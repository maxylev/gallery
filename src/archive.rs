//! Public collection operations: search, similar images, saved pages, uploads.
//!
//! Each operation writes through a [`Sink`]: a [`FolderSink`] (a folder archive
//! with an offline gallery) or a [`SiteSink`] (a gallery of the site). The
//! `archive*` functions are the folder archive, configured by `archive.output`;
//! the `collect*` functions take any sink.

mod pipeline;
mod similar;
mod sink;
mod site;

use std::{fs::File, io::Read, path::Path};

use anyhow::{Context, Result};
use serde::Serialize;
use url::Url;

use self::pipeline::run;
pub(crate) use self::sink::{
    UPLOAD_SCHEME, display_name, process_options, upload_note, upload_url,
};
pub use self::{
    similar::{collect_picture, collect_similar, collect_similar_to_file},
    sink::{Disposition, Origin, Picture, Recorded, Seed, Sink},
    site::SiteSink,
};
use crate::{
    FolderSink,
    config::Config,
    db::{
        Db,
        galleries::{self, Gallery, NewGallery},
    },
    discovery::{Mode, Source},
    evaluation::{Evaluation, Evaluator},
    transport::{Http, MAX_PAGE_BYTES, SavedListing, Transport},
};

type Evaluate<'a> = dyn Fn(&[u8], &str) -> Result<Evaluation> + 'a;

/// The normal stopping condition of an archive run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stop {
    Limit,
    PageLimit,
    SavedPage,
    Exhausted,
    RepeatedPage,
    /// The sink's [`Interrupt`](crate::Interrupt) was triggered; completed work was kept.
    Interrupted,
}

/// Counts for this invocation. Previous entries are not counted again.
#[derive(Debug, Serialize)]
pub struct Report {
    pub stop: Stop,
    pub pages: usize,
    pub attempted: usize,
    pub saved: usize,
    pub review: usize,
    pub discarded: usize,
    pub duplicates: usize,
    pub unavailable: usize,
    pub evaluation_failures: usize,
    /// A bounded sample; `unavailable` and `evaluation_failures` count all failures.
    pub warnings: Vec<String>,
    /// The browser's next results link, if a complete saved page exposed one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page: Option<Url>,
}

impl Report {
    fn new() -> Self {
        Self {
            stop: Stop::PageLimit,
            pages: 0,
            attempted: 0,
            saved: 0,
            review: 0,
            discarded: 0,
            duplicates: 0,
            unavailable: 0,
            evaluation_failures: 0,
            warnings: Vec::new(),
            next_page: None,
        }
    }

    fn count(&mut self, outcome: Outcome) {
        *match outcome {
            Outcome::Saved => &mut self.saved,
            Outcome::Review => &mut self.review,
            Outcome::Discarded => &mut self.discarded,
            Outcome::Duplicate => &mut self.duplicates,
            Outcome::Unavailable => &mut self.unavailable,
        } += 1;
    }

    /// Add the counts of a follow-up run; its stop reason wins.
    fn absorb(&mut self, other: Report) {
        self.stop = other.stop;
        self.pages += other.pages;
        self.attempted += other.attempted;
        self.saved += other.saved;
        self.review += other.review;
        self.discarded += other.discarded;
        self.duplicates += other.duplicates;
        self.unavailable += other.unavailable;
        self.evaluation_failures += other.evaluation_failures;
        for warning in other.warnings {
            self.warn(warning);
        }
        self.next_page = other.next_page;
    }

    fn warn(&mut self, text: String) {
        if self.warnings.len() < 10 {
            self.warnings.push(text);
        }
    }
}

/// A progress update for reading a results page or processing its originals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Progress {
    ReadingSavedPage,
    FetchingPage {
        page: usize,
        max_pages: usize,
    },
    FetchingOriginal {
        attempt: usize,
        limit: usize,
        saved: usize,
        review: usize,
        unavailable: usize,
    },
    PageProcessed {
        page: usize,
        originals: usize,
        already_archived: usize,
        attempted: usize,
    },
    /// The image viewer had no related images, so the run continues with
    /// reverse image search.
    UsingReverseSearch,
    /// The image is being uploaded for a reverse image search.
    UploadingImage,
    /// An attempted original finished with this outcome.
    OriginalDone {
        attempt: usize,
        limit: usize,
        outcome: Outcome,
    },
}

