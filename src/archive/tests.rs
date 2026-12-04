use std::{collections::VecDeque, fs, io::Cursor, path::Path};

use anyhow::bail;
use image::{ImageFormat, Rgb, RgbImage};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::{
    FolderSink, Interrupt,
    config::{ArchiveConfig, Rejection},
    db::{Page, items},
    evaluation::EvaluationAnswer,
    transport::{MAX_CHALLENGE_RETRIES, RequestKind, Response},
};

const ORIGINAL: &str = "https://origin.example/original";
const MIRROR: &str = "https://mirror.example/copy";
const SECOND: &str = "https://origin.example/second";
const THIRD: &str = "https://origin.example/third";
const THUMBNAIL: &str = "https://thumb.example/preview.jpg";
const IMAGE_MIB: usize = 3;

/// The destination a test runs against. The pipeline behaves the same on both,
/// so most tests run once per kind (see `both!`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Site,
    Folder,
}

/// What a test can observe about a stored picture, independent of the sink.
#[derive(Clone, Debug, PartialEq)]
struct Pic {
    key: String,
    sha256: String,
    origin_url: String,
    status: Disposition,
    notes: Vec<String>,
    evaluation: Option<Value>,
    listing_url: Option<String>,
    page_url: Option<String>,
    page_title: Option<String>,
    page_domain: Option<String>,
    snippet: Option<String>,
    alt: Option<String>,
    width: u32,
    height: u32,
    mime: String,
    /// Only the site records the search text per item.
    query: Option<String>,
    file: std::path::PathBuf,
}

struct Env {
    _temp: TempDir,
    kind: Kind,
    db: Db,
    config: Config,
    gallery: Gallery,
    interrupt: Interrupt,
}

impl Env {
    fn sink(&self) -> Box<dyn Sink + '_> {
        match self.kind {
            Kind::Site => Box::new(
                SiteSink::new(&self.db, &self.config, &self.gallery)
                    .with_interrupt(self.interrupt.clone()),
            ),
            Kind::Folder => Box::new(
                FolderSink::for_input(&self.config, "macro garden")
                    .unwrap()
                    .with_interrupt(self.interrupt.clone()),
            ),
        }
    }

    fn index(&self) -> Value {
        let path = self.config.archive.output.join("index.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn items(&self) -> Vec<Pic> {
        match self.kind {
            Kind::Site => {
                let id = self.gallery.id;
                self.db
                    .read(|conn| items::list(conn, id, None, Page::first(200)))
                    .unwrap()
                    .items
                    .into_iter()
                    .map(|view| Pic {
                        key: view.item.key.clone(),
                        sha256: view.image.sha256.clone(),
                        origin_url: view.item.origin_url.clone(),
                        status: crate::archive::site::picture(&view).status,
                        notes: view.item.notes.clone(),
                        evaluation: view.item.evaluation.clone(),
                        listing_url: view.item.listing_url.clone(),
                        page_url: view.item.page_url.clone(),
                        page_title: view.item.page_title.clone(),
                        page_domain: view.item.page_domain.clone(),
                        snippet: view.item.snippet.clone(),
                        alt: view.item.alt.clone(),
                        width: view.image.width,
                        height: view.image.height,
                        mime: view.image.mime.clone(),
                        query: view.item.query.clone(),
                        file: self.config.data_dir.join(view.image.media_path().unwrap()),
                    })
                    .collect()
            }
            Kind::Folder => {
                let index = self.index();
                let text = |entry: &Value, key: &str| entry[key].as_str().map(str::to_owned);
                index["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry["status"] != "discard")
                    .map(|entry| Pic {
                        key: text(entry, "sha256").unwrap(),
                        sha256: text(entry, "sha256").unwrap(),
                        origin_url: text(entry, "url").unwrap(),
                        status: if entry["status"] == "review" {
                            Disposition::Review
                        } else {
                            Disposition::Keep
                        },
                        notes: ["reasons", "notes"]
                            .iter()
                            .flat_map(|key| entry[*key].as_array().unwrap())
                            .map(|note| note.as_str().unwrap().to_owned())
                            .collect(),
                        evaluation: Some(entry["evaluation"].clone()).filter(|v| !v.is_null()),
                        listing_url: text(entry, "listing_url"),
                        page_url: text(entry, "page_url"),
                        page_title: text(entry, "page_title"),
                        page_domain: text(entry, "page_domain"),
                        snippet: text(entry, "snippet"),
                        alt: text(entry, "alt"),
                        width: entry["width"].as_u64().unwrap() as u32,
                        height: entry["height"].as_u64().unwrap() as u32,
                        mime: text(entry, "mime").unwrap(),
                        query: None,
                        file: self
                            .config
                            .archive
                            .output
                            .join(entry["path"].as_str().unwrap()),
                    })
                    .collect()
            }
        }
    }

    fn file(&self, pic: &Pic) -> Vec<u8> {
        fs::read(&pic.file).unwrap()
    }

    fn media_files(&self) -> usize {
        fn count(dir: &Path) -> usize {
            fs::read_dir(dir).map_or(0, |entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .map(|path| if path.is_dir() { count(&path) } else { 1 })
                    .sum()
            })
        }
        match self.kind {
            Kind::Site => count(&self.config.data_dir.join("media")),
            Kind::Folder => {
                let out = &self.config.archive.output;
                count(&out.join("images")) + count(&out.join("review"))
            }
        }
    }

    /// The original URLs of the pictures linked under `seed`, in order.
    fn similar_of(&self, seed: &Pic) -> Vec<String> {
        match self.kind {
            Kind::Site => self
                .db
                .read(|conn| {
                    let id = items::get_by_key(conn, self.gallery.id, &seed.key)?
                        .unwrap()
                        .item
                        .id;
                    items::list_similar(conn, id, None, 100)
                })
                .unwrap()
                .into_iter()
                .map(|view| view.item.origin_url)
                .collect(),
            Kind::Folder => {
                let index = self.index();
                let urls: std::collections::HashMap<_, _> = index["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| {
                        (
                            entry["sha256"].as_str().unwrap(),
                            entry["url"].as_str().unwrap(),
                        )
                    })
                    .collect();
                index["similar"][&seed.sha256]
                    .as_array()
                    .map(|ids| {
                        ids.iter()
                            .map(|id| urls[id.as_str().unwrap()].to_owned())
                            .collect()
                    })
                    .unwrap_or_default()
            }
        }
    }

    /// Add a picture from the user's computer.
    fn upload(&self, bytes: &[u8], name: &str) -> Pic {
        let key = self.sink().import_picture(bytes, name).unwrap().key;
        self.items().into_iter().find(|pic| pic.key == key).unwrap()
    }

    fn seen(&self, url: &str) -> bool {
        self.sink().seen_url(&Url::parse(url).unwrap()).unwrap()
    }

    /// Public (kept) images of the gallery, where the destination counts them.
    fn public_count(&self) -> Option<i64> {
        (self.kind == Kind::Site).then(|| {
            self.db
                .read(|c| galleries::get(c, self.gallery.id))
                .unwrap()
                .unwrap()
                .item_count
        })
    }
}

