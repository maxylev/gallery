//! Where the collection pipeline writes.
//!
//! The pipeline (search, the viewer feed, similar images, search by image,
//! saved pages) never knows whether it fills a folder archive or a site
//! gallery: it talks to a [`Sink`]. [`FolderSink`](crate::FolderSink) writes
//! originals, `index.json` and the offline gallery into a directory;
//! [`SiteSink`](crate::SiteSink) writes into the SQLite database and the
//! content-addressed media store.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::{
    Interrupt,
    config::Config,
    discovery::Candidate,
    media::{self, Processed},
};

/// What to do with a picture that has been downloaded and verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Show it in the gallery.
    Keep,
    /// Hold it for review.
    Review,
    /// Remember the URL only.
    Discard,
}

impl Disposition {
    /// The folder of a folder archive that holds pictures with this disposition.
    pub(crate) fn directory(self) -> Option<&'static str> {
        match self {
            Self::Keep => Some("images"),
            Self::Review => Some("review"),
            Self::Discard => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Review => "review",
            Self::Discard => "discard",
        }
    }
}

/// The scheme of pictures that were uploaded rather than downloaded.
pub(crate) const UPLOAD_SCHEME: &str = "upload";

/// Where a picture came from.
#[derive(Debug, Clone, Copy)]
pub struct Origin<'a> {
    /// The original's URL and what the results say about it.
    pub candidate: &'a Candidate,
    /// The Yandex results page that listed it.
    pub listing_url: Option<&'a Url>,
    /// The search text.
    pub query: Option<&'a str>,
}

/// A picture the sink holds, in terms both kinds of sink can express.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// The name to search from: the full SHA-256 in a folder archive, the
    /// short key shown in the URL in a site gallery.
    pub key: String,
    pub sha256: String,
    /// [`Disposition::Keep`] or [`Disposition::Review`], or
    /// [`Disposition::Discard`] for a duplicate of a picture that was discarded.
    pub status: Disposition,
}

/// What [`Sink::record`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// A new picture was added.
    Added(Picture),
    /// The gallery already held this picture; the URL was remembered.
    Duplicate(Picture),
    /// Only the URL was remembered.
    Discarded,
}

/// A picture to search from.
#[derive(Debug, Clone)]
pub struct Seed {
    pub picture: Picture,
    /// Its original URL; not an HTTP(S) URL for an uploaded picture.
    pub original: Url,
    /// The search text it was found with, when there was one.
    pub text: Option<String>,
    /// The stored file, which can be uploaded when the original is not public.
    pub file: PathBuf,
    pub mime: String,
}

/// The destination of a collection run.
///
/// Implementations keep their own record of which URLs and pictures are known,
/// so repeating a run skips them. All methods are called from one thread.
pub trait Sink {
    /// The configuration the run follows (`archive.*`, `llm`, `evaluation`, `proxy`).
    fn config(&self) -> &Config;

    /// Asks the run to stop at the next safe point.
    fn interrupt(&self) -> &Interrupt;

    /// Verify and normalize downloaded bytes according to `archive.*`: file
    /// rules are checked, BMP becomes PNG, and with `archive.reencode` still
    /// JPEG and PNG are re-encoded.
    fn process(&self, bytes: &[u8]) -> Result<Processed> {
        media::process(
            bytes,
            &self.config().archive.files,
            process_options(self.config()),
        )
    }

    /// The stored picture `key` (or its full SHA-256), to search from.
    fn seed(&self, key: &str) -> Result<Seed>;

    /// Link every picture found from now on to the picture `key`.
    fn bind_seed(&mut self, key: &str) -> Result<()>;

    /// Whether `url` was already decided on.
    fn seen_url(&self, url: &Url) -> Result<bool>;

    /// Whether the destination already holds the picture with this SHA-256.
    fn has_image(&self, sha256: &str) -> Result<bool>;

    /// Relate an already known URL to the seed without downloading it again.
    fn relate_known(&mut self, url: &Url) -> Result<()>;

    /// Remember a new URL for a picture the destination already holds, and
    /// relate it to the seed. The picture is not stored or evaluated again.
    fn remember_duplicate(&mut self, url: &Url, sha256: &str) -> Result<()>;

    /// Store a picture and its metadata, or only remember its URL for
    /// [`Disposition::Discard`]. A picture already held is a duplicate.
    fn record(
        &mut self,
        origin: Origin<'_>,
        processed: &Processed,
        disposition: Disposition,
        notes: Vec<String>,
        evaluation: Option<Value>,
    ) -> Result<Recorded>;

    /// Add a picture from the user's computer, for "search by image". Any
    /// supported picture is accepted (file rules are for downloads). The same
    /// bytes are stored once, so repeating this returns the existing picture.
    fn import_picture(&mut self, bytes: &[u8], file_name: &str) -> Result<Picture>;

    /// Called when a run ends, successfully or not, so the destination can
    /// publish its final state (the offline gallery).
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

impl<S: Sink + ?Sized> Sink for Box<S> {
    fn config(&self) -> &Config {
        (**self).config()
    }

    fn interrupt(&self) -> &Interrupt {
        (**self).interrupt()
    }

    fn process(&self, bytes: &[u8]) -> Result<Processed> {
        (**self).process(bytes)
    }

    fn seed(&self, key: &str) -> Result<Seed> {
        (**self).seed(key)
    }

    fn bind_seed(&mut self, key: &str) -> Result<()> {
        (**self).bind_seed(key)
    }

    fn seen_url(&self, url: &Url) -> Result<bool> {
        (**self).seen_url(url)
    }

    fn has_image(&self, sha256: &str) -> Result<bool> {
        (**self).has_image(sha256)
    }

    fn relate_known(&mut self, url: &Url) -> Result<()> {
        (**self).relate_known(url)
    }

    fn remember_duplicate(&mut self, url: &Url, sha256: &str) -> Result<()> {
        (**self).remember_duplicate(url, sha256)
    }

    fn record(
        &mut self,
        origin: Origin<'_>,
        processed: &Processed,
        disposition: Disposition,
        notes: Vec<String>,
        evaluation: Option<Value>,
    ) -> Result<Recorded> {
        (**self).record(origin, processed, disposition, notes, evaluation)
    }

    fn import_picture(&mut self, bytes: &[u8], file_name: &str) -> Result<Picture> {
        (**self).import_picture(bytes, file_name)
    }

    fn finish(&mut self) -> Result<()> {
        (**self).finish()
    }
}

/// How `archive.*` says pictures are prepared for storage.
pub(crate) fn process_options(config: &Config) -> media::ProcessOptions {
    media::ProcessOptions {
        max_pixels: config.archive.max_pixels,
        reencode: config.archive.reencode,
    }
}

/// A short, single-line file name for notes.
pub(crate) fn display_name(file_name: &str) -> String {
    let name: String = file_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "image".to_owned()
    } else {
        name.to_owned()
    }
}

/// The note recorded with an uploaded picture.
pub(crate) fn upload_note(file_name: &str) -> String {
    format!("uploaded as {}", display_name(file_name))
}

/// The pseudo-URL of an uploaded picture.
pub(crate) fn upload_url(sha256: &str) -> Result<Url> {
    Ok(Url::parse(&format!("{UPLOAD_SCHEME}:{sha256}"))?)
}
