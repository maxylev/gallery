//! The public, read-only JSON API (`/api/v1`).
//!
//! The handlers share the data loaders of the HTML pages. Responses pass the
//! response cache; CORS is not enabled.

use axum::{
    Json,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::json;

use super::{AppState, WebError, auth::Staff, data, pages::Params};
use crate::db::{
    Page,
    galleries::{SearchParams, Sort},
    items::ItemStatus,
};

/// Staff see hidden galleries and review images; `?show=review|public` narrows it.
fn audience(staff: &Staff, params: &Params) -> data::Audience {
    if staff.0.is_none() {
        return data::Audience::Public;
    }
    data::Audience::Staff(match params.show.as_deref() {
        Some("review") => Some(ItemStatus::Review),
        Some("public") => Some(ItemStatus::Keep),
        _ => None,
    })
}

/// Most rows an API page returns.
const MAX_PER_PAGE: u32 = 100;
const DEFAULT_PER_PAGE: u32 = 24;

#[derive(Serialize)]
struct Listing<T> {
    page: u32,
    per_page: u32,
    has_more: bool,
    items: Vec<T>,
}

fn listing<T: Serialize>(page: u32, per_page: u32, items: Vec<T>, has_more: bool) -> Response {
    Json(Listing {
        page,
        per_page,
        has_more,
        items,
    })
    .into_response()
}

/// `GET /api/v1/galleries?sort=new|popular|trending|updated|largest&tag=&page=&per_page=`
pub async fn galleries(
    State(s): State<AppState>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let sort: Sort = match params.sort.as_deref().filter(|v| !v.is_empty()) {
        None => Sort::New,
        Some(text) => text.parse().map_err(|_| WebError::BadRequest)?,
    };
    let page = params.page(s.site.max_page)?;
    let per_page = params.per_page(DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let tag = params.tag();
    let origin = s.site.origin.clone();
    let (items, has_more) = s
        .blocking(move |db| {
            db.read(|c| {
                data::list_galleries(
                    c,
                    &origin,
                    sort,
                    Page::numbered(page, per_page),
                    tag.as_deref(),
                )
            })
        })
        .await?;
    Ok(listing(page, per_page, items, has_more))
}

/// `GET /api/v1/search?q=&tag=&sort=&min_images=&since=&page=`
pub async fn search(
    State(s): State<AppState>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let per_page = params.per_page(DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let text = params.query();
    let sort = params.search_sort()?;
    let origin = s.site.origin.clone();
    let mut search = SearchParams::new(text, Page::numbered(page, per_page));
    search.tag = params.tag();
    search.sort = sort;
    search.min_images = params.min_images();
    search.since = params.since();
    let (items, has_more) = s
        .blocking(move |db| db.read(|c| data::search_galleries(c, &origin, &search)))
        .await?;
    Ok(listing(page, per_page, items, has_more))
}

/// `GET /api/v1/galleries/{slug}`
pub async fn gallery(
    State(s): State<AppState>,
    staff: Staff,
    Path(slug): Path<String>,
) -> Result<Response, WebError> {
    let origin = s.site.origin.clone();
    let audience = audience(&staff, &Params::default());
    let found = s
        .blocking(move |db| db.read(|c| data::gallery_page_for(c, &origin, &slug, 1, 1, audience)))
        .await?;
    let found = found.ok_or(WebError::NotFound)?;
    Ok(Json(found.gallery).into_response())
}

/// `GET /api/v1/galleries/{slug}/items?page=&per_page=`
pub async fn items(
    State(s): State<AppState>,
    staff: Staff,
    Path(slug): Path<String>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let per_page = params.per_page(s.site.per_page, MAX_PER_PAGE);
    let origin = s.site.origin.clone();
    let audience = audience(&staff, &params);
    let found = s
        .blocking(move |db| {
            db.read(|c| data::gallery_page_for(c, &origin, &slug, page, per_page, audience))
        })
        .await?;
    let found = found.ok_or(WebError::NotFound)?;
    Ok(listing(page, per_page, found.items, found.has_more))
}

/// `GET /api/v1/galleries/{slug}/items/{key}`
pub async fn item(
    State(s): State<AppState>,
    staff: Staff,
    Path((slug, key)): Path<(String, String)>,
) -> Result<Response, WebError> {
    let origin = s.site.origin.clone();
    let audience = if staff.0.is_some() {
        data::Audience::Staff(None)
    } else {
        data::Audience::Public
    };
    let found = s
        .blocking(move |db| db.read(|c| data::item_page_for(c, &origin, &slug, &key, audience)))
        .await?;
    let found = found.ok_or(WebError::NotFound)?;
    // What the staff scripts need to edit the image in the viewer.
    let staff_block = staff.0.as_ref().map(|principal| {
        json!({
            "title": found.view.item.title,
            "alt": found.view.item.alt,
            "description": found.view.item.description,
            "tags": found.staff_tags,
            "review": found.view.item.status == ItemStatus::Review,
            "caps": super::staff::item_caps(&s, principal, &found.row, found.view.item.added_at),
            "gallery_caps": super::staff::gallery_caps(&s, principal, &found.row),
        })
    });
    Ok(Json(json!({
        "staff": staff_block,
        "item": found.item,
        "gallery": found.gallery,
        "prev": found.prev,
        "next": found.next,
        "index": found.index,
        "total": found.total,
        "similar": found.similar,
    }))
    .into_response())
}

/// `GET /api/v1/tags?page=&per_page=`
pub async fn tags(
    State(s): State<AppState>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let per_page = params.per_page(100, MAX_PER_PAGE);
    let (items, has_more) = s
        .blocking(move |db| db.read(|c| data::popular_tags(c, Page::numbered(page, per_page))))
        .await?;
    Ok(listing(page, per_page, items, has_more))
}

/// `GET /api/v1/suggest?q=`
pub async fn suggest(
    State(s): State<AppState>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let text = params.query();
    let found = if text.is_empty() {
        data::Suggestions {
            galleries: Vec::new(),
            tags: Vec::new(),
        }
    } else {
        s.blocking(move |db| db.read(|c| data::suggest(c, &text)))
            .await?
    };
    Ok(Json(found).into_response())
}
