//! The gate in front of the router and the response cache.

use std::net::{IpAddr, SocketAddr};

use axum::{
    body::{Body, to_bytes},
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::{
    AppState, ClientIp, Lang, WebError,
    cache::{Entry, RankingDependent, normalize_query},
    i18n::negotiate,
    security::{apply_security_headers, host_name, is_bot, is_loopback_host},
    static_lang,
};
use crate::util::sha256_hex;

/// Paths that are HTML pages: language negotiation applies to them.
fn is_page_path(path: &str) -> bool {
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    matches!(first, "" | "g" | "search" | "galleries" | "images" | "tags")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    None,
    Pages,
    Api,
    Beacon,
}

fn classify(path: &str) -> Class {
    if path.starts_with("/api/") {
        Class::Api
    } else if path == "/v" {
        Class::Beacon
    } else if path.starts_with("/static/")
        || path.starts_with("/media/")
        || path.starts_with("/thumbs/")
        || path == "/healthz"
        || path == "/favicon.ico"
    {
        Class::None
    } else {
        Class::Pages
    }
}

fn cookie_lang(headers: &HeaderMap, enabled: &[&'static str]) -> Option<&'static str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix("lang="))
        .find_map(|value| enabled.iter().copied().find(|l| *l == value.trim()))
}

fn redirect(status: StatusCode, to: &str) -> Response {
    let mut response = status.into_response();
    if let Ok(value) = HeaderValue::from_str(to) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

fn with_query(path: &str, query: Option<&str>) -> String {
    match query {
        Some(q) if !q.is_empty() => format!("{path}?{q}"),
        _ => path.to_owned(),
    }
}

/// The gate: host check, language prefix and negotiation, rate limits, error
/// pages and security headers.
pub async fn gate(State(s): State<AppState>, mut req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::from([127, 0, 0, 1]), |c| c.0.ip());
    let ip = super::security::client_ip(peer, req.headers(), &s.trusted);
    req.extensions_mut().insert(ClientIp(ip));

    let path = req.uri().path().to_owned();
    let is_api = path.starts_with("/api/");
    let mut lang = s.site.default_lang;
    let mut response = route(&s, req, &mut lang, next).await;

    let status = response.status();
    let page_path = response.extensions().get::<PagePath>().is_some_and(|p| p.0);
    if (status.is_client_error() || status.is_server_error())
        && !response.headers().contains_key(header::CONTENT_TYPE)
    {
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let allow = response.headers().get(header::ALLOW).cloned();
        response = if is_api {
            api_error(status)
        } else {
            s.error_page(lang, status, retry)
        };
        if let Some(retry) = retry {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry));
        }
        if let Some(allow) = allow {
            response.headers_mut().insert(header::ALLOW, allow);
        }
    }
    let headers = response.headers_mut();
    apply_security_headers(headers, &s.site.csp, s.site.https);
    // The admin path is secret and not listed in robots.txt: keep every staff
    // response (pages, redirects, errors) out of search indexes by header.
    let admin = &s.config.server.admin_path;
    if path == *admin
        || path
            .strip_prefix(admin.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    {
        headers.insert(
            HeaderName::from_static("x-robots-tag"),
            HeaderValue::from_static("noindex, nofollow"),
        );
    }
    if page_path && s.site.langs.len() > 1 {
        headers.append(
            header::VARY,
            HeaderValue::from_static("Accept-Language, Cookie"),
        );
    }
    response
}

/// Set by [`route`] on responses to unprefixed page URLs.
#[derive(Clone, Copy)]
struct PagePath(bool);

