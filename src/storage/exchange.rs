//! Moving galleries between the two modes: publish a folder archive into the
//! site (`gallery site import`) and write a site gallery back to a folder
//! (`gallery site export`).

use std::{collections::HashMap, fs, path::Path};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use serde::Serialize;
use url::Url;

use super::{
    durable::{
        ensure_directory, lock_archive, remove_stale_staging, store_original, sync_directory,
    },
    gallery::write_html,
    index::{Entry, INDEX_NAME, INDEX_VERSION, Index, read_index, write_index},
    local_path,
};
use crate::{
    archive::{Disposition, Origin, Picture, Recorded, Sink, SiteSink},
    config::Config,
    db::{
        Db, Page,
        ai::{self, Generated},
        galleries::{self, Gallery, NewGallery},
        images::{AiStatus, Image},
        items::{self, ItemStatus},
        tags::{self, TagSource},
    },
    discovery::{Candidate, ResultMeta},
    enrich::Enriched,
    gallery::{gallery_title, query_title},
    media::{MediaStore, extension},
};

/// The AI text of a stored picture, in the folder archive's form.
fn ai_text(conn: &Connection, item_id: i64, image: &Image) -> Result<Option<Enriched>> {
    let (AiStatus::Done, Some(title), Some(alt), Some(description)) = (
        image.ai.status,
        &image.ai.title,
        &image.ai.alt,
        &image.ai.description,
    ) else {
        return Ok(None);
    };
    let tags = tags::item_tags(conn, item_id)?
        .into_iter()
        .filter(|(_, source)| *source == TagSource::Ai)
        .map(|(tag, _)| tag.name)
        .collect();
    Ok(Some(Enriched {
        title: title.clone(),
        alt: alt.clone(),
        description: description.clone(),
        tags,
        model: image.ai.model.clone().unwrap_or_default(),
        lang: image.ai.lang.clone().unwrap_or_default(),
    }))
}

/// What [`import_folder`] did.
#[derive(Debug, Serialize)]
pub struct ImportReport {
    pub gallery: String,
    /// New kept images.
    pub saved: usize,
    /// New images in the review queue.
    pub review: usize,
    /// Images the gallery already had.
    pub duplicates: usize,
    /// Discarded URLs remembered as seen.
    pub discarded: usize,
    /// Alias URLs of known pictures remembered as seen.
    pub aliases: usize,
    pub similar_links: usize,
    /// Entries whose file is missing or not a supported image.
    pub skipped: usize,
    /// A bounded sample of reasons for `skipped`.
    pub warnings: Vec<String>,
}

/// What [`export_gallery`] did.
#[derive(Debug, Serialize)]
pub struct ExportReport {
    pub gallery: String,
    pub saved: usize,
    pub review: usize,
    pub similar_links: usize,
}

