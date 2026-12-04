//! The public HTML pages and the view beacon.

use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    AppState, ClientIp, Lang, WebError,
    auth::Staff,
    data::{self, ItemDto, excerpt, pct},
    render::{Crumb, PageSpec},
    security::is_bot,
    seo::{self, Meta, OgImage},
    views::parse_beacon,
};
use crate::{
    db::{
        Page,
        galleries::{self, SearchParams, SearchSort, Sort},
        items::{ItemSort, ItemStatus},
    },
    slug::slugify_max,
    util::now,
};

/// Query parameters shared by listing pages and the JSON API.
#[derive(Debug, Default, Deserialize)]
pub struct Params {
    pub q: Option<String>,
    pub tag: Option<String>,
    pub sort: Option<String>,
    pub min_images: Option<String>,
    pub since: Option<String>,
    pub page: Option<String>,
    pub per_page: Option<String>,
    /// Staff only: `review`, `public` or `all` (the default) images of a gallery.
    pub show: Option<String>,
}

/// Longest search text, in characters.
pub const MAX_QUERY_CHARS: usize = 200;
/// Cards per page of gallery listings and tags per page of the tag index.
const LIST_PER_PAGE: u32 = 24;
const TAGS_PER_PAGE: u32 = 100;
const HUB_SECTION: u32 = 8;

impl Params {
    /// The page number (1-based), 404 beyond `max`, 400 when malformed.
    pub fn page(&self, max: u32) -> Result<u32, WebError> {
        let Some(text) = self.page.as_deref().filter(|t| !t.is_empty()) else {
            return Ok(1);
        };
        let page: u32 = text.parse().map_err(|_| WebError::BadRequest)?;
        if page == 0 {
            return Err(WebError::BadRequest);
        }
        if page > max {
            return Err(WebError::NotFound);
        }
        Ok(page)
    }

    /// Rows per page: the default, or `per_page` clamped to `1..=cap`.
    pub fn per_page(&self, default: u32, cap: u32) -> u32 {
        self.per_page
            .as_deref()
            .and_then(|t| t.parse::<u32>().ok())
            .map_or(default, |n| n.clamp(1, cap))
    }

    /// The search text: control characters removed, whitespace collapsed, bounded.
    pub fn query(&self) -> String {
        clean_query(self.q.as_deref().unwrap_or(""))
    }

    /// The tag filter as a slug.
    pub fn tag(&self) -> Option<String> {
        let slug = slugify_max(self.tag.as_deref().unwrap_or(""), 60);
        (!slug.is_empty()).then_some(slug)
    }

    pub fn min_images(&self) -> Option<i64> {
        self.min_images
            .as_deref()
            .and_then(|t| t.parse::<i64>().ok())
            .filter(|n| *n >= 1)
            .map(|n| n.min(1_000_000))
    }

    /// The `since` filter as a unix time: a keyword (`day`, `week`, `month`, `year`) or a timestamp.
    pub fn since(&self) -> Option<i64> {
        let text = self.since.as_deref()?;
        let seconds = match text {
            "day" => 86_400,
            "week" => 7 * 86_400,
            "month" => 30 * 86_400,
            "year" => 365 * 86_400,
            _ => return text.parse::<i64>().ok().filter(|t| *t > 0),
        };
        Some(now() - seconds)
    }

    pub fn search_sort(&self) -> Result<SearchSort, WebError> {
        match self.sort.as_deref().filter(|s| !s.is_empty()) {
            None => Ok(SearchSort::Relevance),
            Some(text) => text.parse().map_err(|_| WebError::BadRequest),
        }
    }
}

pub fn clean_query(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let cleaned: String = words
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_QUERY_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

/// `path?a=b&page=n` with empty values dropped and page 1 left out.
pub fn list_path(path: &str, pairs: &[(&str, String)], page: u32) -> String {
    let mut query: Vec<String> = pairs
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={}", pct(v)))
        .collect();
    if page > 1 {
        query.push(format!("page={page}"));
    }
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", query.join("&"))
    }
}

impl AppState {
    fn href(&self, lang: Lang, path: &str) -> String {
        self.site.url(lang.0, path)
    }

