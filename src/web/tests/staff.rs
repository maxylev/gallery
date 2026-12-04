//! Staff: sessions, CSRF, tokens, the loopback administrator, authorization on every write
//! endpoint, the write API, slug redirects, cache isolation and the job runner (with a fake pipeline).

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde_json::json;

use super::*;
use crate::{
    Challenge,
    db::{
        jobs::{self, JobKind, JobState, NewJob},
        users::{self, Action as UAction, GalleryScope, NewUser, Policy, Role, User},
    },
    web::{
        auth::cookie_name,
        jobs::{Executor, JobCtx, RunOutcome, upload_dir},
    },
};

const PASSWORD: &str = "correct horse battery";

fn hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| users::hash_password(PASSWORD).unwrap())
}

fn policy(actions: &[UAction], galleries: GalleryScope) -> Policy {
    Policy {
        actions: actions.iter().copied().collect(),
        galleries,
        ..Policy::default()
    }
}

fn add_user(fx: &Fixture, name: &str, role: Role, policy: Policy) -> User {
    fx.state
        .db
        .write_quiet(|tx| {
            users::create(
                tx,
                &NewUser {
                    name: name.into(),
                    password_hash: hash().to_owned(),
                    role,
                    policy,
                },
            )
        })
        .unwrap()
}

fn admin(fx: &Fixture) -> User {
    add_user(fx, "ann", Role::Admin, Policy::default())
}

fn token_for(fx: &Fixture, user: &User) -> String {
    fx.state
        .db
        .write_quiet(|tx| users::create_token(tx, user.id, "agent", None))
        .unwrap()
        .1
}

/// A cookie session of a user.
struct Login {
    cookie: String,
    csrf: String,
}

fn login_for(fx: &Fixture, user: &User) -> Login {
    let session = fx
        .state
        .db
        .write_quiet(|tx| users::create_session(tx, user.id, 7200, None, None))
        .unwrap();
    Login {
        cookie: format!("{}={}", cookie_name(true), session.token),
        csrf: session.csrf,
    }
}

