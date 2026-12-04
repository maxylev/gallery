//! The folder archive: originals, `index.json` and the offline gallery.
//!
//! [`FolderSink`] is the archive-mode destination of the collection pipeline.
//! It holds an exclusive lock on the folder, publishes every decision
//! atomically, and keeps the offline gallery in step with the index. Pictures
//! are verified and normalized by the shared [`media`](crate::media) module.

mod durable;
mod exchange;
mod gallery;
mod index;
mod manage;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use url::Url;

use self::{
    durable::{
        ensure_directory, lock_archive, remove_stale_staging, store_original, sync_directory,
    },
    gallery::write_html,
    index::{Alias, Entry, INDEX_NAME, INDEX_VERSION, Index, read_index, write_index},
};
pub use self::{
    exchange::{ExportReport, ImportReport, export_gallery, import_folder},
    manage::{Manage, Managed},
};
use crate::{
    Interrupt,
    archive::{
        Disposition, Origin, Picture, Recorded, Seed, Sink, UPLOAD_SCHEME, display_name,
        process_options, upload_note, upload_url,
    },
    config::Config,
    discovery::{Candidate, Source},
    enrich::{Enricher, PictureContext},
    gallery::{gallery_title, query_title},
    llm::RateLimited,
    media::{self, FileRules, Processed, extension},
};

/// The folder archive of `archive.output`. Holds an exclusive advisory lock
/// until dropped.
pub struct FolderSink {
    config: Config,
    dir: PathBuf,
    offline: bool,
    index: Index,
    urls: HashMap<String, String>,
    /// Every held picture (kept, in review or discarded): SHA-256 to entry position.
    hashes: HashMap<String, usize>,
    seed: Option<String>,
    linked: HashSet<String>,
    interrupt: Interrupt,
    /// Writes AI text per entry; `None` unless `[enrich]` is `enabled` and `auto`.
    enricher: Option<Enricher>,
    _lock: File,
}

impl FolderSink {
    /// Open the archive of `config.archive.output`, creating it if needed.
    /// `source` is the Yandex URL recorded for a new archive.
    pub fn open(config: &Config, source: &Url) -> Result<Self> {
        Self::open_inner(config, Some(source))
    }

    /// Open an archive that must already exist.
    pub fn open_existing(config: &Config) -> Result<Self> {
        Self::open_inner(config, None)
    }

    /// Open the archive for collecting `input` (a query or Yandex URL).
    pub fn for_input(config: &Config, input: &str) -> Result<Self> {
        let source = Source::parse(
            input,
            &config.archive.domain,
            &config.archive.search.query(),
        )?;
        Self::open(config, &source.url)
    }

    /// Open the archive for a picture from the user's computer.
    pub fn for_file(config: &Config, path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .map_or_else(|| "image".into(), |name| name.to_string_lossy());
        let mut source = Url::parse(&format!("{UPLOAD_SCHEME}:"))?;
        source.set_path(&display_name(&name));
        Self::open(config, &source)
    }

    /// Stop at the next safe point when `interrupt` is triggered.
    pub fn with_interrupt(mut self, interrupt: Interrupt) -> Self {
        self.interrupt = interrupt;
        self
    }

    /// Write AI text for every new entry with `enricher`, whatever `[enrich]` says.
    pub fn with_enricher(mut self, enricher: Enricher) -> Self {
        self.enricher = Some(enricher);
        self
    }

