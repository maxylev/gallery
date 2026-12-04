//! The staff dashboard (`{admin_path}/`): jobs, proxy pool, AI enrichment status,
//! totals and, for admins, users and API tokens. Server-rendered HTML with plain
//! forms (CSRF-checked by the authentication middleware); the jobs panel is kept
//! live by the staff script.

use std::collections::BTreeSet;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    AppState,
    auth::{Staff, staff_lang},
    authz::{Action, Principal, Target, authorize, may},
    render::PageSpec,
    seo::Meta,
    write::ApiError,
};
use crate::{
    db::{
        galleries,
        users::{self, GalleryScope, Policy, Role, UserPatch},
    },
    web::i18n::iso_date,
};

/// Messages the dashboard can show after a form was handled (keys of `staff.msg.*`
/// and `staff.err.*`); anything else in the query string is ignored.
const MESSAGES: [&str; 5] = [
    "user_added",
    "user_saved",
    "password_reset",
    "token_revoked",
    "token_created",
];
const ERRORS: [&str; 6] = ["invalid", "self", "exists", "not_found", "password", "csrf"];

const ACTIONS: [&str; 8] = [
    "create", "collect", "upload", "edit", "move", "delete", "export", "jobs",
];

/// Totals, AI queue and proxy pool, as the dashboard and `GET /admin/status` show them.
pub async fn status_json(s: &AppState) -> Result<Value, ApiError> {
    let config = s.config.clone();
    let value = s
        .blocking(move |db| {
            let (totals, ai, jobs) = db.read(|c| {
                let count = |sql: &str| -> rusqlite::Result<i64> { c.query_row(sql, [], |r| r.get(0)) };
                let totals = json!({
                    "galleries": count("SELECT count(*) FROM galleries")?,
                    "hidden_galleries": count("SELECT count(*) FROM galleries WHERE status = 'hidden'")?,
                    "images": count("SELECT count(*) FROM items WHERE status = 'keep'")?,
                    "review": count("SELECT count(*) FROM items WHERE status = 'review'")?,
                    "users": count("SELECT count(*) FROM users")?,
                });
                let mut ai = serde_json::Map::new();
                for status in ["none", "pending", "done", "failed", "skipped"] {
                    ai.insert(status.into(), json!(0));
                }
                let mut stmt = c.prepare("SELECT ai_status, count(*) FROM images GROUP BY ai_status")?;
                for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                    let (status, n) = row?;
                    ai.insert(status, json!(n));
                }
                let (queued, running, verifying) = crate::db::jobs::active_counts(c)?;
                Ok((
                    totals,
                    Value::Object(ai),
                    json!({"queued": queued, "running": running, "verifying": verifying}),
                ))
            })?;
            let proxies = match crate::net::ClientPool::shared(&config) {
                Ok(pool) => serde_json::to_value(pool.stats())?,
                Err(_) => json!([]),
            };
            Ok(json!({
                "totals": totals,
                "ai": ai,
                "jobs": jobs,
                "proxies": proxies,
                "enrich": {
                    "enabled": config.enrich.enabled,
                    "auto": config.enrich.auto,
                    "model": config.llm.model,
                },
            }))
        })
        .await?;
    Ok(value)
}