fn run(env: &Env, source: &Source, transport: &mut impl Transport) -> Result<Report> {
    run_evaluated(env, source, None, transport)
}

fn run_evaluated(
    env: &Env,
    source: &Source,
    evaluator: Option<&Evaluate<'_>>,
    transport: &mut impl Transport,
) -> Result<Report> {
    super::run(
        source,
        &mut env.sink(),
        env.config.archive.max_pages,
        evaluator,
        transport,
        &mut |_| {},
        &mut |_| false,
    )
}

struct Exchange {
    requested: Url,
    listing: bool,
    response: Response,
}

impl Exchange {
    fn ok(requested: Url, listing: bool, body: impl Into<Vec<u8>>) -> Self {
        Self {
            response: Response {
                url: requested.clone(),
                status: StatusCode::OK,
                retry_after: None,
                body: body.into(),
            },
            requested,
            listing,
        }
    }
}

struct MockTransport(VecDeque<Exchange>);

impl MockTransport {
    fn new(exchanges: impl IntoIterator<Item = Exchange>) -> Self {
        Self(exchanges.into_iter().collect())
    }

    fn assert_done(&self) {
        assert!(self.0.is_empty(), "mock requests left: {}", self.0.len());
    }
}

impl Transport for MockTransport {
    fn post_image(&mut self, url: &Url, image: &[u8], mime: &str) -> Result<Response> {
        assert!(!image.is_empty());
        assert!(mime.starts_with("image/"));
        let next = self
            .0
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected upload: {url}"));
        assert_eq!(*url, next.requested);
        Ok(next.response)
    }

    fn get(&mut self, url: &Url, max: usize, kind: RequestKind) -> Result<Response> {
        let listing = kind == RequestKind::Listing;
        let next = self
            .0
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected request: {url}"));
        assert_eq!(*url, next.requested);
        assert_eq!(listing, next.listing);
        assert_eq!(
            max,
            if listing {
                MAX_PAGE_BYTES
            } else {
                IMAGE_MIB * 1024 * 1024
            }
        );
        Ok(next.response)
    }
}

fn setup(kind: Kind) -> (Env, Source) {
    let temp = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: temp.path().join("data"),
        archive: ArchiveConfig {
            output: temp.path().join("archive"),
            offline: true,
            max_image_mib: IMAGE_MIB,
            max_pages: 4,
            ..ArchiveConfig::default()
        },
        ..Config::default()
    };
    let db = Db::open(&config.data_dir).unwrap();
    let gallery = gallery_for_input(&db, &config, "macro garden", None, None).unwrap();
    let source = Source::parse(
        "macro garden",
        &config.archive.domain,
        &config.archive.search.query(),
    )
    .unwrap();
    let env = Env {
        _temp: temp,
        kind,
        db,
        config,
        gallery,
        interrupt: Interrupt::new(),
    };
    (env, source)
}

fn listing(urls: &[&str], next: Option<&str>) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    if urls.is_empty() {
        html.push_str(
            r#"<script type="application/json">{"initialState":{"serpList":{"isEmptyPage":true}}}</script>"#,
        );
    }
    for url in urls {
        let bem = json!({
            "serp-item": {
                "img_href": url,
                "thumb": { "url": THUMBNAIL },
            },
        });
        html.push_str(&format!(
            "<div class='serp-item' data-bem='{bem}'><img src='{THUMBNAIL}'></div>"
        ));
    }
    if let Some(next) = next {
        let href = next.replace('&', "&amp;");
        html.push_str(&format!("<a rel='next' href='{href}'>Next</a>"));
    }
    html.push_str("</body></html>");
    html
}

fn page(source: &Source, number: usize, urls: &[&str], next: Option<&Url>) -> Exchange {
    Exchange::ok(
        source.page(number).unwrap(),
        true,
        listing(urls, next.map(Url::as_str)),
    )
}

fn media(url: &str, body: &[u8]) -> Exchange {
    Exchange::ok(Url::parse(url).unwrap(), false, body)
}

