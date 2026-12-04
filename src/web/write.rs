//! The write API (`/api/v1`, JSON): staff and agents create and edit galleries and
//! items, start and control jobs, and export galleries.
//!
//! Every handler authorizes through [`authorize`], validates its input (lengths,
//! enums, counts) and answers errors as `{"error": message, "code": code}`.
//! Database writes bump the content generation; handlers also refresh the response
//! cache so the public pages change at once.

use std::collections::BTreeSet;

use anyhow::Context;
use axum::{
    Json,
    extract::{FromRequest, Multipart, Path, Query, Request, State, multipart::MultipartError},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{
    AppState, WebError,
    authz::{Action, Denied, Principal, Target, authorize, check_quota},
    data::{self, gallery_dto, pct},
    jobs::{Answer, upload_dir},
};
use crate::{
    config::Config,
    db::{
        Page,
        galleries::{self, Gallery, GalleryPatch, GalleryStatus, NewGallery},
        items::{self, ItemPatch, ItemStatus, ItemView},
        jobs::{self, Job, JobKind, JobState, NewJob},
        tags, users,
    },
    media::{FileRules, MediaStore},
    util::{now, random_hex},
};

const TITLE_MAX: usize = galleries::TITLE_MAX_CHARS;
const DESCRIPTION_MAX: usize = galleries::DESCRIPTION_MAX_CHARS;
const ITEM_TITLE_MAX: usize = items::TITLE_MAX_CHARS;
const TAGS_MAX: usize = 30;
const TAG_MAX_CHARS: usize = 40;
const INPUT_MAX: usize = 2_000;
const BULK_MAX: usize = 500;
/// Items in a JSON export.
const EXPORT_MAX: usize = 50_000;
/// Saved results pages are at most this large.
pub const IMPORT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Most jobs a listing returns.
const JOBS_MAX: u32 = 100;

/// An API error: `{"error", "code"}` with a status.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub retry_after: Option<u64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn unauthenticated() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "log in or send an API token (Authorization: Bearer …)",
        )
    }

    pub fn denied(denied: Denied) -> Self {
        let status = if denied == Denied::QuotaExceeded {
            StatusCode::TOO_MANY_REQUESTS
        } else {
            StatusCode::FORBIDDEN
        };
        Self::new(status, denied.code(), denied.to_string())
    }

    pub fn invalid(field: &str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_field",
            format!("{field}: {}", message.into()),
        )
    }

    pub fn not_found(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("no such {what}"),
        )
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<ApiError>() {
            Ok(api) => api,
            Err(error) => {
                tracing::error!("api request failed: {error:#}");
                Self::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "something went wrong",
                )
            }
        }
    }
}

impl From<WebError> for ApiError {
    fn from(error: WebError) -> Self {
        match error {
            WebError::Internal(error) => error.into(),
            WebError::NotFound => Self::not_found("resource"),
            WebError::BadRequest => {
                Self::new(StatusCode::BAD_REQUEST, "bad_request", "bad request")
            }
            WebError::Gone => Self::new(StatusCode::GONE, "gone", "gone"),
            WebError::Moved(_) => Self::new(StatusCode::NOT_FOUND, "moved", "moved"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            Json(json!({"error": self.message, "code": self.code})),
        )
            .into_response();
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(seconds) = self.retry_after {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

type ApiResult = Result<Response, ApiError>;

/// A JSON body whose problems are API errors.
pub struct Body<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(ApiError::new(
                rejection.status(),
                "invalid_json",
                rejection.body_text(),
            )),
        }
    }
}

fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn done(status: StatusCode, value: Value) -> Response {
    let mut response = (status, Json(value)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn ok(value: Value) -> ApiResult {
    Ok(done(StatusCode::OK, value))
}

impl AppState {
    /// Run blocking work; failures become API errors.
    async fn api<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&crate::db::Db) -> anyhow::Result<T> + Send + 'static,
    {
        self.blocking(f).await.map_err(ApiError::from)
    }

    /// Make the public pages notice a write at once.
    fn published(&self) {
        self.cache.refresh(&self.db);
    }
}

// ----- validation -----------------------------------------------------------

fn has_bad_controls(text: &str) -> bool {
    text.chars().any(|c| c.is_control() && !c.is_whitespace())
}

/// A trimmed single or multi-line text of at most `max` characters.
fn text(field: &str, value: &str, max: usize, required: bool) -> Result<String, ApiError> {
    let clean = value.trim();
    if has_bad_controls(clean) {
        return Err(ApiError::invalid(
            field,
            "control characters are not allowed",
        ));
    }
    if required && clean.is_empty() {
        return Err(ApiError::invalid(field, "must not be empty"));
    }
    if clean.chars().count() > max {
        return Err(ApiError::invalid(
            field,
            format!("at most {max} characters"),
        ));
    }
    Ok(clean.to_owned())
}

fn tag_list(field: &str, values: &[String]) -> Result<Vec<String>, ApiError> {
    if values.len() > TAGS_MAX {
        return Err(ApiError::invalid(field, format!("at most {TAGS_MAX} tags")));
    }
    values
        .iter()
        .map(|tag| text(field, tag, TAG_MAX_CHARS, false))
        .filter(|tag| !matches!(tag, Ok(t) if t.is_empty()))
        .collect()
}

fn bounded(field: &str, value: Option<u32>, min: u32, max: u32) -> Result<Option<u32>, ApiError> {
    match value {
        Some(n) if !(min..=max).contains(&n) => {
            Err(ApiError::invalid(field, format!("{min}–{max}")))
        }
        other => Ok(other),
    }
}

fn valid_key(key: &str) -> Result<(), ApiError> {
    if (12..=64).contains(&key.len()) && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(ApiError::not_found("image"))
    }
}

/// A Yandex URL or a search text, checked the way the pipeline reads it.
fn check_input(config: &Config, input: &str) -> Result<String, ApiError> {
    let input = text("input", input, INPUT_MAX, true)?;
    crate::discovery::Source::parse(
        &input,
        &config.archive.domain,
        &config.archive.search.query(),
    )
    .map_err(|error| ApiError::invalid("input", format!("{error:#}")))?;
    Ok(input)
}

fn check_http_url(field: &str, value: &str) -> Result<url::Url, ApiError> {
    let value = text(field, value, INPUT_MAX, true)?;
    let url = url::Url::parse(&value).map_err(|_| ApiError::invalid(field, "not a URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ApiError::invalid(
            field,
            "only plain http(s) URLs are accepted",
        ));
    }
    Ok(url)
}

// ----- loading ---------------------------------------------------------------