/// What happened to one attempted original.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// Added to the gallery.
    Saved,
    /// Held in the gallery's review queue.
    Review,
    /// Recorded without keeping the bytes.
    Discarded,
    /// Identical bytes are already in the gallery.
    Duplicate,
    /// The download failed or the bytes were not a supported image.
    Unavailable,
}

/// Yandex returned a challenge. Completed work is preserved.
#[derive(Debug)]
pub struct Challenge {
    /// The final Yandex challenge URL, or the Yandex page hosting an inline challenge.
    /// It may contain temporary verification state; do not share or publish it.
    pub url: Url,
    /// Whether a browser-saved results page can replace the blocked listing.
    pub can_import_results: bool,
}

impl std::fmt::Display for Challenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Yandex requires verification. Completed work was preserved.\n\
             Open this link in your browser to complete the CAPTCHA:\n  {}\n\
             Browser verification may not carry over to this HTTP client.",
            self.url
        )
    }
}

impl std::error::Error for Challenge {}

/// The search text of a query or Yandex URL, if it has one.
fn search_text(source: &Source) -> String {
    source
        .url
        .query_pairs()
        .find_map(|(key, value)| (key == "text").then(|| value.into_owned()))
        .unwrap_or_default()
}

/// The gallery to collect `input` (a query or Yandex URL) into.
///
/// With `slug`, that gallery is used, and created if it does not exist. Without
/// it a new gallery is created, titled with the search text and with a slug
/// derived from it.
pub fn gallery_for_input(
    db: &Db,
    config: &Config,
    input: &str,
    slug: Option<&str>,
    owner_id: Option<i64>,
) -> Result<Gallery> {
    create_gallery_for_input(db, config, input, slug, owner_id).map(|(gallery, _)| gallery)
}

/// Like [`gallery_for_input`], and reports whether the gallery was created by
/// this call (`false`: it already existed under `slug`). The lookup and the
/// insert happen in one write transaction, so two callers racing for one slug
/// never both see "created".
pub fn create_gallery_for_input(
    db: &Db,
    config: &Config,
    input: &str,
    slug: Option<&str>,
    owner_id: Option<i64>,
) -> Result<(Gallery, bool)> {
    let source = Source::parse(
        input,
        &config.archive.domain,
        &config.archive.search.query(),
    )?;
    let text = search_text(&source);
    db.write(|tx| {
        if let Some(slug) = slug
            && let Some(existing) = galleries::get_by_slug(tx, slug)?
        {
            return Ok((existing, false));
        }
        let host = source.url.host_str().unwrap_or(&config.archive.domain);
        let title = if text.trim().is_empty() {
            format!("Images from {host}")
        } else {
            text.trim().to_owned()
        };
        let gallery = galleries::create(
            tx,
            &NewGallery {
                slug: slug.map(str::to_owned),
                query: text,
                source_url: Some(source.url.to_string()),
                domain: Some(host.to_owned()),
                owner_id,
                ..NewGallery::new(title)
            },
        )?;
        Ok((gallery, true))
    })
}

/// Discover and collect originals into `sink`. This uses blocking HTTP; run
/// it off async executor threads.
///
/// For an interactive challenge or HTTP 429 the run stops, but completed items
/// are already saved. Rerunning skips known URLs.
pub fn collect(input: &str, sink: &mut impl Sink) -> Result<Report> {
    collect_with_progress(input, sink, |_| {})
}

/// Like [`collect`], but reports progress synchronously. HTTP redirects
/// do not emit extra events.
pub fn collect_with_progress(
    input: &str,
    sink: &mut impl Sink,
    progress: impl FnMut(Progress),
) -> Result<Report> {
    collect_with_challenge_retry(input, sink, progress, |_| false)
}

