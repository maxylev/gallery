use std::fs;

use image::ImageFormat;
use serde_json::{Value, json};

use super::*;
use crate::{
    archive::{Disposition, Origin, Recorded, Sink},
    config::ArchiveConfig,
    discovery::{Candidate, ResultMeta},
    gallery::embedded_data,
    media::{FileRules, tests::raster_fixture},
    util::sha256_hex,
};

fn config(dir: &Path, offline: bool) -> Config {
    Config {
        archive: ArchiveConfig {
            output: dir.to_owned(),
            offline,
            ..ArchiveConfig::default()
        },
        ..Config::default()
    }
}

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

fn candidate(text: &str) -> Candidate {
    Candidate {
        url: url(text),
        meta: ResultMeta::default(),
    }
}

fn open(dir: &Path, offline: bool) -> FolderSink {
    FolderSink::open(&config(dir, offline), &url("https://example.com/search")).unwrap()
}

fn record(
    sink: &mut FolderSink,
    candidate: &Candidate,
    bytes: &[u8],
    disposition: Disposition,
    notes: Vec<String>,
    evaluation: Option<Value>,
) -> Recorded {
    let processed = sink.process(bytes).unwrap();
    let origin = Origin {
        candidate,
        listing_url: None,
        query: None,
    };
    sink.record(origin, &processed, disposition, notes, evaluation)
        .unwrap()
}

fn keep(sink: &mut FolderSink, text: &str, bytes: &[u8]) -> Recorded {
    record(
        sink,
        &candidate(text),
        bytes,
        Disposition::Keep,
        vec![],
        None,
    )
}

fn index_of(dir: &Path) -> Index {
    read_index(dir).unwrap()
}

#[test]
fn publishes_empty_and_incremental_index_and_preserves_originals_on_collision() {
    let dir = tempfile::tempdir().unwrap();
    let url_a = url("https://example.com/not-a-png.jpg#first");
    let other = candidate("https://other.example/same-image");
    let third_url = url("https://third.example/same-image");
    let bytes = raster_fixture(ImageFormat::Png, 2);
    let mut sink = open(dir.path(), false);
    assert!(index_of(dir.path()).entries.is_empty());
    assert_eq!(index_of(dir.path()).version, 2);
    assert!(
        FolderSink::open(&config(dir.path(), false), &url_a).is_err(),
        "the archive is locked while a run holds it"
    );

    let group = dir.path().join("images");
    fs::create_dir(&group).unwrap();
    let occupied = group.join(format!("{}.png", sha256_hex(&bytes)));
    fs::write(&occupied, b"do not overwrite").unwrap();
    let first = Candidate {
        url: url_a.clone(),
        meta: ResultMeta::default(),
    };
    assert!(matches!(
        record(&mut sink, &first, &bytes, Disposition::Keep, vec![], None),
        Recorded::Added(_)
    ));
    assert!(matches!(
        record(&mut sink, &other, &bytes, Disposition::Review, vec![], None),
        Recorded::Duplicate(picture) if picture.status == Disposition::Keep
    ));
    assert!(
        sink.remember_duplicate(&third_url, &sha256_hex(b"unknown"))
            .is_err()
    );
    let sha256 = sha256_hex(&bytes);
    sink.remember_duplicate(&third_url, &sha256).unwrap();
    sink.remember_duplicate(&third_url, &sha256).unwrap();
    assert!(
        sink.seen_url(&url("https://example.com/not-a-png.jpg"))
            .unwrap()
    );
    let index = index_of(dir.path());
    assert_eq!(index.entries.len(), 1);
    assert_eq!(index.aliases.len(), 2);
    assert_eq!(index.aliases[1].url, third_url.as_str());
    assert_eq!(index.aliases[1].sha256, index.entries[0].sha256);
    let entry = &index.entries[0];
    assert_eq!(entry.sha256, sha256);
    assert!(entry.path.as_ref().unwrap().ends_with("-1.png"));
    assert_eq!(
        fs::read(dir.path().join(entry.path.as_ref().unwrap())).unwrap(),
        bytes
    );
    assert_eq!(fs::read(occupied).unwrap(), b"do not overwrite");
    sink.finish().unwrap();
    assert!(!dir.path().join("index.html").exists());
    drop(sink);

    let sink = open(dir.path(), false);
    assert!(sink.seen_url(&url_a).unwrap());
    assert!(sink.seen_url(&other.url).unwrap());
    assert!(sink.seen_url(&third_url).unwrap());
    assert!(sink.has_image(&sha256).unwrap());
    assert!(!sink.has_image(&sha256_hex(b"other")).unwrap());
}