fn load_gallery(db: &crate::db::Db, slug: &str) -> anyhow::Result<Gallery> {
    let slug = slug.to_owned();
    db.read(|c| galleries::get_by_slug(c, &slug))?
        .ok_or_else(|| ApiError::not_found("gallery").into())
}

fn load_item(db: &crate::db::Db, gallery: &Gallery, key: &str) -> anyhow::Result<ItemView> {
    let (id, key) = (gallery.id, key.to_owned());
    db.read(|c| items::get_by_key(c, id, &key))?
        .ok_or_else(|| ApiError::not_found("image").into())
}

fn gallery_json(
    conn: &rusqlite::Connection,
    s: &AppState,
    gallery: &Gallery,
) -> anyhow::Result<Value> {
    let dto = gallery_dto(conn, &s.site.origin, gallery)?;
    let mut value = serde_json::to_value(dto)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("status".into(), json!(gallery.status.as_str()));
        object.insert("owner_id".into(), json!(gallery.owner_id));
        object.insert("query".into(), json!(gallery.query));
        object.insert(
            "review_count".into(),
            json!(items::count(conn, gallery.id, ItemStatus::Review)?),
        );
    }
    Ok(value)
}

fn day_start() -> i64 {
    now() - now().rem_euclid(86_400)
}

/// Queue a job after the per-day quota check.
fn enqueue(
    s: &AppState,
    db: &crate::db::Db,
    principal: &Principal,
    kind: JobKind,
    params: Value,
    gallery_id: Option<i64>,
) -> anyhow::Result<Job> {
    let user_id = principal.user_id();
    let job = db.write_quiet(|tx| {
        if let Some(id) = user_id {
            let today = jobs::count_since(tx, id, day_start())?;
            check_quota(principal, today).map_err(ApiError::denied)?;
        }
        jobs::enqueue(
            tx,
            &NewJob {
                kind,
                params,
                gallery_id,
                user_id,
            },
        )
    })?;
    s.jobs.kick();
    Ok(job)
}

/// A job for the API: its gallery and progress, without internal file names.
pub fn job_json(conn: &rusqlite::Connection, job: &Job) -> anyhow::Result<Value> {
    let gallery = match job.gallery_id {
        Some(id) => galleries::get(conn, id)?.map(
            |g| json!({"slug": g.slug, "title": g.title, "path": data::gallery_path(&g.slug)}),
        ),
        None => None,
    };
    let mut params = job.params.clone();
    if let Some(object) = params.as_object_mut() {
        object.remove("file");
    }
    let progress = job.progress.clone();
    Ok(json!({
        "id": job.id,
        "kind": job.kind.as_str(),
        "state": job.state.as_str(),
        "gallery": gallery,
        "user_id": job.user_id,
        "created_at": job.created_at,
        "started_at": job.started_at,
        "finished_at": job.finished_at,
        "attempts": job.attempts,
        "error": job.error,
        "params": params,
        "progress": progress,
        "challenge": progress.get("challenge"),
        "can_retry": matches!(job.state, JobState::Failed | JobState::Cancelled),
    }))
}

// ----- whoami ------------------------------------------------------------------

/// `GET /whoami`
pub async fn whoami(State(s): State<AppState>, principal: Principal) -> ApiResult {
    let user = &principal.user;
    ok(json!({
        "user": {
            "id": principal.user_id(),
            "name": user.name,
            "role": user.role.as_str(),
            "policy": user.policy,
        },
        "via": match principal.via {
            super::authz::Via::Session => "session",
            super::authz::Via::Token => "token",
            super::authz::Via::Local => "local",
        },
        "csrf": principal.csrf,
        "admin_path": s.config.server.admin_path,
        "can": {
            "create": super::authz::may(&principal, Action::Create),
            "collect": super::authz::may(&principal, Action::Collect),
            "upload": super::authz::may(&principal, Action::Upload),
            "edit": super::authz::may(&principal, Action::Edit),
            "move": super::authz::may(&principal, Action::Move),
            "delete": super::authz::may(&principal, Action::Delete),
            "export": super::authz::may(&principal, Action::Export),
            "jobs": super::authz::may(&principal, Action::Jobs),
            "admin": principal.is_admin(),
        },
    }))
}

// ----- galleries ---------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateGallery {
    /// A search text or a Yandex Images URL.
    input: String,
    limit: Option<u32>,
    max_pages: Option<u32>,
    title: Option<String>,
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    status: Option<GalleryStatus>,
    /// The name of the owning user (admins only); the caller by default.
    owner: Option<String>,
    /// The gallery's slug; generated from the title when absent.
    slug: Option<String>,
    /// What to do when `slug` is taken; ignored without `slug`.
    #[serde(default)]
    if_exists: IfExists,
}

/// The policy of `POST /galleries` for a slug that is already in use.
#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum IfExists {
    /// 409 `gallery_exists`.
    #[default]
    Error,
    /// Enqueue a collect job into the existing gallery (needs `collect` on it).
    Collect,
}

/// A slug as the slug module writes it (trimmed; `slugify` leaves it unchanged).
fn valid_slug(wanted: &str) -> Result<String, ApiError> {
    let wanted = wanted.trim();
    if wanted.is_empty() || crate::slug::slugify(wanted) != wanted {
        return Err(ApiError::invalid(
            "slug",
            format!(
                "lowercase letters, digits and '-' only, at most {} bytes",
                crate::slug::MAX_SLUG_BYTES
            ),
        ));
    }
    Ok(wanted.to_owned())
}

fn job_options(limit: Option<u32>, max_pages: Option<u32>) -> Result<Value, ApiError> {
    let limit = bounded("limit", limit, 1, 100_000)?;
    let max_pages = bounded("max_pages", max_pages, 1, 1_000)?;
    let mut params = serde_json::Map::new();
    if let Some(limit) = limit {
        params.insert("limit".into(), json!(limit));
    }
    if let Some(max_pages) = max_pages {
        params.insert("max_pages".into(), json!(max_pages));
    }
    Ok(Value::Object(params))
}

fn merged(mut base: Value, extra: Value) -> Value {
    if let (Some(a), Some(b)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in b {
            a.insert(key.clone(), value.clone());
        }
    }
    base
}