    /// The archive folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn open_inner(config: &Config, source: Option<&Url>) -> Result<Self> {
        let dir = &config.archive.output;
        if source.is_none() {
            ensure!(
                fs::symlink_metadata(dir.join(INDEX_NAME)).is_ok(),
                "there is no archive in {} (no {INDEX_NAME})",
                dir.display()
            );
        }
        ensure_directory(&std::path::absolute(dir)?)
            .with_context(|| format!("create archive {}", dir.display()))?;
        let dir = dir.canonicalize()?;
        let lock = lock_archive(&dir)?;
        remove_stale_staging(&dir);
        let index = match read_index(&dir) {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                let source = source.context("the archive has no index")?;
                let index = Index {
                    version: INDEX_VERSION,
                    source: source.to_string(),
                    entries: Vec::new(),
                    aliases: Vec::new(),
                    similar: BTreeMap::new(),
                };
                write_index(&dir, &index)?;
                sync_directory(&dir)?;
                index
            }
            result => result?,
        };
        let urls = index
            .entries
            .iter()
            .map(|entry| (entry.url.clone(), entry.sha256.clone()))
            .chain(
                index
                    .aliases
                    .iter()
                    .map(|alias| (alias.url.clone(), alias.sha256.clone())),
            )
            .collect();
        let hashes = index
            .entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.sha256.clone(), position))
            .collect();
        let sink = Self {
            config: config.clone(),
            dir,
            offline: config.archive.offline,
            index,
            urls,
            hashes,
            seed: None,
            linked: HashSet::new(),
            interrupt: Interrupt::default(),
            enricher: (config.enrich.enabled && config.enrich.auto)
                .then(|| Enricher::new(config))
                .transpose()?,
            _lock: lock,
        };
        sink.refresh_gallery()?;
        Ok(sink)
    }

    /// Rebuild the offline gallery of the archive in `dir` from its index,
    /// without contacting the source.
    pub fn generate_offline(dir: &Path) -> Result<()> {
        let dir = dir.canonicalize()?;
        let _lock = lock_archive(&dir)?;
        write_html(&dir, &read_index(&dir)?, false)
    }

    /// Keep the offline gallery in step with each index checkpoint, so a
    /// browser refresh shows progress and an interrupted run leaves a usable page.
    fn refresh_gallery(&self) -> Result<()> {
        if self.offline {
            write_html(&self.dir, &self.index, true)?;
        }
        Ok(())
    }

    fn find_seed(&self, key: &str) -> Result<&Entry> {
        ensure!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "an image ID is the image's 64-character SHA-256 hex digest"
        );
        self.index
            .entries
            .iter()
            .find(|entry| {
                entry.sha256.eq_ignore_ascii_case(key) && local_path(&self.dir, entry).is_some()
            })
            .context("the image is not in this archive (or its file was deleted)")
    }

    fn picture(&self, sha256: &str) -> Option<Picture> {
        let entry = &self.index.entries[*self.hashes.get(sha256)?];
        Some(Picture {
            key: entry.sha256.clone(),
            sha256: entry.sha256.clone(),
            status: entry.status,
        })
    }

    fn push_relation(&mut self, id: &str) -> bool {
        let Some(seed) = self.seed.as_ref().filter(|seed| seed.as_str() != id) else {
            return false;
        };
        if !self.linked.insert(id.to_owned()) {
            return false;
        }
        self.index
            .similar
            .entry(seed.clone())
            .or_default()
            .push(id.to_owned());
        true
    }

    fn rollback_relation(&mut self, id: &str) {
        self.linked.remove(id);
        let seed = self.seed.as_ref().expect("a relation requires a seed");
        if let Some(related) = self.index.similar.get_mut(seed) {
            related.pop();
            if related.is_empty() {
                self.index.similar.remove(seed);
            }
        }
    }

    /// Ask the model about the entry just pushed. A failure is noted on the
    /// entry; a provider rate limit also turns enrichment off for this run.
    fn enrich_last(&mut self, processed: &Processed, origin: &Origin<'_>) {
        let Some(enricher) = &self.enricher else {
            return;
        };
        let meta = &origin.candidate.meta;
        let context = PictureContext {
            gallery: gallery_title(&self.index.source),
            query: origin.query.map(str::to_owned),
            page_title: meta.page_title.clone(),
            alt: meta.alt.clone(),
            snippet: meta.snippet.clone(),
            domain: meta.page_domain.clone(),
        };
        let result = enricher.enrich(&processed.bytes, processed.info.mime, &context);
        let entry = self
            .index
            .entries
            .last_mut()
            .expect("an entry was just pushed");
        match result {
            Ok(text) => entry.ai = Some(text),
            Err(error) => {
                entry.notes.push(format!("AI enrichment failed: {error:#}"));
                if error.is::<RateLimited>() {
                    self.enricher = None;
                }
            }
        }
    }

    fn remember_alias(
        &mut self,
        url: Url,
        sha256: String,
        listing_url: Option<String>,
    ) -> Result<()> {
        let url: String = url.into();
        self.index.aliases.push(Alias {
            listing_url,
            url: url.clone(),
            sha256: sha256.clone(),
        });
        let linked = self.push_relation(&sha256);
        if let Err(error) = write_index(&self.dir, &self.index) {
            self.index.aliases.pop();
            if linked {
                self.rollback_relation(&sha256);
            }
            return Err(error);
        }
        self.urls.insert(url, sha256);
        sync_directory(&self.dir)?;
        self.refresh_gallery()
    }
}

