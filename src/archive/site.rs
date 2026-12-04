//! The site's destination of the collection pipeline: a gallery in the database.
//!
//! A [`SiteSink`] sits on top of the database and the media store. It answers
//! "have we seen this URL?", turns a downloaded picture into a stored image and
//! an item with its provenance, and records decisions so that a later run does
//! not fetch the same URL again.

use std::{collections::HashSet, fs};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use url::Url;

use super::sink::{
    Disposition, Origin, Picture, Recorded, Seed, Sink, process_options, upload_note, upload_url,
};
use crate::{
    Interrupt,
    config::Config,
    db::{
        Db, ai,
        galleries::Gallery,
        images::{self, AiStatus, NewImage},
        items::{self, Decision, Inserted, ItemStatus, ItemView, NewItem},
        jobs::{self, JobKind, NewJob},
    },
    discovery::Candidate,
    media::{self, FileRules, MediaStore, Processed},
    util::is_sha256_hex,
};

struct SeedState {
    item_id: i64,
    /// Items already linked to the seed.
    linked: HashSet<i64>,
}

/// Writes collected pictures into one gallery of the site.
pub struct SiteSink<'a> {
    db: &'a Db,
    config: &'a Config,
    media: MediaStore,
    gallery: Gallery,
    interrupt: Interrupt,
    added_by: Option<i64>,
    seed: Option<SeedState>,
    /// Pictures were marked for AI text; `finish` queues the job.
    enrich_pending: bool,
}

/// The picture of an item, in the terms of the pipeline.
pub(crate) fn picture(view: &ItemView) -> Picture {
    Picture {
        key: view.item.key.clone(),
        sha256: view.image.sha256.clone(),
        status: match view.item.status {
            ItemStatus::Keep => Disposition::Keep,
            ItemStatus::Review => Disposition::Review,
        },
    }
}

impl<'a> SiteSink<'a> {
    /// A sink for `gallery`, storing files below `config.data_dir`.
    pub fn new(db: &'a Db, config: &'a Config, gallery: &Gallery) -> Self {
        Self {
            db,
            config,
            media: MediaStore::new(&config.data_dir),
            gallery: gallery.clone(),
            interrupt: Interrupt::default(),
            added_by: None,
            seed: None,
            enrich_pending: false,
        }
    }

    /// Stop at the next safe point when `interrupt` is triggered.
    pub fn with_interrupt(mut self, interrupt: Interrupt) -> Self {
        self.interrupt = interrupt;
        self
    }

    /// Record `user_id` as the one who added the collected items.
    pub fn added_by(mut self, user_id: Option<i64>) -> Self {
        self.added_by = user_id;
        self
    }

    pub fn gallery(&self) -> &Gallery {
        &self.gallery
    }

    pub fn db(&self) -> &'a Db {
        self.db
    }

    /// The item of this gallery with `key` (or its full SHA-256).
    pub fn item(&self, key: &str) -> Result<ItemView> {
        let gallery_id = self.gallery.id;
        self.db
            .read(|conn| {
                if is_sha256_hex(key)
                    && let Some(image) = images::get_by_sha256(conn, key)?
                {
                    return items::find_by_image(conn, gallery_id, image.id);
                }
                items::get_by_key(conn, gallery_id, key)
            })?
            .with_context(|| {
                format!(
                    "there is no image {key:?} in the gallery {}",
                    self.gallery.slug
                )
            })
    }

    fn link(&mut self, item_id: i64) -> Result<()> {
        let Some(seed) = &mut self.seed else {
            return Ok(());
        };
        if item_id == seed.item_id || !seed.linked.insert(item_id) {
            return Ok(());
        }
        let (gallery_id, seed_id) = (self.gallery.id, seed.item_id);
        self.db
            .write(|tx| items::link_similar(tx, gallery_id, seed_id, item_id))?;
        Ok(())
    }

    /// Remember a URL without keeping its picture.
    pub fn discard(&mut self, url: &Url) -> Result<()> {
        let gallery_id = self.gallery.id;
        self.db
            .write(|tx| items::record_seen(tx, gallery_id, url, None, Decision::Discard))
    }
}