/// `POST /galleries`: a new gallery filled by a `search` job. With `slug` and
/// `if_exists: "collect"` an existing gallery gets the job instead (idempotent
/// runs); the default policy answers 409 `gallery_exists`.
pub async fn create_gallery(
    State(s): State<AppState>,
    principal: Principal,
    Body(body): Body<CreateGallery>,
) -> ApiResult {
    let slug = body.slug.as_deref().map(valid_slug).transpose()?;
    let reuse = slug.is_some() && body.if_exists == IfExists::Collect;
    // Reusing a gallery needs only `collect` (checked on that gallery below);
    // creating one needs `create` as well.
    if !reuse {
        authorize(&principal, Action::Create, &Target::Nothing).map_err(ApiError::denied)?;
    }
    authorize(&principal, Action::Collect, &Target::Nothing).map_err(ApiError::denied)?;
    let input = check_input(&s.config, &body.input)?;
    let options = job_options(body.limit, body.max_pages)?;
    let title = body
        .title
        .as_deref()
        .map(|t| text("title", t, TITLE_MAX, true))
        .transpose()?;
    let description = body
        .description
        .as_deref()
        .map(|t| text("description", t, DESCRIPTION_MAX, false))
        .transpose()?;
    let tag_names = tag_list("tags", &body.tags)?;
    if body.owner.is_some() && !principal.is_admin() {
        return Err(ApiError::denied(Denied::AdminOnly));
    }
    let owner = body.owner.clone();
    let config = s.config.clone();
    let status = body.status;
    let state = s.clone();
    let who = principal.clone();
    let (gallery, job, created) = s
        .api(move |db| {
            let owner_id = match &owner {
                Some(name) => Some(
                    db.read(|c| users::get_by_name(c, name))?
                        .ok_or_else(|| ApiError::invalid("owner", "no such user"))?
                        .id,
                ),
                None => who.user_id(),
            };
            if let Some(id) = who.user_id() {
                let today = db.read(|c| jobs::count_since(c, id, day_start()))?;
                check_quota(&who, today).map_err(ApiError::denied)?;
            }
            // The slug is taken: either refuse or collect into that gallery.
            let existing = |gallery: Gallery| -> anyhow::Result<(Value, Value, bool)> {
                if !reuse {
                    return Err(ApiError::conflict(
                        "gallery_exists",
                        "a gallery with this slug exists; use if_exists \"collect\" to add to it",
                    )
                    .into());
                }
                authorize(&who, Action::Collect, &Target::Gallery(&gallery))
                    .map_err(ApiError::denied)?;
                let params = merged(json!({"input": input}), options.clone());
                let job = enqueue(&state, db, &who, JobKind::Search, params, Some(gallery.id))?;
                let value = db.read(|c| gallery_json(c, &state, &gallery))?;
                let job = db.read(|c| job_json(c, &job))?;
                Ok((value, job, false))
            };
            if let Some(slug) = &slug
                && let Some(gallery) = db.read(|c| galleries::get_by_slug(c, slug))?
            {
                return existing(gallery);
            }
            if reuse {
                // The slug looked free, so this is a creation after all.
                authorize(&who, Action::Create, &Target::Nothing).map_err(ApiError::denied)?;
            }
            let (gallery, fresh) =
                crate::create_gallery_for_input(db, &config, &input, slug.as_deref(), owner_id)?;
            if !fresh {
                // Lost a race for the slug to a concurrent request.
                return existing(gallery);
            }
            let gallery = db.write(|tx| {
                galleries::update(
                    tx,
                    gallery.id,
                    &GalleryPatch {
                        title,
                        description,
                        status,
                        tags: (!tag_names.is_empty()).then_some(tag_names),
                        ..GalleryPatch::default()
                    },
                )?
                .context("the gallery vanished")
            })?;
            let params = merged(json!({"input": input}), options);
            let job = enqueue(&state, db, &who, JobKind::Search, params, Some(gallery.id))?;
            let value = db.read(|c| gallery_json(c, &state, &gallery))?;
            let job = db.read(|c| job_json(c, &job))?;
            state.published();
            Ok((value, job, true))
        })
        .await?;
    Ok(done(
        StatusCode::ACCEPTED,
        json!({"gallery": gallery, "job": job, "created": created}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectMore {
    input: Option<String>,
    limit: Option<u32>,
    max_pages: Option<u32>,
}

/// `POST /galleries/{slug}/collect`
pub async fn collect_more(
    State(s): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
    Body(body): Body<CollectMore>,
) -> ApiResult {
    let options = job_options(body.limit, body.max_pages)?;
    let state = s.clone();
    let who = principal.clone();
    let (gallery, job) = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            authorize(&who, Action::Collect, &Target::Gallery(&gallery))
                .map_err(ApiError::denied)?;
            let input = match body.input.as_deref() {
                Some(input) => check_input(&state.config, input)?,
                None => {
                    let fallback = gallery
                        .source_url
                        .clone()
                        .filter(|u| !u.is_empty())
                        .unwrap_or_else(|| gallery.query.clone());
                    if fallback.trim().is_empty() {
                        return Err(ApiError::invalid(
                            "input",
                            "the gallery has no search; give one",
                        )
                        .into());
                    }
                    check_input(&state.config, &fallback)?
                }
            };
            let params = merged(json!({"input": input}), options);
            let job = enqueue(&state, db, &who, JobKind::Search, params, Some(gallery.id))?;
            let job = db.read(|c| job_json(c, &job))?;
            Ok((gallery.slug, job))
        })
        .await?;
    Ok(done(
        StatusCode::ACCEPTED,
        json!({"gallery": gallery, "job": job}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimilarBody {
    limit: Option<u32>,
    max_pages: Option<u32>,
    /// A Yandex viewer or similar-results URL to use instead of the automatic search.
    results_url: Option<String>,
}

/// `POST /galleries/{slug}/items/{key}/similar`
pub async fn similar(
    State(s): State<AppState>,
    principal: Principal,
    Path((slug, key)): Path<(String, String)>,
    Body(body): Body<SimilarBody>,
) -> ApiResult {
    valid_key(&key)?;
    let options = job_options(body.limit, body.max_pages)?;
    let results_url = body
        .results_url
        .as_deref()
        .map(|u| check_http_url("results_url", u).map(|u| u.to_string()))
        .transpose()?;
    let state = s.clone();
    let who = principal.clone();
    let job = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            authorize(&who, Action::Collect, &Target::Gallery(&gallery))
                .map_err(ApiError::denied)?;
            let view = load_item(db, &gallery, &key)?;
            let mut params = merged(json!({"key": view.item.key}), options);
            if let Some(url) = results_url {
                params["results_url"] = json!(url);
            }
            let job = enqueue(&state, db, &who, JobKind::Similar, params, Some(gallery.id))?;
            db.read(|c| job_json(c, &job))
        })
        .await?;
    Ok(done(StatusCode::ACCEPTED, json!({"job": job})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditGallery {
    title: Option<String>,
    description: Option<String>,
    slug: Option<String>,
    tags: Option<Vec<String>>,
    status: Option<GalleryStatus>,
    /// An image key, or `null` for the first public image.
    #[serde(default, deserialize_with = "double_option")]
    cover: Option<Option<String>>,
}

/// `PATCH /galleries/{slug}`
pub async fn edit_gallery(
    State(s): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
    Body(body): Body<EditGallery>,
) -> ApiResult {
    let title = body
        .title
        .as_deref()
        .map(|t| text("title", t, TITLE_MAX, true))
        .transpose()?;
    let description = body
        .description
        .as_deref()
        .map(|t| text("description", t, DESCRIPTION_MAX, false))
        .transpose()?;
    let tag_names = body
        .tags
        .as_deref()
        .map(|t| tag_list("tags", t))
        .transpose()?;
    let new_slug = match body.slug.as_deref() {
        Some(wanted) => Some(valid_slug(wanted)?),
        None => None,
    };
    if let Some(Some(key)) = &body.cover {
        valid_key(key).map_err(|_| ApiError::invalid("cover", "not an image key"))?;
    }
    let state = s.clone();
    let who = principal.clone();
    let cover = body.cover.clone();
    let status = body.status;
    let value = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            authorize(&who, Action::Edit, &Target::Gallery(&gallery)).map_err(ApiError::denied)?;
            let cover_item_id = match cover {
                None => None,
                Some(None) => Some(None),
                Some(Some(key)) => {
                    let view = db
                        .read(|c| items::get_by_key(c, gallery.id, &key))?
                        .filter(|v| v.item.status == ItemStatus::Keep)
                        .ok_or_else(|| {
                            ApiError::invalid("cover", "not a public image of this gallery")
                        })?;
                    Some(Some(view.item.id))
                }
            };
            let updated = db.write(|tx| {
                if let Some(wanted) = &new_slug
                    && *wanted != gallery.slug
                    && galleries::get_by_slug(tx, wanted)?.is_some()
                {
                    return Err(
                        ApiError::conflict("slug_taken", "another gallery uses this slug").into(),
                    );
                }
                galleries::update(
                    tx,
                    gallery.id,
                    &GalleryPatch {
                        slug: new_slug,
                        title,
                        description,
                        status,
                        tags: tag_names,
                        cover_item_id,
                    },
                )?
                .context("the gallery vanished")
            })?;
            let value = db.read(|c| gallery_json(c, &state, &updated))?;
            state.published();
            Ok(value)
        })
        .await?;
    ok(json!({"gallery": value}))
}

/// `DELETE /galleries/{slug}`
pub async fn delete_gallery(
    State(s): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
) -> ApiResult {
    let state = s.clone();
    s.api(move |db| {
        let gallery = load_gallery(db, &slug)?;
        authorize(&principal, Action::Delete, &Target::Gallery(&gallery))
            .map_err(ApiError::denied)?;
        // Deleting the whole gallery must not outflank the date bounds on its items.
        let policy = &principal.user.policy;
        if !principal.is_admin() && (policy.added_after.is_some() || policy.added_before.is_some())
        {
            let outside: i64 = db.read(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM items WHERE gallery_id = ?1
                       AND (added_at < COALESCE(?2, -9223372036854775808)
                            OR added_at >= COALESCE(?3, 9223372036854775807))",
                    rusqlite::params![gallery.id, policy.added_after, policy.added_before],
                    |row| row.get(0),
                )?)
            })?;
            if outside > 0 {
                return Err(ApiError::denied(Denied::DateBounds).into());
            }
        }
        let media = MediaStore::new(db.dir());
        galleries::delete_with_media(db, &media, gallery.id)?;
        state.published();
        Ok(())
    })
    .await?;
    ok(json!({"deleted": true}))
}

/// `GET /galleries/{slug}/export`: the gallery as a JSON download.
pub async fn export_gallery(
    State(s): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
) -> ApiResult {
    let state = s.clone();
    let (file, body) = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            authorize(&principal, Action::Export, &Target::Gallery(&gallery)).map_err(ApiError::denied)?;
            db.read(|c| {
                let tag_names: Vec<String> = tags::gallery_tags(c, gallery.id)?
                    .into_iter()
                    .map(|t| t.name)
                    .collect();
                let mut rows = Vec::new();
                let mut truncated = false;
                let mut offset = 0u32;
                loop {
                    let page = items::list(c, gallery.id, None, Page::new(offset, 500))?;
                    for view in &page.items {
                        let item_tags: Vec<String> = tags::item_tags(c, view.item.id)?
                            .into_iter()
                            .map(|(t, _)| t.name)
                            .collect();
                        rows.push(json!({
                            "key": view.item.key,
                            "status": view.item.status.as_str(),
                            "position": view.item.position,
                            "added_at": view.item.added_at,
                            "title": view.item.title,
                            "alt": view.item.alt,
                            "description": view.item.description,
                            "tags": item_tags,
                            "origin_url": view.item.origin_url,
                            "page_url": view.item.page_url,
                            "page_title": view.item.page_title,
                            "page_domain": view.item.page_domain,
                            "snippet": view.item.snippet,
                            "listing_url": view.item.listing_url,
                            "query": view.item.query,
                            "image": {
                                "sha256": view.image.sha256,
                                "mime": view.image.mime,
                                "width": view.image.width,
                                "height": view.image.height,
                                "bytes": view.image.bytes,
                                "path": view.image.media_path().ok().map(|p| format!("/{p}")),
                                "ai": {
                                    "title": view.image.ai.title,
                                    "alt": view.image.ai.alt,
                                    "description": view.image.ai.description,
                                },
                            },
                        }));
                    }
                    if !page.has_more {
                        break;
                    }
                    if rows.len() >= EXPORT_MAX {
                        truncated = true;
                        break;
                    }
                    offset += 500;
                }
                let value = json!({
                    "version": 1,
                    "site": state.site.origin,
                    "exported_at": now(),
                    "truncated": truncated,
                    "gallery": {
                        "slug": gallery.slug,
                        "title": gallery.title,
                        "description": gallery.description,
                        "status": gallery.status.as_str(),
                        "query": gallery.query,
                        "source_url": gallery.source_url,
                        "tags": tag_names,
                        "created_at": gallery.created_at,
                        "updated_at": gallery.updated_at,
                        "url": format!("{}{}", state.site.origin, data::gallery_path(&gallery.slug)),
                    },
                    "items": rows,
                });
                Ok((gallery.slug.clone(), serde_json::to_vec_pretty(&value)?))
            })
        })
        .await?;
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!(
        "attachment; filename=\"gallery.json\"; filename*=UTF-8''{}.json",
        pct(&file)
    )) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `POST /galleries/{slug}/enrich`