fn png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    RgbImage::from_pixel(width, height, Rgb(color))
        .write_to(&mut output, ImageFormat::Png)
        .unwrap();
    let mut bytes = output.into_inner();
    // A PNG tEXt chunk (length + data + CRC) inserted before the final IEND.
    // Comparing with these input bytes detects a lossy metadata round trip even
    // when a re-encoded image still has identical dimensions and pixel colors.
    let text_chunk = b"\0\0\0\x20tEXtDescription\0original image bytes\x05\x82\xb7E";
    bytes.splice(
        bytes.len() - 12..bytes.len() - 12,
        text_chunk.iter().copied(),
    );
    bytes
}

fn search_follows_next_page_and_preserves_full_resolution_originals(kind: Kind) {
    let (env, source) = setup(kind);
    let original = png(640, 360, [10, 20, 30]);
    let second = png(128, 96, [11, 22, 33]);
    let next = source.page(7).unwrap();
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &original),
        page(&source, 1, &[SECOND], Some(&next)),
        media(SECOND, &second),
        page(&source, 7, &[], None),
    ]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!(report.stop, Stop::Exhausted);
    assert_eq!((report.pages, report.attempted, report.saved), (3, 2, 2));
    assert!(report.warnings.is_empty());
    let items = env.items();
    assert_eq!(items.len(), 2);
    assert_eq!(env.file(&items[0]), original, "the original bytes are kept");
    assert_eq!(env.file(&items[1]), second);
    assert_eq!(items[0].origin_url, ORIGINAL);
    assert_eq!((items[0].width, items[0].height), (640, 360));
    assert_eq!(items[0].mime, "image/png");
    if kind == Kind::Site {
        assert_eq!(items[0].query.as_deref(), Some("macro garden"));
    }
    if kind == Kind::Folder {
        // The offline gallery is kept up to date and shows the results.
        let html = fs::read_to_string(env.config.archive.output.join("index.html")).unwrap();
        assert!(html.contains(&items[0].sha256));
    }
    assert_eq!(
        items[0].listing_url.as_deref(),
        Some(source.page(0).unwrap().as_str())
    );
    if let Some(public) = env.public_count() {
        assert_eq!(public, 2);
    }
}

fn results_pass_their_page_metadata_to_the_item(kind: Kind) {
    let (env, source) = setup(kind);
    let state = json!({"initialState": {"serpList": {"items": {"keys": ["a"], "entities": {"a": {
        "origUrl": ORIGINAL,
        "alt": "A garden",
        "origWidth": 64, "origHeight": 48,
        "snippet": {
            "title": "Garden <b>macro</b>",
            "text": "Close-up of a garden",
            "url": "https://pages.example/garden",
            "domain": "pages.example"
        }
    }}}}}});
    let html = format!("<div data-state='{state}'></div>");
    let mut transport = MockTransport::new([
        Exchange::ok(source.page(0).unwrap(), true, html),
        media(ORIGINAL, &png(64, 48, [1, 2, 3])),
        page(&source, 1, &[], None),
    ]);

    run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    let item = &env.items()[0];
    assert_eq!(item.origin_url, ORIGINAL);
    assert_eq!(
        item.page_url.as_deref(),
        Some("https://pages.example/garden")
    );
    assert_eq!(item.page_title.as_deref(), Some("Garden macro"));
    assert_eq!(item.page_domain.as_deref(), Some("pages.example"));
    assert_eq!(item.snippet.as_deref(), Some("Close-up of a garden"));
    assert_eq!(item.alt.as_deref(), Some("A garden"));
    assert!(
        item.listing_url.as_deref().unwrap().contains("yandex.com"),
        "the Yandex page is the listing, not the source page"
    );
}

fn deduplicates_urls_and_bytes_across_pages_and_runs(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.max_pages = 2;
    let original = png(64, 48, [10, 20, 30]);
    let fragment = format!("{ORIGINAL}#different-fragment");
    let mut first = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &original),
        page(&source, 1, &[&fragment, MIRROR], None),
        media(MIRROR, &original),
    ]);

    let report = run(&env, &source, &mut first).unwrap();

    first.assert_done();
    assert_eq!(
        (report.attempted, report.saved, report.duplicates),
        (2, 1, 2)
    );
    let before = env.items();
    assert_eq!(before.len(), 1);
    assert_eq!(env.media_files(), 1);
    assert!(env.seen(MIRROR), "the mirror URL is remembered too");

    // A previously seen URL needs no GET; a new URL with the same bytes still
    // needs to be fetched, then matches the picture already in the gallery.
    let mut rerun = MockTransport::new([
        page(&source, 0, &[ORIGINAL, MIRROR, SECOND], None),
        media(SECOND, &original),
        page(&source, 1, &[], None),
    ]);
    let report = run(&env, &source, &mut rerun).unwrap();

    rerun.assert_done();
    assert_eq!(
        (report.attempted, report.saved, report.duplicates),
        (1, 0, 3)
    );
    assert_eq!(env.items(), before);
    assert_eq!(env.media_files(), 1);
    assert!(env.seen(SECOND));
}

fn local_dimensions_route_nonconforming_original_to_review(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.files.min_width = Some(100);
    let large = png(128, 96, [1, 2, 3]);
    let small = png(64, 96, [1, 2, 3]);
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL, SECOND], None),
        media(ORIGINAL, &large),
        media(SECOND, &small),
        page(&source, 1, &[], None),
    ]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!((report.saved, report.review, report.discarded), (1, 1, 0));
    assert_eq!(report.unavailable, 0);
    let items = env.items();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].status, Disposition::Keep);
    assert_eq!(items[1].status, Disposition::Review);
    assert_eq!(items[1].notes, ["width 64 is below minimum 100"]);
    assert_eq!(env.file(&items[0]), large);
    assert_eq!(env.file(&items[1]), small);
    if let Some(public) = env.public_count() {
        assert_eq!(public, 1, "only kept items are public");
    }
}

