//! Durable filesystem primitives: locking, atomic publication, and media files.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail, ensure};

const STAGING_PREFIX: &str = ".archive-";
const STAGING_SUFFIX: &str = ".tmp";

pub(super) fn lock_archive(dir: &Path) -> Result<File> {
    let path = dir.join(".archive.lock");
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(metadata.is_file(), "archive lock is not a regular file");
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock.try_lock()
        .with_context(|| format!("lock archive {}", dir.display()))?;
    Ok(lock)
}

// Keep all temporary files on the same filesystem as their destinations.
// create_new prevents truncation on PID reuse or a pre-existing filename.
struct Staged(PathBuf);

impl Staged {
    fn new(dir: &Path) -> Result<(Self, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                "{STAGING_PREFIX}{}-{n}{STAGING_SUFFIX}",
                std::process::id()
            ));
            match OpenOptions::new().create_new(true).write(true).open(&path) {
                Ok(file) => return Ok((Self(path), file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("stage {}", path.display()));
                }
            }
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn atomic_write(
    dir: &Path,
    name: &str,
    body: impl FnOnce(&mut BufWriter<File>) -> Result<()>,
) -> Result<()> {
    let (staged, file) = Staged::new(dir)?;
    let mut out = BufWriter::new(file);
    body(&mut out)?;
    out.flush()?;
    out.get_ref().sync_all()?;
    drop(out);
    fs::rename(&staged.0, dir.join(name)).with_context(|| format!("publish {name}"))
}

pub(super) fn sync_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

// Flush each newly added directory entry, including the archive root itself.
pub(super) fn ensure_directory(dir: &Path) -> Result<()> {
    match fs::metadata(dir) {
        Ok(metadata) => ensure!(metadata.is_dir(), "{} is not a directory", dir.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = dir
                .parent()
                .context("archive directory has no existing root")?;
            ensure_directory(parent)?;
            match fs::create_dir(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    ensure!(
                        fs::metadata(dir)?.is_dir(),
                        "{} is not a directory",
                        dir.display()
                    );
                }
                Err(error) => return Err(error.into()),
            }
            sync_directory(parent)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

// Read only a bounded prefix of matching-size, regular files. A differing file
// (including a symlink) is a naming collision, not permission to overwrite it.
fn same_file(path: &Path, bytes: &[u8]) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() != bytes.len() as u64 {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    let mut buf = [0; 8192];
    for chunk in bytes.chunks(buf.len()) {
        let target = &mut buf[..chunk.len()];
        file.read_exact(target)?;
        if chunk != target {
            return Ok(false);
        }
    }
    Ok(file.read(&mut buf[..1])? == 0)
}

pub(super) fn store_original(
    dir: &Path,
    group: &str,
    hash: &str,
    ext: &str,
    bytes: &[u8],
) -> Result<String> {
    let folder = dir.join(group);
    match fs::create_dir(&folder) {
        Ok(()) => sync_directory(dir)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::symlink_metadata(&folder)?.is_dir(),
                "{group} is not a directory"
            );
        }
        Err(error) => return Err(error.into()),
    }
    let (staged, mut file) = Staged::new(&folder)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    for serial in 0..u32::MAX {
        let name = if serial == 0 {
            format!("{hash}.{ext}")
        } else {
            format!("{hash}-{serial}.{ext}")
        };
        let dest = folder.join(&name);
        match fs::hard_link(&staged.0, &dest) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !same_file(&dest, bytes)? {
                    continue;
                }
                File::open(&dest)?.sync_all()?;
            }
            Err(error) => return Err(error).with_context(|| format!("store {}", dest.display())),
        }
        drop(staged);
        sync_directory(&folder)?;
        return Ok(format!("{group}/{name}"));
    }
    bail!("exhausted image filename variants")
}

/// Remove staging files left by a process that was killed mid-write. Call
/// only while holding the archive lock, so no live writer owns them.
pub(super) fn remove_stale_staging(dir: &Path) {
    for folder in [dir.to_owned(), dir.join("images"), dir.join("review")] {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(STAGING_PREFIX)
                && name.ends_with(STAGING_SUFFIX)
                && entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}