pub async fn enrich_gallery(
    State(s): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
) -> ApiResult {
    start_enrich(&s, principal, slug, None).await
}

/// `POST /galleries/{slug}/items/{key}/enrich`
pub async fn enrich_item(
    State(s): State<AppState>,
    principal: Principal,
    Path((slug, key)): Path<(String, String)>,
) -> ApiResult {
    valid_key(&key)?;
    start_enrich(&s, principal, slug, Some(key)).await
}

async fn start_enrich(
    s: &AppState,
    principal: Principal,
    slug: String,
    key: Option<String>,
) -> ApiResult {
    if !s.config.enrich.enabled {
        return Err(ApiError::conflict(
            "enrich_disabled",
            "AI enrichment is not enabled (enrich.enabled)",
        ));
    }
    let state = s.clone();
    let job = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            let view = match &key {
                Some(key) => Some(load_item(db, &gallery, key)?),
                None => None,
            };
            let target = match &view {
                Some(view) => Target::Item {
                    gallery: &gallery,
                    added_at: view.item.added_at,
                },
                None => Target::Gallery(&gallery),
            };
            authorize(&principal, Action::Edit, &target).map_err(ApiError::denied)?;
            if let Some(view) = &view {
                // The picture is queued again, so its text is regenerated.
                db.write_quiet(|tx| {
                    tx.execute(
                        "UPDATE images SET ai_status = 'pending' WHERE id = ?1 AND ai_status IN ('none', 'failed', 'done')",
                        [view.image.id],
                    )?;
                    Ok(())
                })?;
            }
            let job = enqueue(&state, db, &principal, JobKind::Enrich, json!({"retry_failed": key.is_some()}), Some(gallery.id))?;
            db.read(|c| job_json(c, &job))
        })
        .await?;
    Ok(done(StatusCode::ACCEPTED, json!({"job": job})))
}