#[test]
fn entries_keep_the_metadata_of_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut sink = open(dir.path(), false);
    let found = Candidate {
        url: url("https://origin.example/a.png"),
        meta: ResultMeta {
            page_url: Some(url("https://pages.example/garden")),
            page_title: Some("Garden".into()),
            page_domain: Some("pages.example".into()),
            snippet: Some("Close-up".into()),
            alt: Some("A garden".into()),
            width: Some(9),
            height: Some(9),
        },
    };
    let listing = url("https://yandex.com/images/search?text=garden");
    let bytes = raster_fixture(ImageFormat::Png, 2);
    let processed = sink.process(&bytes).unwrap();
    let origin = Origin {
        candidate: &found,
        listing_url: Some(&listing),
        query: Some("garden"),
    };
    sink.record(origin, &processed, Disposition::Keep, vec![], None)
        .unwrap();
    drop(sink);

    let text = fs::read_to_string(dir.path().join("index.json")).unwrap();
    let json: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["version"], 2);
    let entry = &json["entries"][0];
    assert_eq!(entry["url"], "https://origin.example/a.png");
    assert_eq!(entry["listing_url"], listing.as_str());
    assert_eq!(entry["page_url"], "https://pages.example/garden");
    assert_eq!(entry["page_title"], "Garden");
    assert_eq!(entry["page_domain"], "pages.example");
    assert_eq!(entry["snippet"], "Close-up");
    assert_eq!(entry["alt"], "A garden");
    assert!(
        entry.get("source").is_none(),
        "`source` is now `listing_url`"
    );
    // Entries without metadata do not write empty fields.
    let mut sink = open(dir.path(), false);
    keep(
        &mut sink,
        "https://origin.example/b.png",
        &raster_fixture(ImageFormat::Png, 3),
    );
    drop(sink);
    let json: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("index.json")).unwrap()).unwrap();
    assert!(json["entries"][1].get("page_url").is_none());
    assert!(json["entries"][1].get("listing_url").is_none());
}

#[test]
fn a_version_1_index_still_opens_and_is_upgraded_on_the_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = raster_fixture(ImageFormat::Png, 2);
    let sha256 = sha256_hex(&bytes);
    fs::create_dir(dir.path().join("images")).unwrap();
    fs::write(dir.path().join(format!("images/{sha256}.png")), &bytes).unwrap();
    let old = json!({
        "version": 1,
        "source": "https://yandex.com/images/search?text=old+fox",
        "entries": [{
            "source": "https://yandex.com/images/search?text=old+fox&p=1",
            "url": "https://origin.example/old.png",
            "sha256": sha256,
            "bytes": bytes.len(),
            "mime": "image/png",
            "width": 2, "height": 2,
            "image_type": "still",
            "status": "keep",
            "path": format!("images/{sha256}.png"),
            "reasons": [], "notes": ["kept"], "evaluation": null
        }],
        "aliases": [{
            "source": "https://yandex.com/images/search?text=old+fox",
            "url": "https://mirror.example/old.png",
            "sha256": sha256
        }]
    });
    fs::write(dir.path().join("index.json"), old.to_string()).unwrap();

    let index = index_of(dir.path());
    assert_eq!(index.version, 2);
    let entry = &index.entries[0];
    assert_eq!(
        entry.listing_url.as_deref(),
        Some("https://yandex.com/images/search?text=old+fox&p=1"),
        "`source` is the listing URL"
    );
    assert!(entry.page_url.is_none() && entry.page_title.is_none() && entry.alt.is_none());
    assert_eq!(
        index.aliases[0].listing_url.as_deref(),
        Some("https://yandex.com/images/search?text=old+fox")
    );

    let mut sink = FolderSink::open_existing(&config(dir.path(), true)).unwrap();
    assert!(
        sink.seen_url(&url("https://mirror.example/old.png"))
            .unwrap()
    );
    assert_eq!(
        sink.seed(&sha256).unwrap().text.as_deref(),
        Some("old fox"),
        "the search text comes from the entry's listing"
    );
    keep(
        &mut sink,
        "https://origin.example/new.png",
        &raster_fixture(ImageFormat::Png, 3),
    );
    drop(sink);
    let json: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("index.json")).unwrap()).unwrap();
    assert_eq!(json["version"], 2);
    assert_eq!(
        json["entries"][0]["listing_url"],
        entry.listing_url.as_deref().unwrap()
    );
    let html = fs::read_to_string(dir.path().join("index.html")).unwrap();
    let data = embedded_data(&html);
    assert_eq!(data["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        data["items"][0]["listing_url"],
        "https://yandex.com/images/search?text=old+fox&p=1"
    );
    assert!(data["items"][0]["page_url"].is_null());
}