fn nonconforming_images_can_be_discarded(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.files.min_width = Some(100);
    env.config.archive.nonconforming = Rejection::Discard;
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &png(64, 96, [1, 2, 3])),
        page(&source, 1, &[], None),
    ]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!((report.saved, report.discarded), (0, 1));
    assert!(env.items().is_empty());
    assert_eq!(env.media_files(), 0, "a discarded picture is not stored");
    assert!(env.seen(ORIGINAL));
}

fn evaluation_rejection_and_failure_have_independent_policies(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.evaluation_rejected = Rejection::Discard;
    env.config.archive.evaluation_failed = Rejection::Review;
    let rejected = png(64, 48, [1, 2, 3]);
    let failed = png(64, 48, [4, 5, 6]);
    let accepted = png(64, 48, [7, 8, 9]);
    let evaluator = |bytes: &[u8], mime: &str| {
        assert_eq!(mime, "image/png");
        let answer = |accepted| Evaluation {
            model: "mock".into(),
            answer: EvaluationAnswer::Binary(accepted),
            accepted,
        };
        if bytes == rejected {
            Ok(answer(false))
        } else if bytes == accepted {
            Ok(answer(true))
        } else {
            assert_eq!(bytes, failed);
            bail!("mock evaluator timeout")
        }
    };
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL, SECOND, THIRD], None),
        media(ORIGINAL, &rejected),
        media(SECOND, &failed),
        media(THIRD, &accepted),
        page(&source, 1, &[], None),
    ]);

    let report = run_evaluated(&env, &source, Some(&evaluator), &mut transport).unwrap();

    transport.assert_done();
    assert_eq!(
        (
            report.saved,
            report.discarded,
            report.review,
            report.evaluation_failures
        ),
        (1, 1, 1, 1)
    );
    assert!(env.seen(ORIGINAL), "the rejected URL is remembered");
    let items = env.items();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].status, Disposition::Review);
    assert!(items[0].notes[0].starts_with("evaluation failed"));
    assert!(items[0].evaluation.is_none());
    assert_eq!(env.file(&items[0]), failed);
    assert_eq!(items[1].status, Disposition::Keep);
    assert_eq!(items[1].evaluation.as_ref().unwrap()["answer"], true);
}

fn attempt_limit_counts_unavailable_originals_and_stops_mid_page(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.limit = 1;
    let mut unavailable = media(ORIGINAL, b"");
    unavailable.response.status = StatusCode::NOT_FOUND;
    let mut transport =
        MockTransport::new([page(&source, 0, &[ORIGINAL, SECOND], None), unavailable]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!(report.stop, Stop::Limit);
    assert_eq!((report.pages, report.attempted, report.saved), (1, 1, 0));
    assert_eq!(report.unavailable, 1);
    assert!(report.warnings[0].contains("404"));
    assert!(
        !env.seen(ORIGINAL),
        "an unavailable original can be retried later"
    );
}

fn invalid_images_are_unavailable_not_stored(kind: Kind) {
    let (env, source) = setup(kind);
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
        page(&source, 1, &[], None),
    ]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!(report.unavailable, 1);
    assert!(report.warnings[0].contains("invalid image"));
    assert!(env.items().is_empty());
}

fn page_limit_stops_before_the_next_listing_request(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.max_pages = 1;
    let next = source.page(1).unwrap();
    let original = png(64, 48, [1, 2, 3]);
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], Some(&next)),
        media(ORIGINAL, &original),
    ]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!(report.stop, Stop::PageLimit);
    assert_eq!((report.pages, report.attempted, report.saved), (1, 1, 1));
}

fn challenge_on_second_page_preserves_and_checkpoints_first_page(kind: Kind) {
    let (env, source) = setup(kind);
    let original = png(64, 48, [1, 2, 3]);
    let mut challenge = page(&source, 1, &[], None);
    let challenge_url = source.url.join("/showcaptcha?key=fixture%2Fvalue").unwrap();
    challenge.response.url = challenge_url.clone();
    challenge.response.status = StatusCode::FORBIDDEN;
    challenge.response.body.clear();
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &original),
        challenge,
    ]);

    let mut events = Vec::new();
    let error = super::run(
        &source,
        &mut env.sink(),
        env.config.archive.max_pages,
        None,
        &mut transport,
        &mut |event| events.push(event),
        &mut |_| false,
    )
    .unwrap_err();

    transport.assert_done();
    assert_eq!(
        error.downcast_ref::<Challenge>().unwrap().url,
        challenge_url
    );
    assert!(error.to_string().contains(challenge_url.as_str()));
    let (max_pages, limit) = (env.config.archive.max_pages, env.config.archive.limit);
    assert_eq!(
        events,
        [
            Progress::FetchingPage { page: 1, max_pages },
            Progress::FetchingOriginal {
                attempt: 1,
                limit,
                saved: 0,
                review: 0,
                unavailable: 0
            },
            Progress::OriginalDone {
                attempt: 1,
                limit,
                outcome: Outcome::Saved,
            },
            Progress::PageProcessed {
                page: 1,
                originals: 1,
                already_archived: 0,
                attempted: 1,
            },
            Progress::FetchingPage { page: 2, max_pages },
        ]
    );
    assert_checkpoint(&env, &source, &original);
}

