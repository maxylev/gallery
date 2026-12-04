//! Media, thumbnails, static assets, favicon, manifest and the health check.

use std::{path::Path as FsPath, time::Duration};

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use moka::sync::Cache;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::{AppState, WebError, auth::Staff};
use crate::media::{content_type as media_type, parse_original, parse_thumb};

const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Whether `relative` below `root` is a regular file reached without any symlink.
async fn plain_file(root: &FsPath, relative: &str) -> bool {
    let mut current = root.to_path_buf();
    let parts: Vec<&str> = relative.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let Ok(meta) = tokio::fs::symlink_metadata(&current).await else {
            return false;
        };
        let last = index + 1 == parts.len();
        if meta.file_type().is_symlink() || (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return false;
        }
    }
    true
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim() == "*"
                || v.split(',')
                    .any(|t| t.trim().trim_start_matches("W/") == etag)
        })
}

fn media_headers(response: &mut Response, etag: &str) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-site"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
}

async fn serve_stored(
    state: &AppState,
    relative: String,
    mime: &'static str,
    etag: String,
    request: Request,
) -> Response {
    if !plain_file(state.media.root(), &relative).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    if etag_matches(request.headers(), &etag) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        media_headers(&mut response, &etag);
        return response;
    }
    let file = state.media.resolve(&relative);
    let served = ServeFile::new_with_mime(
        file,
        &mime.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM),
    )
    .oneshot(request)
    .await;
    let mut response = match served {
        Ok(response) => response.map(Body::new),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
        media_headers(&mut response, &etag);
    }
    response
}

/// How long a visibility answer may be reused when the content generation does not change.
const VISIBILITY_TTL: Duration = Duration::from_secs(30);

/// Whether a picture may be served to everyone: it is a kept item of a public gallery.
///
/// Answers are cached per digest together with the content generation they were
/// computed under (and expire after [`VISIBILITY_TTL`]), so serving media stays
/// one in-memory lookup unless the content changed.
#[derive(Clone)]
pub struct Visibility(Cache<String, (u64, bool)>);

impl Visibility {
    pub fn new() -> Self {
        Self(
            Cache::builder()
                .max_capacity(100_000)
                .time_to_live(VISIBILITY_TTL)
                .build(),
        )
    }

    async fn is_public(&self, state: &AppState, sha: &str) -> Result<bool, WebError> {
        let generation = state.cache.generation(&state.db);
        if let Some((seen, public)) = self.0.get(sha)
            && seen == generation
        {
            return Ok(public);
        }
        let digest = sha.to_owned();
        let public = state
            .blocking(move |db| db.read(|c| crate::db::images::is_public(c, &digest)))
            .await?;
        self.0.insert(sha.to_owned(), (generation, public));
        Ok(public)
    }
}

impl Default for Visibility {
    fn default() -> Self {
        Self::new()
    }
}

/// Files of pictures that are in no public gallery are not served, except to staff.
async fn visible(state: &AppState, staff: &Staff, sha: &str) -> bool {
    staff.0.is_some()
        || state
            .visibility
            .is_public(state, sha)
            .await
            .unwrap_or(false)
}

/// `/media/ab/cd/<sha256>.<ext>`
pub async fn media(
    State(s): State<AppState>,
    staff: Staff,
    Path(path): Path<String>,
    request: Request,
) -> Response {
    let Some((sha, extension)) = parse_original(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Ok(relative), Some(mime)) = (
        crate::media::original_path(sha, extension),
        media_type(extension),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !visible(&s, &staff, sha).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_stored(&s, relative, mime, format!("\"{sha}\""), request).await
}

/// `/thumbs/ab/cd/<sha256>-<width>.jpg`
pub async fn thumb(
    State(s): State<AppState>,
    staff: Staff,
    Path(path): Path<String>,
    request: Request,
) -> Response {
    let Some((sha, width)) = parse_thumb(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Only the canonical spelling is served (no `0320`, no aliases).
    let Ok(relative) = crate::media::thumb_path(sha, width) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if relative != format!("thumbs/{path}") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !visible(&s, &staff, sha).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_stored(
        &s,
        relative,
        "image/jpeg",
        format!("\"{sha}-{width}\""),
        request,
    )
    .await
}

/// `/static/<fingerprint>/<path>`
pub async fn static_file(
    State(s): State<AppState>,
    Path((fingerprint, path)): Path<(String, String)>,
) -> Response {
    let Some(asset) = s.assets.get(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if fingerprint != s.assets.fingerprint() {
        // A page cached before a deploy: send the browser to the current file.
        let Some(url) = s.assets.url(&path) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
        if let Ok(value) = HeaderValue::from_str(&url) {
            response.headers_mut().insert(header::LOCATION, value);
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return response;
    }
    let mut response = Response::new(Body::from(asset.bytes.clone()));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-site"),
    );
    if asset.content_type.starts_with("image/svg") {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
        );
    }
    response
}

/// `/favicon.ico`: the configured icon, or the site logo as SVG.
pub async fn favicon(State(s): State<AppState>) -> Response {
    let configured = s.config.site.favicon.as_deref();
    if let Some(value) = configured
        && (value.starts_with("http://") || value.starts_with("https://"))
    {
        let mut response = StatusCode::FOUND.into_response();
        if let Ok(value) = HeaderValue::from_str(value) {
            response.headers_mut().insert(header::LOCATION, value);
        }
        return response;
    }
    let asset = configured
        .and_then(super::assets::clean_relative)
        .and_then(|clean| {
            [clean.clone(), format!("static/{clean}")]
                .into_iter()
                .find_map(|p| s.assets.get(&p))
        })
        .or_else(|| s.assets.get("img/logo.svg"));
    let Some(asset) = asset else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = Response::new(Body::from(asset.bytes.clone()));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    response
}

/// `/manifest.webmanifest`
pub async fn manifest(State(s): State<AppState>) -> Response {
    let site = &s.config.site;
    let icon = s
        .config
        .site
        .logo
        .as_deref()
        .filter(|l| !l.starts_with("http"))
        .and_then(super::assets::clean_relative)
        .and_then(|clean| {
            [clean.clone(), format!("static/{clean}")]
                .into_iter()
                .find(|p| s.assets.get(p).is_some())
        })
        .or_else(|| Some("img/logo.svg".to_owned()))
        .and_then(|path| {
            let type_ = s.assets.get(&path)?.content_type;
            Some(serde_json::json!({"src": s.assets.url(&path)?, "sizes": "any", "type": type_.split(';').next().unwrap_or(type_)}))
        });
    let body = serde_json::json!({
        "name": site.name,
        "short_name": site.name.chars().take(12).collect::<String>(),
        "description": site.description,
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "lang": s.site.default_lang,
        "theme_color": site.accent_color,
        "background_color": "#ffffff",
        "icons": icon.into_iter().collect::<Vec<_>>(),
    });
    let mut response = axum::Json(body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/manifest+json"),
    );
    response
}

/// `/healthz`: the database answers.
pub async fn healthz(State(s): State<AppState>) -> Result<Response, WebError> {
    s.blocking(|db| db.generation().map(|_| ())).await?;
    let mut response = "ok".into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