/// Import the folder archive `dir` (a version 1 or 2 index) into the site.
///
/// With `slug`, that gallery is used (and created if it does not exist);
/// otherwise a new gallery titled with the archive's search text is created.
/// Kept and review images are added with their metadata, similar links are
/// preserved, and discarded and alias URLs are remembered so later collection
/// does not fetch them again. Importing the same archive twice adds nothing.
pub fn import_folder(
    db: &Db,
    config: &Config,
    dir: &Path,
    slug: Option<&str>,
) -> Result<ImportReport> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("open archive {}", dir.display()))?;
    ensure!(
        fs::symlink_metadata(dir.join(INDEX_NAME)).is_ok(),
        "there is no archive in {} (no {INDEX_NAME})",
        dir.display()
    );
    let _lock = lock_archive(&dir)?;
    let index = read_index(&dir)?;
    let query = gallery_title(&index.source);
    let gallery = db.write(|tx| {
        if let Some(slug) = slug
            && let Some(existing) = galleries::get_by_slug(tx, slug)?
        {
            return Ok(existing);
        }
        let title = query
            .clone()
            .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "Imported archive".into());
        let source = Url::parse(&index.source).ok();
        galleries::create(
            tx,
            &NewGallery {
                slug: slug.map(str::to_owned),
                query: query_title(&index.source).unwrap_or_default(),
                source_url: Some(index.source.clone()),
                domain: source
                    .as_ref()
                    .filter(|url| crate::discovery::is_http(url))
                    .and_then(|url| url.host_str().map(str::to_owned)),
                ..NewGallery::new(title)
            },
        )
    })?;
    let mut sink = SiteSink::new(db, config, &gallery);
    let mut report = ImportReport {
        gallery: gallery.slug.clone(),
        saved: 0,
        review: 0,
        duplicates: 0,
        discarded: 0,
        aliases: 0,
        similar_links: 0,
        skipped: 0,
        warnings: Vec::new(),
    };
    let skip = |report: &mut ImportReport, text: String| {
        report.skipped += 1;
        if report.warnings.len() < 10 {
            report.warnings.push(text);
        }
    };
    // Archive picture ID (SHA-256) to the picture in the gallery. They differ
    // when the file was converted (BMP) on the way.
    let mut pictures: HashMap<&str, Picture> = HashMap::new();
    for entry in &index.entries {
        let Ok(url) = Url::parse(&entry.url) else {
            skip(&mut report, format!("{}: invalid URL", entry.url));
            continue;
        };
        if entry.status == Disposition::Discard {
            sink.discard(&url)?;
            report.discarded += 1;
            continue;
        }
        let Some(path) = local_path(&dir, entry) else {
            skip(&mut report, format!("{}: the file is missing", entry.url));
            continue;
        };
        let bytes = fs::read(dir.join(path)).with_context(|| format!("read {path}"))?;
        let processed = match sink.process(&bytes) {
            Ok(processed) => processed,
            Err(error) => {
                skip(&mut report, format!("{path}: {error:#}"));
                continue;
            }
        };
        let candidate = Candidate {
            url,
            meta: ResultMeta {
                page_url: entry.page_url.as_deref().and_then(|u| Url::parse(u).ok()),
                page_title: entry.page_title.clone(),
                page_domain: entry.page_domain.clone(),
                snippet: entry.snippet.clone(),
                alt: entry.alt.clone(),
                width: None,
                height: None,
            },
        };
        let listing = entry
            .listing_url
            .as_deref()
            .and_then(|u| Url::parse(u).ok());
        let search_text = entry
            .listing_url
            .as_deref()
            .and_then(query_title)
            .or_else(|| query_title(&index.source));
        let notes = entry
            .reasons
            .iter()
            .chain(&entry.notes)
            .cloned()
            .collect::<Vec<_>>();
        let recorded = sink.record(
            Origin {
                candidate: &candidate,
                listing_url: listing.as_ref(),
                query: search_text.as_deref(),
            },
            &processed,
            entry.status,
            notes,
            entry.evaluation.clone(),
        )?;
        match recorded {
            Recorded::Added(picture) => {
                if picture.status == Disposition::Review {
                    report.review += 1;
                } else {
                    report.saved += 1;
                }
                if let Some(text) = &entry.ai {
                    let image_id = sink.item(&picture.key)?.image.id;
                    let generated = Generated {
                        title: text.title.clone(),
                        alt: text.alt.clone(),
                        description: text.description.clone(),
                        tags: text.tags.clone(),
                        model: text.model.clone(),
                        lang: text.lang.clone(),
                    };
                    db.write(|tx| {
                        ai::store_done(tx, image_id, &generated, config.enrich.max_tags)
                    })?;
                }
                pictures.insert(&entry.sha256, picture);
            }
            Recorded::Duplicate(picture) => {
                report.duplicates += 1;
                pictures.insert(&entry.sha256, picture);
            }
            Recorded::Discarded => report.discarded += 1,
        }
    }
    for alias in &index.aliases {
        let Ok(url) = Url::parse(&alias.url) else {
            continue;
        };
        match pictures.get(alias.sha256.as_str()) {
            Some(picture) => sink.remember_duplicate(&url, &picture.sha256)?,
            None => sink.discard(&url)?,
        }
        report.aliases += 1;
    }
    for (seed, targets) in &index.similar {
        let Some(seed) = pictures.get(seed.as_str()) else {
            continue;
        };
        let seed_id = sink.item(&seed.key)?.item.id;
        for target in targets {
            let Some(target) = pictures.get(target.as_str()) else {
                continue;
            };
            let target_id = sink.item(&target.key)?.item.id;
            if db.write(|tx| items::link_similar(tx, gallery.id, seed_id, target_id))? {
                report.similar_links += 1;
            }
        }
    }
    Ok(report)
}