#[test]
fn offline_gallery_embeds_metadata_safely_and_links_only_local_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = url("https://example.com/?x=1&y=2");
    let hostile = Candidate {
        url: url("javascript:alert(1)"),
        meta: ResultMeta {
            page_url: Some(url("https://pages.example/p?a=1&b=2")),
            page_title: Some("</script><script>alert(1)</script>".into()),
            page_domain: Some("pages.example".into()),
            snippet: Some("<img src=x onerror=alert(1)>".into()),
            alt: Some("\u{2028}alt".into()),
            width: None,
            height: None,
        },
    };
    let discard_url = candidate("https://example.com/discard");
    let bytes = raster_fixture(ImageFormat::Png, 1);
    let discarded = raster_fixture(ImageFormat::Png, 2);
    let mut sink = FolderSink::open(&config(dir.path(), true), &source).unwrap();
    let path = dir.path().join("index.html");
    let live = embedded_data(&fs::read_to_string(&path).unwrap());
    assert_eq!(live["live"], true);
    assert_eq!(live["items"], serde_json::json!([]));
    record(
        &mut sink,
        &hostile,
        &bytes,
        Disposition::Review,
        vec!["<script>alert('x')</script>".into()],
        Some(serde_json::json!({"text": "</pre>"})),
    );
    // Each checkpoint refreshes the gallery before the run finishes.
    let checkpoint = embedded_data(&fs::read_to_string(&path).unwrap());
    assert_eq!(checkpoint["items"].as_array().unwrap().len(), 1);
    record(
        &mut sink,
        &discard_url,
        &discarded,
        Disposition::Discard,
        vec![],
        None,
    );
    let mut index = index_of(dir.path());
    assert!(index.entries[1].path.is_none());
    assert!(sink.has_image(&sha256_hex(&discarded)).unwrap());
    sink.finish().unwrap();
    drop(sink);
    let html = fs::read_to_string(&path).unwrap();
    assert!(!html.contains("<script>alert"));
    assert!(!html.contains("<img src=x"));
    assert!(!html.contains("</pre>"));
    assert!(html.contains("script-src 'sha256-"));
    let data = embedded_data(&html);
    assert_eq!(data["live"], false);
    assert_eq!(data["source"], "https://example.com/?x=1&y=2");
    let items = data["items"].as_array().unwrap();
    assert_eq!(
        items[0]["path"],
        format!("review/{}.png", sha256_hex(&bytes))
    );
    assert_eq!(items[0]["notes"][0], "<script>alert('x')</script>");
    assert!(items[0]["evaluation"].as_str().unwrap().contains("</pre>"));
    assert_eq!(items[0]["page_url"], "https://pages.example/p?a=1&b=2");
    assert_eq!(
        items[0]["page_title"], "</script><script>alert(1)</script>",
        "text is data; the script escapes it when it shows it"
    );
    assert_eq!(items[0]["page_domain"], "pages.example");
    assert_eq!(items[0]["snippet"], "<img src=x onerror=alert(1)>");
    assert_eq!(items[0]["alt"], "\u{2028}alt");
    // A non-HTTP original cannot be reverse-searched; discarded entries have no file.
    assert!(items[0]["command"].is_null());
    assert!(items[1]["path"].is_null());
    assert!(html.contains(r#"<dialog id="viewer""#));

    index.entries[0].path = Some("review/../../outside.png".into());
    write_index(dir.path(), &index).unwrap();
    fs::remove_file(&path).unwrap();
    FolderSink::generate_offline(dir.path()).unwrap();
    let html = fs::read_to_string(path).unwrap();
    assert!(!html.contains("outside.png"));
    assert!(embedded_data(&html)["items"][0]["path"].is_null());
}

#[test]
fn managing_moves_between_folders_and_deletes_without_forgetting_the_url() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = raster_fixture(ImageFormat::Png, 1);
    let mut sink = open(dir.path(), true);
    keep(&mut sink, "https://example.com/a.png", &bytes);
    let id = sha256_hex(&bytes);
    assert!(FolderSink::manage(dir.path(), &id, Manage::Review).is_err());
    sink.finish().unwrap();
    drop(sink);

    let moved = FolderSink::manage(dir.path(), &id, Manage::Review).unwrap();
    let review = format!("review/{id}.png");
    assert_eq!(moved.path.as_deref(), Some(review.as_str()));
    assert_eq!(fs::read(dir.path().join(&review)).unwrap(), bytes);
    assert!(!dir.path().join(format!("images/{id}.png")).exists());
    let html = fs::read_to_string(dir.path().join("index.html")).unwrap();
    assert_eq!(embedded_data(&html)["items"][0]["path"], review);

    let deleted = FolderSink::manage(dir.path(), &id, Manage::Delete).unwrap();
    assert_eq!((deleted.status, deleted.path), ("discard", None));
    assert!(!dir.path().join(&review).exists());
    assert!(FolderSink::manage(dir.path(), &id, Manage::Keep).is_err());
    let sink = open(dir.path(), false);
    assert!(sink.seen_url(&url("https://example.com/a.png")).unwrap());
}