// ----- items ---------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditItem {
    #[serde(default, deserialize_with = "double_option")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    alt: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    description: Option<Option<String>>,
    tags: Option<Vec<String>>,
    status: Option<ItemStatus>,
}

fn optional_text(
    field: &str,
    value: &Option<Option<String>>,
    max: usize,
) -> Result<Option<Option<String>>, ApiError> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(text_value)) => {
            let clean = text(field, text_value, max, false)?;
            Ok(Some((!clean.is_empty()).then_some(clean)))
        }
    }
}

/// `PATCH /galleries/{slug}/items/{key}`
pub async fn edit_item(
    State(s): State<AppState>,
    principal: Principal,
    Path((slug, key)): Path<(String, String)>,
    Body(body): Body<EditItem>,
) -> ApiResult {
    valid_key(&key)?;
    let patch = ItemPatch {
        title: optional_text("title", &body.title, ITEM_TITLE_MAX)?,
        alt: optional_text("alt", &body.alt, ITEM_TITLE_MAX)?,
        description: optional_text("description", &body.description, DESCRIPTION_MAX)?,
        tags: body
            .tags
            .as_deref()
            .map(|t| tag_list("tags", t))
            .transpose()?,
        status: body.status,
    };
    let state = s.clone();
    let value = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            let view = load_item(db, &gallery, &key)?;
            let target = Target::Item {
                gallery: &gallery,
                added_at: view.item.added_at,
            };
            let text_change = patch.title.is_some()
                || patch.alt.is_some()
                || patch.description.is_some()
                || patch.tags.is_some();
            let status_change = patch.status.is_some_and(|st| st != view.item.status);
            if text_change || !status_change {
                authorize(&principal, Action::Edit, &target).map_err(ApiError::denied)?;
            }
            if status_change {
                authorize(&principal, Action::Move, &target).map_err(ApiError::denied)?;
            }
            let updated = db
                .write(|tx| items::update(tx, view.item.id, &patch))?
                .context("the image vanished")?;
            let gallery = load_gallery(db, &gallery.slug)?;
            let dto = data::item_dto(&state.site.origin, &updated, &gallery.slug, &gallery.title);
            state.published();
            Ok(json!({"item": dto, "status": updated.item.status.as_str()}))
        })
        .await?;
    ok(value)
}

