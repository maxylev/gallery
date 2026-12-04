//! Staff authentication: login sessions, API tokens, CSRF and the loopback auto-admin.
//!
//! * Sessions: a random 256-bit token in a cookie (`__Host-yx_session` over https,
//!   `yx_session` otherwise; `HttpOnly; SameSite=Strict; Path=/`, `Secure` over https).
//!   Only its SHA-256 is stored. A session ends after [`IDLE_SECS`] without use or
//!   [`ABSOLUTE_SECS`] after login; logging in always creates a fresh session.
//! * CSRF: every session has its own token. State-changing requests from a session
//!   must send it as `X-CSRF-Token` (or the `csrf` field of an HTML form) and come
//!   from the same origin (`Origin`, else `Referer`).
//! * Bearer tokens (`Authorization: Bearer yxt_…`) are for agents; they need no CSRF.
//! * Loopback auto-admin: when the server is bound to a loopback address, no enabled
//!   user exists, the TCP peer is loopback, the request carries no proxy headers and
//!   its `Host` is a loopback name, the request is the synthetic local admin.
//!   `X-Forwarded-For` is never believed for this decision.
//!
//! Requests of staff bypass the response cache and are `private, no-store`.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Form,
    body::{Body, to_bytes},
    extract::{ConnectInfo, FromRequestParts, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use super::{
    AppState, CacheBypass, ClientIp, Lang,
    authz::{Principal, Via},
    render::PageSpec,
    security::{host_name, is_loopback_host},
    seo::Meta,
};
use crate::{
    db::users,
    util::{random_hex, sha256_hex},
};

/// A session ends after this long without a request.
pub const IDLE_SECS: i64 = 2 * 3600;
/// A session ends this long after login, however active it is.
pub const ABSOLUTE_SECS: i64 = 24 * 3600;
/// The idle expiry is extended at most this often.
const TOUCH_AFTER_SECS: i64 = 60;

/// Failed logins in a row before a name is delayed, and before an address is.
const USER_FAILURES: u32 = 5;
const IP_FAILURES: u32 = 10;
const BACKOFF_BASE: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
const THROTTLE_CAPACITY: usize = 10_000;

struct Failures {
    count: u32,
    until: Instant,
    last: Instant,
}

/// Failed-login bookkeeping per address and per user name, with exponential backoff.
pub struct Throttle {
    entries: Mutex<HashMap<String, Failures>>,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new()
    }
}

impl Throttle {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn limit(key: &str) -> u32 {
        if key.starts_with("ip:") {
            IP_FAILURES
        } else {
            USER_FAILURES
        }
    }

    /// `Err(wait)` while any of `keys` is delayed.
    pub fn check(&self, keys: &[String]) -> Result<(), Duration> {
        self.check_at(keys, Instant::now())
    }

    fn check_at(&self, keys: &[String], now: Instant) -> Result<(), Duration> {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let wait = keys
            .iter()
            .filter_map(|key| map.get(key))
            .filter(|f| f.until > now)
            .map(|f| f.until - now)
            .max();
        wait.map_or(Ok(()), Err)
    }

    pub fn failure(&self, keys: &[String]) {
        self.failure_at(keys, Instant::now());
    }

    fn failure_at(&self, keys: &[String], now: Instant) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= THROTTLE_CAPACITY {
            map.retain(|_, f| f.until > now || now.duration_since(f.last) < BACKOFF_MAX);
            if map.len() >= THROTTLE_CAPACITY {
                map.clear();
            }
        }
        for key in keys {
            let limit = Self::limit(key);
            let entry = map.entry(key.clone()).or_insert(Failures {
                count: 0,
                until: now,
                last: now,
            });
            // A long quiet time forgives old failures.
            if now.duration_since(entry.last) > BACKOFF_MAX {
                entry.count = 0;
            }
            entry.count = entry.count.saturating_add(1);
            entry.last = now;
            if entry.count >= limit {
                let steps = (entry.count - limit).min(16);
                let delay = BACKOFF_BASE.saturating_mul(1u32 << steps).min(BACKOFF_MAX);
                entry.until = now + delay;
            }
        }
    }

    pub fn success(&self, keys: &[String]) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            map.remove(key);
        }
    }
}

/// How long a new token secret waits to be displayed.
const NEW_TOKEN_TTL: Duration = Duration::from_secs(300);