async fn route(s: &AppState, mut req: Request, lang: &mut &'static str, next: Next) -> Response {
    let method = req.method().clone();
    let safe_method = method == Method::GET || method == Method::HEAD;
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);

    // Host validation (skipped for loopback and in development).
    if !s.site.development && path != "/healthz" {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| req.uri().authority().map(|a| a.to_string()));
        if let Some(host) = host {
            let name = host_name(&host);
            if name != s.site.host && !is_loopback_host(&name) {
                return if safe_method {
                    redirect(
                        StatusCode::MOVED_PERMANENTLY,
                        &format!("{}{}", s.site.origin, with_query(&path, query.as_deref())),
                    )
                } else {
                    StatusCode::MISDIRECTED_REQUEST.into_response()
                };
            }
        }
    }

    // Language prefix.
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let mut rest = path.clone();
    let mut prefixed = false;
    if let Some(code) = static_lang(first) {
        let stripped = path[1 + first.len()..].to_owned();
        let stripped = if stripped.is_empty() {
            "/".to_owned()
        } else {
            stripped
        };
        if code == s.site.default_lang && s.site.langs.contains(&code) {
            if safe_method {
                return redirect(
                    StatusCode::MOVED_PERMANENTLY,
                    &with_query(&stripped, query.as_deref()),
                );
            }
        } else if s.site.langs.contains(&code) {
            *lang = code;
            rest = stripped;
            prefixed = true;
        }
    }

    let page = is_page_path(&rest);

    // Automatic language selection for unprefixed pages.
    if !prefixed && page && s.site.langs.len() > 1 {
        let agent = req
            .headers()
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok());
        if method == Method::GET && !is_bot(agent) {
            let preferred = cookie_lang(req.headers(), &s.site.langs).or_else(|| {
                let has_cookie = req
                    .headers()
                    .get_all(header::COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .any(|v| v.split(';').any(|p| p.trim().starts_with("lang=")));
                if has_cookie {
                    return None;
                }
                let accepted = req
                    .headers()
                    .get(header::ACCEPT_LANGUAGE)
                    .and_then(|v| v.to_str().ok())?;
                let enabled: Vec<String> = s.site.langs.iter().map(|l| (*l).to_owned()).collect();
                negotiate(accepted, &enabled).and_then(static_lang)
            });
            if let Some(code) = preferred
                && code != s.site.default_lang
            {
                let target = with_query(&s.site.url(code, &path), query.as_deref());
                let mut response = redirect(StatusCode::FOUND, &target);
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                );
                response.extensions_mut().insert(PagePath(true));
                return response;
            }
        }
    }

    // Rate limits.
    let limiter = match classify(&rest) {
        Class::None => None,
        Class::Pages => Some(&s.pages_limit),
        Class::Api => Some(&s.api_limit),
        Class::Beacon => Some(&s.beacon_limit),
    };
    if let Some(limiter) = limiter {
        let ip = req
            .extensions()
            .get::<ClientIp>()
            .map_or(IpAddr::from([127, 0, 0, 1]), |c| c.0);
        if let Err(wait) = limiter.check(ip) {
            let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(wait.as_secs().max(1)),
            );
            return response;
        }
    }

    if rest != path {
        let target = with_query(&rest, query.as_deref());
        if let Ok(uri) = target.parse::<Uri>() {
            *req.uri_mut() = uri;
        }
    }
    req.extensions_mut().insert(Lang(lang));
    let mut response = next.run(req).await;
    if !prefixed && page {
        response.extensions_mut().insert(PagePath(true));
    }
    response
}

fn api_error(status: StatusCode) -> Response {
    let message = status.canonical_reason().unwrap_or("error");
    let body = serde_json::json!({"error": {"status": status.as_u16(), "message": message}});
    let mut response = (status, axum::Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Whether an `If-None-Match` value matches `etag`.
fn etag_matches(header: Option<&HeaderValue>, etag: &str) -> bool {
    let Some(value) = header.and_then(|v| v.to_str().ok()) else {
        return false;
    };
    value.trim() == "*"
        || value
            .split(',')
            .map(|t| t.trim().trim_start_matches("W/"))
            .any(|t| t == etag)
}

fn respond(entry: &Entry, if_none_match: Option<&HeaderValue>, head: bool) -> Response {
    let mut headers = entry.headers.clone();
    if let Ok(etag) = HeaderValue::from_str(&entry.etag) {
        headers.insert(header::ETAG, etag);
    }
    let not_modified = entry.status == 200 && etag_matches(if_none_match, &entry.etag);
    let (status, body) = if not_modified {
        headers.remove(header::CONTENT_TYPE);
        headers.remove(header::CONTENT_LENGTH);
        (StatusCode::NOT_MODIFIED, Body::empty())
    } else if head {
        (
            StatusCode::from_u16(entry.status).unwrap_or(StatusCode::OK),
            Body::empty(),
        )
    } else {
        (
            StatusCode::from_u16(entry.status).unwrap_or(StatusCode::OK),
            Body::from(entry.body.clone()),
        )
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    if !not_modified && !head {
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(entry.body.len()));
    }
    response
}

/// The response cache for public pages, sitemaps and the JSON API.
pub async fn cached(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return next.run(req).await;
    }
    if req.extensions().get::<super::CacheBypass>().is_some() {
        let mut response = next.run(req).await;
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        return response;
    }
    let lang = req.extensions().get::<Lang>().map_or("en", |l| l.0);
    let key = (
        format!("{method}:{lang}"),
        format!(
            "{}?{}",
            req.uri().path(),
            normalize_query(req.uri().query())
        ),
    );
    if s.cache.due() {
        let state = s.clone();
        let _ = tokio::task::spawn_blocking(move || state.cache.refresh(&state.db)).await;
    }
    let generation = s.cache.current();
    let head = method == Method::HEAD;
    let if_none_match = req.headers().get(header::IF_NONE_MATCH).cloned();
    if let Some(entry) = s.cache.get(&key, generation) {
        return respond(&entry, if_none_match.as_ref(), head);
    }
    let epoch = s.cache.epoch();
    let response = next.run(req).await;
    let status = response.status();
    if !(status == StatusCode::OK || status == StatusCode::NOT_FOUND)
        || response.headers().contains_key(header::SET_COOKIE)
    {
        return response;
    }
    let ranking = response.extensions().get::<RankingDependent>().is_some();
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, 8 * 1024 * 1024).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let max_age = s.config.server.cache.html_max_age_secs;
    parts.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_str(&format!(
            "public, max-age={max_age}, stale-while-revalidate=600"
        ))
        .unwrap_or_else(|_| HeaderValue::from_static("public, max-age=60")),
    );
    parts.headers.remove(header::CONTENT_LENGTH);
    let entry = Entry {
        status: status.as_u16(),
        headers: parts.headers,
        etag: format!("\"{}\"", &sha256_hex(&bytes)[..20]),
        body: bytes,
        generation,
        epoch: ranking.then_some(epoch),
    };
    let response = respond(&entry, if_none_match.as_ref(), head);
    s.cache.insert(key, entry);
    response
}

