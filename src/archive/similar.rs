//! Similar images for a gallery picture: the image viewer's related images,
//! reverse image search by URL, or reverse image search by uploading the file.

use std::{fs, path::Path};

use anyhow::{Context, Result};

use super::{
    Challenge, Progress, Report, Stop, archive_source,
    sink::{Picture, Seed, Sink},
};
use crate::{
    discovery::{Mode, NoRelatedFeed, Source, is_challenge, is_http},
    media::search_copy,
    transport::{Http, MAX_CHALLENGE_RETRIES, Transport},
};

/// Collect images similar to a picture the sink holds, identified by its key,
/// and link them to it.
///
/// Without `results_url`, this first opens the image the way Yandex does when
/// the result is clicked in a text search (`img_url=…&rpt=simage`), and follows
/// that viewer's related-images feed. If the image has no search text, or the
/// viewer offers no related images, it falls back to reverse image search
/// (`/search?url=…`) with the remaining limits. An image without a public URL
/// (an upload) is searched by uploading its stored file. A verification
/// challenge or rate limit stops the run instead of falling back. Pass a
/// viewer or dedicated similar-results URL to use that page only.
pub fn collect_similar(
    image_key: &str,
    results_url: Option<&str>,
    collector: &mut impl Sink,
    mut progress: impl FnMut(Progress),
    mut retry: impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    let seed = collector.seed(image_key)?;
    let config = collector.config().clone();
    let mut http = Http::new(&config)?;
    let max_pages = config.archive.max_pages;
    if let Some(url) = results_url {
        let mut source = Source::parse(url, &config.archive.domain, &Default::default())?;
        anyhow::ensure!(
            matches!(source.mode, Mode::Similar | Mode::Viewer),
            "expected a Yandex image viewer or similar-results URL"
        );
        source.archive_seed = Some(seed.picture.key.clone());
        return archive_source(
            &source,
            collector,
            max_pages,
            &mut http,
            &mut progress,
            &mut retry,
        );
    }
    similar_with_fallback(&seed, collector, &mut http, &mut progress, &mut retry)
}

pub(super) fn similar_with_fallback(
    seed: &Seed,
    collector: &mut impl Sink,
    transport: &mut impl Transport,
    progress: &mut impl FnMut(Progress),
    retry: &mut impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    let config = collector.config().clone();
    let key = seed.picture.key.clone();
    let max_pages = config.archive.max_pages;
    let mut viewer_pages = 0;
    let mut first = None;
    if let Some(text) = seed.text.as_ref().filter(|_| is_http(&seed.original)) {
        let mut viewer = Source::viewer_for(&seed.original, text, &config.archive.domain)?;
        viewer.archive_seed = Some(key.clone());
        match archive_source(&viewer, collector, max_pages, transport, progress, retry) {
            // Anything found, including results already in the gallery, counts.
            Ok(report) if report.attempted + report.duplicates > 0 => return Ok(report),
            Ok(report) => {
                viewer_pages = report.pages;
                first = Some(report);
            }
            Err(error) if error.is::<NoRelatedFeed>() => viewer_pages = 1,
            Err(error) => return Err(error),
        }
    }
    // A stop requested during the viewer ends the run; no second search starts.
    if collector.interrupt().is_triggered() {
        let mut report = first.unwrap_or_else(Report::new);
        report.stop = Stop::Interrupted;
        return Ok(report);
    }
    if !is_http(&seed.original) {
        return by_upload(seed, collector, transport, progress, retry);
    }
    progress(Progress::UsingReverseSearch);
    // The viewer's page loads count toward the limit, but the fallback always
    // gets at least one page.
    let fallback_pages = max_pages.saturating_sub(viewer_pages).max(1);
    let mut source = Source::similar_for(&seed.original, &config.archive.domain)?;
    source.archive_seed = Some(key);
    let second = archive_source(
        &source,
        collector,
        fallback_pages,
        transport,
        progress,
        retry,
    )?;
    Ok(match first {
        Some(mut report) => {
            report.absorb(second);
            report
        }
        None => second,
    })
}

/// Add a local picture to the sink and return it, for [`collect_similar`] or
/// [`collect_saved_similar_page`](super::collect_saved_similar_page). The same
/// bytes are stored only once, so repeating this returns the same picture.
pub fn collect_picture(path: impl AsRef<Path>, collector: &mut impl Sink) -> Result<Picture> {
    let path = path.as_ref();
    let max = collector.config().archive.max_image_bytes();
    let metadata = fs::metadata(path).with_context(|| format!("open {}", path.display()))?;
    anyhow::ensure!(metadata.is_file(), "{} is not a file", path.display());
    anyhow::ensure!(
        metadata.len() <= max as u64,
        "the image is larger than archive.max_image_mib"
    );
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let name = path
        .file_name()
        .map_or_else(|| "image".into(), |name| name.to_string_lossy());
    collector.import_picture(&bytes, &name)
}

/// Add a local picture and collect images similar to it. Returns the picture
/// with the report; the results are linked to it, as with [`collect_similar`].
pub fn collect_similar_to_file(
    path: impl AsRef<Path>,
    collector: &mut impl Sink,
    progress: impl FnMut(Progress),
    retry: impl FnMut(&Challenge) -> bool,
) -> Result<(Picture, Report)> {
    let picture = collect_picture(path, collector)?;
    let report = collect_similar(&picture.key, None, collector, progress, retry)?;
    Ok((picture, report))
}

/// Upload the stored file, as the site's "search by image" form does, and
/// collect the similar results Yandex returns for it.
fn by_upload(
    seed: &Seed,
    collector: &mut impl Sink,
    transport: &mut impl Transport,
    progress: &mut impl FnMut(Progress),
    retry: &mut impl FnMut(&Challenge) -> bool,
) -> Result<Report> {
    let config = collector.config().clone();
    let original = fs::read(&seed.file).context("read the image to upload")?;
    // Large pictures are sent as a smaller JPEG copy; the stored original is kept.
    let (bytes, mime) = match search_copy(&original, config.archive.max_pixels)
        .context("prepare the image to upload")?
    {
        Some(copy) => (copy, "image/jpeg"),
        None => (original, seed.mime.as_str()),
    };
    progress(Progress::UploadingImage);
    let upload = Source::upload_url(&config.archive.domain)?;
    let mut retries = 0;
    // A CAPTCHA can be solved and the upload repeated, as for any request.
    let (response, body) = loop {
        let response = transport.post_image(&upload, &bytes, mime)?;
        let body = String::from_utf8_lossy(&response.body).into_owned();
        if !is_challenge(&response.url, &body) {
            break (response, body);
        }
        let challenge = Challenge {
            url: response.url.clone(),
            can_import_results: false,
        };
        if retries == MAX_CHALLENGE_RETRIES || !retry(&challenge) {
            return Err(challenge.into());
        }
        retries += 1;
    };
    response.check()?;
    let mut source = Source::uploaded(&response.url, &body)?;
    source.archive_seed = Some(seed.picture.key.clone());
    archive_source(
        &source,
        collector,
        config.archive.max_pages,
        transport,
        progress,
        retry,
    )
}