fn imports_saved_browser_results_without_fetching_the_listing(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.max_pages = 1;
    let next = source.page(4).unwrap();
    let original = png(64, 48, [1, 2, 3]);
    let html = listing(&[ORIGINAL], Some(next.as_str())).into_bytes();
    let mut transport = SavedListing {
        html: Some(html.clone()),
        media: MockTransport::new([media(ORIGINAL, &original)]),
    };
    let report = run(&env, &source, &mut transport).unwrap();
    transport.media.assert_done();
    assert_eq!((report.pages, report.saved), (1, 1));
    assert_eq!(report.stop, Stop::SavedPage);
    assert_eq!(report.next_page, Some(next.clone()));

    let mut transport = SavedListing {
        html: Some(html),
        media: MockTransport::new([]),
    };
    let mut events = Vec::new();
    let report = super::run(
        &source,
        &mut env.sink(),
        1,
        None,
        &mut transport,
        &mut |event| events.push(event),
        &mut |_| false,
    )
    .unwrap();
    transport.media.assert_done();
    assert_eq!(report.next_page, Some(next));
    assert_eq!(
        events,
        [
            Progress::ReadingSavedPage,
            Progress::PageProcessed {
                page: 1,
                originals: 1,
                already_archived: 1,
                attempted: 0,
            },
        ]
    );
}

fn prompted_retry_continues_at_the_blocked_page_on_the_same_transport(kind: Kind) {
    let (env, source) = setup(kind);
    let first = png(32, 24, [1, 2, 3]);
    let second = png(32, 24, [4, 5, 6]);
    let verification = source.url.join("/showcaptcha?state=test").unwrap();
    let mut blocked = page(&source, 1, &[], None);
    blocked.response.url = verification.clone();
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &first),
        blocked,
        page(&source, 1, &[SECOND], None),
        media(SECOND, &second),
        page(&source, 2, &[], None),
    ]);
    let mut prompts = 0;
    let report = super::run(
        &source,
        &mut env.sink(),
        env.config.archive.max_pages,
        None,
        &mut transport,
        &mut |_| {},
        &mut |challenge| {
            prompts += 1;
            assert_eq!(challenge.url, verification);
            assert!(challenge.can_import_results);
            assert_eq!(env.items().len(), 1, "work before the CAPTCHA is saved");
            true
        },
    )
    .unwrap();
    transport.assert_done();
    assert_eq!(prompts, 1);
    assert_eq!((report.pages, report.saved, report.attempted), (3, 2, 2));
}

fn repeated_challenges_cannot_trigger_unlimited_manual_retries(kind: Kind) {
    let (env, source) = setup(kind);
    let requests: [_; MAX_CHALLENGE_RETRIES + 1] = std::array::from_fn(|_| {
        let mut blocked = page(&source, 0, &[], None);
        blocked.response.url = source.url.join("/showcaptcha").unwrap();
        blocked
    });
    let mut transport = MockTransport::new(requests);
    let mut prompts = 0;
    let result = super::run(
        &source,
        &mut env.sink(),
        env.config.archive.max_pages,
        None,
        &mut transport,
        &mut |_| {},
        &mut |_| {
            prompts += 1;
            true
        },
    );
    assert!(result.unwrap_err().is::<Challenge>());
    assert_eq!(prompts, MAX_CHALLENGE_RETRIES);
    transport.assert_done();
}

fn archives_and_links_similar_results_under_the_seed_without_duplicate_files(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.max_pages = 1;
    let images = [
        png(64, 48, [1, 2, 3]),
        png(64, 48, [4, 5, 6]),
        png(64, 48, [7, 8, 9]),
    ];
    let mut first = MockTransport::new([
        page(&source, 0, &[ORIGINAL, SECOND], None),
        media(ORIGINAL, &images[0]),
        media(SECOND, &images[1]),
    ]);
    run(&env, &source, &mut first).unwrap();
    first.assert_done();
    let seed = env.items()[0].clone();
    let known = env.items()[1].clone();
    let seed_info = env.sink().seed(&seed.key).unwrap();
    let mut similar = Source::similar_for(&seed_info.original, &env.config.archive.domain).unwrap();
    assert_eq!(
        similar
            .url
            .query_pairs()
            .find(|(key, _)| key == "url")
            .unwrap()
            .1,
        ORIGINAL
    );
    similar.archive_seed = Some(seed.key.clone());
    let mut second = MockTransport::new([
        page(&similar, 0, &[ORIGINAL, SECOND, MIRROR, THIRD], None),
        media(MIRROR, &images[1]),
        media(THIRD, &images[2]),
    ]);

    let report = run(&env, &similar, &mut second).unwrap();

    second.assert_done();
    assert_eq!((report.saved, report.duplicates), (1, 2));
    assert_eq!(env.media_files(), 3);
    assert_eq!(env.similar_of(&seed), [SECOND, THIRD]);

    // A saved page of the same results adds nothing new but keeps the links.
    let file = env._temp.path().join("similar.html");
    fs::write(&file, listing(&[THIRD, MIRROR], None)).unwrap();
    let report = crate::collect_saved_similar_page(
        &seed.key,
        similar.url.as_str(),
        file,
        &mut env.sink(),
        |_| {},
    )
    .unwrap();
    assert_eq!((report.saved, report.duplicates), (0, 2));
    assert_eq!(env.similar_of(&seed), [SECOND, THIRD]);
    assert_eq!(env.similar_of(&known), Vec::<String>::new());
}

fn saved_page_limit_does_not_suggest_skipping_unprocessed_originals(kind: Kind) {
    let (mut env, source) = setup(kind);
    env.config.archive.max_pages = 1;
    env.config.archive.limit = 1;
    let next = source.page(4).unwrap();
    let original = png(64, 48, [1, 2, 3]);
    let mut transport = SavedListing {
        html: Some(listing(&[ORIGINAL, SECOND], Some(next.as_str())).into_bytes()),
        media: MockTransport::new([media(ORIGINAL, &original)]),
    };
    let report = run(&env, &source, &mut transport).unwrap();
    transport.media.assert_done();
    assert_eq!(report.stop, Stop::Limit);
    assert_eq!(report.next_page, None);
}