/// Write the site gallery `slug` as a folder archive in `dir`: originals in
/// `images/` and `review/`, a version 2 `index.json` with every item's
/// metadata and similar links, and the offline `index.html`.
///
/// `dir` is created if needed and must not already hold an archive. URLs the
/// gallery only remembers (discarded or deleted pictures) are not exported.
pub fn export_gallery(db: &Db, config: &Config, slug: &str, dir: &Path) -> Result<ExportReport> {
    let gallery = db
        .read(|conn| galleries::get_by_slug(conn, slug))?
        .with_context(|| format!("there is no gallery {slug:?}"))?;
    ensure_directory(&std::path::absolute(dir)?)
        .with_context(|| format!("create {}", dir.display()))?;
    let dir = dir.canonicalize()?;
    ensure!(
        fs::symlink_metadata(dir.join(INDEX_NAME)).is_err(),
        "{} already holds an archive",
        dir.display()
    );
    let _lock = lock_archive(&dir)?;
    remove_stale_staging(&dir);
    let store = MediaStore::new(&config.data_dir);
    let mut index = Index {
        version: INDEX_VERSION,
        source: source_of(&gallery),
        entries: Vec::new(),
        aliases: Vec::new(),
        similar: Default::default(),
    };
    let mut keys = HashMap::new();
    let mut report = ExportReport {
        gallery: gallery.slug.clone(),
        saved: 0,
        review: 0,
        similar_links: 0,
    };
    let mut offset = 0;
    loop {
        let listing = db
            .read(|conn| items::list(conn, gallery.id, None, Page::new(offset, Page::MAX_LIMIT)))?;
        for view in &listing.items {
            let (item, image) = (&view.item, &view.image);
            let disposition = match item.status {
                ItemStatus::Keep => Disposition::Keep,
                ItemStatus::Review => Disposition::Review,
            };
            let ext = extension(&image.mime).context("unsupported stored MIME type")?;
            let file = store.resolve(&image.media_path()?);
            let bytes = fs::read(&file).with_context(|| format!("read {}", file.display()))?;
            let path = store_original(
                &dir,
                disposition.directory().expect("items are kept or reviewed"),
                &image.sha256,
                ext,
                &bytes,
            )?;
            index.entries.push(Entry {
                listing_url: item.listing_url.clone(),
                url: item.origin_url.clone(),
                sha256: image.sha256.clone(),
                bytes: bytes.len(),
                mime: image.mime.clone(),
                width: image.width,
                height: image.height,
                image_type: image.kind,
                status: disposition,
                path: Some(path),
                page_url: item.page_url.clone(),
                page_title: item.page_title.clone(),
                page_domain: item.page_domain.clone(),
                snippet: item.snippet.clone(),
                alt: item.alt.clone(),
                reasons: Vec::new(),
                notes: item.notes.clone(),
                evaluation: item.evaluation.clone(),
                ai: db.read(|conn| ai_text(conn, item.id, image))?,
            });
            keys.insert(item.id, image.sha256.clone());
            match disposition {
                Disposition::Review => report.review += 1,
                _ => report.saved += 1,
            }
        }
        if !listing.has_more {
            break;
        }
        offset += Page::MAX_LIMIT;
        if offset > Page::MAX_OFFSET {
            bail!("the gallery has more than {} images", Page::MAX_OFFSET);
        }
    }
    for (seed_id, seed_sha) in &keys {
        let related = db.read(|conn| items::list_similar(conn, *seed_id, None, Page::MAX_LIMIT))?;
        let targets: Vec<String> = related
            .iter()
            .filter_map(|view| keys.get(&view.item.id).cloned())
            .collect();
        if !targets.is_empty() {
            report.similar_links += targets.len();
            index.similar.insert(seed_sha.clone(), targets);
        }
    }
    write_index(&dir, &index)?;
    sync_directory(&dir)?;
    write_html(&dir, &index, false)?;
    Ok(report)
}

/// The Yandex URL recorded as the archive's source: the gallery's own, or one
/// built from its search text so the offline gallery carries the same title.
fn source_of(gallery: &Gallery) -> String {
    if let Some(source) = &gallery.source_url
        && query_title(source).is_some()
    {
        return source.clone();
    }
    let text = [gallery.query.as_str(), gallery.title.as_str()]
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .unwrap_or("images");
    let domain = gallery.domain.as_deref().unwrap_or("yandex.com");
    let mut url = Url::parse(&format!("https://{domain}/images/search"))
        .or_else(|_| Url::parse("https://yandex.com/images/search"))
        .expect("a constant URL parses");
    url.query_pairs_mut().append_pair("text", text);
    url.into()
}