#[test]
fn opening_removes_staging_files_left_by_a_killed_writer() {
    let dir = tempfile::tempdir().unwrap();
    let stale = dir.path().join(".archive-999-0.tmp");
    let unrelated = dir.path().join("notes.tmp");
    fs::write(&stale, b"partial").unwrap();
    fs::write(&unrelated, b"keep").unwrap();
    drop(open(dir.path(), false));
    assert!(!stale.exists());
    assert!(unrelated.exists());
}

#[test]
fn refuses_to_replace_an_unreadable_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(INDEX_NAME);
    fs::write(&path, b"{broken").unwrap();
    assert!(FolderSink::open(&config(dir.path(), true), &url("https://example.com/")).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"{broken");
    fs::write(
        &path,
        json!({"version": 9, "source": "x", "entries": []}).to_string(),
    )
    .unwrap();
    let error = FolderSink::open_existing(&config(dir.path(), false))
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("version 9"));
}

#[test]
fn an_existing_archive_is_required_to_search_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("none");
    let error = FolderSink::open_existing(&config(&missing, false))
        .err()
        .unwrap();
    assert!(error.to_string().contains("there is no archive"));
    assert!(!missing.exists(), "nothing is created");
}

#[test]
fn similar_links_are_stored_per_seed_and_shown_in_the_gallery() {
    let dir = tempfile::tempdir().unwrap();
    let mut sink = open(dir.path(), true);
    let (a, b, c) = (
        raster_fixture(ImageFormat::Png, 2),
        raster_fixture(ImageFormat::Png, 3),
        raster_fixture(ImageFormat::Png, 4),
    );
    keep(&mut sink, "https://o.example/a.png", &a);
    keep(&mut sink, "https://o.example/b.png", &b);
    let seed = sha256_hex(&a);
    sink.bind_seed(&seed).unwrap();
    // A known URL, a new picture and a new URL for a known picture are all related.
    sink.relate_known(&url("https://o.example/b.png")).unwrap();
    sink.relate_known(&url("https://o.example/b.png")).unwrap();
    keep(&mut sink, "https://o.example/c.png", &c);
    sink.remember_duplicate(&url("https://mirror.example/b.png"), &sha256_hex(&b))
        .unwrap();
    sink.finish().unwrap();
    drop(sink);

    let index = index_of(dir.path());
    assert_eq!(
        index.similar[&seed],
        [sha256_hex(&b), sha256_hex(&c)],
        "no duplicates and no self links"
    );
    let html = fs::read_to_string(dir.path().join("index.html")).unwrap();
    let data = embedded_data(&html);
    assert_eq!(data["similar"][&seed].as_array().unwrap().len(), 2);

    // A later run starts from the stored links.
    let mut sink = FolderSink::open_existing(&config(dir.path(), false)).unwrap();
    sink.bind_seed(&seed).unwrap();
    sink.relate_known(&url("https://o.example/b.png")).unwrap();
    drop(sink);
    assert_eq!(index_of(dir.path()).similar[&seed].len(), 2);
    assert!(
        FolderSink::open_existing(&config(dir.path(), false))
            .unwrap()
            .bind_seed("not an id")
            .is_err()
    );
}

