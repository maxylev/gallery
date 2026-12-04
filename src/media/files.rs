//! Content-addressed files: validated relative paths and safe atomic writes.
//!
//! Originals live at `media/ab/cd/<sha256>.<ext>` and thumbnails at
//! `thumbs/ab/cd/<sha256>-<width>.jpg` below the data directory, where `ab`
//! and `cd` are the first two bytes of the digest. Every path is built from a
//! validated digest, extension and width, never from remote or user text.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::fs::File;

use anyhow::{Context, Result, bail, ensure};

use crate::{db::images::Orphan, util::is_sha256_hex};

/// Widths of the generated thumbnails.
pub const THUMB_WIDTHS: [u32; 2] = [320, 640];
/// Extensions of stored originals. BMP is converted to PNG before storing.
const STORED_EXTENSIONS: [&str; 4] = ["jpg", "png", "gif", "webp"];
const STAGING_PREFIX: &str = ".staging-";

fn directories(sha256: &str) -> Result<(&str, &str)> {
    ensure!(
        is_sha256_hex(sha256),
        "an image digest is 64 lowercase hex digits"
    );
    Ok((&sha256[..2], &sha256[2..4]))
}

/// The site-relative path of an original: `media/ab/cd/<sha256>.<ext>`.
pub fn original_path(sha256: &str, extension: &str) -> Result<String> {
    let (a, b) = directories(sha256)?;
    ensure!(
        STORED_EXTENSIONS.contains(&extension),
        "{extension:?} is not a stored image extension"
    );
    Ok(format!("media/{a}/{b}/{sha256}.{extension}"))
}

/// The site-relative path of a thumbnail: `thumbs/ab/cd/<sha256>-<width>.jpg`.
pub fn thumb_path(sha256: &str, width: u32) -> Result<String> {
    let (a, b) = directories(sha256)?;
    ensure!(
        THUMB_WIDTHS.contains(&width),
        "{width} is not a thumbnail width"
    );
    Ok(format!("thumbs/{a}/{b}/{sha256}-{width}.jpg"))
}

/// Parse the part of an original's URL after `/media/`, e.g. `ab/cd/<sha>.jpg`.
/// Returns the digest and extension only when the path is exactly canonical.
pub fn parse_original(path: &str) -> Option<(&str, &'static str)> {
    let (dirs, name) = path.rsplit_once('/')?;
    let (sha256, extension) = name.split_once('.')?;
    let extension = STORED_EXTENSIONS
        .iter()
        .find(|known| **known == extension)?;
    (is_sha256_hex(sha256) && dirs == format!("{}/{}", &sha256[..2], &sha256[2..4]))
        .then_some((sha256, extension))
}

/// Parse the part of a thumbnail's URL after `/thumbs/`, e.g. `ab/cd/<sha>-320.jpg`.
pub fn parse_thumb(path: &str) -> Option<(&str, u32)> {
    let (dirs, name) = path.rsplit_once('/')?;
    let stem = name.strip_suffix(".jpg")?;
    let (sha256, width) = stem.split_once('-')?;
    let width: u32 = width.parse().ok().filter(|w| THUMB_WIDTHS.contains(w))?;
    (is_sha256_hex(sha256) && dirs == format!("{}/{}", &sha256[..2], &sha256[2..4]))
        .then_some((sha256, width))
}