impl Sink for SiteSink<'_> {
    fn config(&self) -> &Config {
        self.config
    }

    fn interrupt(&self) -> &Interrupt {
        &self.interrupt
    }

    fn seed(&self, key: &str) -> Result<Seed> {
        let item = self.item(key)?;
        let file = self.media.resolve(&item.image.media_path()?);
        ensure!(
            fs::symlink_metadata(&file).is_ok_and(|metadata| metadata.is_file()),
            "the file of image {key} is missing"
        );
        let text = [
            item.item.query.as_deref(),
            Some(self.gallery.query.as_str()),
        ]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty())
        .map(str::to_owned);
        Ok(Seed {
            original: Url::parse(&item.item.origin_url)
                .context("invalid original URL of the seed image")?,
            mime: item.image.mime.clone(),
            text,
            file,
            picture: picture(&item),
        })
    }

    fn bind_seed(&mut self, key: &str) -> Result<()> {
        // The picture and its file must exist.
        self.seed(key)?;
        let item_id = self.item(key)?.item.id;
        let linked = self
            .db
            .read(|conn| items::similar_item_ids(conn, item_id))?;
        self.seed = Some(SeedState { item_id, linked });
        Ok(())
    }

    fn seen_url(&self, url: &Url) -> Result<bool> {
        let gallery_id = self.gallery.id;
        Ok(self
            .db
            .read(|conn| items::seen(conn, gallery_id, url))?
            .is_some())
    }

    fn has_image(&self, sha256: &str) -> Result<bool> {
        let gallery_id = self.gallery.id;
        Ok(self
            .db
            .read(|conn| {
                let Some(image) = images::get_by_sha256(conn, sha256)? else {
                    return Ok(None);
                };
                items::find_by_image(conn, gallery_id, image.id)
            })?
            .is_some())
    }

    fn relate_known(&mut self, url: &Url) -> Result<()> {
        if self.seed.is_none() {
            return Ok(());
        }
        let gallery_id = self.gallery.id;
        let found = self.db.read(|conn| {
            let Some(image_id) = items::seen(conn, gallery_id, url)?.and_then(|seen| seen.image_id)
            else {
                return Ok(None);
            };
            Ok(items::find_by_image(conn, gallery_id, image_id)?.map(|view| view.item.id))
        })?;
        if let Some(item_id) = found {
            self.link(item_id)?;
        }
        Ok(())
    }

    fn remember_duplicate(&mut self, url: &Url, sha256: &str) -> Result<()> {
        let gallery_id = self.gallery.id;
        let view = self
            .db
            .write(|tx| {
                let Some(image) = images::get_by_sha256(tx, sha256)? else {
                    return Ok(None);
                };
                let Some(view) = items::find_by_image(tx, gallery_id, image.id)? else {
                    return Ok(None);
                };
                items::record_seen(tx, gallery_id, url, Some(image.id), view.item.status.into())?;
                Ok(Some(view))
            })?
            .context("duplicate content is not in this gallery")?;
        self.link(view.item.id)
    }

    fn record(
        &mut self,
        origin: Origin<'_>,
        processed: &Processed,
        disposition: Disposition,
        notes: Vec<String>,
        evaluation: Option<Value>,
    ) -> Result<Recorded> {
        let mut url = origin.candidate.url.clone();
        url.set_fragment(None);
        let status = match disposition {
            Disposition::Keep => ItemStatus::Keep,
            Disposition::Review => ItemStatus::Review,
            Disposition::Discard => {
                self.discard(&url)?;
                return Ok(Recorded::Discarded);
            }
        };
        self.media.save(processed, self.config.archive.max_pixels)?;
        let meta = &origin.candidate.meta;
        let gallery_id = self.gallery.id;
        let seed_id = self.seed.as_ref().map(|seed| seed.item_id);
        let enrich = self.config.enrich.enabled && self.config.enrich.auto;
        let mut marked = false;
        let inserted = self.db.write(|tx| {
            let (image, _) = images::insert(
                tx,
                &NewImage {
                    sha256: processed.sha256.clone(),
                    mime: processed.info.mime.to_owned(),
                    width: processed.info.width,
                    height: processed.info.height,
                    bytes: i64::try_from(processed.bytes.len())?,
                    kind: processed.info.image_type,
                },
            )?;
            // A picture without AI text waits for it (new pictures, and ones
            // that were collected while enrichment was off).
            if enrich && image.ai.status == AiStatus::None {
                marked = ai::mark_pending(tx, image.id)?;
            }
            let inserted = items::insert(
                tx,
                &NewItem {
                    status,
                    added_by: self.added_by,
                    page_url: meta.page_url.as_ref().map(Url::to_string),
                    page_title: meta.page_title.clone(),
                    page_domain: meta.page_domain.clone(),
                    snippet: meta.snippet.clone(),
                    alt: meta.alt.clone(),
                    listing_url: origin.listing_url.map(Url::to_string),
                    query: origin.query.map(str::to_owned),
                    notes,
                    evaluation,
                    ..NewItem::new(gallery_id, image.id, url.as_str())
                },
            )?;
            let view = inserted.view();
            items::record_seen(
                tx,
                gallery_id,
                &url,
                Some(image.id),
                view.item.status.into(),
            )?;
            if let Some(seed_id) = seed_id {
                items::link_similar(tx, gallery_id, seed_id, view.item.id)?;
            }
            Ok(inserted)
        })?;
        let (view, added) = match inserted {
            Inserted::Created(view) => (view, true),
            Inserted::Existing(view) => (view, false),
        };
        self.enrich_pending |= marked;
        if let Some(seed) = &mut self.seed {
            seed.linked.insert(view.item.id);
        }
        Ok(if added {
            Recorded::Added(picture(&view))
        } else {
            Recorded::Duplicate(picture(&view))
        })
    }

    fn import_picture(&mut self, bytes: &[u8], file_name: &str) -> Result<Picture> {
        let processed = media::process(bytes, &FileRules::default(), process_options(self.config))
            .context("not a supported image")?;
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
        let recorded = self.record(
            origin,
            &processed,
            Disposition::Keep,
            vec![upload_note(file_name)],
            None,
        );
        self.seed = seed;
        match recorded? {
            Recorded::Added(picture) | Recorded::Duplicate(picture) => Ok(picture),
            Recorded::Discarded => bail!("an uploaded picture is always kept"),
        }
    }

    /// Queue the `enrich` job for the pictures this run marked, unless one is
    /// already waiting for this gallery.
    fn finish(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.enrich_pending) {
            return Ok(());
        }
        let gallery_id = self.gallery.id;
        self.db.write_quiet(|tx| {
            if !jobs::has_queued(tx, JobKind::Enrich, Some(gallery_id))? {
                jobs::enqueue(
                    tx,
                    &NewJob {
                        gallery_id: Some(gallery_id),
                        user_id: self.added_by,
                        ..NewJob::new(
                            JobKind::Enrich,
                            serde_json::json!({ "gallery_id": gallery_id }),
                        )
                    },
                )?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        archive::display_name,
        db::{
            galleries::{self, NewGallery},
            testing,
        },
        discovery::ResultMeta,
        media::tests::raster_fixture,
    };
    use image::ImageFormat;

    fn setup() -> (tempfile::TempDir, Db, Config) {
        let (dir, db) = testing::open();
        let config = Config {
            data_dir: dir.path().to_owned(),
            ..Config::default()
        };
        (dir, db, config)
    }

    fn gallery(db: &Db, title: &str) -> Gallery {
        db.write(|tx| galleries::create(tx, &NewGallery::new(title)))
            .unwrap()
    }

    fn candidate(url: &str) -> Candidate {
        Candidate {
            url: Url::parse(url).unwrap(),
            meta: ResultMeta {
                page_url: Some(Url::parse("https://pages.example/p").unwrap()),
                page_title: Some("Page".into()),
                page_domain: Some("pages.example".into()),
                snippet: Some("Around".into()),
                alt: Some("Alt".into()),
                width: None,
                height: None,
            },
        }
    }

    #[test]
    fn display_names_are_single_line_and_short() {
        assert_eq!(display_name("C:\\photos\\Red fox.png"), "Red fox.png");
        assert_eq!(display_name("/tmp/a\nb.png"), "ab.png");
        assert_eq!(display_name("  "), "image");
        assert_eq!(display_name(&"x".repeat(500)).len(), 120);
    }

    fn record_png(sink: &mut SiteSink<'_>, width: u32, url: &str) {
        let processed = sink
            .process(&raster_fixture(ImageFormat::Png, width))
            .unwrap();
        let found = candidate(url);
        let origin = Origin {
            candidate: &found,
            listing_url: None,
            query: Some("fox"),
        };
        sink.record(origin, &processed, Disposition::Keep, Vec::new(), None)
            .unwrap();
    }

    fn enrich_jobs(db: &Db) -> i64 {
        db.read(|conn| {
            Ok(
                conn.query_row("SELECT count(*) FROM jobs WHERE kind = 'enrich'", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap()
    }

    #[test]
    fn auto_enrichment_marks_pictures_and_queues_one_job() {
        let (_dir, db, mut config) = setup();
        let g = gallery(&db, "Foxes");
        // Off by default: nothing is marked or queued.
        let mut sink = SiteSink::new(&db, &config, &g);
        record_png(&mut sink, 3, "https://origin.example/off.png");
        sink.finish().unwrap();
        assert_eq!(enrich_jobs(&db), 0);
        assert_eq!(
            db.read(|c| ai::count_candidates(c, None, false)).unwrap(),
            1,
            "the picture still has no AI text"
        );
        let pending = |db: &Db| -> i64 {
            db.read(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM images WHERE ai_status = 'pending'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(pending(&db), 0);

        config.enrich.enabled = true;
        config.enrich.auto = true;
        let mut sink = SiteSink::new(&db, &config, &g);
        record_png(&mut sink, 4, "https://origin.example/a.png");
        record_png(&mut sink, 5, "https://origin.example/b.png");
        sink.finish().unwrap();
        sink.finish().unwrap();
        assert_eq!(pending(&db), 2);
        assert_eq!(enrich_jobs(&db), 1);
        let job = db.read(|c| crate::db::jobs::get(c, 1)).unwrap().unwrap();
        assert_eq!(job.gallery_id, Some(g.id));
        assert_eq!(job.params["gallery_id"], g.id);
        // Another run while the job still waits does not queue a second one.
        let mut sink = SiteSink::new(&db, &config, &g);
        record_png(&mut sink, 6, "https://origin.example/c.png");
        sink.finish().unwrap();
        assert_eq!(pending(&db), 3);
        assert_eq!(enrich_jobs(&db), 1);
    }

    #[test]
    fn records_provenance_and_remembers_the_url() {
        let (_dir, db, config) = setup();
        let g = gallery(&db, "Foxes");
        let mut collector = SiteSink::new(&db, &config, &g).added_by(None);
        let bytes = raster_fixture(ImageFormat::Png, 3);
        let processed = collector.process(&bytes).unwrap();
        let found = candidate("https://origin.example/a.png#fragment");
        let listing = Url::parse("https://yandex.com/images/search?text=fox").unwrap();
        let origin = Origin {
            candidate: &found,
            listing_url: Some(&listing),
            query: Some("fox"),
        };

        let recorded = collector
            .record(
                origin,
                &processed,
                Disposition::Keep,
                vec!["note".into()],
                Some(serde_json::json!({"accepted": true})),
            )
            .unwrap();
        let Recorded::Added(picture) = recorded else {
            panic!("expected an added item")
        };
        let view = collector.item(&picture.key).unwrap();
        assert_eq!(view.item.origin_url, "https://origin.example/a.png");
        assert_eq!(
            view.item.page_url.as_deref(),
            Some("https://pages.example/p")
        );
        assert_eq!(view.item.page_title.as_deref(), Some("Page"));
        assert_eq!(view.item.page_domain.as_deref(), Some("pages.example"));
        assert_eq!(view.item.snippet.as_deref(), Some("Around"));
        assert_eq!(view.item.alt.as_deref(), Some("Alt"));
        assert_eq!(view.item.listing_url.as_deref(), Some(listing.as_str()));
        assert_eq!(view.item.query.as_deref(), Some("fox"));
        assert_eq!(view.item.notes, ["note"]);
        assert_eq!(view.image.sha256, processed.sha256);
        assert_eq!((view.image.width, view.image.height), (3, 2));
        assert!(
            config
                .data_dir
                .join(view.image.media_path().unwrap())
                .is_file()
        );
        assert!(
            config
                .data_dir
                .join(view.image.thumb_path(320).unwrap())
                .is_file()
        );

        // The URL, with or without a fragment, is known; the picture is a duplicate.
        assert!(
            collector
                .seen_url(&Url::parse("https://origin.example/a.png").unwrap())
                .unwrap()
        );
        assert!(
            !collector
                .seen_url(&Url::parse("https://origin.example/b.png").unwrap())
                .unwrap()
        );
        assert!(collector.has_image(&processed.sha256).unwrap());
        let mirror = candidate("https://mirror.example/a-copy.png");
        let origin = Origin {
            candidate: &mirror,
            listing_url: None,
            query: None,
        };
        let again = collector
            .record(origin, &processed, Disposition::Review, vec![], None)
            .unwrap();
        assert!(matches!(again, Recorded::Duplicate(ref dup) if dup.key == view.item.key));
        assert!(collector.seen_url(&mirror.url).unwrap());
    }

    #[test]
    fn review_and_discard_decisions() {
        let (_dir, db, config) = setup();
        let g = gallery(&db, "Foxes");
        let mut collector = SiteSink::new(&db, &config, &g);
        let review = collector
            .process(&raster_fixture(ImageFormat::Png, 4))
            .unwrap();
        let discarded = collector
            .process(&raster_fixture(ImageFormat::Png, 5))
            .unwrap();
        let (a, b) = (
            candidate("https://origin.example/a.png"),
            candidate("https://origin.example/b.png"),
        );
        let origin = |candidate| Origin {
            candidate,
            listing_url: None,
            query: None,
        };

        let Recorded::Added(picture) = collector
            .record(origin(&a), &review, Disposition::Review, vec![], None)
            .unwrap()
        else {
            panic!("expected an item")
        };
        assert_eq!(picture.status, Disposition::Review);
        assert_eq!(
            collector
                .record(origin(&b), &discarded, Disposition::Discard, vec![], None)
                .unwrap(),
            Recorded::Discarded
        );
        assert!(collector.seen_url(&b.url).unwrap());
        assert!(
            !collector.has_image(&discarded.sha256).unwrap(),
            "a discarded picture is not stored"
        );
        let images: i64 = db
            .read(|c| Ok(c.query_row("SELECT count(*) FROM images", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(images, 1);
        let g = db.read(|c| galleries::get(c, g.id)).unwrap().unwrap();
        assert_eq!(g.item_count, 0, "review items are not public");
    }

    #[test]
    fn an_image_stored_for_another_gallery_is_reused() {
        let (_dir, db, config) = setup();
        let (first, second) = (gallery(&db, "One"), gallery(&db, "Two"));
        let bytes = raster_fixture(ImageFormat::Png, 3);
        let found = candidate("https://origin.example/a.png");
        let origin = Origin {
            candidate: &found,
            listing_url: None,
            query: None,
        };
        let mut one = SiteSink::new(&db, &config, &first);
        let processed = one.process(&bytes).unwrap();
        one.record(origin, &processed, Disposition::Keep, vec![], None)
            .unwrap();
        let mut two = SiteSink::new(&db, &config, &second);
        assert!(
            !two.has_image(&processed.sha256).unwrap(),
            "duplicates are per gallery"
        );
        two.record(origin, &processed, Disposition::Keep, vec![], None)
            .unwrap();
        let images: i64 = db
            .read(|c| Ok(c.query_row("SELECT count(*) FROM images", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(images, 1);
    }

    #[test]
    fn similar_results_are_linked_to_the_seed_including_known_ones() {
        let (_dir, db, config) = setup();
        let g = gallery(&db, "Foxes");
        let mut collector = SiteSink::new(&db, &config, &g);
        let seed_bytes = raster_fixture(ImageFormat::Png, 3);
        let seed_picture = collector
            .import_picture(&seed_bytes, "C:\\x\\seed.png")
            .unwrap();
        let seed_item = collector.item(&seed_picture.key).unwrap();
        assert_eq!(
            seed_item.item.origin_url,
            format!("upload:{}", seed_item.image.sha256)
        );
        assert_eq!(seed_item.item.notes, ["uploaded as seed.png"]);
        let again = collector.import_picture(&seed_bytes, "other.png").unwrap();
        assert_eq!(again, seed_picture, "the same bytes are stored once");
        assert!(collector.import_picture(b"not an image", "x.png").is_err());

        let seed = collector.seed(&seed_item.item.key).unwrap();
        assert!(seed.text.is_none() && seed.file.is_file());
        assert_eq!(seed.mime, "image/png");
        assert_eq!(
            collector.seed(&seed_item.image.sha256).unwrap().picture,
            seed_picture
        );
        assert!(collector.seed("missing").is_err());

        // Items collected before the seed was bound can be related afterwards.
        let known = candidate("https://origin.example/known.png");
        let known_image = collector
            .process(&raster_fixture(ImageFormat::Png, 4))
            .unwrap();
        let origin = Origin {
            candidate: &known,
            listing_url: None,
            query: None,
        };
        collector
            .record(origin, &known_image, Disposition::Keep, vec![], None)
            .unwrap();
        collector.bind_seed(&seed_item.item.key).unwrap();
        collector.relate_known(&known.url).unwrap();
        collector.relate_known(&known.url).unwrap();
        let fresh = candidate("https://origin.example/fresh.png");
        let fresh_image = collector
            .process(&raster_fixture(ImageFormat::Png, 5))
            .unwrap();
        let origin = Origin {
            candidate: &fresh,
            listing_url: None,
            query: None,
        };
        collector
            .record(origin, &fresh_image, Disposition::Keep, vec![], None)
            .unwrap();
        // A new URL for a known picture is related too.
        let mirror = Url::parse("https://mirror.example/known-copy.png").unwrap();
        collector
            .remember_duplicate(&mirror, &known_image.sha256)
            .unwrap();
        assert!(collector.seen_url(&mirror).unwrap());
        assert!(
            collector
                .remember_duplicate(&mirror, &"0".repeat(64))
                .is_err()
        );

        let linked = db
            .read(|c| items::list_similar(c, seed_item.item.id, None, 10))
            .unwrap();
        let urls: Vec<_> = linked.iter().map(|v| v.item.origin_url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://origin.example/known.png",
                "https://origin.example/fresh.png"
            ]
        );

        // A rebound collector knows the existing links and adds no duplicates.
        let mut later = SiteSink::new(&db, &config, &g);
        later.bind_seed(&seed_item.item.key).unwrap();
        later.relate_known(&known.url).unwrap();
        assert_eq!(
            db.read(|c| items::list_similar(c, seed_item.item.id, None, 10))
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn seeds_take_their_search_text_from_the_item_or_the_gallery() {
        let (_dir, db, config) = setup();
        let g = db
            .write(|tx| {
                galleries::create(
                    tx,
                    &NewGallery {
                        query: "red fox".into(),
                        ..NewGallery::new("Foxes")
                    },
                )
            })
            .unwrap();
        let mut collector = SiteSink::new(&db, &config, &g);
        let found = candidate("https://origin.example/a.png");
        let processed = collector
            .process(&raster_fixture(ImageFormat::Png, 3))
            .unwrap();
        let origin = Origin {
            candidate: &found,
            listing_url: None,
            query: Some("arctic fox"),
        };
        let Recorded::Added(first) = collector
            .record(origin, &processed, Disposition::Keep, vec![], None)
            .unwrap()
        else {
            panic!("expected an item")
        };
        assert_eq!(
            collector.seed(&first.key).unwrap().text.as_deref(),
            Some("arctic fox")
        );
        let other = collector
            .process(&raster_fixture(ImageFormat::Png, 4))
            .unwrap();
        let candidate = candidate("https://origin.example/b.png");
        let origin = Origin {
            candidate: &candidate,
            listing_url: None,
            query: None,
        };
        let Recorded::Added(second) = collector
            .record(origin, &other, Disposition::Keep, vec![], None)
            .unwrap()
        else {
            panic!("expected an item")
        };
        assert_eq!(
            collector.seed(&second.key).unwrap().text.as_deref(),
            Some("red fox")
        );
        // A deleted file makes the seed unusable.
        let view = collector.item(&second.key).unwrap();
        let path = config.data_dir.join(view.image.media_path().unwrap());
        std::fs::remove_file(path).unwrap();
        assert!(collector.seed(&second.key).is_err());
    }
}