    /// Pagination links; `total_pages` adds numbered links.
    fn pager(
        &self,
        lang: Lang,
        path: &str,
        pairs: &[(&str, String)],
        page: u32,
        has_more: bool,
        total_pages: Option<u32>,
    ) -> Value {
        let link = |n: u32| self.href(lang, &list_path(path, pairs, n));
        let last = total_pages.unwrap_or(if has_more { page + 1 } else { page });
        let mut numbers: Vec<Value> = Vec::new();
        if let Some(total) = total_pages.filter(|t| *t > 1) {
            let mut shown: Vec<u32> = [1, total]
                .into_iter()
                .chain(page.saturating_sub(2).max(1)..=(page + 2).min(total))
                .collect();
            shown.sort_unstable();
            shown.dedup();
            let mut previous = 0;
            for n in shown {
                if n > previous + 1 {
                    numbers.push(json!({"gap": true}));
                }
                numbers.push(json!({"n": n, "href": link(n), "current": n == page, "gap": false}));
                previous = n;
            }
        }
        json!({
            "page": page,
            "show": page > 1 || has_more,
            "prev": (page > 1).then(|| link(page - 1)),
            "next": (page < last || has_more).then(|| link(page + 1)),
            "numbers": numbers,
        })
    }

    fn titled(&self, lang: Lang, title: &str, page: u32) -> String {
        let site = self.config.site.name.clone();
        if page > 1 {
            self.catalogs.t(
                lang.0,
                "meta.title_page",
                &[
                    ("title", title.to_owned()),
                    ("page", page.to_string()),
                    ("site", site),
                ],
            )
        } else {
            self.catalogs.t(
                lang.0,
                "meta.title_with_site",
                &[("title", title.to_owned()), ("site", site)],
            )
        }
    }

    fn t(&self, lang: Lang, key: &str) -> String {
        self.catalogs.t(lang.0, key, &[])
    }

    fn crumb(&self, lang: Lang, key: &str, path: &str) -> Crumb {
        Crumb {
            name: self.t(lang, key),
            path: path.to_owned(),
        }
    }

    fn home_crumb(&self, lang: Lang) -> Crumb {
        self.crumb(lang, "nav.home", "/")
    }

    fn og_image(&self, thumb: &data::ThumbDto, alt: &str) -> OgImage {
        OgImage {
            url: format!("{}{}", self.site.origin, thumb.large),
            width: Some(thumb.large_width),
            height: Some(thumb.large_height),
            alt: Some(alt.to_owned()),
        }
    }