#[test]
fn imports_a_picture_once_and_refuses_non_images() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = raster_fixture(ImageFormat::Png, 3);
    let id = sha256_hex(&bytes);
    let source = {
        let mut source = url("upload:");
        source.set_path("Red fox.png");
        source
    };
    let mut sink = FolderSink::open(&config(dir.path(), true), &source).unwrap();
    let picture = sink
        .import_picture(&bytes, "C:\\photos\\Red fox.png")
        .unwrap();
    assert_eq!(picture.key, id);
    assert_eq!(sink.import_picture(&bytes, "again.png").unwrap(), picture);
    assert!(sink.import_picture(b"not an image", "x.png").is_err());
    sink.finish().unwrap();
    drop(sink);

    let index = index_of(dir.path());
    assert_eq!(index.entries.len(), 1);
    assert_eq!(index.entries[0].url, format!("upload:{id}"));
    assert_eq!(index.entries[0].notes, ["uploaded as Red fox.png"]);
    assert_eq!(index.source, "upload:Red fox.png");
    let sink = FolderSink::open_existing(&config(dir.path(), true)).unwrap();
    let seed = sink.seed(&id).unwrap();
    assert!(seed.text.is_none());
    assert!(seed.file.is_file());
    assert_eq!(seed.mime, "image/png");
    drop(sink);
    let html = fs::read_to_string(dir.path().join("index.html")).unwrap();
    let data = embedded_data(&html);
    assert_eq!(
        data["items"][0]["command"],
        crate::gallery::similar_command(&id)
    );
    assert_eq!(data["query"], "Similar to Red fox.png");

    // A file that was deleted cannot be reused.
    fs::remove_file(dir.path().join(format!("images/{id}.png"))).unwrap();
    let mut sink = FolderSink::open_existing(&config(dir.path(), true)).unwrap();
    assert!(sink.import_picture(&bytes, "again.png").is_err());
}

#[test]
fn pictures_are_normalized_by_the_shared_media_module() {
    // BMP becomes PNG before it is stored, and file rules route pictures.
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path(), false);
    config.archive.files = FileRules {
        min_width: Some(100),
        ..FileRules::default()
    };
    let mut sink = FolderSink::open(&config, &url("https://example.com/")).unwrap();
    let bmp = raster_fixture(ImageFormat::Bmp, 5);
    let processed = sink.process(&bmp).unwrap();
    assert_eq!(processed.info.mime, "image/png");
    let found = candidate("https://o.example/a.bmp");
    let origin = Origin {
        candidate: &found,
        listing_url: None,
        query: None,
    };
    sink.record(
        origin,
        &processed,
        Disposition::Review,
        processed.info.reasons.clone(),
        None,
    )
    .unwrap();
    drop(sink);
    let index = index_of(dir.path());
    let entry = &index.entries[0];
    assert_eq!(entry.mime, "image/png");
    assert_eq!(entry.sha256, processed.sha256);
    assert_eq!(entry.reasons, ["width 5 is below minimum 100"]);
    assert!(entry.notes.is_empty(), "reasons are not repeated as notes");
    assert!(entry.path.as_deref().unwrap().starts_with("review/"));
}

#[test]
fn sha256_ids_keep_the_existing_lowercase_hex_encoding() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

// ---- Moving galleries between the folder archive and the site ----

mod exchange {
    use super::*;
    use crate::{
        Db,
        db::{galleries, items},
    };

    fn site() -> (tempfile::TempDir, Config, Db) {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(&temp.path().join("archive"), true);
        config.data_dir = temp.path().join("data");
        let db = Db::open(&config.data_dir).unwrap();
        (temp, config, db)
    }