/// Authentication state shared by all requests.
pub struct AuthState {
    /// The CSRF token of the synthetic local admin; random per process.
    local_csrf: String,
    pub throttle: Throttle,
    /// When each API token's `last_used_at` was last written.
    token_touch: Mutex<HashMap<i64, Instant>>,
    /// Freshly created API token secrets waiting to be shown once, keyed by the
    /// creating session; they expire after five minutes.
    new_tokens: moka::sync::Cache<String, String>,
}

impl Default for AuthState {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthState {
    pub fn new() -> Self {
        Self {
            local_csrf: random_hex().unwrap_or_else(|_| sha256_hex(b"local-admin")),
            throttle: Throttle::new(),
            token_touch: Mutex::new(HashMap::new()),
            new_tokens: moka::sync::Cache::builder()
                .max_capacity(1_024)
                .time_to_live(NEW_TOKEN_TTL)
                .build(),
        }
    }

    /// The slot of a principal's one-time token display: its session's CSRF token
    /// (unique per session), or its user id for a bearer-token caller.
    fn token_slot(principal: &Principal) -> String {
        match &principal.csrf {
            Some(csrf) => format!("s:{csrf}"),
            None => format!("u:{}", principal.user.id),
        }
    }

    /// Keep a new token secret for the session's next dashboard view.
    pub fn stash_new_token(&self, principal: &Principal, secret: String) {
        self.new_tokens.insert(Self::token_slot(principal), secret);
    }

    /// Take the stashed secret: it is shown once, then gone.
    pub fn take_new_token(&self, principal: &Principal) -> Option<String> {
        self.new_tokens.remove(&Self::token_slot(principal))
    }

    fn touch_token_due(&self, id: i64) -> bool {
        let mut map = self.token_touch.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 4_096 {
            map.clear();
        }
        let now = Instant::now();
        match map.get(&id) {
            Some(at) if now.duration_since(*at) < Duration::from_secs(60) => false,
            _ => {
                map.insert(id, now);
                true
            }
        }
    }
}

/// The session cookie's name.
pub fn cookie_name(https: bool) -> &'static str {
    if https {
        "__Host-yx_session"
    } else {
        "yx_session"
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.trim().to_owned())
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn session_cookie(https: bool, token: &str, max_age: i64) -> String {
    let secure = if https { "; Secure" } else { "" };
    format!(
        "{}={token}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure}",
        cookie_name(https)
    )
}

/// Constant-time equality of two strings.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(1));
    }
    diff == 0
}

/// The request's origin matches this site: `Origin`, else `Referer`, names the
/// site's own origin or the host the request was sent to.
fn same_origin(s: &AppState, headers: &HeaderMap) -> bool {
    let claimed = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            let referer = headers.get(header::REFERER)?.to_str().ok()?;
            let url = url::Url::parse(referer).ok()?;
            Some(url.origin().ascii_serialization())
        });
    let Some(claimed) = claimed else { return false };
    if claimed == s.site.origin {
        return true;
    }
    let Ok(origin) = url::Url::parse(&claimed) else {
        return false;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let authority = match (origin.host_str(), origin.port()) {
        (Some(h), Some(port)) => format!("{h}:{port}"),
        (Some(h), None) => h.to_owned(),
        _ => return false,
    };
    matches!(origin.scheme(), "http" | "https") && authority.eq_ignore_ascii_case(host)
}

fn is_unsafe(method: &Method) -> bool {
    !matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    )
}

fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// Whether this request is from the operator's own machine on an installation
/// that has no users: the TCP peer and `Host` are loopback, the server listens
/// only on loopback and no proxy header is present. Never looks at `X-Forwarded-For`
/// values; their mere presence withdraws the privilege.
fn local_request(s: &AppState, peer: Option<IpAddr>, headers: &HeaderMap) -> bool {
    let Some(peer) = peer.map(unmap) else {
        return false;
    };
    if !s.config.server.bind.is_loopback() || !peer.is_loopback() {
        return false;
    }
    if s.trusted.iter().any(|net| net.contains(peer)) {
        return false;
    }
    let proxied = [
        "x-forwarded-for",
        "forwarded",
        "x-real-ip",
        "x-forwarded-host",
    ]
    .iter()
    .any(|name| headers.contains_key(*name));
    if proxied {
        return false;
    }
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|host| is_loopback_host(&host_name(host)))
}

/// Why authentication failed outright.
enum Rejected {
    BadToken,
}

enum Found {
    Anonymous,
    Staff(Principal),
}