fn inline_challenge_reports_the_page_that_hosts_it(kind: Kind) {
    let (env, source) = setup(kind);
    let url = source.page(0).unwrap();
    let mut transport = MockTransport::new([Exchange::ok(
        url.clone(),
        true,
        "<form action='/checkcaptcha'></form>",
    )]);
    let error = run(&env, &source, &mut transport).unwrap_err();
    transport.assert_done();
    assert_eq!(error.downcast_ref::<Challenge>().unwrap().url, url);
}

fn accepts_an_ordinary_redirect_already_resolved_by_transport(kind: Kind) {
    let (env, source) = setup(kind);
    let original = png(64, 48, [1, 2, 3]);
    let relative_next = "?text=macro+garden&p=7";
    let mut redirected = Exchange::ok(
        source.page(0).unwrap(),
        true,
        listing(&[ORIGINAL], Some(relative_next)),
    );
    redirected
        .response
        .url
        .set_host(Some("www.yandex.by"))
        .unwrap();
    let final_next = redirected.response.url.join(relative_next).unwrap();
    let mut transport = MockTransport::new([
        redirected,
        media(ORIGINAL, &original),
        Exchange::ok(final_next, true, listing(&[], None)),
    ]);

    let report = run(&env, &source, &mut transport).unwrap();

    transport.assert_done();
    assert_eq!(report.stop, Stop::Exhausted);
    assert_eq!((report.pages, report.saved), (2, 1));
    assert!(report.warnings.is_empty());
    assert!(
        env.items()[0]
            .listing_url
            .as_deref()
            .unwrap()
            .contains("www.yandex.by"),
        "the listing is the page that answered"
    );
}

fn original_rate_limit_stops_immediately_and_checkpoints_completed_work(kind: Kind) {
    let (env, source) = setup(kind);
    let original = png(64, 48, [1, 2, 3]);
    let mut throttled = media(SECOND, b"");
    throttled.response.status = StatusCode::TOO_MANY_REQUESTS;
    throttled.response.retry_after = Some("30".into());
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL, SECOND, MIRROR], None),
        media(ORIGINAL, &original),
        throttled,
    ]);

    let error = run(&env, &source, &mut transport).unwrap_err();

    transport.assert_done();
    assert_rate_limit(error);
    assert_checkpoint(&env, &source, &original);
}

fn listing_rate_limit_stops_pagination_and_checkpoints_completed_work(kind: Kind) {
    let (env, source) = setup(kind);
    let original = png(64, 48, [1, 2, 3]);
    let mut throttled = page(&source, 1, &[], None);
    throttled.response.status = StatusCode::TOO_MANY_REQUESTS;
    throttled.response.retry_after = Some("30".into());
    throttled.response.body.clear();
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &original),
        throttled,
    ]);

    let error = run(&env, &source, &mut transport).unwrap_err();

    transport.assert_done();
    assert_rate_limit(error);
    assert_checkpoint(&env, &source, &original);
}

fn assert_rate_limit(error: anyhow::Error) {
    let message = error.to_string();
    assert!(message.contains("HTTP 429"), "{message}");
    assert!(message.contains("Retry-After: 30"), "{message}");
}

fn assert_checkpoint(env: &Env, source: &Source, original: &[u8]) {
    let items = env.items();
    assert_eq!(items.len(), 1);
    assert_eq!(env.file(&items[0]), original);
    assert_eq!(env.media_files(), 1);
    let mut rerun = MockTransport::new([
        page(source, 0, &[ORIGINAL], None),
        page(source, 1, &[], None),
    ]);

    let report = run(env, source, &mut rerun).unwrap();

    rerun.assert_done();
    assert_eq!(
        (report.attempted, report.saved, report.duplicates),
        (0, 0, 1)
    );
    assert_eq!(env.items(), items);
}

fn interruption_stops_before_the_next_download_and_keeps_completed_work(kind: Kind) {
    let (env, source) = setup(kind);
    let original = png(64, 48, [1, 2, 3]);
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL, SECOND, MIRROR], None),
        media(ORIGINAL, &original),
    ]);
    let interrupt = env.interrupt.clone();

    let report = super::run(
        &source,
        &mut env.sink(),
        env.config.archive.max_pages,
        None,
        &mut transport,
        &mut |event| {
            if matches!(event, Progress::OriginalDone { .. }) {
                interrupt.trigger();
            }
        },
        &mut |_| false,
    )
    .unwrap();

    transport.assert_done();
    assert_eq!(report.stop, Stop::Interrupted);
    assert_eq!((report.attempted, report.saved), (1, 1));
    assert_eq!(env.items().len(), 1);
}

fn seeded(kind: Kind) -> (Env, Pic) {
    let (env, source) = setup(kind);
    let original = png(64, 48, [9, 8, 7]);
    let mut transport = MockTransport::new([
        page(&source, 0, &[ORIGINAL], None),
        media(ORIGINAL, &original),
        page(&source, 1, &[], None),
    ]);
    run(&env, &source, &mut transport).unwrap();
    let seed = env.items().remove(0);
    (env, seed)
}

fn similar_run(
    env: &Env,
    seed: &Pic,
    transport: &mut impl Transport,
    events: &mut Vec<Progress>,
) -> Result<Report> {
    let mut collector = env.sink();
    let seed = collector.seed(&seed.key).unwrap();
    super::similar::similar_with_fallback(
        &seed,
        &mut collector,
        transport,
        &mut |event| events.push(event),
        &mut |_| false,
    )
}