    /// An archive with a kept and a review picture, an alias, a discarded URL,
    /// similar links and full metadata.
    fn build_archive(config: &Config) -> (Vec<u8>, Vec<u8>) {
        let (kept, review) = (
            raster_fixture(ImageFormat::Png, 2),
            raster_fixture(ImageFormat::Png, 3),
        );
        let source = url("https://yandex.com/images/search?text=red+fox");
        let mut sink = FolderSink::open(config, &source).unwrap();
        let found = Candidate {
            url: url("https://o.example/fox.png"),
            meta: ResultMeta {
                page_url: Some(url("https://pages.example/fox")),
                page_title: Some("Fox".into()),
                page_domain: Some("pages.example".into()),
                snippet: Some("A red fox".into()),
                alt: Some("fox alt".into()),
                width: None,
                height: None,
            },
        };
        let processed = sink.process(&kept).unwrap();
        sink.record(
            Origin {
                candidate: &found,
                listing_url: Some(&source),
                query: Some("red fox"),
            },
            &processed,
            Disposition::Keep,
            vec!["note".into()],
            Some(json!({"accepted": true})),
        )
        .unwrap();
        record(
            &mut sink,
            &candidate("https://o.example/review.png"),
            &review,
            Disposition::Review,
            vec!["held".into()],
            None,
        );
        record(
            &mut sink,
            &candidate("https://o.example/bad.png"),
            &raster_fixture(ImageFormat::Png, 4),
            Disposition::Discard,
            vec![],
            None,
        );
        sink.remember_duplicate(&url("https://mirror.example/fox.png"), &sha256_hex(&kept))
            .unwrap();
        sink.bind_seed(&sha256_hex(&kept)).unwrap();
        sink.relate_known(&url("https://o.example/review.png"))
            .unwrap();
        sink.finish().unwrap();
        (kept, review)
    }