#[derive(Deserialize)]
pub struct SwitchQuery {
    next: Option<String>,
}

/// A same-site relative path from the `next` parameter, without a language prefix.
pub fn safe_next(next: Option<&str>) -> String {
    let Some(next) = next else {
        return "/".to_owned();
    };
    let ok = next.len() <= 2_000
        && next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !next.chars().any(|c| c.is_control() || c.is_whitespace());
    if !ok {
        return "/".to_owned();
    }
    let first = next[1..].split(['/', '?']).next().unwrap_or("");
    if static_lang(first).is_some() {
        let stripped = &next[1 + first.len()..];
        return if stripped.is_empty() || stripped.starts_with('?') {
            format!("/{stripped}")
        } else {
            stripped.to_owned()
        };
    }
    next.to_owned()
}

/// `/lang/{code}?next=`: remember the language and go to the same page in it.
pub async fn switch_language(
    State(s): State<AppState>,
    Path(code): Path<String>,
    Query(query): Query<SwitchQuery>,
) -> Result<Response, WebError> {
    let Some(code) = s.site.langs.iter().copied().find(|l| *l == code) else {
        return Err(WebError::NotFound);
    };
    let next = safe_next(query.next.as_deref());
    let target = s.site.url(code, &next);
    let secure = if s.site.https { "; Secure" } else { "" };
    let cookie = format!("lang={code}; Path=/; Max-Age=31536000; SameSite=Lax{secure}");
    let mut response = redirect(StatusCode::SEE_OTHER, &target);
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        headers.insert(header::SET_COOKIE, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_must_be_a_same_site_path() {
        assert_eq!(safe_next(None), "/");
        assert_eq!(safe_next(Some("/g/fox?page=2")), "/g/fox?page=2");
        for bad in [
            "//evil.com",
            "https://evil.com",
            "/\\evil.com",
            "evil",
            "/a b",
            "/a\nb",
            "",
        ] {
            assert_eq!(safe_next(Some(bad)), "/", "{bad:?}");
        }
        assert_eq!(safe_next(Some("/es/g/fox")), "/g/fox");
        assert_eq!(safe_next(Some("/es")), "/");
        assert_eq!(safe_next(Some("/ru?q=1")), "/?q=1");
    }

    #[test]
    fn etags_match_lists_and_weak_tags() {
        let h = |v: &str| HeaderValue::from_str(v).unwrap();
        assert!(etag_matches(Some(&h("\"a\"")), "\"a\""));
        assert!(etag_matches(Some(&h("W/\"a\", \"b\"")), "\"a\""));
        assert!(etag_matches(Some(&h("*")), "\"a\""));
        assert!(!etag_matches(Some(&h("\"b\"")), "\"a\""));
        assert!(!etag_matches(None, "\"a\""));
    }
}