/// `DELETE /galleries/{slug}/items/{key}`
pub async fn delete_item(
    State(s): State<AppState>,
    principal: Principal,
    Path((slug, key)): Path<(String, String)>,
) -> ApiResult {
    valid_key(&key)?;
    let state = s.clone();
    s.api(move |db| {
        let gallery = load_gallery(db, &slug)?;
        let view = load_item(db, &gallery, &key)?;
        authorize(
            &principal,
            Action::Delete,
            &Target::Item {
                gallery: &gallery,
                added_at: view.item.added_at,
            },
        )
        .map_err(ApiError::denied)?;
        let media = MediaStore::new(db.dir());
        items::delete_with_media(db, &media, view.item.id)?;
        state.published();
        Ok(())
    })
    .await?;
    ok(json!({"deleted": true}))
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BulkAction {
    Keep,
    Review,
    Move,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bulk {
    keys: Vec<String>,
    action: BulkAction,
    /// The target gallery's slug for `move`.
    to_gallery: Option<String>,
}

/// `POST /galleries/{slug}/items/bulk`: keep, review, move or delete several images.
pub async fn bulk(
    State(s): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
    Body(body): Body<Bulk>,
) -> ApiResult {
    if body.keys.is_empty() || body.keys.len() > BULK_MAX {
        return Err(ApiError::invalid(
            "keys",
            format!("1–{BULK_MAX} image keys"),
        ));
    }
    for key in &body.keys {
        valid_key(key).map_err(|_| ApiError::invalid("keys", "not an image key"))?;
    }
    if body.action == BulkAction::Move && body.to_gallery.is_none() {
        return Err(ApiError::invalid("to_gallery", "needed to move images"));
    }
    let state = s.clone();
    let value = s
        .api(move |db| {
            let gallery = load_gallery(db, &slug)?;
            let action = body.action;
            let target_gallery = match (&body.to_gallery, action) {
                (Some(to), BulkAction::Move) => {
                    let target = load_gallery(db, to).map_err(|_| {
                        anyhow::Error::from(ApiError::invalid("to_gallery", "no such gallery"))
                    })?;
                    authorize(&principal, Action::Move, &Target::Gallery(&target))
                        .map_err(ApiError::denied)?;
                    Some(target)
                }
                _ => None,
            };
            let needed = match action {
                BulkAction::Delete => Action::Delete,
                _ => Action::Move,
            };
            authorize(&principal, needed, &Target::Gallery(&gallery)).map_err(ApiError::denied)?;
            let mut seen = BTreeSet::new();
            let keys: Vec<&String> = body
                .keys
                .iter()
                .filter(|k| seen.insert((*k).clone()))
                .collect();
            let mut changed: Vec<String> = Vec::new();
            let mut skipped: Vec<Value> = Vec::new();
            let mut orphans = Vec::new();
            db.write(|tx| {
                for key in keys {
                    let Some(view) = items::get_by_key(tx, gallery.id, key)? else {
                        skipped.push(json!({"key": key, "code": "not_found"}));
                        continue;
                    };
                    let target = Target::Item {
                        gallery: &gallery,
                        added_at: view.item.added_at,
                    };
                    if let Err(denied) = authorize(&principal, needed, &target) {
                        skipped.push(json!({"key": key, "code": denied.code()}));
                        continue;
                    }
                    match action {
                        BulkAction::Keep | BulkAction::Review => {
                            let status = if action == BulkAction::Keep {
                                ItemStatus::Keep
                            } else {
                                ItemStatus::Review
                            };
                            items::update(
                                tx,
                                view.item.id,
                                &ItemPatch {
                                    status: Some(status),
                                    ..ItemPatch::default()
                                },
                            )?;
                        }
                        BulkAction::Move => {
                            let target = target_gallery.as_ref().context("no target gallery")?;
                            items::move_to_gallery(tx, view.item.id, target.id)?;
                        }
                        BulkAction::Delete => {
                            if let Some(deleted) = items::delete(tx, view.item.id)?
                                && let Some(orphan) = deleted.orphan
                            {
                                orphans.push(orphan);
                            }
                        }
                    }
                    changed.push(key.clone());
                }
                Ok(())
            })?;
            let media = MediaStore::new(db.dir());
            for orphan in &orphans {
                media.remove(orphan)?;
            }
            state.published();
            Ok(json!({"done": changed.len(), "keys": changed, "skipped": skipped}))
        })
        .await?;
    ok(value)
}

// ----- uploads (search by image) ------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadByUrl {
    url: String,
    #[serde(flatten)]
    common: UploadCommon,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct UploadCommon {
    /// An existing gallery; a new one is created without it.
    gallery: Option<String>,
    title: Option<String>,
    limit: Option<u32>,
    max_pages: Option<u32>,
    status: Option<GalleryStatus>,
}

fn multipart_error(error: MultipartError) -> ApiError {
    ApiError::new(
        error.status(),
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            "too_large"
        } else {
            "invalid_multipart"
        },
        error.body_text(),
    )
}

/// Read a form field of at most `max` bytes.
async fn small_field(
    field: axum::extract::multipart::Field<'_>,
    max: usize,
) -> Result<String, ApiError> {
    let name = field.name().unwrap_or("").to_owned();
    let bytes = field.bytes().await.map_err(multipart_error)?;
    if bytes.len() > max {
        return Err(ApiError::invalid(&name, "too long"));
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| ApiError::invalid(&name, "not UTF-8"))
}

fn parse_number(field: &str, value: &str) -> Result<u32, ApiError> {
    value
        .trim()
        .parse()
        .map_err(|_| ApiError::invalid(field, "not a number"))
}

/// Download a picture for "search by image": only public addresses, bounded size.
fn fetch_image(config: &Config, url: &url::Url) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let pool = crate::net::ClientPool::shared(config)?;
    let max = config.archive.max_image_bytes();
    let (status, bytes) = pool
        .fetch(
            crate::net::Scope::Original,
            None,
            url,
            &|client| client.get(url.clone()),
            &|response| {
                let status = response.status();
                if !status.is_success() {
                    return Ok((status, Vec::new()));
                }
                anyhow::ensure!(
                    response
                        .content_length()
                        .is_none_or(|len| len <= max as u64),
                    "the picture is larger than {} MiB",
                    config.archive.max_image_mib
                );
                let mut bytes = Vec::new();
                response.take(max as u64 + 1).read_to_end(&mut bytes)?;
                anyhow::ensure!(
                    bytes.len() <= max,
                    "the picture is larger than {} MiB",
                    config.archive.max_image_mib
                );
                Ok((status, bytes))
            },
            &|(status, _)| {
                (*status == StatusCode::TOO_MANY_REQUESTS)
                    .then_some(crate::net::Failure::RateLimited)
            },
        )
        .map_err(|error| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "fetch_failed",
                format!("{error:#}"),
            )
        })?;
    if !status.is_success() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "fetch_failed",
            format!("the server answered HTTP {status}"),
        )
        .into());
    }
    Ok(bytes)
}

struct Picked {
    bytes: Vec<u8>,
    name: String,
    common: UploadCommon,
    tags: Vec<String>,
}

