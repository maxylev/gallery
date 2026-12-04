//! Folder management: move an image between folders or delete it.

use std::{fs, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    FolderSink,
    durable::{lock_archive, store_original, sync_directory},
    extension,
    gallery::write_html,
    index::{read_index, write_index},
    local_path,
};
use crate::{archive::Disposition, gallery::HTML_NAME};

impl FolderSink {
    /// Move one archived image between `images/` and `review/`, or delete its
    /// file. A deleted image stays indexed as discarded, so later runs skip
    /// its URL instead of downloading it again. Fails while a run holds the lock.
    pub fn manage(dir: &Path, id: &str, action: Manage) -> Result<Managed> {
        let dir = dir.canonicalize()?;
        let _lock =
            lock_archive(&dir).context("the archive is busy; try again when the run ends")?;
        let mut index = read_index(&dir)?;
        let position = index
            .entries
            .iter()
            .position(|entry| {
                entry.sha256.eq_ignore_ascii_case(id) && local_path(&dir, entry).is_some()
            })
            .context("image is not available in this archive")?;
        let entry = &index.entries[position];
        let old_path = entry.path.clone().expect("local entries have a path");
        let target = match action {
            Manage::Keep => Disposition::Keep,
            Manage::Review => Disposition::Review,
            Manage::Delete => Disposition::Discard,
        };
        if entry.status == target {
            return Ok(Managed {
                status: target.as_str(),
                path: entry.path.clone(),
            });
        }
        let new_path = match target.directory() {
            Some(group) => {
                let ext = extension(&entry.mime).context("unsupported archived MIME type")?;
                let bytes = fs::read(dir.join(&old_path))?;
                Some(store_original(&dir, group, &entry.sha256, ext, &bytes)?)
            }
            None => None,
        };
        let entry = &mut index.entries[position];
        entry.status = target;
        entry.path.clone_from(&new_path);
        if target == Disposition::Discard {
            entry.notes.push("deleted in the gallery".into());
        }
        // Publish the index before removing the old file, so a crash never
        // leaves an entry pointing at a missing file.
        write_index(&dir, &index)?;
        sync_directory(&dir)?;
        fs::remove_file(dir.join(&old_path)).with_context(|| format!("remove {old_path}"))?;
        if let Some(parent) = dir.join(&old_path).parent() {
            sync_directory(parent)?;
        }
        if dir.join(HTML_NAME).exists() {
            write_html(&dir, &index, false)?;
        }
        Ok(Managed {
            status: target.as_str(),
            path: new_path,
        })
    }
}

/// A folder management action for one image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Manage {
    Keep,
    Review,
    Delete,
}

/// The image's state after [`FolderSink::manage`].
#[derive(Debug, Serialize)]
pub struct Managed {
    pub status: &'static str,
    pub path: Option<String>,
}