impl Sink for FolderSink {
    fn config(&self) -> &Config {
        &self.config
    }

    fn interrupt(&self) -> &Interrupt {
        &self.interrupt
    }

    fn seed(&self, key: &str) -> Result<Seed> {
        let entry = self.find_seed(key)?;
        let path = local_path(&self.dir, entry).context("seed image has no local file")?;
        let text = entry
            .listing_url
            .as_deref()
            .and_then(query_title)
            .or_else(|| query_title(&self.index.source));
        Ok(Seed {
            picture: Picture {
                key: entry.sha256.clone(),
                sha256: entry.sha256.clone(),
                status: entry.status,
            },
            original: Url::parse(&entry.url).context("invalid original URL for archived seed")?,
            text,
            file: self.dir.join(path),
            mime: entry.mime.clone(),
        })
    }

    fn bind_seed(&mut self, key: &str) -> Result<()> {
        let sha256 = self.find_seed(key)?.sha256.clone();
        self.linked = self
            .index
            .similar
            .get(&sha256)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        self.seed = Some(sha256);
        Ok(())
    }

    fn seen_url(&self, url: &Url) -> Result<bool> {
        Ok(self.urls.contains_key(url_key(url).as_str()))
    }

    fn has_image(&self, sha256: &str) -> Result<bool> {
        Ok(self.hashes.contains_key(sha256))
    }

    fn relate_known(&mut self, url: &Url) -> Result<()> {
        if self.seed.is_none() {
            return Ok(());
        }
        if let Some(id) = self.urls.get(url_key(url).as_str()).cloned()
            && self.push_relation(&id)
        {
            if let Err(error) = write_index(&self.dir, &self.index) {
                self.rollback_relation(&id);
                return Err(error);
            }
            sync_directory(&self.dir)?;
            self.refresh_gallery()?;
        }
        Ok(())
    }

    fn remember_duplicate(&mut self, url: &Url, sha256: &str) -> Result<()> {
        let url = url_key(url);
        if self.urls.contains_key(url.as_str()) {
            return self.relate_known(&url);
        }
        ensure!(
            self.hashes.contains_key(sha256),
            "duplicate content is not indexed"
        );
        self.remember_alias(url, sha256.to_owned(), None)
    }