/// Collect with an optional manual retry at a challenge. Return `true` from
/// `retry` to repeat the blocked request with the same HTTP client, or `false`
/// to stop. There are at most three user-directed retries per request.
/// This does not read browser cookies or automate verification.
pub fn collect_with_challenge_retry(
    input: &str,
    sink: &mut impl Sink,
    mut progress: impl FnMut(Progress),
    mut retry: impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    let config = sink.config().clone();
    let source = Source::parse(
        input,
        &config.archive.domain,
        &config.archive.search.query(),
    )?;
    let mut http = Http::new(&config)?;
    let max_pages = config.archive.max_pages;
    archive_source(
        &source,
        sink,
        max_pages,
        &mut http,
        &mut progress,
        &mut retry,
    )
}

/// Import a results page saved in a browser after manual verification.
///
/// `results_url` is the exact browser address of the results (not the CAPTCHA
/// URL). This reads one local HTML document and fetches its originals without
/// requesting the Yandex listing or sharing browser cookies. Text and
/// dedicated similar-results pages are supported; a viewer's lazy-loaded feed
/// is not part of the saved HTML.
pub fn collect_saved_page(
    results_url: &str,
    html_path: impl AsRef<Path>,
    sink: &mut impl Sink,
    progress: impl FnMut(Progress),
) -> Result<Report> {
    collect_saved_page_for(results_url, html_path.as_ref(), sink, None, progress)
}

/// Import browser-saved similar results and relate them to the picture `image_key`.
pub fn collect_saved_similar_page(
    image_key: &str,
    results_url: &str,
    html_path: impl AsRef<Path>,
    sink: &mut impl Sink,
    progress: impl FnMut(Progress),
) -> Result<Report> {
    sink.seed(image_key)?;
    collect_saved_page_for(
        results_url,
        html_path.as_ref(),
        sink,
        Some(image_key),
        progress,
    )
}

fn collect_saved_page_for(
    results_url: &str,
    path: &Path,
    sink: &mut impl Sink,
    image_key: Option<&str>,
    mut progress: impl FnMut(Progress),
) -> Result<Report> {
    let url =
        Url::parse(results_url).context("a saved page needs the browser's URL of the results")?;
    let config = sink.config().clone();
    let mut source = Source::parse(url.as_str(), &config.archive.domain, &Default::default())?;
    anyhow::ensure!(
        source.mode != Mode::Viewer,
        "save a search or dedicated similar-results page, not an image viewer"
    );
    if let Some(image_key) = image_key {
        anyhow::ensure!(
            source.mode == Mode::Similar,
            "save the dedicated Yandex similar-results page for this seed"
        );
        source.archive_seed = Some(image_key.to_owned());
    }
    let metadata = path
        .metadata()
        .with_context(|| format!("inspect saved results {}", path.display()))?;
    anyhow::ensure!(metadata.is_file(), "saved results must be a regular file");
    anyhow::ensure!(
        metadata.len() <= MAX_PAGE_BYTES as u64,
        "saved results exceed 16 MiB"
    );
    let file =
        File::open(path).with_context(|| format!("open saved results {}", path.display()))?;
    let mut html = Vec::new();
    file.take(MAX_PAGE_BYTES as u64 + 1)
        .read_to_end(&mut html)?;
    anyhow::ensure!(html.len() <= MAX_PAGE_BYTES, "saved results exceed 16 MiB");
    let mut transport = SavedListing {
        html: Some(html),
        media: Http::new(&config)?,
    };
    archive_source(&source, sink, 1, &mut transport, &mut progress, &mut |_| false).context(
        "import saved results (make sure you saved the results after verification, not the CAPTCHA)",
    )
}

