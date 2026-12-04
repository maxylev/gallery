//! Loaders that turn database rows into the public data model.
//!
//! Every function takes a read connection and returns plain serializable
//! values, so HTML pages and the JSON API share them. All paths are
//! root-relative, percent-encoded and without a language prefix; `url` fields
//! are absolute (`site.base_url` + path).

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

use super::i18n::iso_date;
use crate::{
    db::{
        Listing, Page,
        galleries::{self, Gallery, ListParams, SearchParams, Sort},
        items::{self, ItemSort, ItemStatus, ItemView, PublicItem},
        tags::{self, Tag, TagSource},
        views,
    },
    media::THUMB_WIDTHS,
    slug::slugify_max,
    util::{now, unix_day},
};

/// Longest title slug appended to image URLs, in bytes.
const TITLE_SLUG_BYTES: usize = 60;
/// How many similar images an image page shows.
pub const SIMILAR_LIMIT: u32 = 12;

/// Percent-encode text for use in a URL path segment or query value.
pub fn pct(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Shorten `text` to at most `max` characters at a word boundary, adding `…`.
pub fn excerpt(text: &str, max: usize) -> String {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let cut: String = text.chars().take(max).collect();
    let next_is_space = text.chars().nth(max).is_some_and(char::is_whitespace);
    let trimmed = if next_is_space {
        cut.as_str()
    } else {
        // Drop the partial last word, unless that would leave almost nothing.
        match cut.rfind(char::is_whitespace) {
            Some(index) if index > max / 3 => &cut[..index],
            _ => cut.as_str(),
        }
    };
    format!(
        "{}…",
        trimmed.trim_end_matches(|c: char| c.is_whitespace() || ",.;:-–—".contains(c))
    )
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ThumbDto {
    pub src: String,
    pub srcset: String,
    pub width: u32,
    pub height: u32,
    /// The large (640 px) thumbnail and its size.
    pub large: String,
    pub large_width: u32,
    pub large_height: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TagDto {
    pub slug: String,
    pub name: String,
    pub path: String,
    pub gallery_count: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CoverDto {
    pub thumb: ThumbDto,
    pub alt: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GalleryDto {
    pub id: i64,
    pub slug: String,
    pub path: String,
    pub url: String,
    pub title: String,
    pub description: String,
    pub excerpt: String,
    pub image_count: i64,
    pub view_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub created: String,
    pub updated: String,
    pub cover: Option<CoverDto>,
    pub tags: Vec<TagDto>,
    /// Not shown to visitors (only staff ever see such galleries).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GalleryRef {
    pub slug: String,
    pub title: String,
    pub path: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SourceDto {
    pub url: String,
    pub domain: String,
    pub title: Option<String>,
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OriginalDto {
    pub path: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ItemDto {
    pub id: i64,
    pub key: String,
    pub path: String,
    pub url: String,
    pub title: String,
    /// Whether `title` is real text rather than the generated fallback.
    pub has_title: bool,
    pub alt: String,
    pub description: Option<String>,
    pub width: u32,
    pub height: u32,
    pub mime: String,
    pub format: String,
    pub bytes: i64,
    pub size: String,
    pub thumb: ThumbDto,
    pub original: OriginalDto,
    /// `srcset` of the full-size image: thumbnails and the original by width.
    pub srcset: String,
    pub animated: bool,
    pub source: Option<SourceDto>,
    pub tags: Vec<TagDto>,
    pub view_count: i64,
    pub position: i64,
    pub added_at: i64,
    pub added: String,
    pub gallery: GalleryRef,
    /// Waiting in the review queue (only staff ever see such items).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub review: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct NeighborDto {
    pub key: String,
    pub path: String,
    pub title: String,
    pub thumb: ThumbDto,
}

pub fn thumb(image: &crate::db::images::Image) -> ThumbDto {
    let width = image.width.clamp(1, THUMB_WIDTHS[0]);
    let height = ((u64::from(image.height.max(1)) * u64::from(width))
        .div_ceil(u64::from(image.width.max(1))))
    .max(1) as u32;
    let large_width = image.width.clamp(1, THUMB_WIDTHS[1]);
    let large_height = ((u64::from(image.height.max(1)) * u64::from(large_width))
        .div_ceil(u64::from(image.width.max(1))))
    .max(1) as u32;
    let small = image.thumb_path(THUMB_WIDTHS[0]).unwrap_or_default();
    let large = image.thumb_path(THUMB_WIDTHS[1]).unwrap_or_default();
    let srcset = if image.width > THUMB_WIDTHS[0] {
        format!(
            "/{small} {}w, /{large} {}w",
            THUMB_WIDTHS[0], THUMB_WIDTHS[1]
        )
    } else {
        format!("/{small} {}w", width)
    };
    ThumbDto {
        src: format!("/{small}"),
        srcset,
        width,
        height,
        large: format!("/{large}"),
        large_width,
        large_height,
    }
}

fn format_name(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "JPEG",
        "image/png" => "PNG",
        "image/gif" => "GIF",
        "image/webp" => "WebP",
        _ => "Image",
    }
}

fn human_size(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{:.1} MB", b / 1024.0 / 1024.0)
    }
}

pub fn gallery_path(slug: &str) -> String {
    format!("/g/{}", pct(slug))
}

pub fn tag_path(slug: &str) -> String {
    format!("/tags/{}", pct(slug))
}

/// The canonical path of an image page.
pub fn item_path(gallery_slug: &str, key: &str, title: Option<&str>) -> String {
    let slug = title
        .map(|t| slugify_max(t, TITLE_SLUG_BYTES))
        .unwrap_or_default();
    if slug.is_empty() {
        format!("{}/{key}", gallery_path(gallery_slug))
    } else {
        format!("{}/{key}-{}", gallery_path(gallery_slug), pct(&slug))
    }
}

pub fn tag_dto(tag: &Tag) -> TagDto {
    TagDto {
        slug: tag.slug.clone(),
        name: tag.name.clone(),
        path: tag_path(&tag.slug),
        gallery_count: tag.gallery_count,
    }
}

pub fn item_dto(origin: &str, view: &ItemView, gallery_slug: &str, gallery_title: &str) -> ItemDto {
    let real = view.title();
    let title = real.or(view.item.alt.as_deref()).map_or_else(
        || format!("{gallery_title} #{}", view.item.position),
        str::to_owned,
    );
    let path = item_path(gallery_slug, &view.item.key, real);
    let alt = view.alt().map_or_else(|| title.clone(), str::to_owned);
    let media = view.image.media_path().unwrap_or_default();
    let source = view.item.page_url.as_ref().map(|url| SourceDto {
        url: url.clone(),
        domain: view
            .item
            .page_domain
            .clone()
            .or_else(|| {
                url::Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
            })
            .unwrap_or_default(),
        title: view.item.page_title.clone(),
        snippet: view.item.snippet.clone(),
    });
    let animated = view.image.kind.as_str() == "animated";
    let srcset = {
        let mut candidates = Vec::new();
        if view.image.width > THUMB_WIDTHS[0] {
            candidates.push(format!("{} {}w", thumb(&view.image).src, THUMB_WIDTHS[0]));
        }
        if view.image.width > THUMB_WIDTHS[1] {
            candidates.push(format!("{} {}w", thumb(&view.image).large, THUMB_WIDTHS[1]));
        }
        candidates.push(format!("/{media} {}w", view.image.width));
        candidates.join(", ")
    };
    ItemDto {
        id: view.item.id,
        key: view.item.key.clone(),
        url: format!("{origin}{path}"),
        path,
        has_title: real.is_some() || view.item.alt.is_some(),
        title,
        alt,
        description: view.description().map(str::to_owned),
        width: view.image.width,
        height: view.image.height,
        mime: view.image.mime.clone(),
        format: format_name(&view.image.mime).to_owned(),
        bytes: view.image.bytes,
        size: human_size(view.image.bytes),
        thumb: thumb(&view.image),
        original: OriginalDto {
            url: format!("{origin}/{media}"),
            path: format!("/{media}"),
        },
        srcset,
        animated,
        source,
        tags: Vec::new(),
        view_count: view.item.view_count,
        position: view.item.position,
        added_at: view.item.added_at,
        added: iso_date(view.item.added_at),
        gallery: GalleryRef {
            slug: gallery_slug.to_owned(),
            title: gallery_title.to_owned(),
            path: gallery_path(gallery_slug),
            url: format!("{origin}{}", gallery_path(gallery_slug)),
        },
        review: view.item.status == ItemStatus::Review,
    }
}

pub fn public_item_dto(origin: &str, item: &PublicItem) -> ItemDto {
    item_dto(origin, &item.view, &item.gallery_slug, &item.gallery_title)
}

/// A gallery with its cover and tags.
pub fn gallery_dto(conn: &Connection, origin: &str, g: &Gallery) -> Result<GalleryDto> {
    let cover = match g.cover_item_id {
        Some(id) => items::get(conn, id)?
            .filter(|v| v.item.status == ItemStatus::Keep)
            .map(|v| {
                let dto = item_dto(origin, &v, &g.slug, &g.title);
                CoverDto {
                    alt: dto.alt,
                    path: dto.path,
                    thumb: dto.thumb,
                }
            }),
        None => None,
    };
    let tags = tags::gallery_tags(conn, g.id)?
        .iter()
        .map(tag_dto)
        .collect();
    let path = gallery_path(&g.slug);
    Ok(GalleryDto {
        id: g.id,
        slug: g.slug.clone(),
        url: format!("{origin}{path}"),
        path,
        title: g.title.clone(),
        excerpt: excerpt(&g.description, 200),
        description: g.description.clone(),
        image_count: g.item_count,
        view_count: g.view_count,
        created_at: g.created_at,
        updated_at: g.updated_at,
        created: iso_date(g.created_at),
        updated: iso_date(g.updated_at),
        cover,
        tags,
        hidden: g.status == galleries::GalleryStatus::Hidden,
    })
}

pub fn gallery_dtos(
    conn: &Connection,
    origin: &str,
    listing: Listing<Gallery>,
) -> Result<(Vec<GalleryDto>, bool)> {
    let dtos = listing
        .items
        .iter()
        .map(|g| gallery_dto(conn, origin, g))
        .collect::<Result<Vec<_>>>()?;
    Ok((dtos, listing.has_more))
}

pub fn list_galleries(
    conn: &Connection,
    origin: &str,
    sort: Sort,
    page: Page,
    tag: Option<&str>,
) -> Result<(Vec<GalleryDto>, bool)> {
    let mut params = ListParams::new(sort, page);
    params.tag = tag.map(str::to_owned);
    // A gallery without public images has nothing to show.
    params.min_items = 1;
    gallery_dtos(conn, origin, galleries::list(conn, &params)?)
}

pub fn search_galleries(
    conn: &Connection,
    origin: &str,
    params: &SearchParams,
) -> Result<(Vec<GalleryDto>, bool)> {
    gallery_dtos(conn, origin, galleries::search(conn, params)?)
}

/// What a visitor of a gallery page sees: public images of a public gallery; staff
/// also see hidden galleries and review images (all, or only one status).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Public,
    Staff(Option<ItemStatus>),
}

/// A gallery and one page of its images.
pub struct GalleryPage {
    pub gallery: GalleryDto,
    pub items: Vec<ItemDto>,
    pub has_more: bool,
    /// The gallery row and the items' rows, for staff tools.
    pub row: Gallery,
    pub views: Vec<ItemView>,
    /// How many images the audience's filter selects.
    pub total: i64,
}

/// A gallery and one page of its images for `audience`; `None` when it is missing or not visible to it.
pub fn gallery_page_for(
    conn: &Connection,
    origin: &str,
    slug: &str,
    page: u32,
    per_page: u32,
    audience: Audience,
) -> Result<Option<GalleryPage>> {
    let Some(gallery) = galleries::get_by_slug(conn, slug)?
        .filter(|g| audience != Audience::Public || g.status == galleries::GalleryStatus::Public)
    else {
        return Ok(None);
    };
    let filter = match audience {
        Audience::Public => Some(ItemStatus::Keep),
        Audience::Staff(filter) => filter,
    };
    let listing = items::list(conn, gallery.id, filter, Page::numbered(page, per_page))?;
    let dtos = listing
        .items
        .iter()
        .map(|v| item_dto(origin, v, &gallery.slug, &gallery.title))
        .collect();
    let total = match filter {
        Some(status) => items::count(conn, gallery.id, status)?,
        None => {
            items::count(conn, gallery.id, ItemStatus::Keep)?
                + items::count(conn, gallery.id, ItemStatus::Review)?
        }
    };
    Ok(Some(GalleryPage {
        gallery: gallery_dto(conn, origin, &gallery)?,
        items: dtos,
        has_more: listing.has_more,
        row: gallery,
        views: listing.items,
        total,
    }))
}

/// Extra data for the staff tools of a gallery page.
pub struct StaffExtra {
    /// Staff-assigned tags of each listed item.
    pub tags: Vec<Vec<String>>,
    pub cover_key: Option<String>,
    pub review_count: i64,
    pub public_count: i64,
}

pub fn staff_extra(conn: &Connection, gallery: &Gallery, views: &[ItemView]) -> Result<StaffExtra> {
    let tags = views
        .iter()
        .map(|v| {
            Ok(tags::item_tags(conn, v.item.id)?
                .into_iter()
                .filter(|(_, source)| *source == TagSource::Staff)
                .map(|(tag, _)| tag.name)
                .collect())
        })
        .collect::<Result<Vec<Vec<String>>>>()?;
    let cover_key = match gallery.cover_item_id {
        Some(id) => items::get(conn, id)?.map(|v| v.item.key),
        None => None,
    };
    Ok(StaffExtra {
        tags,
        cover_key,
        review_count: items::count(conn, gallery.id, ItemStatus::Review)?,
        public_count: items::count(conn, gallery.id, ItemStatus::Keep)?,
    })
}

/// An image with its surroundings.
pub struct ItemPage {
    pub gallery: GalleryDto,
    pub item: ItemDto,
    pub prev: Option<NeighborDto>,
    pub next: Option<NeighborDto>,
    pub similar: Vec<ItemDto>,
    /// Position among the gallery's public images, 1-based.
    pub index: i64,
    pub total: i64,
    /// The rows behind the page, for staff tools.
    pub row: Gallery,
    pub view: ItemView,
    /// Tags assigned by staff (the ones staff can edit).
    pub staff_tags: Vec<String>,
}

fn neighbor(
    conn: &Connection,
    origin: &str,
    gallery: &Gallery,
    n: Option<crate::db::items::Neighbor>,
) -> Result<Option<NeighborDto>> {
    let Some(n) = n else { return Ok(None) };
    Ok(items::get(conn, n.id)?.map(|view| {
        let dto = item_dto(origin, &view, &gallery.slug, &gallery.title);
        NeighborDto {
            key: dto.key,
            path: dto.path,
            title: dto.title,
            thumb: dto.thumb,
        }
    }))
}

/// Public images of the gallery that share a tag with `item_id`, most viewed first.
fn same_tag_items(
    conn: &Connection,
    gallery_id: i64,
    item_id: i64,
    limit: u32,
) -> Result<Vec<PublicItem>> {
    let sql = format!(
        "{} WHERE i.gallery_id = ?1 AND i.status = 'keep' AND g.status = 'public' AND i.id <> ?2
         AND EXISTS (SELECT 1 FROM item_tags a JOIN item_tags b ON a.tag_id = b.tag_id
                     WHERE a.item_id = i.id AND b.item_id = ?2)
         ORDER BY i.view_count DESC, i.id DESC LIMIT ?3",
        PublicItem::select()
    );
    Ok(conn
        .prepare_cached(&sql)?
        .query_map(params![gallery_id, item_id, limit], PublicItem::from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// An image of a gallery for `audience`; `None` when either is missing or not visible to it.
pub fn item_page_for(
    conn: &Connection,
    origin: &str,
    slug: &str,
    key: &str,
    audience: Audience,
) -> Result<Option<ItemPage>> {
    let staff = audience != Audience::Public;
    let Some(gallery) = galleries::get_by_slug(conn, slug)?
        .filter(|g| staff || g.status == galleries::GalleryStatus::Public)
    else {
        return Ok(None);
    };
    let Some(view) = items::get_by_key(conn, gallery.id, key)?
        .filter(|v| staff || v.item.status == ItemStatus::Keep)
    else {
        return Ok(None);
    };
    // Neighbours and the position follow the image's own queue (public or review).
    let queue = view.item.status;
    let mut item = item_dto(origin, &view, &gallery.slug, &gallery.title);
    let all_tags = tags::item_tags(conn, view.item.id)?;
    item.tags = all_tags.iter().map(|(tag, _)| tag_dto(tag)).collect();
    let staff_tags = all_tags
        .iter()
        .filter(|(_, source)| *source == TagSource::Staff)
        .map(|(tag, _)| tag.name.clone())
        .collect();
    let (prev, next) = items::prev_next(conn, gallery.id, queue, view.item.position)?;
    let index: i64 = conn.query_row(
        "SELECT count(*) FROM items WHERE gallery_id = ?1 AND status = ?3 AND position <= ?2",
        params![gallery.id, view.item.position, queue],
        |row| row.get(0),
    )?;
    let similar_filter = if staff { None } else { Some(ItemStatus::Keep) };
    let mut similar: Vec<ItemDto> =
        items::list_similar(conn, view.item.id, similar_filter, SIMILAR_LIMIT)?
            .iter()
            .map(|v| item_dto(origin, v, &gallery.slug, &gallery.title))
            .collect();
    if similar.len() < SIMILAR_LIMIT as usize {
        let missing = SIMILAR_LIMIT as usize - similar.len();
        for other in same_tag_items(conn, gallery.id, view.item.id, SIMILAR_LIMIT)? {
            if similar.len() >= SIMILAR_LIMIT as usize || missing == 0 {
                break;
            }
            if similar.iter().all(|s| s.id != other.view.item.id) {
                similar.push(public_item_dto(origin, &other));
            }
        }
    }
    let total = items::count(conn, gallery.id, queue)?;
    Ok(Some(ItemPage {
        gallery: gallery_dto(conn, origin, &gallery)?,
        item,
        prev: neighbor(conn, origin, &gallery, prev)?,
        next: neighbor(conn, origin, &gallery, next)?,
        similar,
        index,
        total,
        row: gallery,
        view,
        staff_tags,
    }))
}

pub fn popular_tags(conn: &Connection, page: Page) -> Result<(Vec<TagDto>, bool)> {
    let listing = tags::popular(conn, page)?;
    Ok((
        listing.items.iter().map(tag_dto).collect(),
        listing.has_more,
    ))
}

pub fn tag_by_slug(conn: &Connection, slug: &str) -> Result<Option<TagDto>> {
    Ok(tags::get_by_slug(conn, slug)?
        .filter(|t| t.gallery_count > 0)
        .map(|t| tag_dto(&t)))
}

pub fn list_images(
    conn: &Connection,
    origin: &str,
    sort: ItemSort,
    page: Page,
) -> Result<(Vec<ItemDto>, bool)> {
    let listing = items::list_public(conn, sort, page)?;
    Ok((
        listing
            .items
            .iter()
            .map(|i| public_item_dto(origin, i))
            .collect(),
        listing.has_more,
    ))
}

/// The rankings shown on the galleries hub.
pub struct Hub {
    pub newest: Vec<GalleryDto>,
    pub popular: Vec<GalleryDto>,
    pub trending: Vec<GalleryDto>,
    pub updated: Vec<GalleryDto>,
    pub images: Vec<ItemDto>,
    pub tags: Vec<TagDto>,
}

pub fn hub(conn: &Connection, origin: &str, per_section: u32) -> Result<Hub> {
    let first = Page::first(per_section);
    let galleries_of = |sort| -> Result<Vec<GalleryDto>> {
        Ok(list_galleries(conn, origin, sort, first, None)?.0)
    };
    // Trending images need views; fall back to the lifetime ranking when none are recent.
    let since = unix_day(now()) - galleries::TRENDING_DAYS + 1;
    let mut images: Vec<ItemDto> = views::trending_items(conn, since, first)?
        .items
        .iter()
        .map(|i| public_item_dto(origin, i))
        .collect();
    if images.is_empty() {
        images = list_images(conn, origin, ItemSort::Popular, first)?.0;
    }
    Ok(Hub {
        newest: galleries_of(Sort::New)?,
        popular: galleries_of(Sort::Popular)?,
        trending: galleries_of(Sort::Trending)?,
        updated: galleries_of(Sort::Updated)?,
        images,
        tags: popular_tags(conn, first)?.0,
    })
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Suggestions {
    pub galleries: Vec<SuggestGallery>,
    pub tags: Vec<SuggestTag>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SuggestGallery {
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SuggestTag {
    pub name: String,
    pub path: String,
}

/// Gallery titles and tags that start with what the visitor has typed.
pub fn suggest(conn: &Connection, text: &str) -> Result<Suggestions> {
    let mut found = Suggestions {
        galleries: Vec::new(),
        tags: Vec::new(),
    };
    let params = SearchParams::new(text, Page::first(6));
    for g in galleries::search(conn, &params)?.items {
        if g.item_count > 0 {
            found.galleries.push(SuggestGallery {
                path: gallery_path(&g.slug),
                title: g.title,
            });
        }
    }
    let prefix = slugify_max(text, 60);
    if !prefix.is_empty() {
        let upper = format!("{prefix}\u{10ffff}");
        found.tags = conn
            .prepare_cached(
                "SELECT slug, name FROM tags WHERE slug >= ?1 AND slug < ?2 AND gallery_count > 0
                 ORDER BY gallery_count DESC, slug LIMIT 5",
            )?
            .query_map(params![prefix, upper], |row| {
                let slug: String = row.get(0)?;
                Ok(SuggestTag {
                    path: tag_path(&slug),
                    name: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_cut_at_words() {
        assert_eq!(excerpt("short text", 50), "short text");
        assert_eq!(excerpt("one two three four", 9), "one two…");
        assert_eq!(excerpt("one two  three", 7), "one two…");
        assert_eq!(excerpt("  a   b ", 10), "a b");
        assert_eq!(excerpt("supercalifragilistic", 5), "super…");
        assert!(excerpt(&"слово ".repeat(100), 160).chars().count() <= 161);
    }

    #[test]
    fn percent_encoding_keeps_unreserved_characters() {
        assert_eq!(pct("red-fox_1.~"), "red-fox_1.~");
        assert_eq!(pct("лиса"), "%D0%BB%D0%B8%D1%81%D0%B0");
        assert_eq!(pct("a b/c?"), "a%20b%2Fc%3F");
    }

    #[test]
    fn image_paths_carry_the_title_slug() {
        assert_eq!(
            item_path("fox", "abc", Some("A Red Fox!")),
            "/g/fox/abc-a-red-fox"
        );
        assert_eq!(item_path("fox", "abc", Some("!!!")), "/g/fox/abc");
        assert_eq!(item_path("fox", "abc", None), "/g/fox/abc");
        assert!(item_path("лиса", "abc", None).starts_with("/g/%D0"));
    }
}