    #[test]
    fn a_folder_archive_is_imported_into_a_gallery() {
        let (_temp, config, db) = site();
        let (kept, review) = build_archive(&config);

        let report = import_folder(&db, &config, &config.archive.output, None).unwrap();

        assert_eq!(report.gallery, "red-fox");
        assert_eq!(
            (
                report.saved,
                report.review,
                report.duplicates,
                report.skipped
            ),
            (1, 1, 0, 0)
        );
        assert_eq!(
            (report.discarded, report.aliases, report.similar_links),
            (1, 1, 1)
        );
        let gallery = db
            .read(|conn| galleries::get_by_slug(conn, "red-fox"))
            .unwrap()
            .unwrap();
        assert_eq!(gallery.title, "red fox");
        assert_eq!(gallery.query, "red fox");
        assert_eq!(gallery.item_count, 1);
        let listing = db
            .read(|conn| items::list(conn, gallery.id, None, crate::db::Page::first(10)))
            .unwrap()
            .items;
        assert_eq!(listing.len(), 2);
        let fox = &listing[0].item;
        assert_eq!(fox.origin_url, "https://o.example/fox.png");
        assert_eq!(fox.page_url.as_deref(), Some("https://pages.example/fox"));
        assert_eq!(fox.page_title.as_deref(), Some("Fox"));
        assert_eq!(fox.page_domain.as_deref(), Some("pages.example"));
        assert_eq!(fox.snippet.as_deref(), Some("A red fox"));
        assert_eq!(fox.alt.as_deref(), Some("fox alt"));
        assert_eq!(fox.query.as_deref(), Some("red fox"));
        assert_eq!(fox.notes, ["note"]);
        assert_eq!(fox.evaluation, Some(json!({"accepted": true})));
        assert_eq!(listing[1].item.status, crate::db::items::ItemStatus::Review);
        assert_eq!(listing[1].image.sha256, sha256_hex(&review));
        assert_eq!(listing[0].image.sha256, sha256_hex(&kept));
        let linked = db
            .read(|conn| items::list_similar(conn, fox.id, None, 10))
            .unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].image.sha256, sha256_hex(&review));
        // Discarded and alias URLs are remembered, so collection skips them.
        let sink = crate::SiteSink::new(&db, &config, &gallery);
        for seen in [
            "https://o.example/bad.png",
            "https://mirror.example/fox.png",
            "https://o.example/fox.png",
        ] {
            assert!(sink.seen_url(&url(seen)).unwrap(), "{seen}");
        }

        // Importing again adds nothing; a named gallery is reused.
        let again = import_folder(&db, &config, &config.archive.output, Some("red-fox")).unwrap();
        assert_eq!((again.saved, again.review, again.duplicates), (0, 0, 2));
        assert_eq!(again.similar_links, 0);
        let named = import_folder(&db, &config, &config.archive.output, Some("fox-copy")).unwrap();
        assert_eq!(named.gallery, "fox-copy");
        assert_eq!((named.saved, named.review), (1, 1));
    }

    #[test]
    fn a_version_1_archive_is_imported_too_and_missing_files_are_skipped() {
        let (_temp, config, db) = site();
        let (kept, _) = build_archive(&config);
        let dir = &config.archive.output;
        // Rewrite the index the way version 1 wrote it, and lose one file.
        let mut index: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("index.json")).unwrap()).unwrap();
        index["version"] = 1.into();
        for entry in index["entries"].as_array_mut().unwrap() {
            let object = entry.as_object_mut().unwrap();
            for key in ["page_url", "page_title", "page_domain", "snippet", "alt"] {
                object.remove(key);
            }
            if let Some(listing) = object.remove("listing_url") {
                object.insert("source".into(), listing);
            }
        }
        fs::write(dir.join("index.json"), index.to_string()).unwrap();
        fs::remove_file(dir.join(format!(
            "review/{}.png",
            sha256_hex(&raster_fixture(ImageFormat::Png, 3))
        )))
        .unwrap();

        let report = import_folder(&db, &config, dir, Some("old")).unwrap();

        assert_eq!((report.saved, report.review, report.skipped), (1, 0, 1));
        assert!(report.warnings[0].contains("file is missing"));
        let gallery = db
            .read(|conn| galleries::get_by_slug(conn, "old"))
            .unwrap()
            .unwrap();
        let listing = db
            .read(|conn| items::list(conn, gallery.id, None, crate::db::Page::first(10)))
            .unwrap()
            .items;
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].image.sha256, sha256_hex(&kept));
        assert!(listing[0].item.page_url.is_none());
        assert!(
            listing[0]
                .item
                .listing_url
                .as_deref()
                .unwrap()
                .contains("text=red+fox"),
            "`source` becomes the listing URL"
        );
        assert!(import_folder(&db, &config, &dir.join("nothing"), None).is_err());
        let empty = dir.join("images");
        assert!(import_folder(&db, &config, &empty, None).is_err());
    }

    #[test]
    fn a_gallery_exports_to_a_folder_and_round_trips() {
        let (temp, config, db) = site();
        let (kept, review) = build_archive(&config);
        import_folder(&db, &config, &config.archive.output, None).unwrap();

        let out = temp.path().join("exported");
        let report = export_gallery(&db, &config, "red-fox", &out).unwrap();

        assert_eq!(
            (report.saved, report.review, report.similar_links),
            (1, 1, 1)
        );
        let index = read_index(&out).unwrap();
        assert_eq!(index.version, 2);
        assert_eq!(index.entries.len(), 2);
        let fox = &index.entries[0];
        assert_eq!(fox.sha256, sha256_hex(&kept));
        assert_eq!(fox.status, Disposition::Keep);
        assert_eq!(fox.url, "https://o.example/fox.png");
        assert_eq!(fox.page_url.as_deref(), Some("https://pages.example/fox"));
        assert_eq!(fox.page_title.as_deref(), Some("Fox"));
        assert_eq!(fox.snippet.as_deref(), Some("A red fox"));
        assert_eq!(fox.alt.as_deref(), Some("fox alt"));
        assert_eq!(fox.notes, ["note"]);
        assert_eq!(
            fs::read(out.join(fox.path.as_ref().unwrap())).unwrap(),
            kept
        );
        assert_eq!(index.entries[1].status, Disposition::Review);
        assert!(
            index.entries[1]
                .path
                .as_ref()
                .unwrap()
                .starts_with("review/")
        );
        assert_eq!(index.similar[&fox.sha256], [sha256_hex(&review)]);
        assert!(index.source.contains("text=red+fox"));
        // The offline gallery works from the folder.
        let html = fs::read_to_string(out.join("index.html")).unwrap();
        let data = embedded_data(&html);
        assert_eq!(data["items"].as_array().unwrap().len(), 2);
        assert_eq!(data["items"][0]["page_title"], "Fox");
        assert_eq!(data["query"], "red fox");
        assert_eq!(data["similar"][&fox.sha256].as_array().unwrap().len(), 1);

        // The exported folder is a normal archive: it can be resumed and
        // imported into another site with the same result.
        assert!(export_gallery(&db, &config, "red-fox", &out).is_err());
        assert!(export_gallery(&db, &config, "missing", &temp.path().join("x")).is_err());
        let resumed = FolderSink::open_existing(&Config {
            archive: ArchiveConfig {
                output: out.clone(),
                ..config.archive.clone()
            },
            ..config.clone()
        })
        .unwrap();
        assert!(
            resumed
                .seen_url(&url("https://o.example/review.png"))
                .unwrap()
        );
        drop(resumed);
        let other = Db::open(temp.path().join("other-data")).unwrap();
        let round = import_folder(&other, &config, &out, Some("again")).unwrap();
        assert_eq!((round.saved, round.review, round.similar_links), (1, 1, 1));
        let gallery = other
            .read(|conn| galleries::get_by_slug(conn, "again"))
            .unwrap()
            .unwrap();
        let listing = other
            .read(|conn| items::list(conn, gallery.id, None, crate::db::Page::first(10)))
            .unwrap()
            .items;
        assert_eq!(listing[0].item.page_title.as_deref(), Some("Fox"));
        assert_eq!(listing[0].item.snippet.as_deref(), Some("A red fox"));
        assert_eq!(listing[0].item.alt.as_deref(), Some("fox alt"));
        assert_eq!(listing[0].item.evaluation, Some(json!({"accepted": true})));
    }
}