    fn record(
        &mut self,
        origin: Origin<'_>,
        processed: &Processed,
        disposition: Disposition,
        notes: Vec<String>,
        evaluation: Option<Value>,
    ) -> Result<Recorded> {
        let url = url_key(&origin.candidate.url);
        let sha256 = processed.sha256.clone();
        let listing_url = origin.listing_url.map(Url::to_string);
        if let Some(known) = self.urls.get(url.as_str()).cloned() {
            self.relate_known(&url)?;
            let picture = self.picture(&known).context("a known URL has no entry")?;
            return Ok(Recorded::Duplicate(picture));
        }
        if self.hashes.contains_key(&sha256) {
            self.remember_alias(url, sha256.clone(), listing_url)?;
            let picture = self.picture(&sha256).context("a known hash has no entry")?;
            return Ok(Recorded::Duplicate(picture));
        }
        let path = disposition
            .directory()
            .map(|dir| {
                store_original(
                    &self.dir,
                    dir,
                    &sha256,
                    processed.extension(),
                    &processed.bytes,
                )
            })
            .transpose()?;
        let url: String = url.into();
        let meta = &origin.candidate.meta;
        // The reasons of a nonconforming picture are kept in `reasons`; the
        // pipeline also passes them as notes.
        let reasons = processed.info.reasons.clone();
        let notes: Vec<String> = notes
            .into_iter()
            .filter(|note| !reasons.contains(note))
            .collect();
        self.index.entries.push(Entry {
            listing_url,
            url: url.clone(),
            sha256: sha256.clone(),
            bytes: processed.bytes.len(),
            mime: processed.info.mime.into(),
            width: processed.info.width,
            height: processed.info.height,
            image_type: processed.info.image_type,
            status: disposition,
            path,
            page_url: meta.page_url.as_ref().map(Url::to_string),
            page_title: meta.page_title.clone(),
            page_domain: meta.page_domain.clone(),
            snippet: meta.snippet.clone(),
            alt: meta.alt.clone(),
            reasons,
            notes,
            evaluation,
            ai: None,
        });
        if disposition != Disposition::Discard {
            self.enrich_last(processed, &origin);
        }
        let linked = self.push_relation(&sha256);
        if let Err(error) = write_index(&self.dir, &self.index) {
            self.index.entries.pop();
            if linked {
                self.rollback_relation(&sha256);
            }
            return Err(error);
        }
        self.urls.insert(url, sha256.clone());
        self.hashes
            .insert(sha256.clone(), self.index.entries.len() - 1);
        sync_directory(&self.dir)?;
        self.refresh_gallery()?;
        Ok(match self.picture(&sha256) {
            Some(picture) if disposition != Disposition::Discard => Recorded::Added(picture),
            _ => Recorded::Discarded,
        })
    }

    fn import_picture(&mut self, bytes: &[u8], file_name: &str) -> Result<Picture> {
        // Any supported, decodable image is accepted; file rules are for downloads.
        let processed = media::process(bytes, &FileRules::default(), process_options(&self.config))
            .context("not a supported image")?;
        if let Some(picture) = self.picture(&processed.sha256) {
            let entry = &self.index.entries[self.hashes[&processed.sha256]];
            ensure!(
                local_path(&self.dir, entry).is_some(),
                "this picture is in the archive but its file was deleted"
            );
            return Ok(picture);
        }
        let candidate = Candidate {
            url: upload_url(&processed.sha256)?,
            meta: Default::default(),
        };
        let origin = Origin {
            candidate: &candidate,
            listing_url: None,
            query: None,
        };
        // Importing must not relate the picture to an earlier seed.
        let seed = self.seed.take();
        let linked = std::mem::take(&mut self.linked);
        let recorded = self.record(
            origin,
            &processed,
            Disposition::Keep,
            vec![upload_note(file_name)],
            None,
        );
        self.seed = seed;
        self.linked = linked;
        match recorded? {
            Recorded::Added(picture) | Recorded::Duplicate(picture) => Ok(picture),
            Recorded::Discarded => bail!("an uploaded picture is always kept"),
        }
    }

    /// Publish the final offline gallery.
    fn finish(&mut self) -> Result<()> {
        if self.offline {
            write_html(&self.dir, &self.index, false)?;
        }
        Ok(())
    }
}

// Seed lookup and the offline gallery only accept files in the archive's
// expected layout, not arbitrary paths supplied by the index.
fn local_path<'a>(root: &Path, entry: &'a Entry) -> Option<&'a str> {
    let path = entry.path.as_deref()?;
    let (group, name) = path.split_once('/')?;
    if group != entry.status.directory()? {
        return None;
    }
    let (stem, ext) = name.rsplit_once('.')?;
    if ext != extension(&entry.mime)? {
        return None;
    }
    let (hash, serial) = stem
        .split_once('-')
        .map_or((stem, None), |(a, b)| (a, Some(b)));
    if hash != entry.sha256
        || hash.len() != 64
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        || serial.is_some_and(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if !fs::symlink_metadata(root.join(group)).ok()?.is_dir()
        || !fs::symlink_metadata(root.join(path)).ok()?.is_file()
    {
        return None;
    }
    Some(path)
}

fn url_key(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    url
}

#[cfg(test)]
mod tests;