async fn send_raw(
    app: &Router,
    peer: &str,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    let mut has_host = false;
    for (name, value) in headers {
        has_host |= name.eq_ignore_ascii_case("host");
        builder = builder.header(*name, *value);
    }
    if !has_host {
        builder = builder.header(header::HOST, "pics.example.test");
    }
    builder = builder.header(header::USER_AGENT, BROWSER);
    let mut request = builder.body(Body::from(body)).unwrap();
    request.extensions_mut().insert(ConnectInfo::<SocketAddr>(
        if peer.contains(':') {
            format!("[{peer}]:4000")
        } else {
            format!("{peer}:4000")
        }
        .parse()
        .unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: to_bytes(body, 64 * 1024 * 1024).await.unwrap().to_vec(),
    }
}

/// A JSON request as a logged-in browser sends it.
async fn call(fx: &Fixture, login: &Login, method: Method, path: &str, body: &str) -> Reply {
    send(
        &fx.app,
        method,
        path,
        &[
            ("cookie", &login.cookie),
            ("x-csrf-token", &login.csrf),
            ("origin", SITE),
            ("content-type", "application/json"),
        ],
        body,
    )
    .await
}

/// A JSON request with an API token.
async fn api(fx: &Fixture, secret: &str, method: Method, path: &str, body: &str) -> Reply {
    send(
        &fx.app,
        method,
        path,
        &[
            ("authorization", &format!("Bearer {secret}")),
            ("content-type", "application/json"),
        ],
        body,
    )
    .await
}

fn multipart(parts: &[(&str, Option<&str>, &[u8])]) -> (String, Vec<u8>) {
    let boundary = "----yxtestboundary";
    let mut body = Vec::new();
    for (name, file, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match file {
            Some(file) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{file}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            ),
        }
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn set_cookies(reply: &Reply) -> Vec<String> {
    reply
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect()
}

fn cookie_from(reply: &Reply) -> String {
    let cookie = set_cookies(reply)
        .into_iter()
        .find(|c| c.starts_with(cookie_name(true)) && !c.contains("Max-Age=0"))
        .expect("a session cookie");
    cookie.split(';').next().unwrap().to_owned()
}

fn form(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

fn staff_data(html: &str) -> Value {
    let rest = html
        .split("<script type=\"application/json\" id=\"staff-data\">")
        .nth(1)
        .expect("staff data");
    serde_json::from_str(rest.split("</script>").next().unwrap()).unwrap()
}

fn job_row(fx: &Fixture, id: i64) -> jobs::Job {
    fx.state.db.read(|c| jobs::get(c, id)).unwrap().unwrap()
}

// ----- sign-in ---------------------------------------------------------------------------------

#[tokio::test]
async fn sign_in_sets_a_strict_cookie_and_logout_ends_the_session() {
    let fx = fixture();
    admin(&fx);
    let page = get(&fx.app, "/admin/login").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("name=\"password\""));
    assert!(page.text().contains("noindex"));
    assert_eq!(page.header("cache-control"), "private, no-store");
    assert_no_inline_code(&page.text());
    // The login page is never linked from public pages.
    let home = get(&fx.app, "/").await.text();
    assert!(
        !home.contains("/admin"),
        "the staff area must not be linked"
    );

    let wrong = send(
        &fx.app,
        Method::POST,
        "/admin/login",
        &[
            ("origin", SITE),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        &form(&[("username", "ann"), ("password", "nope nope nope")]),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert!(set_cookies(&wrong).is_empty());
    let unknown = send(
        &fx.app,
        Method::POST,
        "/admin/login",
        &[
            ("origin", SITE),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        &form(&[("username", "nobody"), ("password", PASSWORD)]),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);

    let login_headers = [
        ("origin", SITE),
        ("content-type", "application/x-www-form-urlencoded"),
    ];
    let body = form(&[("username", "ann"), ("password", PASSWORD)]);
    let ok = send(&fx.app, Method::POST, "/admin/login", &login_headers, &body).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    assert_eq!(ok.header("location"), "/admin/");
    let raw = set_cookies(&ok).remove(0);
    for part in [
        "__Host-yx_session=",
        "Path=/",
        "HttpOnly",
        "SameSite=Strict",
        "Secure",
    ] {
        assert!(raw.contains(part), "{part} in {raw}");
    }
    assert!(!raw.contains("Domain"), "{raw}");
    let cookie = cookie_from(&ok);
    // Only a hash of the token is stored.
    let token = cookie.split('=').nth(1).unwrap().to_owned();
    let stored: i64 = fx
        .state
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM sessions WHERE hex(token_hash) = upper(?1)",
                [&token],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(stored, 0, "the raw token must not be stored");

    // Logging in again with the old cookie replaces it (rotation).
    let mut headers = login_headers.to_vec();
    headers.push(("cookie", &cookie));
    let again = send(&fx.app, Method::POST, "/admin/login", &headers, &body).await;
    let rotated = cookie_from(&again);
    assert_ne!(rotated, cookie);
    let dash = get_with(&fx.app, "/admin/", &[("cookie", &cookie)]).await;
    assert_eq!(
        dash.status,
        StatusCode::SEE_OTHER,
        "the old session is gone"
    );
    let dash = get_with(&fx.app, "/admin/", &[("cookie", &rotated)]).await;
    assert_eq!(dash.status, StatusCode::OK);
    let csrf = staff_data(&dash.text())["csrf"]
        .as_str()
        .unwrap()
        .to_owned();

    // Logout is a POST that needs the CSRF token.
    let denied = send(
        &fx.app,
        Method::POST,
        "/admin/logout",
        &[("cookie", &rotated), ("origin", SITE)],
        "",
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(
        get(&fx.app, "/admin/logout").await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    let out = send(
        &fx.app,
        Method::POST,
        "/admin/logout",
        &[
            ("cookie", &rotated),
            ("origin", SITE),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        &form(&[("csrf", &csrf)]),
    )
    .await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert!(set_cookies(&out)[0].contains("Max-Age=0"));
    let after = get_with(&fx.app, "/admin/", &[("cookie", &rotated)]).await;
    assert_eq!(after.status, StatusCode::SEE_OTHER);
    assert_eq!(after.header("location"), "/admin/login");
}

#[tokio::test]
async fn http_sites_use_a_plain_cookie_name_without_secure() {
    let fx = fixture_with(
        |c| c.site.base_url = "http://pics.example.test".into(),
        Options::default(),
    );
    admin(&fx);
    let ok = send(
        &fx.app,
        Method::POST,
        "/admin/login",
        &[
            ("origin", "http://pics.example.test"),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        &form(&[("username", "ann"), ("password", PASSWORD)]),
    )
    .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let raw = set_cookies(&ok).remove(0);
    assert!(raw.starts_with("yx_session="), "{raw}");
    assert!(raw.contains("HttpOnly") && raw.contains("SameSite=Strict") && !raw.contains("Secure"));
}

#[tokio::test]
async fn failed_logins_back_off_per_name_and_address() {
    let fx = fixture();
    admin(&fx);
    let attempt = |user: &'static str, pass: &'static str| {
        let app = fx.app.clone();
        async move {
            send(
                &app,
                Method::POST,
                "/admin/login",
                &[
                    ("origin", SITE),
                    ("content-type", "application/x-www-form-urlencoded"),
                ],
                &form(&[("username", user), ("password", pass)]),
            )
            .await
        }
    };
    for _ in 0..5 {
        assert_eq!(
            attempt("ann", "wrong wrong").await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    // Even the right password waits now.
    let blocked = attempt("ann", PASSWORD).await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked.header("retry-after").parse::<u64>().unwrap() >= 1);
}

#[tokio::test]
async fn sessions_expire_when_idle_or_too_old() {
    let fx = fixture();
    let user = admin(&fx);
    let login = login_for(&fx, &user);
    let at = |path: &'static str| {
        let app = fx.app.clone();
        let cookie = login.cookie.clone();
        async move { send(&app, Method::GET, path, &[("cookie", &cookie)], "").await }
    };
    assert_eq!(at("/api/v1/whoami").await.status, StatusCode::OK);
    // Idle expiry.
    fx.state
        .db
        .write_quiet(|tx| {
            tx.execute(
                "UPDATE sessions SET expires_at = ?1",
                [crate::util::now() - 1],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(at("/api/v1/whoami").await.status, StatusCode::UNAUTHORIZED);
    // Active use extends the idle limit but not past the absolute one.
    let fresh = login_for(&fx, &user);
    fx.state
        .db
        .write_quiet(|tx| {
            tx.execute(
                "UPDATE sessions SET created_at = ?1, expires_at = ?2 WHERE csrf = ?3",
                rusqlite::params![
                    crate::util::now() - 25 * 3600,
                    crate::util::now() + 600,
                    fresh.csrf
                ],
            )?;
            Ok(())
        })
        .unwrap();
    let old = send(
        &fx.app,
        Method::GET,
        "/api/v1/whoami",
        &[("cookie", &fresh.cookie)],
        "",
    )
    .await;
    // Past the absolute limit the session is over however recently it was used.
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    if old.status == StatusCode::OK {
        let expires: i64 = fx
            .state
            .db
            .read(|c| {
                Ok(c.query_row(
                    "SELECT expires_at FROM sessions WHERE csrf = ?1",
                    [&fresh.csrf],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let created: i64 = fx
            .state
            .db
            .read(|c| {
                Ok(c.query_row(
                    "SELECT created_at FROM sessions WHERE csrf = ?1",
                    [&fresh.csrf],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(expires <= created + 24 * 3600);
    }
}

// ----- CSRF and origin ---------------------------------------------------------------------------

#[tokio::test]
async fn session_writes_need_the_csrf_token_and_the_same_origin() {
    let fx = fixture();
    let user = admin(&fx);
    let login = login_for(&fx, &user);
    let url = "/api/v1/galleries/red-fox";
    let body = r#"{"description":"Edited"}"#;
    let with = |extra: Vec<(&'static str, String)>| {
        let app = fx.app.clone();
        let cookie = login.cookie.clone();
        async move {
            let mut headers: Vec<(&str, String)> = vec![
                ("cookie", cookie),
                ("content-type", "application/json".into()),
            ];
            headers.extend(extra);
            let refs: Vec<(&str, &str)> = headers.iter().map(|(a, b)| (*a, b.as_str())).collect();
            send(&app, Method::PATCH, url, &refs, body).await
        }
    };
    let none = with(vec![("origin", SITE.into())]).await;
    assert_eq!(none.status, StatusCode::FORBIDDEN);
    assert_eq!(none.json()["code"], "csrf");
    let wrong = with(vec![
        ("origin", SITE.into()),
        ("x-csrf-token", "0".repeat(64)),
    ])
    .await;
    assert_eq!(wrong.json()["code"], "csrf");
    let evil = with(vec![
        ("origin", "https://evil.test".into()),
        ("x-csrf-token", login.csrf.clone()),
    ])
    .await;
    assert_eq!(evil.status, StatusCode::FORBIDDEN);
    assert_eq!(evil.json()["code"], "bad_origin");
    let nothing = with(vec![("x-csrf-token", login.csrf.clone())]).await;
    assert_eq!(
        nothing.json()["code"],
        "bad_origin",
        "neither Origin nor Referer"
    );
    let referer = with(vec![
        ("referer", format!("{SITE}/g/red-fox")),
        ("x-csrf-token", login.csrf.clone()),
    ])
    .await;
    assert_eq!(referer.status, StatusCode::OK, "{}", referer.text());
    let right = with(vec![
        ("origin", SITE.into()),
        ("x-csrf-token", login.csrf.clone()),
    ])
    .await;
    assert_eq!(right.status, StatusCode::OK);
    assert_eq!(
        call(&fx, &login, Method::PATCH, url, body).await.status,
        StatusCode::OK
    );
    // Reads need neither.
    let read = send(
        &fx.app,
        Method::GET,
        "/api/v1/whoami",
        &[("cookie", &login.cookie)],
        "",
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.json()["csrf"], login.csrf.as_str());
}

#[tokio::test]
async fn the_view_beacon_needs_the_origin_but_no_csrf_token() {
    let fx = fixture();
    let user = admin(&fx);
    let login = login_for(&fx, &user);
    // sendBeacon cannot set headers, so a signed-in browser's view is sent without a token.
    let beacon = |origin: &str| {
        let app = fx.app.clone();
        let cookie = login.cookie.clone();
        let origin = origin.to_owned();
        async move {
            send(
                &app,
                Method::POST,
                "/v",
                &[("cookie", &cookie), ("origin", &origin)],
                "g:1",
            )
            .await
        }
    };
    assert_eq!(beacon(SITE).await.status, StatusCode::NO_CONTENT);
    let foreign = beacon("https://evil.test").await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    // Other writes still need the token.
    let write = send(
        &fx.app,
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        &[
            ("cookie", &login.cookie),
            ("origin", SITE),
            ("content-type", "application/json"),
        ],
        r#"{"description":"x"}"#,
    )
    .await;
    assert_eq!(write.json()["code"], "csrf");
}

#[tokio::test]
async fn bearer_tokens_skip_csrf_and_touch_last_used_once_a_minute() {
    let fx = fixture();
    let user = admin(&fx);
    let secret = token_for(&fx, &user);
    let edit = api(
        &fx,
        &secret,
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        r#"{"title":"Fox Gallery"}"#,
    )
    .await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.text());
    assert_eq!(edit.header("cache-control"), "private, no-store");
    let used = |fx: &Fixture| -> Option<i64> {
        fx.state
            .db
            .read(|c| Ok(c.query_row("SELECT last_used_at FROM api_tokens", [], |r| r.get(0))?))
            .unwrap()
    };
    assert!(used(&fx).is_some());
    fx.state
        .db
        .write_quiet(|tx| {
            tx.execute("UPDATE api_tokens SET last_used_at = 1000", [])?;
            Ok(())
        })
        .unwrap();
    api(&fx, &secret, Method::GET, "/api/v1/whoami", "").await;
    assert_eq!(used(&fx), Some(1000), "not rewritten within a minute");
    let who = api(&fx, &secret, Method::GET, "/api/v1/whoami", "")
        .await
        .json();
    assert_eq!(who["via"], "token");
    assert_eq!(who["user"]["name"], "ann");
    // A bad token is refused even where anonymous access would do.
    let bad = api(&fx, "yxt_nope", Method::GET, "/api/v1/galleries", "").await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    assert_eq!(bad.json()["code"], "invalid_token");
    // Revoked tokens stop working at once.
    fx.state
        .db
        .write_quiet(|tx| {
            let id = users::list_tokens(tx, None)?[0].id;
            users::revoke_token(tx, id)
        })
        .unwrap();
    assert_eq!(
        api(&fx, &secret, Method::GET, "/api/v1/whoami", "")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

// ----- the loopback administrator ------------------------------------------------------------------

async fn local(
    fx: &Fixture,
    peer: &str,
    method: Method,
    path: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> Reply {
    let mut headers = vec![
        ("host", "localhost:8787"),
        ("content-type", "application/json"),
    ];
    headers.extend_from_slice(extra);
    send_raw(
        &fx.app,
        peer,
        method,
        path,
        &headers,
        body.as_bytes().to_vec(),
    )
    .await
}

#[tokio::test]
async fn loopback_without_users_is_the_local_admin_but_still_needs_csrf() {
    let fx = fixture();
    let who = local(&fx, "127.0.0.1", Method::GET, "/api/v1/whoami", &[], "").await;
    assert_eq!(who.status, StatusCode::OK, "{}", who.text());
    let who = who.json();
    assert_eq!(who["via"], "local");
    assert_eq!(who["user"]["role"], "admin");
    let csrf = who["csrf"].as_str().unwrap().to_owned();
    let edit = r#"{"description":"Local edit"}"#;
    let no_csrf = local(
        &fx,
        "127.0.0.1",
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        &[("origin", "http://localhost:8787")],
        edit,
    )
    .await;
    assert_eq!(no_csrf.json()["code"], "csrf");
    let cross = local(
        &fx,
        "127.0.0.1",
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        &[("origin", "http://evil.test"), ("x-csrf-token", &csrf)],
        edit,
    )
    .await;
    assert_eq!(cross.json()["code"], "bad_origin");
    let ok = local(
        &fx,
        "127.0.0.1",
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        &[("origin", "http://localhost:8787"), ("x-csrf-token", &csrf)],
        edit,
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text());
    // The staff UI shows for the local admin, without a logout button.
    let page = local(&fx, "127.0.0.1", Method::GET, "/g/red-fox", &[], "").await;
    assert!(page.text().contains("staff-bar"));
    assert!(!page.text().contains("/admin/logout"));
    assert_eq!(page.header("cache-control"), "private, no-store");
    // IPv4-mapped loopback is loopback too.
    let mapped = local(
        &fx,
        "::ffff:127.0.0.1",
        Method::GET,
        "/api/v1/whoami",
        &[],
        "",
    )
    .await;
    assert_eq!(mapped.status, StatusCode::OK);
}

#[tokio::test]
async fn the_local_admin_is_never_granted_to_others() {
    let fx = fixture();
    // A remote peer that claims to be local through headers.
    let remote = local(&fx, "203.0.113.5", Method::GET, "/api/v1/whoami", &[], "").await;
    assert_eq!(remote.status, StatusCode::UNAUTHORIZED);
    let spoof = local(
        &fx,
        "203.0.113.5",
        Method::GET,
        "/api/v1/whoami",
        &[("x-forwarded-for", "127.0.0.1")],
        "",
    )
    .await;
    assert_eq!(spoof.status, StatusCode::UNAUTHORIZED);
    // A loopback peer behind a proxy (it sends forwarding headers) is not the operator.
    for name in ["x-forwarded-for", "forwarded", "x-real-ip"] {
        let proxied = local(
            &fx,
            "127.0.0.1",
            Method::GET,
            "/api/v1/whoami",
            &[(name, "198.51.100.9")],
            "",
        )
        .await;
        assert_eq!(proxied.status, StatusCode::UNAUTHORIZED, "{name}");
    }
    // A public Host name through a loopback peer is not local use either.
    let public = send_raw(
        &fx.app,
        "127.0.0.1",
        Method::GET,
        "/api/v1/whoami",
        &[("host", "pics.example.test")],
        Vec::new(),
    )
    .await;
    assert_eq!(public.status, StatusCode::UNAUTHORIZED);
    // Once a user exists, nobody is automatically admin.
    admin(&fx);
    let after = local(&fx, "127.0.0.1", Method::GET, "/api/v1/whoami", &[], "").await;
    assert_eq!(after.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_server_listening_beyond_loopback_has_no_local_admin() {
    let fx = fixture_with(
        |c| c.server.bind = "0.0.0.0".parse().unwrap(),
        Options::default(),
    );
    let who = local(&fx, "127.0.0.1", Method::GET, "/api/v1/whoami", &[], "").await;
    assert_eq!(who.status, StatusCode::UNAUTHORIZED);
    let spoofed_proxy = fixture_with(
        |c| c.server.trusted_proxies = vec!["127.0.0.1/32".into()],
        Options::default(),
    );
    let who = local(
        &spoofed_proxy,
        "127.0.0.1",
        Method::GET,
        "/api/v1/whoami",
        &[],
        "",
    )
    .await;
    assert_eq!(
        who.status,
        StatusCode::UNAUTHORIZED,
        "a trusted proxy peer is a proxy, not the operator"
    );
}

// ----- authorization on the endpoints ----------------------------------------------------------------

struct Endpoint {
    name: &'static str,
    /// The actions that must all be allowed.
    needs: &'static [UAction],
    /// Whether the target gallery matters (false: creating things).
    scoped: bool,
    build: fn(&str, &str) -> (Method, String, String),
}

fn endpoints() -> Vec<Endpoint> {
    vec![
        Endpoint {
            name: "edit gallery",
            needs: &[UAction::Edit],
            scoped: true,
            build: |s, _| {
                (
                    Method::PATCH,
                    format!("/api/v1/galleries/{s}"),
                    r#"{"description":"x"}"#.into(),
                )
            },
        },
        Endpoint {
            name: "delete gallery",
            needs: &[UAction::Delete],
            scoped: true,
            build: |s, _| {
                (
                    Method::DELETE,
                    format!("/api/v1/galleries/{s}"),
                    String::new(),
                )
            },
        },
        Endpoint {
            name: "export",
            needs: &[UAction::Export],
            scoped: true,
            build: |s, _| {
                (
                    Method::GET,
                    format!("/api/v1/galleries/{s}/export"),
                    String::new(),
                )
            },
        },
        Endpoint {
            name: "collect more",
            needs: &[UAction::Collect],
            scoped: true,
            build: |s, _| {
                (
                    Method::POST,
                    format!("/api/v1/galleries/{s}/collect"),
                    r#"{"input":"more foxes"}"#.into(),
                )
            },
        },
        Endpoint {
            name: "edit item",
            needs: &[UAction::Edit],
            scoped: true,
            build: |s, k| {
                (
                    Method::PATCH,
                    format!("/api/v1/galleries/{s}/items/{k}"),
                    r#"{"title":"T"}"#.into(),
                )
            },
        },
        Endpoint {
            name: "review item",
            needs: &[UAction::Move],
            scoped: true,
            build: |s, k| {
                (
                    Method::PATCH,
                    format!("/api/v1/galleries/{s}/items/{k}"),
                    r#"{"status":"review"}"#.into(),
                )
            },
        },
        Endpoint {
            name: "delete item",
            needs: &[UAction::Delete],
            scoped: true,
            build: |s, k| {
                (
                    Method::DELETE,
                    format!("/api/v1/galleries/{s}/items/{k}"),
                    String::new(),
                )
            },
        },
        Endpoint {
            name: "bulk keep",
            needs: &[UAction::Move],
            scoped: true,
            build: |s, k| {
                (
                    Method::POST,
                    format!("/api/v1/galleries/{s}/items/bulk"),
                    format!(r#"{{"keys":["{k}"],"action":"keep"}}"#),
                )
            },
        },
        Endpoint {
            name: "bulk delete",
            needs: &[UAction::Delete],
            scoped: true,
            build: |s, k| {
                (
                    Method::POST,
                    format!("/api/v1/galleries/{s}/items/bulk"),
                    format!(r#"{{"keys":["{k}"],"action":"delete"}}"#),
                )
            },
        },
        Endpoint {
            name: "similar",
            needs: &[UAction::Collect],
            scoped: true,
            build: |s, k| {
                (
                    Method::POST,
                    format!("/api/v1/galleries/{s}/items/{k}/similar"),
                    "{}".into(),
                )
            },
        },
        Endpoint {
            name: "create gallery",
            needs: &[UAction::Create, UAction::Collect],
            scoped: false,
            build: |_, _| {
                (
                    Method::POST,
                    "/api/v1/galleries".into(),
                    r#"{"input":"red pandas"}"#.into(),
                )
            },
        },
        Endpoint {
            name: "list jobs",
            needs: &[UAction::Jobs],
            scoped: false,
            build: |_, _| (Method::GET, "/api/v1/jobs".into(), String::new()),
        },
        Endpoint {
            name: "admin status",
            needs: &[],
            scoped: false,
            build: |_, _| (Method::GET, "/api/v1/admin/status".into(), String::new()),
        },
    ]
}

fn spare_gallery(fx: &Fixture, n: usize, owner: Option<i64>) -> (String, String) {
    let gallery = fx
        .state
        .db
        .write(|tx| {
            galleries::create(
                tx,
                &NewGallery {
                    owner_id: owner,
                    ..NewGallery::new(format!("Spare {n}"))
                },
            )
        })
        .unwrap();
    let view = add_picture(
        &fx.state.db,
        &fx.media,
        &gallery,
        100 + (n % 100) as u8,
        (100, 80),
        ItemStatus::Keep,
    );
    (gallery.slug, view.item.key)
}

#[tokio::test]
async fn every_write_endpoint_checks_action_scope_and_role() {
    let fx = fixture();
    let owner = add_user(&fx, "owner", Role::Moderator, Policy::default());
    let mut n = 0;
    for endpoint in endpoints() {
        let admin_only = endpoint.name == "admin status";
        // (label, policy, disabled, owns the gallery, expected: allowed?)
        let mut cases: Vec<(&str, Policy, bool, bool)> = Vec::new();
        cases.push(("no actions", policy(&[], GalleryScope::All), false, false));
        let other_action = if endpoint.needs.contains(&UAction::Export) {
            UAction::Jobs
        } else {
            UAction::Export
        };
        cases.push((
            "another action",
            policy(&[other_action], GalleryScope::All),
            false,
            false,
        ));
        let only_needed = policy(endpoint.needs, GalleryScope::All);
        let allowed = !admin_only;
        cases.push(("all galleries", only_needed.clone(), false, false));
        if endpoint.scoped {
            cases.push((
                "own, not the owner",
                policy(endpoint.needs, GalleryScope::Own),
                false,
                false,
            ));
            cases.push((
                "own, the owner",
                policy(endpoint.needs, GalleryScope::Own),
                false,
                true,
            ));
            cases.push((
                "another list",
                policy(endpoint.needs, GalleryScope::Only(vec!["elsewhere".into()])),
                false,
                false,
            ));
            cases.push((
                "listed",
                policy(endpoint.needs, GalleryScope::Only(vec!["LISTED".into()])),
                false,
                false,
            ));
        }
        for (label, policy, _, owned) in cases {
            n += 1;
            let user = add_user(&fx, &format!("m{n}"), Role::Moderator, policy.clone());
            let (slug, key) = spare_gallery(&fx, n, owned.then_some(user.id));
            if label == "listed" {
                fx.state
                    .db
                    .write_quiet(|tx| {
                        let mut p = policy.clone();
                        p.galleries = GalleryScope::Only(vec![slug.clone()]);
                        users::update(
                            tx,
                            user.id,
                            &users::UserPatch {
                                policy: Some(p),
                                ..Default::default()
                            },
                        )
                    })
                    .unwrap();
            }
            let expect_allowed = allowed
                && match label {
                    "no actions" | "another action" => endpoint.needs.is_empty() && false,
                    "all galleries" | "own, the owner" | "listed" => true,
                    _ => false,
                };
            let secret = token_for(&fx, &user);
            let (method, path, body) = (endpoint.build)(&slug, &key);
            let reply = api(&fx, &secret, method, &path, &body).await;
            if expect_allowed {
                assert!(
                    reply.status.is_success(),
                    "{} / {label}: expected success, got {} {}",
                    endpoint.name,
                    reply.status,
                    reply.text()
                );
            } else {
                assert_eq!(
                    reply.status,
                    StatusCode::FORBIDDEN,
                    "{} / {label}: {}",
                    endpoint.name,
                    reply.text()
                );
                assert!(reply.json()["code"].is_string());
            }
        }
        // A disabled user is refused at once, with a valid token.
        n += 1;
        let user = add_user(
            &fx,
            &format!("m{n}"),
            Role::Moderator,
            policy(endpoint.needs, GalleryScope::All),
        );
        let (slug, key) = spare_gallery(&fx, n, None);
        let secret = token_for(&fx, &user);
        fx.state
            .db
            .write_quiet(|tx| {
                users::update(
                    tx,
                    user.id,
                    &users::UserPatch {
                        disabled: Some(true),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let (method, path, body) = (endpoint.build)(&slug, &key);
        let reply = api(&fx, &secret, method, &path, &body).await;
        assert!(
            reply.status == StatusCode::UNAUTHORIZED || reply.status == StatusCode::FORBIDDEN,
            "{}: disabled user got {}",
            endpoint.name,
            reply.status
        );
    }
    drop(owner);
    // Admins pass the admin-only endpoint; the same request without staff is a 401.
    let boss = admin(&fx);
    let secret = token_for(&fx, &boss);
    let status = api(&fx, &secret, Method::GET, "/api/v1/admin/status", "").await;
    assert_eq!(status.status, StatusCode::OK);
    assert!(status.json()["totals"]["galleries"].as_i64().unwrap() >= 1);
    assert_eq!(
        get(&fx.app, "/api/v1/admin/status").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn item_date_bounds_and_the_daily_quota_apply_to_requests() {
    let fx = fixture();
    let mut bounded = policy(
        &[UAction::Edit, UAction::Create, UAction::Collect],
        GalleryScope::All,
    );
    bounded.added_after = Some(crate::util::now() + 1000);
    bounded.max_jobs_per_day = Some(1);
    let user = add_user(&fx, "bounded", Role::Moderator, bounded);
    let secret = token_for(&fx, &user);
    let key = &fx.items[0].item.key;
    let edit = api(
        &fx,
        &secret,
        Method::PATCH,
        &format!("/api/v1/galleries/red-fox/items/{key}"),
        r#"{"title":"No"}"#,
    )
    .await;
    assert_eq!(edit.status, StatusCode::FORBIDDEN);
    // The gallery itself is not bounded by item dates.
    let gallery = api(
        &fx,
        &secret,
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        r#"{"description":"Fine"}"#,
    )
    .await;
    assert_eq!(gallery.status, StatusCode::OK);
    let first = api(
        &fx,
        &secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"one"}"#,
    )
    .await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text());
    let second = api(
        &fx,
        &secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"two"}"#,
    )
    .await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second.json()["code"], "quota_exceeded");
}

// ----- the write API ---------------------------------------------------------------------------------

#[tokio::test]
async fn editing_a_gallery_updates_public_pages_and_old_slugs_redirect() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    // Warm the cache.
    assert!(get(&fx.app, "/g/red-fox").await.text().contains("Red Fox"));
    let edit = api(
        &fx,
        &secret,
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        r#"{"title":"Arctic Foxes","description":"Cold and white.","slug":"arctic-foxes","tags":["Arctic","Snow"],"status":"public"}"#,
    )
    .await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.text());
    let json = edit.json();
    assert_eq!(json["gallery"]["slug"], "arctic-foxes");
    assert_eq!(json["gallery"]["path"], "/g/arctic-foxes");
    let page = get(&fx.app, "/g/arctic-foxes").await.text();
    assert!(page.contains("Arctic Foxes") && page.contains("Cold and white."));
    assert!(page.contains("Arctic"));
    // The old address (and old image addresses) move permanently.
    let old = get(&fx.app, "/g/red-fox").await;
    assert_eq!(old.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(old.header("location"), "/g/arctic-foxes");
    let key = &fx.items[0].item.key;
    let old_image = get(&fx.app, &format!("/g/red-fox/{key}")).await;
    assert_eq!(old_image.status, StatusCode::MOVED_PERMANENTLY);
    assert!(old_image.header("location").starts_with("/g/arctic-foxes/"));
    // Another gallery cannot take a slug that redirects, and bad slugs are refused.
    let (other, _) = spare_gallery(&fx, 1, None);
    // A live slug of another gallery is refused; an old name that nobody uses any more is taken over.
    let clash = api(
        &fx,
        &secret,
        Method::PATCH,
        &format!("/api/v1/galleries/{other}"),
        r#"{"slug":"arctic-foxes"}"#,
    )
    .await;
    assert!(clash.status.is_client_error(), "{}", clash.text());
    let taken = api(
        &fx,
        &secret,
        Method::PATCH,
        &format!("/api/v1/galleries/{other}"),
        r#"{"slug":"red-fox"}"#,
    )
    .await;
    assert_eq!(taken.status, StatusCode::OK, "{}", taken.text());
    assert_eq!(get(&fx.app, "/g/red-fox").await.status, StatusCode::OK);
    api(
        &fx,
        &secret,
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        &format!(r#"{{"slug":"{other}"}}"#),
    )
    .await;
    // Validation.
    for body in [
        r#"{"title":""}"#,
        r#"{"title":"x","bogus":1}"#,
        r#"{"status":"secret"}"#,
        r#"{"tags":["a\u0000b"]}"#,
    ] {
        let bad = api(
            &fx,
            &secret,
            Method::PATCH,
            "/api/v1/galleries/arctic-foxes",
            body,
        )
        .await;
        assert!(bad.status.is_client_error(), "{body}: {}", bad.status);
        assert!(
            bad.json()["error"].is_string() && bad.json()["code"].is_string(),
            "{body}"
        );
    }
    let missing = api(
        &fx,
        &secret,
        Method::PATCH,
        "/api/v1/galleries/nothing-here",
        r#"{"title":"x"}"#,
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    // Hiding takes the gallery off the public site.
    api(
        &fx,
        &secret,
        Method::PATCH,
        "/api/v1/galleries/arctic-foxes",
        r#"{"status":"hidden"}"#,
    )
    .await;
    assert_eq!(
        get(&fx.app, "/g/arctic-foxes").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn editing_an_item_and_moving_items() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    let key = fx.items[2].item.key.clone();
    let path = format!("/api/v1/galleries/red-fox/items/{key}");
    let edit = api(
        &fx,
        &secret,
        Method::PATCH,
        &path,
        r#"{"title":"Fox on a log","alt":"A fox resting on a log","description":"Resting.","tags":["Log","Rest"]}"#,
    )
    .await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.text());
    let page = get(&fx.app, &format!("/g/red-fox/{key}-fox-on-a-log")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("Fox on a log") && page.text().contains("Resting."));
    // Clearing a field falls back to the automatic text.
    let cleared = api(&fx, &secret, Method::PATCH, &path, r#"{"title":null}"#).await;
    assert_eq!(cleared.status, StatusCode::OK);
    for body in [
        r#"{"title":"x","nope":1}"#,
        r#"{"status":"gone"}"#,
        &format!(r#"{{"title":"{}"}}"#, "x".repeat(2000)),
    ] {
        let bad = api(&fx, &secret, Method::PATCH, &path, body).await;
        assert!(
            bad.status.is_client_error(),
            "{}",
            &body[..body.len().min(40)]
        );
    }
    assert!(
        api(
            &fx,
            &secret,
            Method::PATCH,
            "/api/v1/galleries/red-fox/items/zzzz",
            "{}"
        )
        .await
        .status
        .is_client_error()
    );

    // Keep-review: the image leaves the public site and comes back.
    let hide = api(&fx, &secret, Method::PATCH, &path, r#"{"status":"review"}"#).await;
    assert_eq!(hide.status, StatusCode::OK);
    assert_eq!(
        get(&fx.app, &format!("/g/red-fox/{key}")).await.status,
        StatusCode::NOT_FOUND
    );
    let bulk = "/api/v1/galleries/red-fox/items/bulk".to_owned();
    let back = api(
        &fx,
        &secret,
        Method::POST,
        &bulk,
        &format!(r#"{{"keys":["{key}"],"action":"keep"}}"#),
    )
    .await;
    assert_eq!(back.status, StatusCode::OK, "{}", back.text());
    assert_eq!(back.json()["done"], 1);
    assert_eq!(
        get(&fx.app, &format!("/g/red-fox/{key}")).await.status,
        StatusCode::MOVED_PERMANENTLY
    );

    // Move between galleries.
    let (other, _) = spare_gallery(&fx, 7, None);
    let k3 = fx.items[3].item.key.clone();
    let moved = api(
        &fx,
        &secret,
        Method::POST,
        &bulk,
        &format!(r#"{{"keys":["{k3}","ffffffffffff"],"action":"move","to_gallery":"{other}"}}"#),
    )
    .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.text());
    assert_eq!(moved.json()["done"], 1);
    assert_eq!(
        moved.json()["skipped"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        1
    );
    assert_eq!(
        api(
            &fx,
            &secret,
            Method::GET,
            &format!("/api/v1/galleries/{other}/items"),
            ""
        )
        .await
        .json()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let missing_target = api(
        &fx,
        &secret,
        Method::POST,
        &bulk,
        &format!(r#"{{"keys":["{key}"],"action":"move"}}"#),
    )
    .await;
    assert!(missing_target.status.is_client_error());
    let nowhere = api(
        &fx,
        &secret,
        Method::POST,
        &bulk,
        &format!(r#"{{"keys":["{key}"],"action":"move","to_gallery":"no-such"}}"#),
    )
    .await;
    assert!(nowhere.status.is_client_error());
    let empty = api(
        &fx,
        &secret,
        Method::POST,
        &bulk,
        r#"{"keys":[],"action":"keep"}"#,
    )
    .await;
    assert!(empty.status.is_client_error() || empty.json()["done"] == 0);
    let too_many: Vec<String> = (0..600).map(|i| format!("{i:012x}")).collect();
    let many = api(
        &fx,
        &secret,
        Method::POST,
        &bulk,
        &json!({"keys": too_many, "action": "keep"}).to_string(),
    )
    .await;
    assert!(many.status.is_client_error());
}

#[tokio::test]
async fn deleting_removes_media_only_when_nothing_else_uses_it() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    let (slug, key) = spare_gallery(&fx, 3, None);
    let view = fx
        .state
        .db
        .read(|c| {
            let gallery = galleries::get_by_slug(c, &slug)?.unwrap();
            Ok(items::get_by_key(c, gallery.id, &key)?.unwrap())
        })
        .unwrap();
    let media = |sha: &str| {
        fx.dir
            .path()
            .join("media")
            .join(&sha[0..2])
            .join(&sha[2..4])
            .join(format!("{sha}.png"))
    };
    assert!(media(&view.image.sha256).exists());
    let gone = api(
        &fx,
        &secret,
        Method::DELETE,
        &format!("/api/v1/galleries/{slug}/items/{key}"),
        "",
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK);
    assert!(
        !media(&view.image.sha256).exists(),
        "the orphaned file is removed"
    );
    assert_eq!(
        api(
            &fx,
            &secret,
            Method::DELETE,
            &format!("/api/v1/galleries/{slug}/items/{key}"),
            ""
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    // A picture shared with another gallery stays when one item goes.
    let fox_view = fx.items[0].clone();
    let other = spare_gallery(&fx, 4, None).0;
    fx.state
        .db
        .write(|tx| {
            let g = galleries::get_by_slug(tx, &other)?.unwrap();
            let mut item = NewItem::new(
                g.id,
                fox_view.image.id,
                "https://img.example.net/shared.png",
            );
            item.status = ItemStatus::Keep;
            items::insert(tx, &item)?;
            Ok(())
        })
        .unwrap();
    let shared = api(
        &fx,
        &secret,
        Method::DELETE,
        &format!("/api/v1/galleries/{other}"),
        "",
    )
    .await;
    assert_eq!(shared.status, StatusCode::OK);
    assert!(
        media(&fox_view.image.sha256).exists(),
        "still used by the fox gallery"
    );
    // Deleting a whole gallery removes its pictures.
    let sha = fx.items[1].image.sha256.clone();
    let all = api(
        &fx,
        &secret,
        Method::DELETE,
        "/api/v1/galleries/red-fox",
        "",
    )
    .await;
    assert_eq!(all.status, StatusCode::OK);
    assert_eq!(
        get(&fx.app, "/g/red-fox").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(!media(&sha).exists());
}

#[tokio::test]
async fn galleries_export_as_json() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    let export = api(
        &fx,
        &secret,
        Method::GET,
        "/api/v1/galleries/red-fox/export",
        "",
    )
    .await;
    assert_eq!(export.status, StatusCode::OK);
    assert!(export.header("content-disposition").contains("attachment"));
    let json = export.json();
    let text = json.to_string();
    assert!(text.contains("Red Fox"));
    assert!(text.contains(&fx.items[0].item.key));
}

#[tokio::test]
async fn creating_and_collecting_queue_jobs_after_validation() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    let created = api(
        &fx,
        &secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"red pandas","limit":20,"max_pages":2,"title":"Pandas","description":"Red ones.","tags":["Panda"],"status":"hidden"}"#,
    )
    .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.text());
    let json = created.json();
    assert_eq!(json["gallery"]["title"], "Pandas");
    assert_eq!(json["gallery"]["status"], "hidden");
    assert_eq!(json["job"]["kind"], "search");
    assert_eq!(json["job"]["state"], "queued");
    assert_eq!(json["job"]["params"]["limit"], 20);
    let id = json["job"]["id"].as_i64().unwrap();
    assert_eq!(job_row(&fx, id).state, JobState::Queued);
    let collect = api(
        &fx,
        &secret,
        Method::POST,
        "/api/v1/galleries/red-fox/collect",
        r#"{"input":"more foxes","limit":5}"#,
    )
    .await;
    assert_eq!(collect.status, StatusCode::ACCEPTED, "{}", collect.text());
    let key = &fx.items[0].item.key;
    let similar = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/galleries/red-fox/items/{key}/similar"),
        "{}",
    )
    .await;
    assert_eq!(similar.status, StatusCode::ACCEPTED, "{}", similar.text());
    assert_eq!(similar.json()["job"]["kind"], "similar");
    for body in [
        r#"{"input":""}"#,
        r#"{"input":"x","limit":0}"#,
        r#"{"input":"x","limit":100001}"#,
        r#"{"input":"x","max_pages":0}"#,
        r#"{"input":"x","status":"nope"}"#,
        r#"{"input":"x","owner":"ghost"}"#,
        r#"{"input":"x","unknown":true}"#,
        r#"{"input":"file:///etc/passwd"}"#,
        r#"{"input":"https://user:pw@yandex.com/images/search?text=a"}"#,
    ] {
        let bad = api(&fx, &secret, Method::POST, "/api/v1/galleries", body).await;
        assert!(
            bad.status.is_client_error(),
            "{body}: {} {}",
            bad.status,
            bad.text()
        );
        assert!(bad.json()["code"].is_string());
    }
    let oversized = "x".repeat(70 * 1024);
    let large = api(
        &fx,
        &secret,
        Method::POST,
        "/api/v1/galleries",
        &format!(r#"{{"input":"{oversized}"}}"#),
    )
    .await;
    assert_eq!(large.status, StatusCode::PAYLOAD_TOO_LARGE);
    // Only admins may name an owner.
    let moderator = add_user(
        &fx,
        "mod",
        Role::Moderator,
        policy(&[UAction::Create, UAction::Collect], GalleryScope::Own),
    );
    let mod_secret = token_for(&fx, &moderator);
    let owned = api(
        &fx,
        &mod_secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"mine","owner":"ann"}"#,
    )
    .await;
    assert_eq!(owned.status, StatusCode::FORBIDDEN);
    let mine = api(
        &fx,
        &mod_secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"mine"}"#,
    )
    .await;
    assert_eq!(mine.status, StatusCode::ACCEPTED);
    assert_eq!(mine.json()["gallery"]["owner_id"], moderator.id);
}

#[tokio::test]
async fn creating_a_gallery_with_a_slug_follows_the_if_exists_policy() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    let post = |body: &'static str| {
        let (fx, secret) = (&fx, secret.clone());
        async move { api(fx, &secret, Method::POST, "/api/v1/galleries", body).await }
    };
    let first = post(r#"{"input":"daily cats","slug":"daily-cats"}"#).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text());
    assert_eq!(first.json()["gallery"]["slug"], "daily-cats");
    assert_eq!(first.json()["created"], true);
    let jobs = || -> i64 {
        fx.state
            .db
            .read(|c| Ok(c.query_row("SELECT count(*) FROM jobs", [], |r| r.get(0))?))
            .unwrap()
    };
    assert_eq!(jobs(), 1);
    // The default policy and an explicit "error" refuse and enqueue nothing.
    for body in [
        r#"{"input":"daily cats","slug":"daily-cats"}"#,
        r#"{"input":"daily cats","slug":"daily-cats","if_exists":"error"}"#,
    ] {
        let conflict = post(body).await;
        assert_eq!(conflict.status, StatusCode::CONFLICT, "{}", conflict.text());
        assert_eq!(conflict.json()["code"], "gallery_exists");
    }
    assert_eq!(jobs(), 1);
    // "collect" adds a job to the existing gallery and creates no second one.
    let again = post(r#"{"input":"daily cats","slug":"daily-cats","if_exists":"collect"}"#).await;
    assert_eq!(again.status, StatusCode::ACCEPTED, "{}", again.text());
    assert_eq!(again.json()["gallery"]["slug"], "daily-cats");
    assert_eq!(again.json()["created"], false);
    assert_eq!(again.json()["job"]["kind"], "search");
    assert_eq!(jobs(), 2);
    assert!(
        fx.state
            .db
            .read(|c| crate::db::galleries::get_by_slug(c, "daily-cats-2"))
            .unwrap()
            .is_none()
    );
    // "collect" on a new slug creates it.
    let fresh = post(r#"{"input":"owls","slug":"owls","if_exists":"collect"}"#).await;
    assert_eq!(fresh.status, StatusCode::ACCEPTED);
    assert_eq!(fresh.json()["created"], true);
    // Slugs follow the slug module's rules; unknown policies are refused.
    for body in [
        r#"{"input":"x","slug":"Not A Slug"}"#,
        r#"{"input":"x","slug":""}"#,
        r#"{"input":"x","slug":"a/b"}"#,
        r#"{"input":"x","slug":"x","if_exists":"replace"}"#,
    ] {
        let bad = post(body).await;
        assert_eq!(
            bad.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {}",
            bad.text()
        );
    }
}

#[tokio::test]
async fn reusing_a_gallery_needs_collect_on_that_gallery() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    let made = api(
        &fx,
        &secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"daily cats","slug":"daily-cats"}"#,
    )
    .await;
    assert_eq!(made.status, StatusCode::ACCEPTED);
    let body = |slug: &str| format!(r#"{{"input":"cats","slug":"{slug}","if_exists":"collect"}}"#);
    // Collect only, limited to one gallery: may reuse it, not another, not create.
    let scoped = add_user(
        &fx,
        "scoped",
        Role::Moderator,
        policy(
            &[UAction::Collect],
            GalleryScope::Only(vec!["daily-cats".into()]),
        ),
    );
    let scoped_secret = token_for(&fx, &scoped);
    let post = |secret: &str, slug: &str| {
        let (fx, secret, body) = (&fx, secret.to_owned(), body(slug));
        async move { api(fx, &secret, Method::POST, "/api/v1/galleries", &body).await }
    };
    let ok = post(&scoped_secret, "daily-cats").await;
    assert_eq!(ok.status, StatusCode::ACCEPTED, "{}", ok.text());
    let other = post(&scoped_secret, "red-fox").await;
    assert_eq!(other.status, StatusCode::FORBIDDEN);
    assert_eq!(other.json()["code"], "out_of_scope");
    let create = post(&scoped_secret, "brand-new").await;
    assert_eq!(create.status, StatusCode::FORBIDDEN);
    assert_eq!(create.json()["code"], "action_not_allowed");
    // Without collect, nothing works, even for an existing gallery.
    let creator = add_user(
        &fx,
        "creator",
        Role::Moderator,
        policy(&[UAction::Create], GalleryScope::All),
    );
    let creator_secret = token_for(&fx, &creator);
    assert_eq!(
        post(&creator_secret, "daily-cats").await.status,
        StatusCode::FORBIDDEN
    );
    // Own galleries only: someone else's gallery is out of scope, one's own is reusable.
    let own = add_user(
        &fx,
        "own",
        Role::Moderator,
        policy(&[UAction::Create, UAction::Collect], GalleryScope::Own),
    );
    let own_secret = token_for(&fx, &own);
    let denied = post(&own_secret, "daily-cats").await;
    assert_eq!(denied.json()["code"], "out_of_scope");
    assert_eq!(post(&own_secret, "mine").await.json()["created"], true);
    let reuse = post(&own_secret, "mine").await;
    assert_eq!(reuse.status, StatusCode::ACCEPTED, "{}", reuse.text());
    assert_eq!(reuse.json()["created"], false);
}

#[tokio::test]
async fn files_of_hidden_pictures_are_served_only_to_staff() {
    use crate::db::galleries::GalleryStatus;
    let fx = fixture();
    let hidden = fx
        .state
        .db
        .write(|tx| {
            let mut new = NewGallery::new("Secret");
            new.status = GalleryStatus::Hidden;
            galleries::create(tx, &new)
        })
        .unwrap();
    let secret = add_picture(
        &fx.state.db,
        &fx.media,
        &hidden,
        42,
        (100, 80),
        ItemStatus::Keep,
    );
    let paths = |image: &crate::db::images::Image| {
        vec![
            format!("/{}", image.media_path().unwrap()),
            format!("/{}", image.thumb_path(THUMB_WIDTHS[0]).unwrap()),
        ]
    };
    let hidden_paths = paths(&secret.image);
    let public_paths = paths(&fx.items[0].image);
    let review = add_picture(
        &fx.state.db,
        &fx.media,
        &fx.fox,
        43,
        (100, 80),
        ItemStatus::Review,
    );
    let review_paths = paths(&review.image);
    let login = login_for(&fx, &admin(&fx));
    for path in &public_paths {
        assert_eq!(get(&fx.app, path).await.status, StatusCode::OK, "{path}");
    }
    for path in hidden_paths.iter().chain(&review_paths) {
        assert_eq!(
            get(&fx.app, path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
        let conditional = get_with(&fx.app, path, &[("if-none-match", "*")]).await;
        assert_eq!(
            conditional.status,
            StatusCode::NOT_FOUND,
            "{path}: no 304 for outsiders"
        );
        let staff = get_with(&fx.app, path, &[("cookie", &login.cookie)]).await;
        assert_eq!(staff.status, StatusCode::OK, "{path}");
        assert_eq!(staff.header("cache-control"), "private, no-store");
    }
    // The answer follows the content: publishing the gallery opens its files at once.
    fx.state
        .db
        .write(|tx| {
            galleries::update(
                tx,
                hidden.id,
                &GalleryPatch {
                    status: Some(GalleryStatus::Public),
                    ..GalleryPatch::default()
                },
            )
        })
        .unwrap();
    fx.state.cache.refresh(&fx.state.db);
    for path in &hidden_paths {
        assert_eq!(get(&fx.app, path).await.status, StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn the_footer_says_the_site_is_not_affiliated_with_yandex() {
    let fx = fixture();
    assert!(
        get(&fx.app, "/")
            .await
            .text()
            .contains("Not affiliated with Yandex.")
    );
    let russian = get(&fx.app, "/ru/").await.text();
    assert!(russian.contains("Не связано с Яндексом."), "{russian}");
    assert_eq!(crate::config::SiteConfig::default().name, "Image Archive");
}

#[tokio::test]
async fn uploads_are_size_limited_and_must_be_pictures() {
    let fx = fixture_with(|c| c.archive.max_image_mib = 1, Options::default());
    let secret = token_for(&fx, &admin(&fx));
    let send_upload = |parts: Vec<(&'static str, Option<&'static str>, Vec<u8>)>| {
        upload_parts(&fx, &secret, parts)
    };
    let picture = png(7, 64, 48);
    let ok = send_upload(vec![
        ("file", Some("My Cat.png"), picture.clone()),
        ("max_pages", None, b"2".to_vec()),
    ])
    .await;
    assert_eq!(ok.status, StatusCode::ACCEPTED, "{}", ok.text());
    let json = ok.json();
    assert_eq!(json["job"]["kind"], "upload");
    assert_eq!(json["gallery"]["title"], "My Cat");
    let stored: Vec<_> = std::fs::read_dir(upload_dir(fx.dir.path()))
        .unwrap()
        .collect();
    assert_eq!(stored.len(), 1, "the picture waits on disk for the job");
    assert!(
        json["job"]["params"].get("file").is_none(),
        "file names stay internal"
    );
    // Into an existing gallery.
    let into = send_upload(vec![
        ("file", Some("a.png"), picture.clone()),
        ("gallery", None, b"red-fox".to_vec()),
    ])
    .await;
    assert_eq!(into.status, StatusCode::ACCEPTED, "{}", into.text());
    assert_eq!(into.json()["gallery"]["slug"], "red-fox");
    // Too large.
    let big = send_upload(vec![("file", Some("big.png"), vec![0u8; 1_500_000])]).await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", big.text());
    assert_eq!(big.json()["code"], "too_large");
    // Not a picture: text, HTML, SVG.
    for (name, data) in [
        ("a.png", b"just text".to_vec()),
        ("a.png", b"<html><script>1</script>".to_vec()),
        (
            "a.svg",
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
        ),
    ] {
        let bad = send_upload(vec![("file", Some(name), data)]).await;
        assert_eq!(
            bad.status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{name}: {}",
            bad.text()
        );
        assert_eq!(bad.json()["code"], "not_an_image");
    }
    assert!(
        send_upload(vec![("gallery", None, b"red-fox".to_vec())])
            .await
            .status
            .is_client_error(),
        "no file"
    );
    assert!(
        send_upload(vec![
            ("file", Some("a.png"), picture.clone()),
            ("evil", None, b"1".to_vec())
        ])
        .await
        .status
        .is_client_error()
    );
    assert!(
        send_upload(vec![
            ("file", Some("a.png"), picture),
            ("limit", None, b"abc".to_vec())
        ])
        .await
        .status
        .is_client_error()
    );
    // Nothing from the failed attempts is left on disk.
    let files = std::fs::read_dir(upload_dir(fx.dir.path()))
        .unwrap()
        .count();
    assert_eq!(files, 2);
    // By address: private and loopback targets are refused before any request is made.
    for url in [
        "http://127.0.0.1/a.png",
        "http://localhost:8080/a.png",
        "http://10.0.0.5/a.png",
        "http://169.254.169.254/latest",
        "ftp://example.com/a.png",
        "file:///etc/passwd",
    ] {
        let reply = api(
            &fx,
            &secret,
            Method::POST,
            "/api/v1/uploads",
            &json!({"url": url}).to_string(),
        )
        .await;
        assert!(
            reply.status.is_client_error() || reply.status == StatusCode::BAD_GATEWAY,
            "{url}: {}",
            reply.status
        );
        assert!(!reply.status.is_success(), "{url}");
    }
    assert_eq!(
        std::fs::read_dir(upload_dir(fx.dir.path()))
            .unwrap()
            .count(),
        2
    );
    // Other content types are refused.
    let text = send_raw(
        &fx.app,
        "203.0.113.5",
        Method::POST,
        "/api/v1/uploads",
        &[
            ("authorization", &format!("Bearer {secret}")),
            ("content-type", "text/plain"),
        ],
        b"x".to_vec(),
    )
    .await;
    assert_eq!(text.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

async fn upload_parts(
    fx: &Fixture,
    secret: &str,
    parts: Vec<(&'static str, Option<&'static str>, Vec<u8>)>,
) -> Reply {
    let refs: Vec<(&str, Option<&str>, &[u8])> = parts
        .iter()
        .map(|(a, b, c)| (*a, *b, c.as_slice()))
        .collect();
    let (content_type, body) = multipart(&refs);
    send_raw(
        &fx.app,
        "203.0.113.5",
        Method::POST,
        "/api/v1/uploads",
        &[
            ("authorization", &format!("Bearer {secret}")),
            ("content-type", &content_type),
        ],
        body,
    )
    .await
}

// ----- caches and staff markup ------------------------------------------------------------------------

#[tokio::test]
async fn staff_pages_bypass_the_cache_and_public_pages_never_contain_staff_markup() {
    let fx = fixture();
    let user = admin(&fx);
    let login = login_for(&fx, &user);
    let paths = [
        "/g/red-fox".to_owned(),
        format!("{}-a-fox-in-the-snow", key_path(&fx, 0)),
        "/".to_owned(),
        "/galleries".to_owned(),
    ];
    // Staff first: nothing they see may land in the shared cache.
    for path in &paths {
        let staff = get_with(&fx.app, path, &[("cookie", &login.cookie)]).await;
        assert_eq!(staff.status, StatusCode::OK, "{path}");
        assert_eq!(staff.header("cache-control"), "private, no-store", "{path}");
        assert!(staff.text().contains("staff-bar"), "{path}");
        assert!(staff.text().contains("id=\"staff-data\""), "{path}");
        assert_no_inline_code(&staff.text());
    }
    for path in &paths {
        let public = get(&fx.app, path).await;
        let again = get(&fx.app, path).await;
        for reply in [&public, &again] {
            let html = reply.text();
            for marker in ["staff", "csrf", "/admin"] {
                assert!(!html.contains(marker), "{path} leaks {marker}");
            }
            assert!(
                reply.header("cache-control").starts_with("public"),
                "{path}"
            );
        }
    }
    // The public page changes when staff edit, with no stale copy.
    api(
        &fx,
        &token_for(&fx, &user),
        Method::PATCH,
        "/api/v1/galleries/red-fox",
        r#"{"title":"Renamed Fox"}"#,
    )
    .await;
    assert!(
        get(&fx.app, "/g/red-fox")
            .await
            .text()
            .contains("Renamed Fox")
    );
}

#[tokio::test]
async fn staff_see_review_images_and_the_tools_their_policy_allows() {
    let fx = fixture();
    let boss = admin(&fx);
    let login = login_for(&fx, &boss);
    let page = get_with(
        &fx.app,
        "/g/red-fox?show=review",
        &[("cookie", &login.cookie)],
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let html = page.text();
    assert!(html.contains("data-staff-gallery"));
    let data = staff_data(&html);
    assert_eq!(data["page"]["kind"], "gallery");
    assert_eq!(data["page"]["review_count"], 1);
    assert_eq!(data["page"]["caps"]["delete"], true);
    assert_eq!(data["csrf"], login.csrf.as_str());
    assert!(data["labels"]["delete"].is_string());
    assert_eq!(
        html.matches("<li class=\"tile\"").count(),
        1,
        "only the review image"
    );
    // A moderator who may only edit gets only the matching capabilities.
    let editor = add_user(
        &fx,
        "editor",
        Role::Moderator,
        policy(&[UAction::Edit], GalleryScope::All),
    );
    let login = login_for(&fx, &editor);
    let page = get_with(&fx.app, "/g/red-fox", &[("cookie", &login.cookie)])
        .await
        .text();
    let data = staff_data(&page);
    assert_eq!(data["page"]["caps"]["edit"], true);
    assert_eq!(data["page"]["caps"]["delete"], false);
    assert_eq!(data["page"]["caps"]["move"], false);
    assert_eq!(data["can"]["create"], false);
    assert_eq!(data["can"]["admin"], false);
    assert!(!page.contains("data-staff-new"));
    // The image page carries its own staff data.
    let image = get_with(
        &fx.app,
        &format!("{}-a-fox-in-the-snow", key_path(&fx, 0)),
        &[("cookie", &login.cookie)],
    )
    .await
    .text();
    assert!(image.contains("data-staff-image"));
    assert_eq!(staff_data(&image)["page"]["kind"], "image");
    // Every staff script module the page loads exists and is served as JavaScript.
    let entry = image
        .split("<script type=\"module\" src=\"")
        .last()
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    assert!(entry.contains("/js/staff.js"), "{entry}");
    let base = entry.trim_end_matches("staff.js").to_owned();
    let mut seen = vec![entry.clone()];
    let mut queue = vec![entry];
    while let Some(url) = queue.pop() {
        let js = get(&fx.app, &url).await;
        assert_eq!(js.status, StatusCode::OK, "{url}");
        assert!(js.header("content-type").starts_with("text/javascript"));
        for line in js.text().lines() {
            if let Some(rest) = line.split(" from \"./").nth(1) {
                let name = rest.split('"').next().unwrap();
                let next = format!("{base}{name}");
                if !seen.contains(&next) {
                    seen.push(next.clone());
                    queue.push(next);
                }
            }
        }
    }
    assert!(seen.len() >= 4, "{seen:?}");
    // Loaded on demand by `import()`.
    assert_eq!(
        get(&fx.app, &format!("{base}staff-gallery.js"))
            .await
            .status,
        StatusCode::OK
    );
}

// ----- the dashboard, users and tokens -----------------------------------------------------------------

#[tokio::test]
async fn the_dashboard_is_for_staff_and_user_management_for_admins() {
    let fx = fixture();
    let boss = admin(&fx);
    let anonymous = get(&fx.app, "/admin/").await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert_eq!(anonymous.header("location"), "/admin/login");
    assert_eq!(get(&fx.app, "/admin").await.status, StatusCode::SEE_OTHER);
    let login = login_for(&fx, &boss);
    let dash = get_with(&fx.app, "/admin/", &[("cookie", &login.cookie)]).await;
    assert_eq!(dash.status, StatusCode::OK);
    let html = dash.text();
    assert!(
        html.contains("data-staff-joblist")
            && html.contains("action=\"/admin/users\"")
            && html.contains("action=\"/admin/tokens\"")
    );
    assert!(html.contains("content=\"noindex, nofollow\""));
    assert_eq!(dash.header("x-robots-tag"), "noindex, nofollow");
    assert_eq!(anonymous.header("x-robots-tag"), "noindex, nofollow");
    assert_no_inline_code(&html);
    assert_eq!(staff_data(&html)["page"]["kind"], "dashboard");

    let post = |path: &'static str, fields: Vec<(&'static str, String)>, csrf: String| {
        let app = fx.app.clone();
        let cookie = login.cookie.clone();
        async move {
            let mut all: Vec<(&str, &str)> = fields.iter().map(|(a, b)| (*a, b.as_str())).collect();
            all.push(("csrf", &csrf));
            send(
                &app,
                Method::POST,
                path,
                &[
                    ("cookie", &cookie),
                    ("origin", SITE),
                    ("content-type", "application/x-www-form-urlencoded"),
                ],
                &form(&all),
            )
            .await
        }
    };
    // Forms need the CSRF field.
    let missing = post(
        "/admin/users",
        vec![
            ("name", "bob".into()),
            ("password", "long enough pass".into()),
        ],
        "x".into(),
    )
    .await;
    assert_eq!(missing.status, StatusCode::FORBIDDEN);
    let added = post(
        "/admin/users",
        vec![
            ("name", "bob".into()),
            ("password", "long enough pass".into()),
            ("role", "moderator".into()),
            ("action", "edit".into()),
            ("action", "move".into()),
            ("scope", "only".into()),
            ("slugs", "red-fox other".into()),
            ("max_jobs", "3".into()),
        ],
        login.csrf.clone(),
    )
    .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text());
    assert!(added.header("location").contains("msg=user_added"));
    let bob = fx
        .state
        .db
        .read(|c| users::get_by_name(c, "bob"))
        .unwrap()
        .unwrap();
    assert_eq!(bob.role, Role::Moderator);
    assert_eq!(bob.policy.max_jobs_per_day, Some(3));
    assert_eq!(
        bob.policy.galleries,
        GalleryScope::Only(vec!["red-fox".into(), "other".into()])
    );
    assert!(bob.policy.allows(UAction::Move) && !bob.policy.allows(UAction::Delete));
    let dup = post(
        "/admin/users",
        vec![
            ("name", "bob".into()),
            ("password", "long enough pass".into()),
        ],
        login.csrf.clone(),
    )
    .await;
    assert!(dup.header("location").contains("err=exists"));
    let weak = post(
        "/admin/users",
        vec![("name", "carl".into()), ("password", "short".into())],
        login.csrf.clone(),
    )
    .await;
    assert!(weak.header("location").contains("err=password"));
    // Edit: promote and disable via the form; admins cannot lock themselves out.
    let update = post(
        "/admin/users/2",
        vec![
            ("role", "moderator".into()),
            ("disabled", "1".into()),
            ("action", "edit".into()),
        ],
        login.csrf.clone(),
    )
    .await;
    assert!(
        update.header("location").contains("msg=user_saved"),
        "{}",
        update.header("location")
    );
    assert!(
        fx.state
            .db
            .read(|c| users::get(c, bob.id))
            .unwrap()
            .unwrap()
            .disabled
    );
    let own = post(
        "/admin/users/1",
        vec![("role", "moderator".into())],
        login.csrf.clone(),
    )
    .await;
    assert!(own.header("location").contains("err=self"));
    // A password reset ends that user's sessions.
    let bob_login = login_for(&fx, &bob);
    fx.state
        .db
        .write_quiet(|tx| {
            users::update(
                tx,
                bob.id,
                &users::UserPatch {
                    disabled: Some(false),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    assert_eq!(
        send(
            &fx.app,
            Method::GET,
            "/api/v1/whoami",
            &[("cookie", &bob_login.cookie)],
            ""
        )
        .await
        .status,
        StatusCode::OK
    );
    let reset = post(
        "/admin/users/2/password",
        vec![("password", "another good pass".into())],
        login.csrf.clone(),
    )
    .await;
    assert!(reset.header("location").contains("msg=password_reset"));
    assert_eq!(
        send(
            &fx.app,
            Method::GET,
            "/api/v1/whoami",
            &[("cookie", &bob_login.cookie)],
            ""
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );
    // Tokens: the secret is shown once.
    let created = post(
        "/admin/tokens",
        vec![
            ("user", "1".into()),
            ("name", "ci".into()),
            ("days", "30".into()),
        ],
        login.csrf.clone(),
    )
    .await;
    // Post/Redirect/Get: the POST answers 303 and shows nothing.
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.text());
    assert_eq!(created.header("location"), "/admin/?msg=token_created");
    assert!(!created.text().contains("yxt_"));
    let tokens = || fx.state.db.read(|c| users::list_tokens(c, None)).unwrap();
    assert_eq!(tokens().len(), 1);
    // Another session of the same user cannot take the secret.
    let other = login_for(&fx, &boss);
    let stolen = get_with(
        &fx.app,
        "/admin/?msg=token_created",
        &[("cookie", &other.cookie)],
    )
    .await
    .text();
    assert!(!stolen.contains("yxt_") && !stolen.contains("staff-secret"));
    // The first view of the creating session shows the secret once.
    let shown = get_with(
        &fx.app,
        "/admin/?msg=token_created",
        &[("cookie", &login.cookie)],
    )
    .await;
    assert_eq!(shown.status, StatusCode::OK);
    assert_eq!(shown.header("cache-control"), "private, no-store");
    let text = shown.text();
    let secret = text
        .split("<code>")
        .nth(1)
        .unwrap()
        .split("</code>")
        .next()
        .unwrap()
        .to_owned();
    assert!(secret.starts_with("yxt_"));
    // Reloading shows neither the secret nor the message, and creates nothing.
    let reload = get_with(
        &fx.app,
        "/admin/?msg=token_created",
        &[("cookie", &login.cookie)],
    )
    .await
    .text();
    assert!(!reload.contains(&secret) && !reload.contains("staff-secret"));
    assert_eq!(tokens().len(), 1);
    assert_eq!(
        api(&fx, &secret, Method::GET, "/api/v1/whoami", "")
            .await
            .status,
        StatusCode::OK
    );
    let listing = get_with(&fx.app, "/admin/", &[("cookie", &login.cookie)])
        .await
        .text();
    assert!(
        !listing.contains(&secret),
        "the secret is never shown again"
    );
    let id = fx.state.db.read(|c| users::list_tokens(c, None)).unwrap()[0]
        .id
        .to_string();
    let path: &'static str = Box::leak(format!("/admin/tokens/{id}/revoke").into_boxed_str());
    let revoked = post(path, vec![], login.csrf.clone()).await;
    assert!(revoked.header("location").contains("msg=token_revoked"));
    assert_eq!(
        api(&fx, &secret, Method::GET, "/api/v1/whoami", "")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // Moderators never reach user or token management, and see no such panels.
    let editor = add_user(
        &fx,
        "ed",
        Role::Moderator,
        policy(&[UAction::Edit], GalleryScope::All),
    );
    let editor_login = login_for(&fx, &editor);
    let denied = send(
        &fx.app,
        Method::POST,
        "/admin/users",
        &[
            ("cookie", &editor_login.cookie),
            ("origin", SITE),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        &form(&[
            ("name", "eve"),
            ("password", "long enough pass"),
            ("role", "admin"),
            ("csrf", &editor_login.csrf),
        ]),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert!(
        fx.state
            .db
            .read(|c| users::get_by_name(c, "eve"))
            .unwrap()
            .is_none()
    );
    let panel = get_with(&fx.app, "/admin/", &[("cookie", &editor_login.cookie)])
        .await
        .text();
    assert!(!panel.contains("action=\"/admin/users\"") && !panel.contains("data-staff-joblist"));
}

// ----- the job runner with a fake pipeline ----------------------------------------------------------------

struct Fake;

impl Executor for Fake {
    fn run(&self, ctx: &JobCtx) -> anyhow::Result<RunOutcome> {
        let mode = ctx.job.params["mode"]
            .as_str()
            .unwrap_or("quick")
            .to_owned();
        match mode.as_str() {
            "challenge" => {
                let challenge = Challenge {
                    url: url::Url::parse("https://yandex.com/showcaptcha?token=1").unwrap(),
                    can_import_results: true,
                };
                let go = ctx.challenge(&challenge);
                ctx.update(|p| {
                    p.insert("continued".into(), json!(go));
                });
            }
            "loop" => {
                ctx.update(|p| {
                    p.insert("started".into(), json!(true));
                });
                while !ctx.interrupt.is_triggered() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                anyhow::bail!("interrupted");
            }
            "fail" => anyhow::bail!("boom"),
            "burst" => {
                ctx.update(|p| {
                    p.insert("n".into(), json!(1));
                });
                ctx.update(|p| {
                    p.insert("n".into(), json!(2));
                });
                let seen = ctx
                    .state
                    .db
                    .read(|c| jobs::get(c, ctx.job.id))
                    .unwrap()
                    .unwrap()
                    .progress["n"]
                    .clone();
                ctx.update(|p| {
                    p.insert("seen".into(), seen);
                });
            }
            _ => ctx.update(|p| {
                p.insert("saved".into(), json!(3));
            }),
        }
        Ok(RunOutcome::default())
    }
}

fn queue(fx: &Fixture, kind: JobKind, params: Value) -> i64 {
    let job = fx
        .state
        .db
        .write_quiet(|tx| jobs::enqueue(tx, &NewJob::new(kind, params)))
        .unwrap();
    fx.state.jobs.kick();
    job.id
}

async fn wait_for(fx: &Fixture, id: i64, state: JobState) -> jobs::Job {
    for _ in 0..600 {
        let job = job_row(fx, id);
        if job.state == state {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "job {id} is {:?}, expected {state:?}",
        job_row(fx, id).state
    );
}

fn start(fx: &Fixture) {
    fx.state.jobs.start(&fx.state, Arc::new(Fake)).unwrap();
}

#[tokio::test]
async fn jobs_run_to_completion_report_progress_and_fail_cleanly() {
    let fx = fixture();
    start(&fx);
    let ok = queue(&fx, JobKind::Search, json!({"input": "x"}));
    let job = wait_for(&fx, ok, JobState::Done).await;
    assert_eq!(job.progress["saved"], 3);
    assert!(job.started_at.is_some() && job.finished_at.is_some());
    let bad = queue(&fx, JobKind::Search, json!({"mode": "fail"}));
    let job = wait_for(&fx, bad, JobState::Failed).await;
    assert!(job.error.unwrap().contains("boom"));
    // Progress is written at most about once a second; the final state is complete.
    let burst = queue(&fx, JobKind::Search, json!({"mode": "burst"}));
    let job = wait_for(&fx, burst, JobState::Done).await;
    assert_eq!(job.progress["n"], 2, "the last value is flushed at the end");
    assert_eq!(job.progress["seen"], 1, "the second update was held back");
    fx.state.jobs.shutdown();
}

#[tokio::test]
async fn a_captcha_pauses_the_job_until_continue_or_stop() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    start(&fx);
    let first = queue(&fx, JobKind::Search, json!({"mode": "challenge"}));
    let paused = wait_for(&fx, first, JobState::Verifying).await;
    assert!(
        paused.progress["challenge"]
            .as_str()
            .unwrap()
            .starts_with("https://yandex.com/showcaptcha")
    );
    let shown = api(
        &fx,
        &secret,
        Method::GET,
        &format!("/api/v1/jobs/{first}"),
        "",
    )
    .await
    .json();
    assert_eq!(shown["job"]["state"], "verifying");
    assert!(shown["job"]["challenge"].is_string());
    let active = api(&fx, &secret, Method::GET, "/api/v1/jobs?active=1", "")
        .await
        .json();
    assert_eq!(active["waiting_for_captcha"], 1);
    // Continue repeats the blocked request in the same session.
    let cont = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{first}/continue"),
        "",
    )
    .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.text());
    let done = wait_for(&fx, first, JobState::Done).await;
    assert_eq!(done.progress["continued"], true);
    assert!(done.progress.get("challenge").is_none());
    // Continue on a job that is not waiting is a conflict.
    let again = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{first}/continue"),
        "",
    )
    .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    // Stop at the CAPTCHA ends the job as cancelled; retry runs it again.
    let second = queue(&fx, JobKind::Search, json!({"mode": "challenge"}));
    wait_for(&fx, second, JobState::Verifying).await;
    let stop = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{second}/stop"),
        "",
    )
    .await;
    assert_eq!(stop.status, StatusCode::OK, "{}", stop.text());
    wait_for(&fx, second, JobState::Cancelled).await;
    let retry = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{second}/retry"),
        "",
    )
    .await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
    wait_for(&fx, second, JobState::Verifying).await;
    api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{second}/continue"),
        "",
    )
    .await;
    wait_for(&fx, second, JobState::Done).await;
    fx.state.jobs.shutdown();
}

#[tokio::test]
async fn a_captcha_unanswered_for_the_timeout_fails_the_job() {
    let fx = fixture_with(|c| c.collect.verify_timeout_secs = 10, Options::default());
    start(&fx);
    let id = queue(&fx, JobKind::Search, json!({"mode": "challenge"}));
    let job = wait_for(&fx, id, JobState::Done).await;
    assert_eq!(
        job.progress["continued"], false,
        "nobody answered: the request is not repeated"
    );
    fx.state.jobs.shutdown();
}

#[tokio::test]
async fn running_jobs_stop_queued_jobs_cancel_and_failed_jobs_retry() {
    let fx = fixture();
    let secret = token_for(&fx, &admin(&fx));
    // Without workers, jobs stay queued: cancel and stop both remove them.
    let queued = queue(&fx, JobKind::Search, json!({}));
    let cancel = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{queued}/cancel"),
        "",
    )
    .await;
    assert_eq!(cancel.status, StatusCode::OK, "{}", cancel.text());
    assert_eq!(job_row(&fx, queued).state, JobState::Cancelled);
    assert_eq!(
        api(
            &fx,
            &secret,
            Method::POST,
            &format!("/api/v1/jobs/{queued}/cancel"),
            ""
        )
        .await
        .status,
        StatusCode::CONFLICT
    );
    let other = queue(&fx, JobKind::Search, json!({}));
    assert_eq!(
        api(
            &fx,
            &secret,
            Method::POST,
            &format!("/api/v1/jobs/{other}/stop"),
            ""
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(job_row(&fx, other).state, JobState::Cancelled);
    assert_eq!(
        api(
            &fx,
            &secret,
            Method::POST,
            &format!("/api/v1/jobs/{other}/retry"),
            ""
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(job_row(&fx, other).state, JobState::Queued);
    assert_eq!(
        api(&fx, &secret, Method::POST, "/api/v1/jobs/9999/stop", "")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api(
            &fx,
            &secret,
            Method::POST,
            &format!("/api/v1/jobs/{other}/retry"),
            ""
        )
        .await
        .status,
        StatusCode::CONFLICT
    );
    // A worker takes the retried job; stop interrupts a running one.
    start(&fx);
    let running = queue(&fx, JobKind::Search, json!({"mode": "loop"}));
    wait_for(&fx, other, JobState::Done).await;
    for _ in 0..200 {
        if job_row(&fx, running).progress.get("started").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let stop = api(
        &fx,
        &secret,
        Method::POST,
        &format!("/api/v1/jobs/{running}/stop"),
        "",
    )
    .await;
    assert_eq!(stop.status, StatusCode::OK, "{}", stop.text());
    wait_for(&fx, running, JobState::Cancelled).await;
    let failing = queue(&fx, JobKind::Search, json!({"mode": "fail"}));
    wait_for(&fx, failing, JobState::Failed).await;
    let listing = api(&fx, &secret, Method::GET, "/api/v1/jobs?state=failed", "")
        .await
        .json();
    assert_eq!(listing["items"][0]["id"], failing);
    assert_eq!(listing["items"][0]["can_retry"], true);
    assert_eq!(
        api(&fx, &secret, Method::GET, "/api/v1/jobs?state=bogus", "")
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    fx.state.jobs.shutdown();
}

#[tokio::test]
async fn jobs_interrupted_by_a_restart_are_queued_again_and_finished() {
    let fx = fixture();
    // The previous process died with one job running and another waiting at a CAPTCHA.
    let a = queue(&fx, JobKind::Search, json!({}));
    let b = queue(&fx, JobKind::Search, json!({}));
    fx.state
        .db
        .write_quiet(|tx| {
            tx.execute("UPDATE jobs SET state = 'running', started_at = 5, progress = '{\"saved\":9}' WHERE id = ?1", [a])?;
            tx.execute("UPDATE jobs SET state = 'verifying', progress = '{\"challenge\":\"https://yandex.com/c\"}' WHERE id = ?1", [b])?;
            Ok(())
        })
        .unwrap();
    // Starting recovers them before any worker claims work.
    fx.state
        .db
        .write_quiet(|tx| jobs::recover_interrupted(tx))
        .unwrap();
    for id in [a, b] {
        let job = job_row(&fx, id);
        assert_eq!(job.state, JobState::Queued);
        assert!(job.progress.get("challenge").is_none());
    }
    start(&fx);
    wait_for(&fx, a, JobState::Done).await;
    wait_for(&fx, b, JobState::Done).await;
    // A graceful shutdown puts a running job back in the queue for the next start.
    let running = queue(&fx, JobKind::Search, json!({"mode": "loop"}));
    for _ in 0..200 {
        if job_row(&fx, running).progress.get("started").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    fx.state.jobs.shutdown();
    let job = job_row(&fx, running);
    assert_eq!(
        job.state,
        JobState::Queued,
        "not failed: it runs again after the restart"
    );
    assert_eq!(job.progress["note"], "restarted");
}

#[tokio::test]
async fn uploaded_pictures_are_deleted_when_their_job_is_done_and_kept_for_retries() {
    let fx = fixture();
    let dir = upload_dir(fx.dir.path());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("done.bin"), b"x").unwrap();
    std::fs::write(dir.join("failed.bin"), b"x").unwrap();
    std::fs::write(dir.join("cancelled.bin"), b"x").unwrap();
    start(&fx);
    let done = queue(&fx, JobKind::Upload, json!({"file": "done.bin"}));
    let failed = queue(
        &fx,
        JobKind::Upload,
        json!({"file": "failed.bin", "mode": "fail"}),
    );
    wait_for(&fx, done, JobState::Done).await;
    wait_for(&fx, failed, JobState::Failed).await;
    assert!(!dir.join("done.bin").exists());
    assert!(dir.join("failed.bin").exists(), "kept so a retry can run");
    let running = queue(
        &fx,
        JobKind::Upload,
        json!({"file": "cancelled.bin", "mode": "loop"}),
    );
    for _ in 0..200 {
        if job_row(&fx, running).progress.get("started").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    fx.state.jobs.stop(running);
    wait_for(&fx, running, JobState::Cancelled).await;
    for _ in 0..100 {
        if !dir.join("cancelled.bin").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!dir.join("cancelled.bin").exists());
    // File names that try to leave the directory are ignored.
    std::fs::write(fx.dir.path().join("outside.bin"), b"x").unwrap();
    crate::web::jobs::remove_upload(fx.dir.path(), "../outside.bin");
    assert!(fx.dir.path().join("outside.bin").exists());
    fx.state.jobs.shutdown();
}

#[tokio::test]
async fn jobs_are_visible_to_their_owners_and_to_those_who_may_manage_the_gallery() {
    let fx = fixture();
    let ann = add_user(
        &fx,
        "ann2",
        Role::Moderator,
        policy(
            &[UAction::Jobs, UAction::Create, UAction::Collect],
            GalleryScope::Own,
        ),
    );
    let bob = add_user(
        &fx,
        "bob2",
        Role::Moderator,
        policy(
            &[UAction::Jobs, UAction::Create, UAction::Collect],
            GalleryScope::Own,
        ),
    );
    let ann_secret = token_for(&fx, &ann);
    let bob_secret = token_for(&fx, &bob);
    let created = api(
        &fx,
        &ann_secret,
        Method::POST,
        "/api/v1/galleries",
        r#"{"input":"owls"}"#,
    )
    .await;
    let id = created.json()["job"]["id"].as_i64().unwrap();
    let mine = api(&fx, &ann_secret, Method::GET, "/api/v1/jobs", "")
        .await
        .json();
    assert_eq!(mine["items"].as_array().unwrap().len(), 1);
    let theirs = api(&fx, &bob_secret, Method::GET, "/api/v1/jobs", "")
        .await
        .json();
    assert_eq!(theirs["items"].as_array().unwrap().len(), 0);
    let peek = api(
        &fx,
        &bob_secret,
        Method::GET,
        &format!("/api/v1/jobs/{id}"),
        "",
    )
    .await;
    assert_eq!(peek.status, StatusCode::FORBIDDEN);
    let stop = api(
        &fx,
        &bob_secret,
        Method::POST,
        &format!("/api/v1/jobs/{id}/stop"),
        "",
    )
    .await;
    assert_eq!(stop.status, StatusCode::FORBIDDEN);
    assert_eq!(job_row(&fx, id).state, JobState::Queued);
}