/// The `Content-Type` of a stored original.
pub fn content_type(extension: &str) -> Option<&'static str> {
    match extension {
        "jpg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// The media and thumbnail directories under a data directory.
#[derive(Debug, Clone)]
pub struct MediaStore {
    root: PathBuf,
}

impl MediaStore {
    /// A store below `data_dir`; directories are created when first written.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: data_dir.into(),
        }
    }

    /// The data directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The absolute path of a validated site-relative path such as one from [`original_path`].
    pub fn resolve(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Store an original unless an identical file is already there.
    pub fn store_original(&self, sha256: &str, extension: &str, bytes: &[u8]) -> Result<()> {
        write_atomic(&self.root, &original_path(sha256, extension)?, bytes)
    }

    /// Store a thumbnail unless a file of the same size is already there.
    pub fn store_thumb(&self, sha256: &str, width: u32, bytes: &[u8]) -> Result<()> {
        write_atomic(&self.root, &thumb_path(sha256, width)?, bytes)
    }

    /// Whether the original and every thumbnail are on disk.
    pub fn is_complete(&self, sha256: &str, extension: &str) -> Result<bool> {
        let mut paths = vec![original_path(sha256, extension)?];
        for width in THUMB_WIDTHS {
            paths.push(thumb_path(sha256, width)?);
        }
        Ok(paths
            .iter()
            .all(|path| fs::symlink_metadata(self.resolve(path)).is_ok_and(|m| m.is_file())))
    }

    /// Delete the files of an image nothing shows any more. Missing files are fine.
    pub fn remove(&self, orphan: &Orphan) -> Result<()> {
        let mut paths = vec![original_path(&orphan.sha256, orphan.extension)?];
        for width in THUMB_WIDTHS {
            paths.push(thumb_path(&orphan.sha256, width)?);
        }
        for path in paths {
            let path = self.resolve(&path);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("delete {}", path.display()));
                }
            }
        }
        Ok(())
    }

    /// Delete staging files that a killed process left behind. Call at startup,
    /// when no other process of this data directory is writing.
    pub fn remove_stale_staging(&self) {
        for group in ["media", "thumbs"] {
            let Ok(first) = fs::read_dir(self.root.join(group)) else {
                continue;
            };
            for a in first
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            {
                let Ok(second) = fs::read_dir(a.path()) else {
                    continue;
                };
                for b in second
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                {
                    let Ok(files) = fs::read_dir(b.path()) else {
                        continue;
                    };
                    for file in files.flatten() {
                        let name = file.file_name();
                        if name.to_string_lossy().starts_with(STAGING_PREFIX)
                            && file.file_type().is_ok_and(|t| t.is_file())
                        {
                            let _ = fs::remove_file(file.path());
                        }
                    }
                }
            }
        }
    }
}