fn similar_images_come_from_the_viewer_when_it_has_related_results(kind: Kind) {
    let (env, seed) = seeded(kind);
    let info = env.sink().seed(&seed.key).unwrap();
    assert_eq!(info.text.as_deref(), Some("macro garden"));
    let viewer =
        Source::viewer_for(&info.original, "macro garden", &env.config.archive.domain).unwrap();
    let html = format!(
        r#"<div data-state='{{"initialState":{{"viewer":{{}},"related":{{"data":[{{"origUrl":"{SECOND}"}}]}}}}}}'></div>"#
    );
    let mut transport = MockTransport::new([
        Exchange::ok(viewer.url.clone(), true, html),
        media(SECOND, &png(32, 32, [1, 1, 1])),
    ]);
    let mut events = Vec::new();

    let report = similar_run(&env, &seed, &mut transport, &mut events).unwrap();

    transport.assert_done();
    assert_eq!(report.saved, 1);
    assert!(!events.contains(&Progress::UsingReverseSearch));
    assert_eq!(env.similar_of(&seed), [SECOND]);
}

fn similar_images_fall_back_to_reverse_search_when_the_viewer_has_none(kind: Kind) {
    let (env, seed) = seeded(kind);
    let info = env.sink().seed(&seed.key).unwrap();
    let domain = &env.config.archive.domain;
    let viewer = Source::viewer_for(&info.original, "macro garden", domain).unwrap();
    let reverse = Source::similar_for(&info.original, domain).unwrap();
    let mut transport = MockTransport::new([
        Exchange::ok(viewer.url.clone(), true, "<html><body></body></html>"),
        page(&reverse, 0, &[THIRD], None),
        media(THIRD, &png(30, 20, [2, 2, 2])),
        page(&reverse, 1, &[], None),
    ]);
    let mut events = Vec::new();

    let report = similar_run(&env, &seed, &mut transport, &mut events).unwrap();

    transport.assert_done();
    assert_eq!(report.saved, 1);
    assert!(events.contains(&Progress::UsingReverseSearch));
    assert_eq!(env.similar_of(&seed), [THIRD]);
}

fn a_viewer_challenge_stops_without_falling_back(kind: Kind) {
    let (env, seed) = seeded(kind);
    let info = env.sink().seed(&seed.key).unwrap();
    let viewer =
        Source::viewer_for(&info.original, "macro garden", &env.config.archive.domain).unwrap();
    let mut transport = MockTransport::new([Exchange::ok(
        viewer.url.clone(),
        true,
        "<form action='/checkcaptcha'></form>",
    )]);
    let mut events = Vec::new();

    let error = similar_run(&env, &seed, &mut transport, &mut events).unwrap_err();

    transport.assert_done();
    assert!(error.is::<Challenge>());
    assert!(!events.contains(&Progress::UsingReverseSearch));
}

fn a_stop_during_the_viewer_does_not_start_reverse_search(kind: Kind) {
    let (env, seed) = seeded(kind);
    let mut collector = env.sink();
    let info = collector.seed(&seed.key).unwrap();
    let viewer =
        Source::viewer_for(&info.original, "macro garden", &env.config.archive.domain).unwrap();
    // The viewer has no related images, which would normally fall back.
    let mut transport = MockTransport::new([Exchange::ok(
        viewer.url.clone(),
        true,
        "<html><body></body></html>",
    )]);
    let interrupt = env.interrupt.clone();

    let report = super::similar::similar_with_fallback(
        &info,
        &mut collector,
        &mut transport,
        &mut |event| {
            assert_ne!(event, Progress::UsingReverseSearch);
            if matches!(event, Progress::FetchingPage { .. }) {
                interrupt.trigger();
            }
        },
        &mut |_| false,
    )
    .unwrap();

    transport.assert_done();
    assert_eq!(report.stop, Stop::Interrupted);
}

fn an_uploaded_picture_is_searched_by_uploading_its_file(kind: Kind) {
    let (env, _source) = setup(kind);
    let picture = env.upload(&png(40, 30, [5, 6, 7]), "fox.png");
    let upload = Source::upload_url(&env.config.archive.domain).unwrap();
    // Yandex answers from a regional host; results come from that host.
    let mut answered = Exchange::ok(
        upload.clone(),
        true,
        r#"{"blocks":[{"params":{"cbirId":"1/AbC","originalImageUrl":"https://avatars.mds.yandex.net/get-images-cbir/1/AbC/orig"}}]}"#,
    );
    answered.response.url =
        Url::parse("https://yandex.kz/images/search?rpt=imageview&format=json").unwrap();
    let results = Source::uploaded(
        &answered.response.url,
        std::str::from_utf8(&answered.response.body).unwrap(),
    )
    .unwrap();
    let mut transport = MockTransport::new([
        answered,
        page(&results, 0, &[SECOND], None),
        media(SECOND, &png(33, 22, [1, 2, 3])),
        page(&results, 1, &[], None),
    ]);
    let mut events = Vec::new();

    let report = similar_run(&env, &picture, &mut transport, &mut events).unwrap();

    transport.assert_done();
    assert_eq!(report.saved, 1);
    assert!(events.contains(&Progress::UploadingImage));
    assert!(!events.contains(&Progress::UsingReverseSearch));
    assert_eq!(env.similar_of(&picture), [SECOND]);
}