fn archive_source(
    source: &Source,
    sink: &mut impl Sink,
    max_pages: usize,
    transport: &mut impl Transport,
    progress: &mut impl FnMut(Progress),
    retry: &mut impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    let config = sink.config().clone();
    let goal = search_text(source);
    let evaluator = config
        .evaluation
        .clone()
        .map(|evaluation| Evaluator::new(&config, evaluation, &goal))
        .transpose()?;
    let evaluate = evaluator
        .as_ref()
        .map(|evaluator| move |bytes: &[u8], mime: &str| evaluator.evaluate(bytes, mime));
    run(
        source,
        sink,
        max_pages,
        evaluate.as_ref().map(|eval| eval as &Evaluate<'_>),
        transport,
        progress,
        retry,
    )
}

// The folder archive: the same operations, writing to `archive.output`.

/// Rebuild an existing folder archive's HTML gallery from its JSON index
/// without network access.
pub fn generate_offline(dir: impl AsRef<Path>) -> Result<()> {
    FolderSink::generate_offline(dir.as_ref())
}

/// Discover and archive originals into the folder `config.archive.output`.
/// This uses blocking HTTP; run it off async executor threads.
///
/// For an interactive challenge or HTTP 429 the run stops, but completed entries are
/// checkpointed. Rerunning into the same folder skips known URLs and content.
pub fn archive(input: &str, config: &Config) -> Result<Report> {
    archive_with_progress(input, config, |_| {})
}

/// Like [`archive`], but reports progress synchronously.
pub fn archive_with_progress(
    input: &str,
    config: &Config,
    progress: impl FnMut(Progress),
) -> Result<Report> {
    archive_with_challenge_retry(input, config, progress, |_| false)
}

/// Archive with an optional manual retry at a challenge; see
/// [`collect_with_challenge_retry`].
pub fn archive_with_challenge_retry(
    input: &str,
    config: &Config,
    progress: impl FnMut(Progress),
    retry: impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    config.validate()?;
    let mut sink = FolderSink::for_input(config, input)?;
    collect_with_challenge_retry(input, &mut sink, progress, retry)
}

/// Import a results page saved in a browser into the folder archive; see
/// [`collect_saved_page`].
pub fn archive_saved_page(
    results_url: &str,
    html_path: impl AsRef<Path>,
    config: &Config,
    progress: impl FnMut(Progress),
) -> Result<Report> {
    config.validate()?;
    let mut sink = FolderSink::for_input(config, results_url)?;
    collect_saved_page(results_url, html_path, &mut sink, progress)
}

/// Import browser-saved similar results and associate them with an archived image.
pub fn archive_saved_similar_page(
    image_id: &str,
    results_url: &str,
    html_path: impl AsRef<Path>,
    config: &Config,
    progress: impl FnMut(Progress),
) -> Result<Report> {
    config.validate()?;
    let mut sink = FolderSink::open_existing(config)?;
    collect_saved_similar_page(image_id, results_url, html_path, &mut sink, progress)
}

/// Archive images similar to an archived image, identified by its SHA-256 ID,
/// and link them to it; see [`collect_similar`].
pub fn archive_similar(
    image_id: &str,
    results_url: Option<&str>,
    config: &Config,
    progress: impl FnMut(Progress),
    retry: impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    config.validate()?;
    let mut sink = FolderSink::open_existing(config)?;
    collect_similar(image_id, results_url, &mut sink, progress, retry)
}

/// Store a local picture in the folder archive (created if needed) and return
/// its image ID, for [`archive_similar`]. The same bytes are stored only once,
/// so repeating this returns the same ID.
pub fn import_picture(path: impl AsRef<Path>, config: &Config) -> Result<String> {
    config.validate()?;
    let mut sink = FolderSink::for_file(config, path.as_ref())?;
    Ok(collect_picture(path, &mut sink)?.key)
}

/// Store a local picture in the folder archive and archive images similar to
/// it. Returns the picture's image ID with the report.
pub fn archive_similar_to_file(
    path: impl AsRef<Path>,
    config: &Config,
    progress: impl FnMut(Progress),
    retry: impl FnMut(&Challenge) -> bool,
) -> Result<(String, Report)> {
    config.validate()?;
    let mut sink = FolderSink::for_file(config, path.as_ref())?;
    let (picture, report) = collect_similar_to_file(path, &mut sink, progress, retry)?;
    Ok((picture.key, report))
}

#[cfg(test)]
mod tests;