fn redirect_to(admin: &str, query: &str) -> Response {
    let target = if query.is_empty() {
        format!("{admin}/")
    } else {
        format!("{admin}/?{query}")
    };
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(value) = HeaderValue::from_str(&target) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

#[derive(Deserialize, Default)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

fn user_json(user: &users::User) -> Value {
    let (scope, slugs) = match &user.policy.galleries {
        GalleryScope::Own => ("own", String::new()),
        GalleryScope::All => ("all", String::new()),
        GalleryScope::Only(slugs) => ("only", slugs.join("\n")),
    };
    json!({
        "id": user.id,
        "name": user.name,
        "role": user.role.as_str(),
        "disabled": user.disabled,
        "created": iso_date(user.created_at),
        "actions": user.policy.actions.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "scope": scope,
        "slugs": slugs,
        "after": user.policy.added_after.map(iso_date),
        "before": user.policy.added_before.map(iso_date),
        "max_jobs": user.policy.max_jobs_per_day,
    })
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    async fn dashboard_page(
        &self,
        principal: &Principal,
        headers: &HeaderMap,
        flash: &Flash,
        new_token: Option<String>,
        status: StatusCode,
    ) -> Result<Response, ApiError> {
        let lang = staff_lang(self, headers);
        let is_admin = principal.is_admin();
        let stats = if may(principal, Action::Settings) {
            Some(status_json(self).await?)
        } else {
            None
        };
        let (user_rows, token_rows) = if is_admin {
            let (users, tokens) = self
                .blocking(|db| db.read(|c| Ok((users::list(c)?, users::list_tokens(c, None)?))))
                .await?;
            let users: Vec<Value> = users.iter().map(user_json).collect();
            let tokens: Vec<Value> = tokens
                .iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "user": t.user_name,
                        "created": iso_date(t.created_at),
                        "last_used": t.last_used_at.map(iso_date),
                        "expires": t.expires_at.map(iso_date),
                    })
                })
                .collect();
            (users, tokens)
        } else {
            (Vec::new(), Vec::new())
        };
        let msg = flash
            .msg
            .as_deref()
            .filter(|m| MESSAGES.contains(m))
            .map(|m| self.catalogs.t(lang.0, &format!("staff.msg.{m}"), &[]));
        let err = flash
            .err
            .as_deref()
            .filter(|m| ERRORS.contains(m))
            .map(|m| self.catalogs.t(lang.0, &format!("staff.err.{m}"), &[]));
        let title = self.catalogs.t(lang.0, "staff.dash.title", &[]);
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
        let admin = &self.config.server.admin_path;
        let data = json!({
            "title": title,
            "admin": admin,
            "can_jobs": may(principal, Action::Jobs),
            "is_admin": is_admin,
            "stats": stats,
            "users": user_rows,
            "tokens": token_rows,
            "actions": ACTIONS,
            "msg": msg,
            "err": err,
            "new_token": new_token,
            "self_id": principal.user_id(),
        });
        let mut spec = PageSpec::new("admin/dashboard.html", meta, data);
        spec.status = status;
        spec.staff = Some(principal.clone());
        spec.staff_page = Some(json!({"kind": "dashboard"}));
        self.page(lang, spec).map_err(ApiError::from)
    }
}

fn deny_page(error: ApiError) -> Response {
    error.status.into_response()
}

/// `GET {admin}/`
pub async fn dashboard(
    State(s): State<AppState>,
    staff: Staff,
    headers: HeaderMap,
    Query(flash): Query<Flash>,
) -> Response {
    let Some(principal) = staff.0 else {
        let mut response = StatusCode::SEE_OTHER.into_response();
        if let Ok(value) = HeaderValue::from_str(&s.login_path()) {
            response.headers_mut().insert(header::LOCATION, value);
        }
        return response;
    };
    // The token secret is displayed once: the redirect after creating it carries
    // `msg=token_created`, and only the first view finds the secret.
    let mut flash = flash;
    let new_token = if flash.msg.as_deref() == Some("token_created") {
        let secret = s.auth.take_new_token(&principal);
        if secret.is_none() {
            flash.msg = None;
        }
        secret
    } else {
        None
    };
    match s
        .dashboard_page(&principal, &headers, &flash, new_token, StatusCode::OK)
        .await
    {
        Ok(response) => response,
        Err(error) => deny_page(error),
    }
}

/// `GET {admin}` without the slash.
pub async fn dashboard_slash(State(s): State<AppState>) -> Response {
    redirect_to(&s.config.server.admin_path, "")
}

fn pairs(body: &Bytes) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// `YYYY-MM-DD` as the unix time of that day's start (UTC).
fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.trim().split('-');
    let (y, m, d): (i64, i64, i64) = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    if parts.next().is_some()
        || !(1970..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
    {
        return None;
    }
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400)
}

/// The policy a user form describes.
fn policy_from(form: &[(String, String)]) -> Result<Policy, &'static str> {
    let mut actions = BTreeSet::new();
    for (key, value) in form {
        if key == "action" {
            actions.insert(value.parse::<users::Action>().map_err(|_| "invalid")?);
        }
    }
    let galleries = match field(form, "scope").unwrap_or("own") {
        "own" => GalleryScope::Own,
        "all" => GalleryScope::All,
        "only" => {
            let slugs: Vec<String> = field(form, "slugs")
                .unwrap_or("")
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if slugs.len() > 200 || slugs.iter().any(|s| s.len() > crate::slug::MAX_SLUG_BYTES) {
                return Err("invalid");
            }
            GalleryScope::Only(slugs)
        }
        _ => return Err("invalid"),
    };
    let date = |name: &str| -> Result<Option<i64>, &'static str> {
        match field(form, name).map(str::trim).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(text) => parse_date(text).map(Some).ok_or("invalid"),
        }
    };
    let max_jobs_per_day = match field(form, "max_jobs")
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        None => None,
        Some(text) => Some(text.parse::<u32>().map_err(|_| "invalid")?),
    };
    Ok(Policy {
        actions,
        galleries,
        added_after: date("after")?,
        added_before: date("before")?,
        max_jobs_per_day,
    })
}