fn a_captcha_on_upload_can_be_solved_and_the_upload_repeated(kind: Kind) {
    let (env, _source) = setup(kind);
    let picture = env.upload(&png(40, 30, [5, 6, 7]), "fox.png");
    let upload = Source::upload_url(&env.config.archive.domain).unwrap();
    let blocked = || {
        let mut blocked = Exchange::ok(upload.clone(), true, "");
        blocked.response.url = upload.join("/showcaptcha?state=upload").unwrap();
        blocked
    };
    let mut transport = MockTransport::new([blocked(), blocked()]);
    let mut collector = env.sink();
    let seed = collector.seed(&picture.key).unwrap();
    let mut asked = Vec::new();
    let error = super::similar::similar_with_fallback(
        &seed,
        &mut collector,
        &mut transport,
        &mut |_| {},
        &mut |challenge| {
            asked.push(challenge.url.clone());
            asked.len() == 1
        },
    )
    .unwrap_err();
    transport.assert_done();
    assert_eq!(
        asked.len(),
        2,
        "the upload was repeated after the first CAPTCHA"
    );
    assert!(
        !error
            .downcast_ref::<Challenge>()
            .unwrap()
            .can_import_results
    );
}

fn importing_a_picture_file_is_repeatable_and_needs_a_file(kind: Kind) {
    let (env, _source) = setup(kind);
    let path = env._temp.path().join("fox.png");
    fs::write(&path, png(12, 8, [4, 5, 6])).unwrap();
    let mut collector = env.sink();

    let item = crate::collect_picture(&path, &mut collector).unwrap();

    assert_eq!(crate::collect_picture(&path, &mut collector).unwrap(), item);
    assert_eq!(env.items().len(), 1);
    assert_eq!(env.items()[0].notes, ["uploaded as fox.png"]);
    assert_eq!(env.items()[0].origin_url, format!("upload:{}", item.sha256));
    assert!(collector.seed(&item.key).is_ok());
    assert!(crate::collect_picture(env._temp.path(), &mut collector).is_err());
    let big = env._temp.path().join("big.bin");
    fs::write(&big, vec![0; (IMAGE_MIB << 20) + 1]).unwrap();
    assert!(crate::collect_picture(&big, &mut collector).is_err());
}

#[test]
fn input_decides_which_gallery_collection_goes_to() {
    let (env, _source) = setup(Kind::Site);
    let config = &env.config;
    let created = |input, slug| gallery_for_input(&env.db, config, input, slug, None).unwrap();

    // Without a slug every call creates a gallery named after the search text.
    assert_eq!(env.gallery.title, "macro garden");
    assert_eq!(env.gallery.query, "macro garden");
    assert_eq!(env.gallery.slug, "macro-garden");
    assert_eq!(created("macro garden", None).slug, "macro-garden-2");

    // A slug names the gallery, creating it once and reusing it afterwards.
    let named = created(
        "https://yandex.ru/images/search?text=red+fox&p=2",
        Some("foxes"),
    );
    assert_eq!(
        (
            named.slug.as_str(),
            named.title.as_str(),
            named.query.as_str()
        ),
        ("foxes", "red fox", "red fox")
    );
    assert!(named.source_url.as_deref().unwrap().contains("yandex.ru"));
    assert_eq!(created("anything else", Some("foxes")).id, named.id);

    // A similar-results URL has no search text.
    let similar = created(
        "https://yandex.com/images/search?cbir_page=similar&rpt=imageview&url=https%3A%2F%2Forigin.example%2Fa.jpg",
        None,
    );
    assert_eq!(similar.title, "Images from yandex.com");
    assert!(gallery_for_input(&env.db, config, "", None, None).is_err());
}

macro_rules! both {
    ($($name:ident),* $(,)?) => {
        mod on_the_site {
            use super::*;
            $(#[test] fn $name() { super::$name(Kind::Site) })*
        }
        mod on_a_folder {
            use super::*;
            $(#[test] fn $name() { super::$name(Kind::Folder) })*
        }
    };
}

both!(
    search_follows_next_page_and_preserves_full_resolution_originals,
    results_pass_their_page_metadata_to_the_item,
    deduplicates_urls_and_bytes_across_pages_and_runs,
    local_dimensions_route_nonconforming_original_to_review,
    nonconforming_images_can_be_discarded,
    evaluation_rejection_and_failure_have_independent_policies,
    attempt_limit_counts_unavailable_originals_and_stops_mid_page,
    invalid_images_are_unavailable_not_stored,
    page_limit_stops_before_the_next_listing_request,
    challenge_on_second_page_preserves_and_checkpoints_first_page,
    imports_saved_browser_results_without_fetching_the_listing,
    prompted_retry_continues_at_the_blocked_page_on_the_same_transport,
    repeated_challenges_cannot_trigger_unlimited_manual_retries,
    archives_and_links_similar_results_under_the_seed_without_duplicate_files,
    saved_page_limit_does_not_suggest_skipping_unprocessed_originals,
    inline_challenge_reports_the_page_that_hosts_it,
    accepts_an_ordinary_redirect_already_resolved_by_transport,
    original_rate_limit_stops_immediately_and_checkpoints_completed_work,
    listing_rate_limit_stops_pagination_and_checkpoints_completed_work,
    interruption_stops_before_the_next_download_and_keeps_completed_work,
    similar_images_come_from_the_viewer_when_it_has_related_results,
    similar_images_fall_back_to_reverse_search_when_the_viewer_has_none,
    a_viewer_challenge_stops_without_falling_back,
    a_stop_during_the_viewer_does_not_start_reverse_search,
    an_uploaded_picture_is_searched_by_uploading_its_file,
    a_captcha_on_upload_can_be_solved_and_the_upload_repeated,
    importing_a_picture_file_is_repeatable_and_needs_a_file,
);