    /// The site-wide share image, when one is configured.
    fn site_image(&self) -> Option<OgImage> {
        let value = self.config.site.og_image.as_deref()?;
        let url = if value.starts_with("http://") || value.starts_with("https://") {
            value.to_owned()
        } else if value.starts_with('/') {
            format!("{}{value}", self.site.origin)
        } else {
            let clean = super::assets::clean_relative(value)?;
            let path = [clean.clone(), format!("static/{clean}")]
                .into_iter()
                .find(|p| self.assets.get(p).is_some())?;
            format!("{}{}", self.site.origin, self.assets.url(&path)?)
        };
        Some(OgImage {
            url,
            width: None,
            height: None,
            alt: Some(self.config.site.name.clone()),
        })
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

pub async fn home(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
) -> Result<Response, WebError> {
    let site = &s.config.site;
    let title = match (&site.title, site.tagline.is_empty()) {
        (Some(title), _) => title.clone(),
        (None, true) => site.name.clone(),
        (None, false) => format!("{} – {}", site.name, site.tagline),
    };
    let description = if site.description.is_empty() {
        s.t(lang, "meta.home_description")
    } else {
        site.description.clone()
    };
    let mut meta = Meta::new(title.clone(), &description, Some("/".into()));
    meta.image = s.site_image();
    meta.jsonld
        .push(seo::website_ld(&s, lang.0, &site.name, &description));
    let data = json!({"search_action": s.href(lang, "/search"), "description": description});
    s.page(lang, PageSpec::new("home.html", meta, data).staffed(&staff))
}

pub async fn search(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let text = params.query();
    let tag = params.tag();
    let sort = params.search_sort()?;
    let min_images = params.min_images();
    let since = params.since();
    let searched = !text.is_empty() || tag.is_some();
    let per_page = LIST_PER_PAGE;
    let origin = s.site.origin.clone();
    let (results, has_more) = if searched {
        let (text, tag) = (text.clone(), tag.clone());
        s.blocking(move |db| {
            db.read(|c| {
                if text.is_empty() {
                    let by = match sort {
                        SearchSort::New => Sort::New,
                        SearchSort::Largest => Sort::Largest,
                        SearchSort::Updated => Sort::Updated,
                        _ => Sort::Popular,
                    };
                    data::list_galleries(
                        c,
                        &origin,
                        by,
                        Page::numbered(page, per_page),
                        tag.as_deref(),
                    )
                } else {
                    let mut p = SearchParams::new(text, Page::numbered(page, per_page));
                    p.tag = tag;
                    p.sort = sort;
                    p.min_images = min_images;
                    p.since = since;
                    data::search_galleries(c, &origin, &p)
                }
            })
        })
        .await?
    } else {
        (Vec::new(), false)
    };
    if page > 1 && results.is_empty() {
        return Err(WebError::NotFound);
    }
    let sort_name = params
        .sort
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let pairs = vec![
        ("q", text.clone()),
        ("tag", tag.clone().unwrap_or_default()),
        ("sort", sort_name.clone()),
        (
            "min_images",
            min_images.map(|n| n.to_string()).unwrap_or_default(),
        ),
        ("since", params.since.clone().unwrap_or_default()),
    ];
    let title = if text.is_empty() {
        s.t(lang, "search.title_empty")
    } else {
        s.catalogs
            .t(lang.0, "search.title", &[("query", text.clone())])
    };
    let meta = Meta::noindex(s.titled(lang, &title, page), &s.t(lang, "search.prompt"));
    let next_path = list_path("/search", &pairs, page);
    let summary = (searched && page == 1 && !has_more).then_some(results.len());
    let data = json!({
        "q": text,
        "tag": tag,
        "sort": if sort_name.is_empty() { "relevance".to_owned() } else { sort_name },
        "min_images": min_images,
        "since": params.since.clone().filter(|s| matches!(s.as_str(), "day" | "week" | "month" | "year")),
        "searched": searched,
        "results": to_json(&results),
        "summary": summary,
        "pager": s.pager(lang, "/search", &pairs, page, has_more, None),
        "next_path": next_path,
        "sorts": ["relevance", "new", "popular", "largest", "updated"],
        "sinces": ["day", "week", "month", "year"],
        "action": s.href(lang, "/search"),
    });
    let mut spec = PageSpec::new("search.html", meta, data);
    spec.ranking = true;
    spec.crumbs = vec![
        s.home_crumb(lang),
        s.crumb(lang, "nav.galleries", "/galleries"),
    ];
    s.page(lang, spec.staffed(&staff))
}

fn sort_key(sort: &str) -> Option<(&'static str, Sort)> {
    Some(match sort {
        "new" => ("newest", Sort::New),
        "popular" => ("popular", Sort::Popular),
        "trending" => ("trending", Sort::Trending),
        "updated" => ("updated", Sort::Updated),
        "largest" => ("largest", Sort::Largest),
        _ => return None,
    })
}

pub async fn galleries(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let origin = s.site.origin.clone();
    let sort_name = params.sort.clone().filter(|v| !v.is_empty());
    let Some(sort_name) = sort_name else {
        // The rankings hub.
        let hub = s
            .blocking(move |db| db.read(|c| data::hub(c, &origin, HUB_SECTION)))
            .await?;
        let title = s.t(lang, "galleries.title");
        let mut meta = Meta::new(
            s.titled(lang, &title, 1),
            &s.t(lang, "galleries.description"),
            Some("/galleries".into()),
        );
        meta.jsonld.push(seo::breadcrumbs_ld(
            &s,
            lang.0,
            &[
                (s.t(lang, "nav.home"), "/".into()),
                (title.clone(), "/galleries".into()),
            ],
        ));
        let see = |sort: &str| s.href(lang, &format!("/galleries?sort={sort}"));
        let data = json!({
            "heading": title,
            "description": s.t(lang, "galleries.description"),
            "sections": [
                {"key": "newest", "title": s.t(lang, "galleries.newest"), "more": see("new"), "galleries": to_json(&hub.newest)},
                {"key": "popular", "title": s.t(lang, "galleries.popular"), "more": see("popular"), "galleries": to_json(&hub.popular)},
                {"key": "trending", "title": s.t(lang, "galleries.trending"), "more": see("trending"), "galleries": to_json(&hub.trending)},
                {"key": "updated", "title": s.t(lang, "galleries.updated"), "more": see("updated"), "galleries": to_json(&hub.updated)},
            ],
            "images_title": s.t(lang, "galleries.images"),
            "images_more": s.href(lang, "/images?sort=popular"),
            "images": to_json(&hub.images),
            "tags_title": s.t(lang, "galleries.tags"),
            "tags_more": s.href(lang, "/tags"),
            "tags": to_json(&hub.tags),
            "largest_more": see("largest"),
            "largest_title": s.t(lang, "galleries.largest"),
        });
        let mut spec = PageSpec::new("galleries.html", meta, data);
        spec.ranking = true;
        spec.crumbs = vec![
            s.home_crumb(lang),
            Crumb {
                name: title,
                path: "/galleries".into(),
            },
        ];
        return s.page(lang, spec.staffed(&staff));
    };
    let Some((key, sort)) = sort_key(&sort_name) else {
        return Err(WebError::NotFound);
    };
    let page = params.page(s.site.max_page)?;
    let (results, has_more) = s
        .blocking(move |db| {
            db.read(|c| {
                data::list_galleries(c, &origin, sort, Page::numbered(page, LIST_PER_PAGE), None)
            })
        })
        .await?;
    if page > 1 && results.is_empty() {
        return Err(WebError::NotFound);
    }
    let heading = s.t(lang, &format!("galleries.{key}"));
    let pairs = [("sort", sort_name.clone())];
    let canonical = list_path("/galleries", &pairs, page);
    let mut meta = Meta::new(
        s.titled(lang, &heading, page),
        &s.t(lang, "galleries.description"),
        Some(canonical),
    );
    meta.prev = (page > 1).then(|| list_path("/galleries", &pairs, page - 1));
    meta.next = has_more.then(|| list_path("/galleries", &pairs, page + 1));
    meta.image = results
        .first()
        .and_then(|g| g.cover.as_ref())
        .map(|c| s.og_image(&c.thumb, &c.alt));
    let data = json!({
        "heading": heading,
        "results": to_json(&results),
        "pager": s.pager(lang, "/galleries", &pairs, page, has_more, None),
        "empty_key": "galleries.empty",
    });
    let mut spec = PageSpec::new("listing.html", meta, data);
    spec.ranking = true;
    spec.crumbs = vec![
        s.home_crumb(lang),
        s.crumb(lang, "galleries.title", "/galleries"),
        Crumb {
            name: heading,
            path: "/galleries".into(),
        },
    ];
    s.page(lang, spec.staffed(&staff))
}

pub async fn images(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let (sort, key, name) = match params.sort.as_deref().filter(|v| !v.is_empty()) {
        None | Some("popular") => (ItemSort::Popular, "popular", ""),
        Some("new") => (ItemSort::New, "new", "new"),
        Some(_) => return Err(WebError::NotFound),
    };
    let page = params.page(s.site.max_page)?;
    let per_page = s.site.per_page;
    let origin = s.site.origin.clone();
    let (items, has_more) = s
        .blocking(move |db| {
            db.read(|c| data::list_images(c, &origin, sort, Page::numbered(page, per_page)))
        })
        .await?;
    if page > 1 && items.is_empty() {
        return Err(WebError::NotFound);
    }
    let heading = s.t(lang, &format!("images.{key}"));
    let pairs = [("sort", name.to_owned())];
    let mut meta = Meta::new(
        s.titled(lang, &heading, page),
        &s.t(lang, "images.description"),
        Some(list_path("/images", &pairs, page)),
    );
    meta.prev = (page > 1).then(|| list_path("/images", &pairs, page - 1));
    meta.next = has_more.then(|| list_path("/images", &pairs, page + 1));
    meta.image = items.first().map(|i| s.og_image(&i.thumb, &i.alt));
    let data = json!({
        "heading": heading,
        "items": to_json(&items),
        "other_sort": if key == "popular" { "new" } else { "popular" },
        "other_title": s.t(lang, &format!("images.{}", if key == "popular" { "new" } else { "popular" })),
        "other_href": s.href(lang, &format!("/images?sort={}", if key == "popular" { "new" } else { "popular" })),
        "pager": s.pager(lang, "/images", &pairs, page, has_more, None),
    });
    let mut spec = PageSpec::new("images.html", meta, data);
    spec.ranking = true;
    spec.crumbs = vec![
        s.home_crumb(lang),
        Crumb {
            name: heading,
            path: "/images".into(),
        },
    ];
    s.page(lang, spec.staffed(&staff))
}

pub async fn tags(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let (tags, has_more) = s
        .blocking(move |db| db.read(|c| data::popular_tags(c, Page::numbered(page, TAGS_PER_PAGE))))
        .await?;
    if page > 1 && tags.is_empty() {
        return Err(WebError::NotFound);
    }
    let heading = s.t(lang, "tags.title");
    let mut meta = Meta::new(
        s.titled(lang, &heading, page),
        &s.t(lang, "tags.description"),
        Some(list_path("/tags", &[], page)),
    );
    meta.prev = (page > 1).then(|| list_path("/tags", &[], page - 1));
    meta.next = has_more.then(|| list_path("/tags", &[], page + 1));
    let data = json!({
        "heading": heading,
        "tags": to_json(&tags),
        "pager": s.pager(lang, "/tags", &[], page, has_more, None),
    });
    let mut spec = PageSpec::new("tags.html", meta, data);
    spec.ranking = true;
    spec.crumbs = vec![
        s.home_crumb(lang),
        Crumb {
            name: heading,
            path: "/tags".into(),
        },
    ];
    s.page(lang, spec.staffed(&staff))
}

pub async fn tag(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Path(slug): Path<String>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let origin = s.site.origin.clone();
    let slug_for_db = slug.clone();
    let found = s
        .blocking(move |db| {
            db.read(|c| {
                let Some(tag) = data::tag_by_slug(c, &slug_for_db)? else {
                    return Ok(None);
                };
                let (list, more) = data::list_galleries(
                    c,
                    &origin,
                    Sort::Popular,
                    Page::numbered(page, LIST_PER_PAGE),
                    Some(&slug_for_db),
                )?;
                Ok(Some((tag, list, more)))
            })
        })
        .await?;
    let Some((tag, results, has_more)) = found else {
        return Err(WebError::NotFound);
    };
    if page > 1 && results.is_empty() {
        return Err(WebError::NotFound);
    }
    let path = data::tag_path(&tag.slug);
    let title = s
        .catalogs
        .t(lang.0, "tags.tag_title", &[("tag", tag.name.clone())]);
    let mut meta = Meta::new(
        s.titled(lang, &title, page),
        &s.catalogs
            .t(lang.0, "tags.tag_description", &[("tag", tag.name.clone())]),
        Some(list_path(&path, &[], page)),
    );
    meta.prev = (page > 1).then(|| list_path(&path, &[], page - 1));
    meta.next = has_more.then(|| list_path(&path, &[], page + 1));
    meta.image = results
        .first()
        .and_then(|g| g.cover.as_ref())
        .map(|c| s.og_image(&c.thumb, &c.alt));
    let heading = s
        .catalogs
        .t(lang.0, "tags.heading", &[("tag", tag.name.clone())]);
    let data = json!({
        "heading": heading,
        "tag": to_json(&tag),
        "count": tag.gallery_count,
        "results": to_json(&results),
        "pager": s.pager(lang, &path, &[], page, has_more, None),
    });
    let mut spec = PageSpec::new("tag.html", meta, data);
    spec.ranking = true;
    spec.crumbs = vec![
        s.home_crumb(lang),
        s.crumb(lang, "tags.title", "/tags"),
        Crumb {
            name: tag.name,
            path,
        },
    ];
    s.page(lang, spec.staffed(&staff))
}

fn gallery_ld(
    s: &AppState,
    lang: Lang,
    g: &data::GalleryDto,
    items: &[ItemDto],
    canonical: &str,
    description: &str,
) -> Value {
    let elements: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            json!({
                "@type": "ListItem",
                "position": i + 1,
                "url": s.site.absolute(lang.0, &item.path),
                "name": item.title,
            })
        })
        .collect();
    let mut ld = json!({
        "@context": "https://schema.org",
        "@type": ["CollectionPage", "ImageGallery"],
        "name": g.title,
        "description": description,
        "url": s.site.absolute(lang.0, canonical),
        "inLanguage": lang.0,
        "dateModified": super::i18n::rfc3339(g.updated_at),
        "datePublished": super::i18n::rfc3339(g.created_at),
        "isPartOf": {"@type": "WebSite", "name": s.config.site.name, "url": s.site.absolute(lang.0, "/")},
        "mainEntity": {
            "@type": "ItemList",
            "numberOfItems": g.image_count,
            "itemListElement": elements,
        },
    });
    if !g.tags.is_empty() {
        ld["keywords"] = json!(
            g.tags
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(cover) = &g.cover {
        ld["image"] = json!(format!("{}{}", s.site.origin, cover.thumb.large));
    }
    ld
}

pub async fn gallery(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Path(slug): Path<String>,
    Query(params): Query<Params>,
) -> Result<Response, WebError> {
    let page = params.page(s.site.max_page)?;
    let per_page = s.site.per_page;
    let origin = s.site.origin.clone();
    let slug_for_db = slug.clone();
    let show = match params.show.as_deref() {
        Some("review") => "review",
        Some("public") => "public",
        _ => "all",
    };
    let audience = if staff.0.is_none() {
        data::Audience::Public
    } else {
        data::Audience::Staff(match show {
            "review" => Some(ItemStatus::Review),
            "public" => Some(ItemStatus::Keep),
            _ => None,
        })
    };
    let with_staff = staff.0.is_some();
    let found = s
        .blocking(move |db| {
            db.read(|c| {
                let Some(found) =
                    data::gallery_page_for(c, &origin, &slug_for_db, page, per_page, audience)?
                else {
                    let moved = galleries::redirect_target(c, &slug_for_db)?;
                    return Ok(Err(moved));
                };
                let extra = if with_staff {
                    Some(data::staff_extra(c, &found.row, &found.views)?)
                } else {
                    None
                };
                Ok(Ok((found, extra)))
            })
        })
        .await?;
    let (found, extra) = match found {
        Ok(pair) => pair,
        Err(Some(new_slug)) => {
            let path = list_path(&data::gallery_path(&new_slug), &[], page);
            return Err(WebError::Moved(s.href(lang, &path)));
        }
        Err(None) => return Err(WebError::NotFound),
    };
    if page > 1 && found.items.is_empty() {
        return Err(WebError::NotFound);
    }
    let g = &found.gallery;
    let total_pages = u32::try_from(if staff.0.is_some() {
        found.total
    } else {
        g.image_count
    })
    .unwrap_or(u32::MAX)
    .div_ceil(per_page)
    .max(1);
    let canonical = list_path(&g.path, &[], page);
    let description = if g.description.trim().is_empty() {
        s.catalogs.t_count(
            lang.0,
            "meta.gallery_fallback",
            Some(g.image_count),
            &[("title", g.title.clone())],
        )
    } else {
        g.description.clone()
    };
    let mut meta = Meta::new(
        s.titled(lang, &g.title, page),
        &description,
        Some(canonical.clone()),
    );
    meta.prev = (page > 1).then(|| list_path(&g.path, &[], page - 1));
    meta.next = found.has_more.then(|| list_path(&g.path, &[], page + 1));
    meta.image = g
        .cover
        .as_ref()
        .map(|c| s.og_image(&c.thumb, &c.alt))
        .or_else(|| found.items.first().map(|i| s.og_image(&i.thumb, &i.alt)))
        .or_else(|| s.site_image());
    meta.jsonld.push(gallery_ld(
        &s,
        lang,
        g,
        &found.items,
        &canonical,
        &excerpt(&description, 300),
    ));
    let crumbs = vec![
        s.home_crumb(lang),
        s.crumb(lang, "nav.galleries", "/galleries"),
        Crumb {
            name: g.title.clone(),
            path: g.path.clone(),
        },
    ];
    meta.jsonld.push(seo::breadcrumbs_ld(
        &s,
        lang.0,
        &crumbs
            .iter()
            .map(|c| (c.name.clone(), c.path.clone()))
            .collect::<Vec<_>>(),
    ));
    let data = json!({
        "gallery": to_json(g),
        "items": to_json(&found.items),
        "page": page,
        "first_row": 4,
        "pager": s.pager(lang, &g.path, &[("show", if show == "all" { String::new() } else { show.to_owned() })], page, found.has_more, Some(total_pages)),
        "api_base": format!("/api/v1/galleries/{}/items/", pct(&g.slug)),
        "show": show,
    });
    let mut spec = PageSpec::new("gallery.html", meta, data);
    spec.crumbs = crumbs;
    if let (Some(principal), Some(extra)) = (&staff.0, &extra) {
        spec.staff_page = Some(staff_gallery_page(&s, principal, &found, extra, show));
    } else {
        // Only public views are counted.
        spec.view = Some(format!("g:{}", g.id));
    }
    s.page(lang, spec.staffed(&staff))
}

/// Page data of the staff tools on a gallery page.
fn staff_gallery_page(
    s: &AppState,
    principal: &super::authz::Principal,
    found: &data::GalleryPage,
    extra: &data::StaffExtra,
    show: &str,
) -> Value {
    let caps = super::staff::gallery_caps(s, principal, &found.row);
    let mut items = serde_json::Map::new();
    for (view, tags) in found.views.iter().zip(&extra.tags) {
        items.insert(
            view.item.key.clone(),
            json!({
                "id": view.item.id,
                "title": view.item.title,
                "alt": view.item.alt,
                "description": view.item.description,
                "tags": tags,
                "review": view.item.status == ItemStatus::Review,
                "caps": super::staff::item_caps(s, principal, &found.row, view.item.added_at),
            }),
        );
    }
    let select = caps["move"] == true || caps["delete"] == true;
    json!({
        "kind": "gallery",
        "gallery": {
            "slug": found.row.slug,
            "title": found.row.title,
            "description": found.row.description,
            "status": found.row.status.as_str(),
            "tags": found.gallery.tags.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            "cover": extra.cover_key,
            "path": found.gallery.path,
            "source": found.row.source_url,
            "query": found.row.query,
        },
        "caps": caps,
        "items": items,
        "show": show,
        "review_count": extra.review_count,
        "public_count": extra.public_count,
        "select": select,
    })
}

/// Page data of the staff tools on an image page.
fn staff_image_page(
    s: &AppState,
    principal: &super::authz::Principal,
    found: &data::ItemPage,
) -> Value {
    let view = &found.view;
    json!({
        "kind": "image",
        "gallery": {
            "slug": found.row.slug,
            "title": found.row.title,
            "path": found.gallery.path,
            "caps": super::staff::gallery_caps(s, principal, &found.row),
        },
        "item": {
            "key": view.item.key,
            "id": view.item.id,
            "title": view.item.title,
            "alt": view.item.alt,
            "description": view.item.description,
            "tags": found.staff_tags,
            "review": view.item.status == ItemStatus::Review,
            "path": found.item.path,
            "caps": super::staff::item_caps(s, principal, &found.row, view.item.added_at),
        },
    })
}

/// Split the last path segment of an image URL into its key and optional title slug.
pub fn split_item_segment(segment: &str) -> Option<(&str, &str)> {
    let (key, rest) = segment.split_once('-').unwrap_or((segment, ""));
    let valid = (12..=64).contains(&key.len())
        && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    valid.then_some((key, rest))
}

pub async fn image(
    State(s): State<AppState>,
    lang: Lang,
    staff: Staff,
    Path((slug, segment)): Path<(String, String)>,
) -> Result<Response, WebError> {
    let Some((key, _)) = split_item_segment(&segment) else {
        return Err(WebError::NotFound);
    };
    let key = key.to_owned();
    let origin = s.site.origin.clone();
    let slug_for_db = slug.clone();
    let audience = if staff.0.is_some() {
        data::Audience::Staff(None)
    } else {
        data::Audience::Public
    };
    let found = s
        .blocking(move |db| {
            db.read(|c| {
                let found = data::item_page_for(c, &origin, &slug_for_db, &key, audience)?;
                if found.is_none() {
                    // A renamed gallery: send old image links to the current slug.
                    let moved = galleries::redirect_target(c, &slug_for_db)?;
                    if let Some(new_slug) = moved {
                        let page = data::item_page_for(c, &origin, &new_slug, &key, audience)?;
                        return Ok(page.map(Err));
                    }
                }
                Ok(found.map(Ok))
            })
        })
        .await?;
    let found = match found {
        Some(Ok(found)) => found,
        Some(Err(moved)) => return Err(WebError::Moved(s.href(lang, &moved.item.path))),
        None => return Err(WebError::NotFound),
    };
    let item = &found.item;
    // Only the canonical form is served; every other spelling redirects there.
    let canonical_segment = item.path.rsplit('/').next().unwrap_or("");
    if pct_decode(canonical_segment) != segment || found.gallery.slug != slug {
        return Err(WebError::Moved(s.href(lang, &item.path)));
    }
    let g = &found.gallery;
    let description = item
        .description
        .clone()
        .or_else(|| item.source.as_ref().and_then(|src| src.snippet.clone()))
        .unwrap_or_else(|| {
            s.catalogs.t(
                lang.0,
                "meta.image_fallback",
                &[
                    ("title", item.title.clone()),
                    ("gallery", g.title.clone()),
                    ("site", s.config.site.name.clone()),
                ],
            )
        });
    let mut meta = Meta::new(
        s.titled(lang, &item.title, 1),
        &description,
        Some(item.path.clone()),
    );
    meta.og_type = "article";
    meta.image = Some(s.og_image(&item.thumb, &item.alt));
    let mut ld = json!({
        "@context": "https://schema.org",
        "@type": "ImageObject",
        "name": item.title,
        "caption": item.alt,
        "description": excerpt(&description, 300),
        "contentUrl": item.original.url,
        "thumbnailUrl": format!("{}{}", s.site.origin, item.thumb.src),
        "url": s.site.absolute(lang.0, &item.path),
        "width": item.width,
        "height": item.height,
        "encodingFormat": item.mime,
        "uploadDate": super::i18n::rfc3339(item.added_at),
        "inLanguage": lang.0,
        "representativeOfPage": true,
        "isPartOf": {
            "@type": ["CollectionPage", "ImageGallery"],
            "name": g.title,
            "url": s.site.absolute(lang.0, &g.path),
        },
    });
    if !item.tags.is_empty() {
        ld["keywords"] = json!(
            item.tags
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    meta.jsonld.push(ld);
    let crumbs = vec![
        s.home_crumb(lang),
        s.crumb(lang, "nav.galleries", "/galleries"),
        Crumb {
            name: g.title.clone(),
            path: g.path.clone(),
        },
        Crumb {
            name: item.title.clone(),
            path: item.path.clone(),
        },
    ];
    meta.jsonld.push(seo::breadcrumbs_ld(
        &s,
        lang.0,
        &crumbs
            .iter()
            .map(|c| (c.name.clone(), c.path.clone()))
            .collect::<Vec<_>>(),
    ));
    let data = json!({
        "gallery": to_json(g),
        "item": to_json(item),
        "prev": to_json(&found.prev),
        "next": to_json(&found.next),
        "similar": to_json(&found.similar),
        "index": found.index,
        "total": found.total,
        "description": description,
        "has_real_description": item.description.is_some(),
    });
    let mut spec = PageSpec::new("image.html", meta, data);
    spec.crumbs = crumbs;
    if let Some(principal) = &staff.0 {
        spec.staff_page = Some(staff_image_page(&s, principal, &found));
    } else {
        spec.view = Some(format!("i:{}", item.id));
    }
    s.page(lang, spec.staffed(&staff))
}

/// Decode `%XX` escapes (invalid ones stay as they are).
pub fn pct_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `POST /v`: count one view. Always answers 204 so that nothing can be probed.
pub async fn beacon(
    State(s): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    if !is_bot(agent)
        && let Some((kind, id)) = parse_beacon(&body)
    {
        s.views.record(ip, kind, id);
    }
    StatusCode::NO_CONTENT
}