fn admin_only(principal: &Principal, action: Action) -> Result<(), StatusCode> {
    authorize(principal, action, &Target::Nothing).map_err(|_| {
        if principal.user.disabled {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::FORBIDDEN
        }
    })
}

/// `POST {admin}/users`: add a user.
pub async fn user_create(State(s): State<AppState>, staff: Staff, body: Bytes) -> Response {
    let Some(principal) = staff.0 else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(status) = admin_only(&principal, Action::Users) {
        return status.into_response();
    }
    let admin = s.config.server.admin_path.clone();
    let form = pairs(&body);
    let name = field(&form, "name").unwrap_or("").trim().to_owned();
    let password = field(&form, "password").unwrap_or("").to_owned();
    let role = match field(&form, "role").unwrap_or("moderator").parse::<Role>() {
        Ok(role) => role,
        Err(_) => return redirect_to(&admin, "err=invalid"),
    };
    let policy = match policy_from(&form) {
        Ok(policy) => policy,
        Err(key) => return redirect_to(&admin, &format!("err={key}")),
    };
    let result = s
        .blocking(move |db| {
            let hash = match users::hash_password(&password) {
                Ok(hash) => hash,
                Err(_) => return Ok("password"),
            };
            let created = db.write_quiet(|tx| {
                users::create(
                    tx,
                    &users::NewUser {
                        name,
                        password_hash: hash,
                        role,
                        policy,
                    },
                )
            });
            Ok(match created {
                Ok(_) => "",
                Err(error) if error.to_string().contains("already exists") => "exists",
                Err(_) => "invalid",
            })
        })
        .await;
    match result {
        Ok("") => redirect_to(&admin, "msg=user_added"),
        Ok(key) => redirect_to(&admin, &format!("err={key}")),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST {admin}/users/{id}`: change role, policy or the disabled flag.
pub async fn user_update(
    State(s): State<AppState>,
    staff: Staff,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let Some(principal) = staff.0 else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(status) = admin_only(&principal, Action::Users) {
        return status.into_response();
    }
    let admin = s.config.server.admin_path.clone();
    let form = pairs(&body);
    let role = match field(&form, "role").unwrap_or("moderator").parse::<Role>() {
        Ok(role) => role,
        Err(_) => return redirect_to(&admin, "err=invalid"),
    };
    let disabled = field(&form, "disabled").is_some();
    // Nobody locks themselves out.
    if principal.user_id() == Some(id) && (disabled || role != Role::Admin) {
        return redirect_to(&admin, "err=self");
    }
    let policy = match policy_from(&form) {
        Ok(policy) => policy,
        Err(key) => return redirect_to(&admin, &format!("err={key}")),
    };
    let updated = s
        .blocking(move |db| {
            db.write_quiet(|tx| {
                users::update(
                    tx,
                    id,
                    &UserPatch {
                        role: Some(role),
                        policy: Some(policy),
                        disabled: Some(disabled),
                        ..UserPatch::default()
                    },
                )
            })
        })
        .await;
    match updated {
        Ok(Some(_)) => redirect_to(&admin, "msg=user_saved"),
        Ok(None) => redirect_to(&admin, "err=not_found"),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST {admin}/users/{id}/password`: set a new password (ends the user's sessions).
pub async fn user_password(
    State(s): State<AppState>,
    staff: Staff,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let Some(principal) = staff.0 else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(status) = admin_only(&principal, Action::Users) {
        return status.into_response();
    }
    let admin = s.config.server.admin_path.clone();
    let password = field(&pairs(&body), "password").unwrap_or("").to_owned();
    let result = s
        .blocking(move |db| {
            let Ok(hash) = users::hash_password(&password) else {
                return Ok("password");
            };
            let changed = db.write_quiet(|tx| {
                users::update(
                    tx,
                    id,
                    &UserPatch {
                        password_hash: Some(hash),
                        ..UserPatch::default()
                    },
                )
            })?;
            Ok(if changed.is_some() { "" } else { "not_found" })
        })
        .await;
    match result {
        Ok("") => redirect_to(&admin, "msg=password_reset"),
        Ok(key) => redirect_to(&admin, &format!("err={key}")),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST {admin}/tokens`: create a token and redirect (303) to the dashboard, which
/// shows the secret once.
pub async fn token_create(State(s): State<AppState>, staff: Staff, body: Bytes) -> Response {
    let Some(principal) = staff.0 else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(status) = admin_only(&principal, Action::Tokens) {
        return status.into_response();
    }
    let admin = s.config.server.admin_path.clone();
    let form = pairs(&body);
    let user_id: Option<i64> = field(&form, "user").and_then(|v| v.parse().ok());
    let name = field(&form, "name").unwrap_or("").to_owned();
    let days: Option<i64> = match field(&form, "days")
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        None => None,
        Some(text) => match text.parse::<i64>() {
            Ok(n) if (1..=3650).contains(&n) => Some(n),
            _ => return redirect_to(&admin, "err=invalid"),
        },
    };
    let Some(user_id) = user_id else {
        return redirect_to(&admin, "err=invalid");
    };
    let created = s
        .blocking(move |db| {
            db.write_quiet(|tx| {
                if users::get(tx, user_id)?.is_none() {
                    return Ok(None);
                }
                let expires = days.map(|d| crate::util::now() + d * 86_400);
                Ok(users::create_token(tx, user_id, &name, expires).ok())
            })
        })
        .await;
    match created {
        Ok(Some((_, secret))) => {
            // Post/Redirect/Get: the secret waits in a one-time slot of this
            // session, so reloading the page neither shows it nor posts again.
            s.auth.stash_new_token(&principal, secret);
            redirect_to(&admin, "msg=token_created")
        }
        Ok(None) => redirect_to(&admin, "err=invalid"),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST {admin}/tokens/{id}/revoke`
pub async fn token_revoke(
    State(s): State<AppState>,
    staff: Staff,
    Path(id): Path<i64>,
) -> Response {
    let Some(principal) = staff.0 else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(status) = admin_only(&principal, Action::Tokens) {
        return status.into_response();
    }
    let admin = s.config.server.admin_path.clone();
    match s
        .blocking(move |db| db.write_quiet(|tx| users::revoke_token(tx, id)))
        .await
    {
        Ok(true) => redirect_to(&admin, "msg=token_revoked"),
        Ok(false) => redirect_to(&admin, "err=not_found"),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// How many galleries exist (used by the dashboard's empty state).
#[allow(dead_code)]
fn gallery_total(conn: &rusqlite::Connection) -> anyhow::Result<i64> {
    galleries::count(conn, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_utc_day_starts() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2025-12-01"), Some(1_764_547_200));
        assert_eq!(parse_date("2024-02-29"), Some(1_709_164_800));
        for bad in [
            "",
            "2025",
            "2025-13-01",
            "2025-00-10",
            "x-y-z",
            "2025-1-1-1",
            "1960-01-01",
        ] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn policies_come_from_forms() {
        let form = |items: &[(&str, &str)]| -> Vec<(String, String)> {
            items
                .iter()
                .map(|(a, b)| ((*a).into(), (*b).into()))
                .collect()
        };
        let policy = policy_from(&form(&[
            ("action", "edit"),
            ("action", "move"),
            ("scope", "only"),
            ("slugs", "fox, cats\nbirds"),
            ("after", "2025-12-01"),
            ("max_jobs", "5"),
        ]))
        .unwrap();
        assert_eq!(policy.actions.len(), 2);
        assert_eq!(
            policy.galleries,
            GalleryScope::Only(vec!["fox".into(), "cats".into(), "birds".into()])
        );
        assert_eq!(policy.added_after, Some(1_764_547_200));
        assert_eq!(policy.added_before, None);
        assert_eq!(policy.max_jobs_per_day, Some(5));
        for bad in [
            form(&[("action", "fly")]),
            form(&[("scope", "everything")]),
            form(&[("after", "yesterday")]),
            form(&[("max_jobs", "-1")]),
        ] {
            assert!(policy_from(&bad).is_err());
        }
        assert_eq!(policy_from(&[]).unwrap().galleries, GalleryScope::Own);
    }
}