mod enrichment {
    use super::*;
    use crate::{
        enrich::Enricher,
        llm::testing::{Script, client, config as stub_config, serve},
    };

    const GOOD: &str = r#"{"title":"Red fox","alt":"A red fox in snow","description":"A fox looks up.","tags":["fox","snow"]}"#;

    #[test]
    fn ai_text_reaches_the_index_and_the_offline_gallery() {
        let dir = tempfile::tempdir().unwrap();
        let stub = serve(vec![Script::chat(GOOD), Script::chat("not json at all")]);
        let llm = stub_config(&stub);
        let mut sink =
            open(dir.path(), true).with_enricher(Enricher::with_client(&llm, client(&llm)));
        let found = Candidate {
            url: url("https://origin.example/fox.png"),
            meta: ResultMeta {
                page_title: Some("Fox page".into()),
                page_domain: Some("nature.example".into()),
                ..ResultMeta::default()
            },
        };
        record(
            &mut sink,
            &found,
            &raster_fixture(ImageFormat::Png, 3),
            Disposition::Keep,
            vec![],
            None,
        );
        // The second answer is unusable: the entry is kept, with a note.
        keep(
            &mut sink,
            "https://origin.example/other.png",
            &raster_fixture(ImageFormat::Png, 4),
        );
        sink.finish().unwrap();

        let index = index_of(dir.path());
        let ai = index.entries[0].ai.as_ref().expect("AI text");
        assert_eq!(ai.title, "Red fox");
        assert_eq!(ai.alt, "A red fox in snow");
        assert_eq!(ai.tags, ["fox", "snow"]);
        assert_eq!(ai.model, "test-model");
        assert!(index.entries[1].ai.is_none());
        assert!(
            index.entries[1]
                .notes
                .iter()
                .any(|note| note.starts_with("AI enrichment failed"))
        );
        // The prompt carried the page context to the model.
        let requests = stub.requests.lock().unwrap();
        let prompt = requests[0].1["messages"][1]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(prompt.contains("Page title: Fox page"));
        drop(requests);

        let raw: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join(INDEX_NAME)).unwrap())
                .unwrap();
        assert_eq!(raw["entries"][0]["ai"]["title"], "Red fox");
        assert!(raw["entries"][1].get("ai").is_none());

        let html = fs::read_to_string(dir.path().join("index.html")).unwrap();
        let data = embedded_data(&html);
        assert_eq!(data["items"][0]["ai"]["description"], "A fox looks up.");
        assert_eq!(data["items"][0]["ai"]["tags"], json!(["fox", "snow"]));
        assert!(data["items"][1]["ai"].is_null());

        // Reopening keeps the text, and an archive without enrichment writes none.
        drop(sink);
        let mut plain = open(dir.path(), false);
        keep(
            &mut plain,
            "https://origin.example/third.png",
            &raster_fixture(ImageFormat::Png, 5),
        );
        let index = index_of(dir.path());
        assert!(index.entries[0].ai.is_some());
        assert!(index.entries[2].ai.is_none());
    }
}