/// `POST /uploads`: search by image. Multipart (`file` plus optional `gallery`,
/// `title`, `limit`, `max_pages`, `status`) or JSON (`{url, …}`); the picture is stored
/// on disk and a `upload` job searches for similar images.
pub async fn upload(State(s): State<AppState>, principal: Principal, req: Request) -> ApiResult {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let max = s.config.archive.max_image_bytes();
    let picked = if content_type.starts_with("multipart/form-data") {
        let mut multipart = Multipart::from_request(req, &s)
            .await
            .map_err(|rejection| {
                ApiError::new(
                    rejection.status(),
                    "invalid_multipart",
                    rejection.body_text(),
                )
            })?;
        let mut bytes: Option<Vec<u8>> = None;
        let mut name = String::from("picture");
        let mut common = UploadCommon::default();
        let mut tags = Vec::new();
        while let Some(mut field) = multipart.next_field().await.map_err(multipart_error)? {
            let field_name = field.name().unwrap_or("").to_owned();
            match field_name.as_str() {
                "file" => {
                    if bytes.is_some() {
                        return Err(ApiError::invalid("file", "send one picture"));
                    }
                    if let Some(file_name) = field.file_name() {
                        name = file_name.to_owned();
                    }
                    let mut data = Vec::new();
                    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                        if data.len() + chunk.len() > max {
                            return Err(ApiError::new(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                "too_large",
                                format!(
                                    "the picture is larger than {} MiB",
                                    s.config.archive.max_image_mib
                                ),
                            ));
                        }
                        data.extend_from_slice(&chunk);
                    }
                    bytes = Some(data);
                }
                "gallery" => common.gallery = Some(small_field(field, 200).await?),
                "title" => common.title = Some(small_field(field, 1_000).await?),
                "limit" => {
                    common.limit = Some(parse_number("limit", &small_field(field, 12).await?)?)
                }
                "max_pages" => {
                    common.max_pages =
                        Some(parse_number("max_pages", &small_field(field, 12).await?)?);
                }
                "status" => {
                    let value = small_field(field, 12).await?;
                    common.status = Some(
                        value
                            .parse()
                            .map_err(|_| ApiError::invalid("status", "public or hidden"))?,
                    );
                }
                "tags" => tags.push(small_field(field, 200).await?),
                _ => return Err(ApiError::invalid(&field_name, "unknown field")),
            }
        }
        let bytes = bytes.ok_or_else(|| ApiError::invalid("file", "a picture is required"))?;
        Picked {
            bytes,
            name,
            common,
            tags,
        }
    } else if content_type.starts_with("application/json") {
        let Body(body) = Body::<UploadByUrl>::from_request(req, &s).await?;
        let url = check_http_url("url", &body.url)?;
        let config = s.config.clone();
        let target = url.clone();
        let bytes = s.api(move |_| fetch_image(&config, &target)).await?;
        let name = url
            .path_segments()
            .and_then(|mut parts| parts.next_back().map(str::to_owned))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "picture".into());
        Picked {
            bytes,
            name,
            common: body.common,
            tags: Vec::new(),
        }
    } else {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "send multipart/form-data with a file, or JSON with a url",
        ));
    };
    let Picked {
        bytes,
        name,
        common,
        tags: tag_names,
    } = picked;
    let options = job_options(common.limit, common.max_pages)?;
    let title = common
        .title
        .as_deref()
        .map(|t| text("title", t, TITLE_MAX, true))
        .transpose()?;
    let tag_names = tag_list("tags", &tag_names)?;
    let gallery_slug = common.gallery.clone();
    let status = common.status;
    let state = s.clone();
    let (gallery, job) = s
        .api(move |db| {
            let existing = match &gallery_slug {
                Some(slug) => Some(load_gallery(db, slug)?),
                None => None,
            };
            match &existing {
                Some(gallery) => {
                    authorize(&principal, Action::Upload, &Target::Gallery(gallery))
                        .map_err(ApiError::denied)?;
                }
                None => {
                    authorize(&principal, Action::Create, &Target::Nothing)
                        .map_err(ApiError::denied)?;
                    authorize(&principal, Action::Upload, &Target::Nothing)
                        .map_err(ApiError::denied)?;
                }
            }
            // Only real pictures are stored.
            crate::media::process(
                &bytes,
                &FileRules::default(),
                crate::archive::process_options(&state.config),
            )
            .map_err(|_| {
                ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "not_an_image",
                    "the file is not a supported picture (JPEG, PNG, GIF, WebP or BMP)",
                )
            })?;
            let dir = upload_dir(db.dir());
            std::fs::create_dir_all(&dir).context("create the uploads directory")?;
            let stored = format!("{}.bin", random_hex()?);
            std::fs::write(dir.join(&stored), &bytes).context("store the picture")?;
            let created = (|| {
                let gallery = match existing {
                    Some(gallery) => gallery,
                    None => {
                        let title = title.clone().unwrap_or_else(|| {
                            let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
                            if stem.trim().is_empty() {
                                "Search by image".to_owned()
                            } else {
                                stem.chars().take(TITLE_MAX).collect()
                            }
                        });
                        db.write(|tx| {
                            let gallery = galleries::create(
                                tx,
                                &NewGallery {
                                    status: status.unwrap_or(GalleryStatus::Public),
                                    owner_id: principal.user_id(),
                                    ..NewGallery::new(title)
                                },
                            )?;
                            if tag_names.is_empty() {
                                Ok(gallery)
                            } else {
                                galleries::update(
                                    tx,
                                    gallery.id,
                                    &GalleryPatch {
                                        tags: Some(tag_names),
                                        ..GalleryPatch::default()
                                    },
                                )?
                                .context("the gallery vanished")
                            }
                        })?
                    }
                };
                let params = merged(
                    json!({"file": stored, "name": name.chars().take(100).collect::<String>()}),
                    options,
                );
                let job = enqueue(
                    &state,
                    db,
                    &principal,
                    JobKind::Upload,
                    params,
                    Some(gallery.id),
                )?;
                Ok::<_, anyhow::Error>((gallery, job))
            })();
            let (gallery, job) = match created {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = std::fs::remove_file(dir.join(&stored));
                    return Err(error);
                }
            };
            let value = db.read(|c| gallery_json(c, &state, &gallery))?;
            let job = db.read(|c| job_json(c, &job))?;
            state.published();
            Ok((value, job))
        })
        .await?;
    Ok(done(
        StatusCode::ACCEPTED,
        json!({"gallery": gallery, "job": job}),
    ))
}

// ----- jobs ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct JobsQuery {
    state: Option<String>,
    /// `1` lists unfinished jobs only.
    active: Option<String>,
    page: Option<u32>,
}

/// Jobs the principal may see, newest first.
fn visible_jobs(
    conn: &rusqlite::Connection,
    principal: &Principal,
    jobs_list: Vec<Job>,
) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::new();
    for job in &jobs_list {
        let gallery = match job.gallery_id {
            Some(id) => galleries::get(conn, id)?,
            None => None,
        };
        let target = Target::Job {
            user_id: job.user_id,
            gallery: gallery.as_ref(),
        };
        if authorize(principal, Action::Jobs, &target).is_ok() {
            out.push(job_json(conn, job)?);
        }
    }
    Ok(out)
}

/// `GET /jobs?state=&active=1&page=`
pub async fn list_jobs(
    State(s): State<AppState>,
    principal: Principal,
    Query(query): Query<JobsQuery>,
) -> ApiResult {
    authorize(&principal, Action::Jobs, &Target::Nothing).map_err(ApiError::denied)?;
    let state: Option<JobState> = match query.state.as_deref().filter(|v| !v.is_empty()) {
        Some(text) => Some(
            text.parse()
                .map_err(|_| ApiError::invalid("state", "not a job state"))?,
        ),
        None => None,
    };
    let active = query.active.as_deref() == Some("1");
    let page = query.page.unwrap_or(1).clamp(1, 1_000);
    let (items_json, has_more) = s
        .api(move |db| {
            db.read(|c| {
                let (rows, more) = if active {
                    (jobs::active(c)?, false)
                } else {
                    let listing = jobs::list(c, state, Page::numbered(page, JOBS_MAX))?;
                    (listing.items, listing.has_more)
                };
                Ok((visible_jobs(c, &principal, rows)?, more))
            })
        })
        .await?;
    let waiting = items_json
        .iter()
        .filter(|j| j["state"] == "verifying")
        .count();
    ok(json!({
        "page": page,
        "has_more": has_more,
        "items": items_json,
        "waiting_for_captcha": waiting,
    }))
}

