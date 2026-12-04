//! Embedded static files with theme overrides and one content fingerprint.
//!
//! Every file is addressed as `/static/<fingerprint>/<path>`. The fingerprint is
//! a hash of all files and their paths, computed once at startup, so relative
//! imports between scripts keep working and every URL is immutable.

use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use axum::body::Bytes;

use crate::util::sha256_hex;

const EMBEDDED: [(&str, &[u8]); 11] = [
    ("css/site.css", include_bytes!("static/css/site.css")),
    ("js/theme.js", include_bytes!("static/js/theme.js")),
    ("js/app.js", include_bytes!("static/js/app.js")),
    ("js/suggest.js", include_bytes!("static/js/suggest.js")),
    ("js/viewer.js", include_bytes!("static/js/viewer.js")),
    ("css/staff.css", include_bytes!("static/css/staff.css")),
    ("js/staff.js", include_bytes!("static/js/staff.js")),
    (
        "js/staff-core.js",
        include_bytes!("static/js/staff-core.js"),
    ),
    (
        "js/staff-dialogs.js",
        include_bytes!("static/js/staff-dialogs.js"),
    ),
    (
        "js/staff-gallery.js",
        include_bytes!("static/js/staff-gallery.js"),
    ),
    (
        "js/staff-jobs.js",
        include_bytes!("static/js/staff-jobs.js"),
    ),
];
const LOGO: &[u8] = include_bytes!("static/img/logo.svg");

/// Largest theme file served, in bytes.
const MAX_FILE: u64 = 8 * 1024 * 1024;
/// Most files read from a theme's static directory.
const MAX_FILES: usize = 2_000;

/// One static file.
#[derive(Debug, Clone)]
pub struct Asset {
    pub bytes: Bytes,
    pub content_type: &'static str,
}

/// All static files of the site.
#[derive(Debug, Clone)]
pub struct Assets {
    files: BTreeMap<String, Asset>,
    fingerprint: String,
}

/// The content type of a static file by extension.
pub fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// A relative path made only of plain components, as a `/`-joined string.
pub fn clean_relative(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            _ => return None,
        }
    }
    (!parts.is_empty() && !path.contains('\\')).then(|| parts.join("/"))
}

fn put(files: &mut BTreeMap<String, Asset>, path: &str, bytes: Vec<u8>) {
    files.insert(
        path.to_owned(),
        Asset {
            bytes: Bytes::from(bytes),
            content_type: content_type(path),
        },
    );
}

fn read_regular(path: &Path) -> Result<Option<Vec<u8>>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Ok(None);
    }
    Ok(Some(fs::read(path)?))
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() && out.len() < MAX_FILES {
            let relative = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((relative, path));
        }
    }
    Ok(())
}

impl Assets {
    /// The embedded files, with `theme_dir/static/**` added or replacing them.
    /// `extra` names more theme files (for example `custom_css`) to publish by
    /// a path relative to `theme_dir`; `generated` files are added last.
    pub fn load(
        theme_dir: Option<&Path>,
        extra: &[String],
        generated: &[(&str, Vec<u8>)],
    ) -> Result<Self> {
        let mut files: BTreeMap<String, Asset> = BTreeMap::new();
        for (path, bytes) in EMBEDDED {
            put(&mut files, path, bytes.to_vec());
        }
        put(&mut files, "img/logo.svg", LOGO.to_vec());
        if let Some(theme) = theme_dir {
            let root = theme.join("static");
            if root.is_dir() {
                let mut found = Vec::new();
                walk(&root, &root, &mut found)?;
                for (relative, path) in found {
                    if clean_relative(&relative).is_none() {
                        continue;
                    }
                    if let Some(bytes) = read_regular(&path)? {
                        put(&mut files, &relative, bytes);
                    }
                }
            }
            for name in extra {
                let Some(relative) = clean_relative(name) else {
                    bail!("theme file {name:?} must be a plain relative path");
                };
                if files.contains_key(&relative) {
                    continue;
                }
                let path = theme.join(&relative);
                let Some(bytes) = read_regular(&path)
                    .with_context(|| format!("read theme file {}", path.display()))?
                else {
                    bail!(
                        "theme file {} is not a regular file of a sensible size",
                        path.display()
                    );
                };
                put(&mut files, &relative, bytes);
            }
        }
        for (path, bytes) in generated {
            put(&mut files, path, bytes.clone());
        }
        let mut digest = String::new();
        for (path, asset) in &files {
            digest.push_str(path);
            digest.push('\0');
            digest.push_str(&sha256_hex(&asset.bytes));
            digest.push('\n');
        }
        let fingerprint = sha256_hex(digest.as_bytes())[..12].to_owned();
        Ok(Self { files, fingerprint })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn get(&self, path: &str) -> Option<&Asset> {
        self.files.get(path)
    }

    /// The URL of a static file, or `None` when it does not exist.
    pub fn url(&self, path: &str) -> Option<String> {
        self.files
            .contains_key(path)
            .then(|| format!("/static/{}/{path}", self.fingerprint))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_reject_traversal() {
        assert_eq!(clean_relative("css/a.css").as_deref(), Some("css/a.css"));
        for bad in ["../a", "/a", "a/../b", "", ".", "a\\b"] {
            assert_eq!(clean_relative(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn themes_override_and_the_fingerprint_follows_content() {
        let plain = Assets::load(None, &[], &[]).unwrap();
        assert!(plain.get("css/site.css").is_some());
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("static/css")).unwrap();
        fs::write(dir.path().join("static/css/site.css"), "body{}").unwrap();
        fs::write(dir.path().join("custom.css"), "a{}").unwrap();
        let themed = Assets::load(Some(dir.path()), &["custom.css".into()], &[]).unwrap();
        assert_eq!(&themed.get("css/site.css").unwrap().bytes[..], b"body{}");
        assert_eq!(&themed.get("custom.css").unwrap().bytes[..], b"a{}");
        assert_ne!(plain.fingerprint(), themed.fingerprint());
        assert_eq!(
            plain.fingerprint(),
            Assets::load(None, &[], &[]).unwrap().fingerprint()
        );
        assert!(Assets::load(Some(dir.path()), &["../x".into()], &[]).is_err());
        assert!(
            themed
                .url("js/app.js")
                .unwrap()
                .starts_with(&format!("/static/{}/", themed.fingerprint()))
        );
    }
}
