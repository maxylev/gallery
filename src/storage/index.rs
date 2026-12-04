//! The folder archive's `index.json`.
//!
//! Version 2 adds what the results say about each picture (`page_url`,
//! `page_title`, `page_domain`, `snippet`, `alt`) and renames the per-entry
//! `source` to `listing_url`. Version 1 files are read as they are: missing
//! fields are `None` and `source` is the listing URL; the next write upgrades
//! the file. The optional `ai` object of an entry (`title`, `alt`,
//! `description`, `tags`, `model`) holds AI text from `[enrich]`.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufReader, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::durable::atomic_write;
use crate::{archive::Disposition, enrich::Enriched, media::ImageType};

/// The version this program writes.
pub(crate) const INDEX_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// The Yandex results page that listed the picture (`source` in version 1).
    #[serde(default, alias = "source", skip_serializing_if = "Option::is_none")]
    pub(crate) listing_url: Option<String>,
    /// The original file's URL.
    pub(crate) url: String,
    pub(crate) sha256: String,
    pub(crate) bytes: usize,
    pub(crate) mime: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) image_type: ImageType,
    pub(crate) status: Disposition,
    pub(crate) path: Option<String>,
    /// The web page that shows the picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page_domain: Option<String>,
    /// The text around the picture on its page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) alt: Option<String>,
    pub(crate) reasons: Vec<String>,
    pub(crate) notes: Vec<String>,
    pub(crate) evaluation: Option<Value>,
    /// AI title, alt text, description and tags, when enrichment was on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ai: Option<Enriched>,
}

/// Another URL that served a picture an entry already holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Alias {
    #[serde(default, alias = "source", skip_serializing_if = "Option::is_none")]
    pub(crate) listing_url: Option<String>,
    pub(crate) url: String,
    pub(crate) sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Index {
    pub(crate) version: u32,
    pub(crate) source: String,
    pub(crate) entries: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) aliases: Vec<Alias>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) similar: BTreeMap<String, Vec<String>>,
}

pub(crate) const INDEX_NAME: &str = "index.json";

pub(crate) fn read_index(dir: &Path) -> Result<Index> {
    let path = dir.join(INDEX_NAME);
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "archive index is not a regular file"
    );
    let mut index: Index = serde_json::from_reader(BufReader::new(File::open(&path)?))
        .with_context(|| format!("read {}", path.display()))?;
    ensure!(
        (1..=INDEX_VERSION).contains(&index.version),
        "unsupported archive index version {}",
        index.version
    );
    // Everything written from here on is version 2.
    index.version = INDEX_VERSION;
    Ok(index)
}

pub(crate) fn write_index(dir: &Path, index: &Index) -> Result<()> {
    atomic_write(dir, INDEX_NAME, |out| {
        serde_json::to_writer_pretty(&mut *out, index)?;
        writeln!(out)?;
        Ok(())
    })
}