/// Load a job and check that the principal may control it.
fn controllable(db: &crate::db::Db, principal: &Principal, id: i64) -> anyhow::Result<Job> {
    let (job, gallery) = db.read(|c| {
        let job = jobs::get(c, id)?.ok_or_else(|| ApiError::not_found("job"))?;
        let gallery = match job.gallery_id {
            Some(g) => galleries::get(c, g)?,
            None => None,
        };
        Ok((job, gallery))
    })?;
    authorize(
        principal,
        Action::Jobs,
        &Target::Job {
            user_id: job.user_id,
            gallery: gallery.as_ref(),
        },
    )
    .map_err(ApiError::denied)?;
    Ok(job)
}

/// `GET /jobs/{id}`
pub async fn job_detail(
    State(s): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult {
    let value = s
        .api(move |db| {
            let job = controllable(db, &principal, id)?;
            db.read(|c| job_json(c, &job))
        })
        .await?;
    ok(json!({"job": value}))
}

#[derive(Clone, Copy)]
pub enum JobCommand {
    Stop,
    Continue,
    Retry,
    Cancel,
}

async fn job_command(s: AppState, principal: Principal, id: i64, command: JobCommand) -> ApiResult {
    let state = s.clone();
    let value = s
        .api(move |db| {
            let job = controllable(db, &principal, id)?;
            match command {
                JobCommand::Stop => {
                    if job.state == JobState::Queued {
                        if !db.write_quiet(|tx| jobs::cancel_queued(tx, id))? {
                            return Err(ApiError::conflict(
                                "not_active",
                                "the job already started",
                            )
                            .into());
                        }
                    } else if !state.jobs.stop(id) {
                        return Err(
                            ApiError::conflict("not_active", "the job is not running").into()
                        );
                    }
                }
                JobCommand::Cancel => {
                    if !db.write_quiet(|tx| jobs::cancel_queued(tx, id))? {
                        return Err(ApiError::conflict(
                            "not_queued",
                            "only queued jobs can be cancelled",
                        )
                        .into());
                    }
                }
                JobCommand::Continue => {
                    if job.state != JobState::Verifying || !state.jobs.answer(id, Answer::Continue)
                    {
                        return Err(ApiError::conflict(
                            "not_waiting",
                            "the job is not waiting for a CAPTCHA",
                        )
                        .into());
                    }
                }
                JobCommand::Retry => {
                    if !db.write_quiet(|tx| jobs::requeue(tx, id))? {
                        return Err(ApiError::conflict(
                            "not_retryable",
                            "only failed or cancelled jobs can be retried",
                        )
                        .into());
                    }
                    state.jobs.kick();
                }
            }
            let job = db.read(|c| jobs::get(c, id))?.context("the job vanished")?;
            db.read(|c| job_json(c, &job))
        })
        .await?;
    ok(json!({"job": value}))
}

/// `POST /jobs/{id}/stop`
pub async fn stop_job(State(s): State<AppState>, p: Principal, Path(id): Path<i64>) -> ApiResult {
    job_command(s, p, id, JobCommand::Stop).await
}

/// `POST /jobs/{id}/continue`
pub async fn continue_job(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult {
    job_command(s, p, id, JobCommand::Continue).await
}

/// `POST /jobs/{id}/retry`
pub async fn retry_job(State(s): State<AppState>, p: Principal, Path(id): Path<i64>) -> ApiResult {
    job_command(s, p, id, JobCommand::Retry).await
}

/// `POST /jobs/{id}/cancel`
pub async fn cancel_job(State(s): State<AppState>, p: Principal, Path(id): Path<i64>) -> ApiResult {
    job_command(s, p, id, JobCommand::Cancel).await
}

/// `POST /jobs/{id}/import`: continue a job waiting at a CAPTCHA with a results page
/// saved in a browser (multipart: `results_url`, `file`).
pub async fn import_results(
    State(s): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    mut multipart: Multipart,
) -> ApiResult {
    let mut url: Option<String> = None;
    let mut html: Option<Vec<u8>> = None;
    while let Some(mut field) = multipart.next_field().await.map_err(multipart_error)? {
        match field.name().unwrap_or("") {
            "results_url" => url = Some(small_field(field, INPUT_MAX).await?),
            "file" => {
                let mut data = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    if data.len() + chunk.len() > IMPORT_MAX_BYTES {
                        return Err(ApiError::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "too_large",
                            "the saved page is larger than 16 MiB",
                        ));
                    }
                    data.extend_from_slice(&chunk);
                }
                html = Some(data);
            }
            other => return Err(ApiError::invalid(other, "unknown field")),
        }
    }
    let url = check_http_url(
        "results_url",
        &url.ok_or_else(|| ApiError::invalid("results_url", "required"))?,
    )?;
    let html = html.ok_or_else(|| ApiError::invalid("file", "the saved page is required"))?;
    let state = s.clone();
    s.api(move |db| {
        let job = controllable(db, &principal, id)?;
        let can_import = job
            .progress
            .get("can_import")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if job.state != JobState::Verifying || !can_import {
            return Err(ApiError::conflict(
                "not_waiting",
                "the job is not waiting for a CAPTCHA that a saved page can replace",
            )
            .into());
        }
        let dir = upload_dir(db.dir());
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("import-{id}-{}.html", random_hex()?));
        std::fs::write(&file, &html)?;
        let answered = state.jobs.answer(
            id,
            Answer::Import {
                url: url.to_string(),
                file: file.clone(),
            },
        );
        if !answered {
            let _ = std::fs::remove_file(&file);
            return Err(
                ApiError::conflict("not_waiting", "the job is not waiting any more").into(),
            );
        }
        Ok(())
    })
    .await?;
    ok(json!({"accepted": true}))
}

/// `GET /admin/status`: proxy pool, AI queue and totals (admins only).
pub async fn admin_status(State(s): State<AppState>, principal: Principal) -> ApiResult {
    authorize(&principal, Action::Settings, &Target::Nothing).map_err(ApiError::denied)?;
    let value = super::admin::status_json(&s).await?;
    ok(value)
}