fn sync_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Create `dir` below an existing parent, refusing to follow a symlink in its place.
fn ensure_real_directory(dir: &Path) -> Result<()> {
    match fs::create_dir(dir) {
        Ok(()) => {
            if let Some(parent) = dir.parent() {
                sync_directory(parent)?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", dir.display())),
    }
    let metadata = fs::symlink_metadata(dir)?;
    ensure!(
        metadata.is_dir(),
        "{} is a symbolic link or not a directory; refusing to write through it",
        dir.display()
    );
    Ok(())
}

/// A staging file, removed unless it is renamed into place.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Write `relative` (a validated path below `root`) durably and atomically:
/// a staging file in the destination directory is synced and renamed, so a
/// reader or a crash never sees a partial file. Symlinks are never followed.
fn write_atomic(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (dirs, name) = relative
        .rsplit_once('/')
        .context("a stored path has directories")?;
    fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
    let mut dir = root.to_owned();
    for component in dirs.split('/') {
        ensure!(
            !component.is_empty() && component != "." && component != "..",
            "invalid stored path {relative:?}"
        );
        dir.push(component);
        ensure_real_directory(&dir)?;
    }
    let dest = dir.join(name);
    match fs::symlink_metadata(&dest) {
        Ok(metadata) if metadata.is_file() && metadata.len() == bytes.len() as u64 => return Ok(()),
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => bail!(
            "{} is not a regular file; refusing to replace it",
            dest.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", dest.display())),
    }
    let (staged, mut file) = loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{STAGING_PREFIX}{}-{n}", std::process::id()));
        match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(file) => break (Staged(path), file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("stage {}", path.display())),
        }
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&staged.0, &dest).with_context(|| format!("publish {}", dest.display()))?;
    sync_directory(&dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::sha256_hex;

    fn digest(seed: &str) -> String {
        sha256_hex(seed.as_bytes())
    }

    #[test]
    fn paths_are_built_only_from_validated_parts() {
        let sha = digest("a");
        assert_eq!(
            original_path(&sha, "jpg").unwrap(),
            format!("media/{}/{}/{sha}.jpg", &sha[..2], &sha[2..4])
        );
        assert_eq!(
            thumb_path(&sha, 640).unwrap(),
            format!("thumbs/{}/{}/{sha}-640.jpg", &sha[..2], &sha[2..4])
        );
        for bad in [
            "",
            "../etc/passwd",
            &sha.to_uppercase(),
            &sha[1..],
            "g".repeat(64).as_str(),
        ] {
            assert!(original_path(bad, "jpg").is_err(), "{bad}");
            assert!(thumb_path(bad, 320).is_err(), "{bad}");
        }
        for ext in ["bmp", "svg", "JPG", "jpg/../x", ""] {
            assert!(original_path(&sha, ext).is_err(), "{ext}");
        }
        assert!(thumb_path(&sha, 100).is_err());
    }

    #[test]
    fn urls_parse_only_in_their_canonical_form() {
        let sha = digest("a");
        let dirs = format!("{}/{}", &sha[..2], &sha[2..4]);
        assert_eq!(
            parse_original(&format!("{dirs}/{sha}.webp")),
            Some((sha.as_str(), "webp"))
        );
        assert_eq!(
            parse_thumb(&format!("{dirs}/{sha}-320.jpg")),
            Some((sha.as_str(), 320))
        );
        for bad in [
            format!("{dirs}/{sha}.svg"),
            format!("zz/zz/{sha}.jpg"),
            format!("{sha}.jpg"),
            format!("../{dirs}/{sha}.jpg"),
            format!("{dirs}/{sha}.jpg.html"),
            format!("{dirs}/{}.jpg", &sha[1..]),
        ] {
            assert!(parse_original(&bad).is_none(), "{bad}");
        }
        for bad in [
            format!("{dirs}/{sha}-999.jpg"),
            format!("{dirs}/{sha}-320.png"),
            format!("{dirs}/{sha}.jpg"),
        ] {
            assert!(parse_thumb(&bad).is_none(), "{bad}");
        }
        assert_eq!(content_type("png"), Some("image/png"));
        assert_eq!(content_type("svg"), None);
    }

    #[test]
    fn files_are_written_atomically_and_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let store = MediaStore::new(dir.path());
        let sha = digest("a");
        store.store_original(&sha, "png", b"first").unwrap();
        let path = store.resolve(&original_path(&sha, "png").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        store.store_original(&sha, "png", b"first").unwrap();
        // A same-size file is trusted as the same content; a damaged size is repaired.
        store.store_original(&sha, "png", b"longer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"longer");
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        assert!(!store.is_complete(&sha, "png").unwrap());
        for width in THUMB_WIDTHS {
            store.store_thumb(&sha, width, b"jpeg").unwrap();
        }
        assert!(store.is_complete(&sha, "png").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_never_followed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = MediaStore::new(dir.path());
        let sha = digest("a");

        // A symlinked directory in the path.
        symlink(outside.path(), dir.path().join("media")).unwrap();
        assert!(store.store_original(&sha, "png", b"x").is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(dir.path().join("media")).unwrap();

        // A symlink in place of the file.
        store.store_original(&sha, "png", b"x").unwrap();
        let path = store.resolve(&original_path(&sha, "png").unwrap());
        fs::remove_file(&path).unwrap();
        let target = outside.path().join("target");
        fs::write(&target, b"precious").unwrap();
        symlink(&target, &path).unwrap();
        assert!(store.store_original(&sha, "png", b"y").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"precious");
        assert!(!store.is_complete(&sha, "png").unwrap());
    }

    #[test]
    fn removal_deletes_the_original_and_thumbnails_and_tolerates_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = MediaStore::new(dir.path());
        let sha = digest("a");
        store.store_original(&sha, "jpg", b"x").unwrap();
        store.store_thumb(&sha, 320, b"t").unwrap();
        let orphan = Orphan {
            sha256: sha.clone(),
            extension: "jpg",
        };
        store.remove(&orphan).unwrap();
        store.remove(&orphan).unwrap();
        assert!(!store.resolve(&original_path(&sha, "jpg").unwrap()).exists());
        assert!(!store.resolve(&thumb_path(&sha, 320).unwrap()).exists());
    }

    #[test]
    fn stale_staging_files_are_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let store = MediaStore::new(dir.path());
        let sha = digest("a");
        store.store_original(&sha, "png", b"x").unwrap();
        let folder = store
            .resolve(&original_path(&sha, "png").unwrap())
            .parent()
            .unwrap()
            .to_owned();
        let stale = folder.join(format!("{STAGING_PREFIX}1-1"));
        fs::write(&stale, b"partial").unwrap();
        store.remove_stale_staging();
        assert!(!stale.exists());
        assert!(store.is_complete(&sha, "png").is_ok());
        assert_eq!(
            fs::read(store.resolve(&original_path(&sha, "png").unwrap())).unwrap(),
            b"x"
        );
    }
}