async fn resolve(
    s: &AppState,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
) -> Result<Found, Rejected> {
    // A bearer token, if sent, must be valid: it never silently falls back.
    if let Some(auth) = headers.get(header::AUTHORIZATION) {
        let text = auth.to_str().unwrap_or("");
        let secret = text
            .strip_prefix("Bearer ")
            .or_else(|| text.strip_prefix("bearer "))
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let touch_check = s.clone();
        let found = s
            .blocking(move |db| {
                let found = db.read(|c| users::authenticate_token(c, &secret))?;
                if let Some((_, id)) = &found
                    && touch_check.auth.touch_token_due(*id)
                {
                    db.write_quiet(|tx| users::touch_token(tx, *id))?;
                }
                Ok(found)
            })
            .await
            .map_err(|_| Rejected::BadToken)?;
        return match found {
            Some((user, _)) => Ok(Found::Staff(Principal {
                user,
                via: Via::Token,
                csrf: None,
            })),
            None => Err(Rejected::BadToken),
        };
    }
    if let Some(token) = cookie_value(headers, cookie_name(s.site.https)) {
        let touch = token.clone();
        let session = s
            .blocking(move |db| {
                let session = db
                    .read(|c| users::session(c, &token))?
                    .filter(|s| crate::util::now() < s.created_at + ABSOLUTE_SECS);
                if let Some(session) = &session {
                    let now = crate::util::now();
                    let wanted = (now + IDLE_SECS).min(session.created_at + ABSOLUTE_SECS);
                    if wanted - session.expires_at > TOUCH_AFTER_SECS {
                        db.write_quiet(|tx| {
                            users::touch_session(tx, &touch, IDLE_SECS, ABSOLUTE_SECS)
                        })?;
                    }
                }
                Ok(session)
            })
            .await
            .ok()
            .flatten();
        if let Some(session) = session {
            return Ok(Found::Staff(Principal {
                user: session.user,
                via: Via::Session,
                csrf: Some(session.csrf),
            }));
        }
    }
    if local_request(s, peer, headers) {
        let any = s
            .blocking(|db| db.read(users::any_enabled))
            .await
            .unwrap_or(true);
        if !any {
            return Ok(Found::Staff(Principal::local_admin(
                s.auth.local_csrf.clone(),
            )));
        }
    }
    Ok(Found::Anonymous)
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut response =
        (status, axum::Json(json!({"error": message, "code": code}))).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// An error in the shape the request expects: JSON for the API, a plain status
/// (turned into an error page by the gate) otherwise.
fn refuse(path: &str, status: StatusCode, code: &str, message: &str) -> Response {
    if path.starts_with("/api/") {
        json_error(status, code, message)
    } else {
        let mut response = status.into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}

fn is_form(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"))
}

/// The authentication middleware: resolves the principal, enforces origin and
/// CSRF on state-changing requests and keeps staff responses out of shared caches.
pub async fn authenticate(State(s): State<AppState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let found = match resolve(&s, peer, req.headers()).await {
        Ok(found) => found,
        Err(Rejected::BadToken) => {
            return refuse(
                &path,
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "the API token is invalid, expired or revoked",
            );
        }
    };
    let login_post = is_unsafe(req.method()) && path == s.login_path();
    let principal = match found {
        Found::Staff(principal) => Some(principal),
        Found::Anonymous => None,
    };
    if let Some(principal) = &principal {
        req.extensions_mut().insert(principal.clone());
        req.extensions_mut().insert(CacheBypass);
    }
    let needs_checks = is_unsafe(req.method())
        && (login_post
            || principal
                .as_ref()
                .is_some_and(|p| matches!(p.via, Via::Session | Via::Local)));
    if needs_checks {
        if !same_origin(&s, req.headers()) {
            return refuse(
                &path,
                StatusCode::FORBIDDEN,
                "bad_origin",
                "the request does not come from this site",
            );
        }
        // Signing in carries no session token to forge: the origin check above is its CSRF defense.
        // The view beacon (`POST /v`, sent by `sendBeacon`, which cannot set headers) changes
        // no state a token protects, so the origin check alone guards it, for staff too.
        if let Some(principal) = principal
            .as_ref()
            .filter(|p| p.via != Via::Token && !login_post && path != "/v")
        {
            let expected = principal.csrf.clone().unwrap_or_default();
            let sent = req
                .headers()
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let sent = match sent {
                Some(token) => Some(token),
                None if is_form(req.headers()) => {
                    // The token travels in the form body; read it and put the body back.
                    let (parts, body) = req.into_parts();
                    let Ok(bytes) = to_bytes(body, 64 * 1024).await else {
                        return refuse(
                            &path,
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "too_large",
                            "the form is too large",
                        );
                    };
                    let field = url::form_urlencoded::parse(&bytes)
                        .find(|(key, _)| key == "csrf")
                        .map(|(_, value)| value.into_owned());
                    req = Request::from_parts(parts, Body::from(bytes));
                    field
                }
                None => None,
            };
            if !sent.is_some_and(|token| !expected.is_empty() && ct_eq(&token, &expected)) {
                return refuse(
                    &path,
                    StatusCode::FORBIDDEN,
                    "csrf",
                    "the CSRF token is missing or wrong; reload the page",
                );
            }
        }
    }
    let staff = principal.is_some();
    let mut response = next.run(req).await;
    if staff {
        let headers = response.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        headers.append(
            header::VARY,
            HeaderValue::from_static("Cookie, Authorization"),
        );
    }
    response
}

impl AppState {
    /// `{admin_path}/login`.
    pub fn login_path(&self) -> String {
        format!("{}/login", self.config.server.admin_path)
    }
}

/// The staff member of a request, if any (set by [`authenticate`]).
#[derive(Debug, Clone)]
pub struct Staff(pub Option<Principal>);

impl<S: Send + Sync> FromRequestParts<S> for Staff {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(parts.extensions.get::<Principal>().cloned()))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Principal {
    type Rejection = super::write::ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Principal>()
            .cloned()
            .ok_or_else(super::write::ApiError::unauthenticated)
    }
}

#[derive(Deserialize)]
pub struct LoginForm {
    username: String,
    password: String,
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn redirect(to: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(value) = HeaderValue::from_str(to) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    no_store(response)
}

/// The language of staff pages: the `lang` cookie, else the default.
pub fn staff_lang(s: &AppState, headers: &HeaderMap) -> Lang {
    let code = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix("lang="))
        .find_map(|value| s.site.langs.iter().copied().find(|l| *l == value.trim()));
    Lang(code.unwrap_or(s.site.default_lang))
}

impl AppState {
    fn login_page(
        &self,
        lang: Lang,
        status: StatusCode,
        error: Option<&str>,
        retry_after: Option<u64>,
    ) -> Response {
        let title = self.catalogs.t(lang.0, "staff.login.title", &[]);
        let meta = Meta::private(
            self.catalogs.t(
                lang.0,
                "meta.title_with_site",
                &[
                    ("title", title.clone()),
                    ("site", self.config.site.name.clone()),
                ],
            ),
            "",
        );
        let data = json!({
            "title": title,
            "action": self.login_path(),
            "error": error.map(|key| self.catalogs.t(lang.0, key, &[])),
        });
        let mut spec = PageSpec::new("admin/login.html", meta, data);
        spec.status = status;
        let mut response = match self.page(lang, spec) {
            Ok(response) => response,
            Err(_) => status.into_response(),
        };
        if let Some(seconds) = retry_after
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        no_store(response)
    }
}

/// `GET {admin}/login`
pub async fn login_form(State(s): State<AppState>, staff: Staff, headers: HeaderMap) -> Response {
    if staff.0.is_some() {
        return redirect(&format!("{}/", s.config.server.admin_path));
    }
    s.login_page(staff_lang(&s, &headers), StatusCode::OK, None, None)
}

/// `POST {admin}/login`: check the credentials, rotate the session, set the cookie.
pub async fn login(
    State(s): State<AppState>,
    ip: Option<axum::Extension<ClientIp>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let lang = staff_lang(&s, &headers);
    let ip = ip.map_or(IpAddr::from([127, 0, 0, 1]), |e| e.0.0);
    let name: String = form.username.trim().chars().take(64).collect();
    let keys = [format!("ip:{ip}"), format!("user:{}", name.to_lowercase())];
    if let Err(wait) = s.auth.throttle.check(&keys) {
        let seconds = wait.as_secs().max(1);
        return s.login_page(
            lang,
            StatusCode::TOO_MANY_REQUESTS,
            Some("staff.login.throttled"),
            Some(seconds),
        );
    }
    if form.password.len() > 512 {
        s.auth.throttle.failure(&keys);
        return s.login_page(
            lang,
            StatusCode::UNAUTHORIZED,
            Some("staff.login.failed"),
            None,
        );
    }
    let old = cookie_value(&headers, cookie_name(s.site.https));
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let address = ip.to_string();
    let password = form.password;
    let lookup = name.clone();
    let created = s
        .blocking(move |db| {
            // Argon2 runs for unknown names too (see `users::authenticate`).
            let Some(user) = db.read(|c| users::authenticate(c, &lookup, &password))? else {
                return Ok(None);
            };
            db.write_quiet(|tx| {
                if let Some(old) = &old {
                    users::delete_session(tx, old)?;
                }
                users::purge_expired_sessions(tx)?;
                users::create_session(tx, user.id, IDLE_SECS, Some(&address), agent.as_deref())
            })
            .map(Some)
        })
        .await;
    match created {
        Ok(Some(session)) => {
            s.auth.throttle.success(&keys);
            let mut response = redirect(&format!("{}/", s.config.server.admin_path));
            if let Ok(value) =
                HeaderValue::from_str(&session_cookie(s.site.https, &session.token, ABSOLUTE_SECS))
            {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            response
        }
        Ok(None) => {
            s.auth.throttle.failure(&keys);
            s.login_page(
                lang,
                StatusCode::UNAUTHORIZED,
                Some("staff.login.failed"),
                None,
            )
        }
        Err(_) => s.login_page(
            lang,
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("staff.login.error"),
            None,
        ),
    }
}

/// `POST {admin}/logout`: end the session (the CSRF check already passed).
pub async fn logout(State(s): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, cookie_name(s.site.https)) {
        let _ = s
            .blocking(move |db| db.write_quiet(|tx| users::delete_session(tx, &token)))
            .await;
    }
    let mut response = redirect("/");
    let secure = if s.site.https { "; Secure" } else { "" };
    let clear = format!(
        "{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict{secure}",
        cookie_name(s.site.https)
    );
    if let Ok(value) = HeaderValue::from_str(&clear) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(name: &str) -> [String; 2] {
        ["ip:192.0.2.1".to_owned(), format!("user:{name}")]
    }

    #[test]
    fn failures_back_off_exponentially_and_success_clears_them() {
        let throttle = Throttle::new();
        let start = Instant::now();
        let k = keys("ann");
        for _ in 0..USER_FAILURES - 1 {
            throttle.failure_at(&k, start);
            assert!(throttle.check_at(&k, start).is_ok());
        }
        throttle.failure_at(&k, start);
        let wait = throttle.check_at(&k, start).unwrap_err();
        assert_eq!(wait, BACKOFF_BASE);
        // The next failure doubles it.
        throttle.failure_at(&k, start + BACKOFF_BASE);
        let wait = throttle.check_at(&k, start + BACKOFF_BASE).unwrap_err();
        assert_eq!(wait, BACKOFF_BASE * 2);
        assert!(throttle.check_at(&k, start + BACKOFF_BASE * 4).is_ok());
        // Another user from the same address is only held by the address limit.
        assert!(throttle.check_at(&keys("bob"), start).is_ok());
        throttle.success(&k);
        assert!(throttle.check_at(&k, start).is_ok());
    }

    #[test]
    fn the_backoff_is_capped_and_the_table_bounded() {
        let throttle = Throttle::new();
        let start = Instant::now();
        let k = ["user:x".to_owned()];
        for _ in 0..40 {
            throttle.failure_at(&k, start);
        }
        assert_eq!(throttle.check_at(&k, start).unwrap_err(), BACKOFF_MAX);
        for n in 0..THROTTLE_CAPACITY + 50 {
            throttle.failure_at(&[format!("user:{n}")], start);
        }
        let size = throttle.entries.lock().unwrap().len();
        assert!(size <= THROTTLE_CAPACITY, "{size}");
    }

    #[test]
    fn addresses_are_throttled_across_user_names() {
        let throttle = Throttle::new();
        let start = Instant::now();
        for n in 0..IP_FAILURES {
            throttle.failure_at(
                &["ip:198.51.100.1".to_owned(), format!("user:name{n}")],
                start,
            );
        }
        let wait = throttle.check_at(
            &["ip:198.51.100.1".to_owned(), "user:fresh".to_owned()],
            start,
        );
        assert!(wait.is_err());
    }

    #[test]
    fn constant_time_comparison() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(!ct_eq("", "a"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn cookies_are_parsed_strictly() {
        let token = "a".repeat(64);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("lang=ru; yx_session={token}; x=1")).unwrap(),
        );
        assert_eq!(cookie_value(&headers, "yx_session"), Some(token));
        assert_eq!(cookie_value(&headers, "__Host-yx_session"), None);
        headers.insert(header::COOKIE, HeaderValue::from_static("yx_session=short"));
        assert_eq!(cookie_value(&headers, "yx_session"), None);
        assert!(session_cookie(true, "t", 5).contains("Secure"));
        assert!(session_cookie(true, "t", 5).starts_with("__Host-yx_session=t; Path=/"));
        assert!(!session_cookie(false, "t", 5).contains("Secure"));
    }
}
