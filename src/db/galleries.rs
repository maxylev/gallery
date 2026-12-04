//! Galleries: creation, editing, listings, rankings and full-text search.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params_from_iter, types::Value};
use serde::Serialize;

use super::{Db, Listing, Page, clean_text, fts, images, images::Orphan, tags, views};
use crate::{
    media::MediaStore,
    slug,
    util::{now, unix_day},
};

text_enum! {
    /// Whether a gallery is shown to visitors.
    pub enum GalleryStatus {
        Public => "public",
        Hidden => "hidden",
    }
}

pub const TITLE_MAX_CHARS: usize = 200;
pub const DESCRIPTION_MAX_CHARS: usize = 5_000;
const QUERY_MAX_CHARS: usize = 300;
const URL_MAX_CHARS: usize = 2_000;
/// Days of views that make a gallery "trending".
pub const TRENDING_DAYS: i64 = 7;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gallery {
    pub id: i64,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub query: String,
    pub source_url: Option<String>,
    pub domain: Option<String>,
    pub lang: Option<String>,
    pub status: GalleryStatus,
    pub owner_id: Option<i64>,
    pub cover_item_id: Option<i64>,
    /// Public (`keep`) items.
    pub item_count: i64,
    pub view_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Gallery {
    const COLUMNS: &'static str = "g.id, g.slug, g.title, g.description, g.query, g.source_url, g.domain, g.lang, \
         g.status, g.owner_id, g.cover_item_id, g.item_count, g.view_count, g.created_at, g.updated_at";

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            slug: row.get(1)?,
            title: row.get(2)?,
            description: row.get(3)?,
            query: row.get(4)?,
            source_url: row.get(5)?,
            domain: row.get(6)?,
            lang: row.get(7)?,
            status: row.get(8)?,
            owner_id: row.get(9)?,
            cover_item_id: row.get(10)?,
            item_count: row.get(11)?,
            view_count: row.get(12)?,
            created_at: row.get(13)?,
            updated_at: row.get(14)?,
        })
    }
}

/// The fields of a gallery to create.
#[derive(Debug, Clone)]
pub struct NewGallery {
    /// Wanted slug; derived from the title when absent. Collisions get `-2`, `-3`, ….
    pub slug: Option<String>,
    pub title: String,
    pub description: String,
    pub query: String,
    pub source_url: Option<String>,
    pub domain: Option<String>,
    pub lang: Option<String>,
    pub status: GalleryStatus,
    pub owner_id: Option<i64>,
}

impl NewGallery {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            slug: None,
            title: title.into(),
            description: String::new(),
            query: String::new(),
            source_url: None,
            domain: None,
            lang: None,
            status: GalleryStatus::Public,
            owner_id: None,
        }
    }
}

/// Create a gallery with a unique slug.
pub fn create(conn: &Connection, new: &NewGallery) -> Result<Gallery> {
    let title = clean_text(&new.title, TITLE_MAX_CHARS).context("a gallery needs a title")?;
    let wanted = new.slug.as_deref().unwrap_or(&title);
    // The writer lock is held, so a slug found free stays free until we insert.
    let slug = slug::unique_slug(wanted, &title, |candidate| {
        conn.query_row(
            "SELECT 1 FROM galleries WHERE slug = ?1",
            [candidate],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    });
    let now = now();
    conn.execute(
        "INSERT INTO galleries (slug, title, description, query, source_url, domain, lang, status,
                                owner_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        rusqlite::params![
            slug,
            title,
            clean_text(&new.description, DESCRIPTION_MAX_CHARS).unwrap_or_default(),
            clean_text(&new.query, QUERY_MAX_CHARS).unwrap_or_default(),
            new.source_url
                .as_deref()
                .and_then(|u| clean_text(u, URL_MAX_CHARS)),
            new.domain.as_deref().and_then(|d| clean_text(d, 100)),
            new.lang.as_deref().and_then(|l| clean_text(l, 16)),
            new.status,
            new.owner_id,
            now,
        ],
    )?;
    let id = conn.last_insert_rowid();
    fts::index_gallery(conn, id)?;
    get(conn, id)?.context("gallery vanished after insert")
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Gallery>> {
    let sql = format!(
        "SELECT {} FROM galleries g WHERE g.id = ?1",
        Gallery::COLUMNS
    );
    Ok(conn.query_row(&sql, [id], Gallery::from_row).optional()?)
}

pub fn get_by_slug(conn: &Connection, slug: &str) -> Result<Option<Gallery>> {
    let sql = format!(
        "SELECT {} FROM galleries g WHERE g.slug = ?1",
        Gallery::COLUMNS
    );
    Ok(conn.query_row(&sql, [slug], Gallery::from_row).optional()?)
}

/// Changes to a gallery; `None` leaves a field alone.
#[derive(Debug, Clone, Default)]
pub struct GalleryPatch {
    /// A new slug (normalized like any slug). The old one redirects to it.
    pub slug: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub status: Option<GalleryStatus>,
    /// Replaces all tags of the gallery.
    pub tags: Option<Vec<String>>,
    /// An item of this gallery, or `None` inside to pick the first public item.
    pub cover_item_id: Option<Option<i64>>,
}

/// Apply `patch`. Returns the updated gallery, or `None` if it does not exist.
pub fn update(conn: &Connection, id: i64, patch: &GalleryPatch) -> Result<Option<Gallery>> {
    let Some(current) = get(conn, id)? else {
        return Ok(None);
    };
    let title = match &patch.title {
        Some(title) => clean_text(title, TITLE_MAX_CHARS).context("a gallery needs a title")?,
        None => current.title.clone(),
    };
    let description = match &patch.description {
        Some(text) => clean_text(text, DESCRIPTION_MAX_CHARS).unwrap_or_default(),
        None => current.description.clone(),
    };
    let status = patch.status.unwrap_or(current.status);
    if let Some(wanted) = &patch.slug {
        rename_slug(conn, &current, wanted)?;
    }
    conn.execute(
        "UPDATE galleries SET title = ?2, description = ?3, status = ?4, updated_at = ?5,
                description_source = CASE WHEN ?6 THEN 'staff' ELSE description_source END
         WHERE id = ?1",
        rusqlite::params![
            id,
            title,
            description,
            status,
            now(),
            patch.description.is_some()
        ],
    )?;
    if let Some(cover) = patch.cover_item_id {
        if let Some(item_id) = cover {
            let belongs: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM items WHERE id = ?1 AND gallery_id = ?2 AND status = 'keep')",
                [item_id, id],
                |row| row.get(0),
            )?;
            ensure!(belongs, "the cover must be a public item of this gallery");
        }
        conn.execute(
            "UPDATE galleries SET cover_item_id = ?2 WHERE id = ?1",
            rusqlite::params![id, cover],
        )?;
        if cover.is_none() {
            refresh(conn, id)?;
        }
    }
    if let Some(names) = &patch.tags {
        tags::set_gallery_tags(conn, id, names)?;
    } else if status != current.status {
        tags::recount_for_gallery(conn, id)?;
    }
    fts::index_gallery(conn, id)?;
    get(conn, id)
}

/// Change a gallery's slug. The new slug must be free (a redirect of this
/// gallery's own old slugs does not count); the old one starts redirecting.
fn rename_slug(conn: &Connection, current: &Gallery, wanted: &str) -> Result<()> {
    let slug = slug::slugify(wanted);
    ensure!(
        !slug.is_empty() && slug == wanted,
        "a slug has lowercase letters, digits and '-' only (at most {} bytes)",
        slug::MAX_SLUG_BYTES
    );
    if slug == current.slug {
        return Ok(());
    }
    let taken: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM galleries WHERE slug = ?1)",
        [&slug],
        |row| row.get(0),
    )?;
    ensure!(
        !taken,
        "the slug {slug:?} is already used by another gallery"
    );
    // The slug may be an old name of this or of another gallery: it now belongs here.
    conn.execute("DELETE FROM slug_redirects WHERE old_slug = ?1", [&slug])?;
    conn.execute(
        "INSERT OR REPLACE INTO slug_redirects (old_slug, gallery_id, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![current.slug, current.id, now()],
    )?;
    conn.execute(
        "UPDATE galleries SET slug = ?2 WHERE id = ?1",
        rusqlite::params![current.id, slug],
    )?;
    Ok(())
}

/// The current slug of the gallery that used to be called `old_slug`.
pub fn redirect_target(conn: &Connection, old_slug: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT g.slug FROM slug_redirects r JOIN galleries g ON g.id = r.gallery_id
             WHERE r.old_slug = ?1",
            [old_slug],
            |row| row.get(0),
        )
        .optional()?)
}

/// Recompute the public item count and make sure the cover is a public item.
pub fn refresh(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE galleries SET
            item_count = (SELECT count(*) FROM items WHERE gallery_id = ?1 AND status = 'keep'),
            cover_item_id = CASE
                WHEN cover_item_id IS NOT NULL AND EXISTS (
                    SELECT 1 FROM items WHERE id = galleries.cover_item_id
                        AND gallery_id = ?1 AND status = 'keep')
                THEN cover_item_id
                ELSE (SELECT id FROM items WHERE gallery_id = ?1 AND status = 'keep'
                      ORDER BY position LIMIT 1)
            END
         WHERE id = ?1",
        [id],
    )?;
    Ok(())
}

/// Mark a gallery as changed now.
pub fn touch(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE galleries SET updated_at = ?2 WHERE id = ?1",
        rusqlite::params![id, now()],
    )?;
    Ok(())
}

/// Delete a gallery with its items, links and view counters. Returns the
/// images nothing else shows any more; remove their files after committing.
pub fn delete(conn: &Connection, id: i64) -> Result<Vec<Orphan>> {
    let image_ids = conn
        .prepare_cached("SELECT DISTINCT image_id FROM items WHERE gallery_id = ?1")?
        .query_map([id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let tag_ids = tags::gallery_tag_ids(conn, id)?;
    views::forget_gallery(conn, id)?;
    conn.execute("DELETE FROM galleries WHERE id = ?1", [id])?;
    tags::recount(conn, &tag_ids)?;
    let mut orphans = Vec::new();
    for image_id in image_ids {
        orphans.extend(images::release_if_unreferenced(conn, image_id)?);
    }
    Ok(orphans)
}

/// [`delete`] in its own transaction, then remove the files of images that
/// nothing shows any more. Returns whether the gallery existed.
pub fn delete_with_media(db: &Db, media: &MediaStore, id: i64) -> Result<bool> {
    let orphans = db.write(|tx| {
        if get(tx, id)?.is_none() {
            return Ok(None);
        }
        delete(tx, id).map(Some)
    })?;
    let Some(orphans) = orphans else {
        return Ok(false);
    };
    for orphan in &orphans {
        media.remove(orphan)?;
    }
    Ok(true)
}

/// Public galleries (or all, with `include_hidden`).
pub fn count(conn: &Connection, include_hidden: bool) -> Result<i64> {
    let sql = if include_hidden {
        "SELECT count(*) FROM galleries"
    } else {
        "SELECT count(*) FROM galleries WHERE status = 'public'"
    };
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

/// How galleries are ranked in a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    /// Newest first.
    New,
    /// Most viewed.
    Popular,
    /// Most views in the last [`TRENDING_DAYS`] days; galleries without recent views are omitted.
    Trending,
    /// Most recently changed.
    Updated,
    /// Most public images.
    Largest,
}

impl std::str::FromStr for Sort {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Ok(match text {
            "new" => Self::New,
            "popular" => Self::Popular,
            "trending" => Self::Trending,
            "updated" => Self::Updated,
            "largest" => Self::Largest,
            other => anyhow::bail!(
                "unknown sort {other:?}; use new, popular, trending, updated or largest"
            ),
        })
    }
}

/// Filters of a listing.
#[derive(Debug, Clone)]
pub struct ListParams {
    pub sort: Sort,
    /// Include hidden galleries (staff).
    pub include_hidden: bool,
    /// Only galleries with at least this many public items.
    pub min_items: i64,
    pub tag: Option<String>,
    pub owner_id: Option<i64>,
    pub page: Page,
}

impl ListParams {
    pub fn new(sort: Sort, page: Page) -> Self {
        Self {
            sort,
            include_hidden: false,
            min_items: 0,
            tag: None,
            owner_id: None,
            page,
        }
    }
}

/// Collects `WHERE` conditions with their bound values.
#[derive(Default)]
struct Filter {
    conditions: Vec<String>,
    values: Vec<Value>,
}

impl Filter {
    /// A condition without parameters.
    fn when(&mut self, condition: &str) {
        self.conditions.push(condition.to_owned());
    }

    /// A condition with one `?` placeholder bound to `value`.
    fn bind(&mut self, condition: &str, value: Value) {
        // Placeholders are numbered by position so the final LIMIT can follow.
        self.values.push(value);
        let number = self.values.len();
        self.conditions
            .push(condition.replace('?', &format!("?{number}")));
    }

    fn visibility(&mut self, include_hidden: bool) {
        if !include_hidden {
            self.when("g.status = 'public'");
        }
    }

    fn tag(&mut self, slug: &str) {
        self.bind(
            "g.id IN (SELECT gt.gallery_id FROM gallery_tags gt WHERE gt.tag_id = (SELECT id FROM tags WHERE slug = ?))",
            Value::Text(slug.to_owned()),
        );
    }

    fn clause(&self) -> String {
        if self.conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", self.conditions.join(" AND "))
        }
    }
}

fn run(
    conn: &Connection,
    sql: &str,
    mut values: Vec<Value>,
    page: Page,
) -> Result<Listing<Gallery>> {
    values.push(Value::Integer(page.fetch()));
    values.push(Value::Integer(i64::from(page.offset)));
    let n = values.len();
    let sql = format!("{sql} LIMIT ?{} OFFSET ?{n}", n - 1);
    let rows = conn
        .prepare_cached(&sql)?
        .query_map(params_from_iter(values), Gallery::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Listing::new(rows, page))
}

/// A ranked page of galleries.
pub fn list(conn: &Connection, params: &ListParams) -> Result<Listing<Gallery>> {
    let mut filter = Filter::default();
    filter.visibility(params.include_hidden);
    if params.min_items > 0 {
        filter.bind("g.item_count >= ?", Value::Integer(params.min_items));
    }
    if let Some(tag) = &params.tag {
        filter.tag(tag);
    }
    if let Some(owner) = params.owner_id {
        filter.bind("g.owner_id = ?", Value::Integer(owner));
    }
    let columns = Gallery::COLUMNS;
    if params.sort == Sort::Trending {
        let since = unix_day(now()) - TRENDING_DAYS + 1;
        filter.bind("v.day >= ?", Value::Integer(since));
        let sql = format!(
            "SELECT {columns} FROM views_daily v JOIN galleries g ON g.id = v.id {} AND v.kind = 'g'
             GROUP BY g.id ORDER BY sum(v.count) DESC, g.id DESC",
            filter.clause()
        );
        return run(conn, &sql, filter.values, params.page);
    }
    let order = match params.sort {
        Sort::New => "g.created_at DESC, g.id DESC",
        Sort::Popular => "g.view_count DESC, g.id DESC",
        Sort::Updated => "g.updated_at DESC, g.id DESC",
        Sort::Largest => "g.item_count DESC, g.id DESC",
        Sort::Trending => unreachable!("handled above"),
    };
    let sql = format!(
        "SELECT {columns} FROM galleries g {} ORDER BY {order}",
        filter.clause()
    );
    run(conn, &sql, filter.values, params.page)
}

/// How search results are ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSort {
    Relevance,
    New,
    Popular,
    Largest,
    Updated,
}

impl std::str::FromStr for SearchSort {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Ok(match text {
            "relevance" => Self::Relevance,
            "new" => Self::New,
            "popular" => Self::Popular,
            "largest" => Self::Largest,
            "updated" => Self::Updated,
            other => {
                anyhow::bail!(
                    "unknown sort {other:?}; use relevance, new, popular, largest or updated"
                )
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct SearchParams {
    /// Free text; every word must match (the last as a prefix).
    pub text: String,
    pub tag: Option<String>,
    pub min_images: Option<i64>,
    /// Only galleries created at or after this time.
    pub since: Option<i64>,
    pub sort: SearchSort,
    pub include_hidden: bool,
    pub page: Page,
}

impl SearchParams {
    pub fn new(text: impl Into<String>, page: Page) -> Self {
        Self {
            text: text.into(),
            tag: None,
            min_images: None,
            since: None,
            sort: SearchSort::Relevance,
            include_hidden: false,
            page,
        }
    }
}

/// Full-text search over titles, descriptions, queries and tags.
pub fn search(conn: &Connection, params: &SearchParams) -> Result<Listing<Gallery>> {
    let Some(query) = fts::match_query(&params.text) else {
        return Ok(Listing {
            items: Vec::new(),
            has_more: false,
        });
    };
    let mut filter = Filter::default();
    filter.bind("galleries_fts MATCH ?", Value::Text(query));
    filter.visibility(params.include_hidden);
    if let Some(min) = params.min_images {
        filter.bind("g.item_count >= ?", Value::Integer(min));
    }
    if let Some(since) = params.since {
        filter.bind("g.created_at >= ?", Value::Integer(since));
    }
    if let Some(tag) = &params.tag {
        filter.tag(tag);
    }
    let order = match params.sort {
        // Titles weigh most, then tags, descriptions and the original query.
        SearchSort::Relevance => "bm25(galleries_fts, 10.0, 2.0, 1.0, 5.0), g.id DESC",
        SearchSort::New => "g.created_at DESC, g.id DESC",
        SearchSort::Popular => "g.view_count DESC, g.id DESC",
        SearchSort::Largest => "g.item_count DESC, g.id DESC",
        SearchSort::Updated => "g.updated_at DESC, g.id DESC",
    };
    let sql = format!(
        "SELECT {} FROM galleries_fts JOIN galleries g ON g.id = galleries_fts.rowid {} ORDER BY {order}",
        Gallery::COLUMNS,
        filter.clause()
    );
    run(conn, &sql, filter.values, params.page)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::{Db, items::tests::add_item, testing};

    pub(crate) fn make(db: &Db, title: &str) -> Gallery {
        db.write(|tx| create(tx, &NewGallery::new(title))).unwrap()
    }

    fn titles(listing: &Listing<Gallery>) -> Vec<&str> {
        listing.items.iter().map(|g| g.title.as_str()).collect()
    }

    #[test]
    fn slugs_are_unique_and_unicode() {
        let (_dir, db) = testing::open();
        let a = make(&db, "Red Fox");
        let b = make(&db, "Red fox!");
        let c = make(&db, "Красная лиса");
        let d = make(&db, "🦊");
        assert_eq!((a.slug.as_str(), b.slug.as_str()), ("red-fox", "red-fox-2"));
        assert_eq!(c.slug, "красная-лиса");
        assert_eq!(
            d.slug, "item",
            "a title without letters falls back to a generic slug"
        );
        let wanted = db
            .write(|tx| {
                create(
                    tx,
                    &NewGallery {
                        slug: Some("Custom Slug".into()),
                        ..NewGallery::new("x")
                    },
                )
            })
            .unwrap();
        assert_eq!(wanted.slug, "custom-slug");
        assert!(db.write(|tx| create(tx, &NewGallery::new("   "))).is_err());
        let found = db.read(|c| get_by_slug(c, "red-fox-2")).unwrap().unwrap();
        assert_eq!(found, b);
        assert_eq!(db.read(|c| get(c, a.id)).unwrap().unwrap(), a);
        assert!(db.read(|c| get(c, 999)).unwrap().is_none());
        assert_eq!(db.read(|c| count(c, false)).unwrap(), 5);
    }

    #[test]
    fn update_edits_fields_status_and_tags() {
        let (_dir, db) = testing::open();
        let g = make(&db, "Old");
        let patch = GalleryPatch {
            title: Some(" New title ".into()),
            description: Some("About foxes".into()),
            status: Some(GalleryStatus::Hidden),
            tags: Some(vec!["Red Fox".into(), "red  fox".into(), "Winter".into()]),
            ..GalleryPatch::default()
        };
        let updated = db.write(|tx| update(tx, g.id, &patch)).unwrap().unwrap();
        assert_eq!(updated.title, "New title");
        assert_eq!(updated.description, "About foxes");
        assert_eq!(updated.status, GalleryStatus::Hidden);
        assert_eq!(
            updated.slug, "old",
            "the URL stays stable when the title changes"
        );
        let tag_names: Vec<String> = db
            .read(|c| tags::gallery_tags(c, g.id))
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(tag_names, ["Red Fox", "Winter"]);
        assert!(db.write(|tx| update(tx, 999, &patch)).unwrap().is_none());
        let blank = GalleryPatch {
            title: Some("  ".into()),
            ..GalleryPatch::default()
        };
        assert!(db.write(|tx| update(tx, g.id, &blank)).is_err());
    }

    #[test]
    fn listings_follow_each_sort_and_paginate() {
        let (_dir, db) = testing::open();
        let a = make(&db, "A");
        let b = make(&db, "B");
        let c = make(&db, "C");
        db.write(|tx| {
            tx.execute("UPDATE galleries SET created_at = 100, updated_at = 300, view_count = 5 WHERE id = ?1", [a.id])?;
            tx.execute("UPDATE galleries SET created_at = 200, updated_at = 100, view_count = 9 WHERE id = ?1", [b.id])?;
            tx.execute("UPDATE galleries SET created_at = 300, updated_at = 200, view_count = 1, item_count = 7 WHERE id = ?1", [c.id])?;
            Ok(())
        })
        .unwrap();
        let ranked = |sort| {
            db.read(|conn| list(conn, &ListParams::new(sort, Page::first(10))))
                .unwrap()
        };
        assert_eq!(titles(&ranked(Sort::New)), ["C", "B", "A"]);
        assert_eq!(titles(&ranked(Sort::Popular)), ["B", "A", "C"]);
        assert_eq!(titles(&ranked(Sort::Updated)), ["A", "C", "B"]);
        assert_eq!(titles(&ranked(Sort::Largest))[0], "C");
        let page = db
            .read(|conn| list_page(conn, Sort::New, Page::new(1, 1)))
            .unwrap();
        assert_eq!((titles(&page), page.has_more), (vec!["B"], true));
        let last = db
            .read(|conn| list_page(conn, Sort::New, Page::new(2, 1)))
            .unwrap();
        assert_eq!((titles(&last), last.has_more), (vec!["A"], false));
    }

    fn list_page(conn: &Connection, sort: Sort, page: Page) -> Result<Listing<Gallery>> {
        list(conn, &ListParams::new(sort, page))
    }

    #[test]
    fn hidden_galleries_and_filters_are_applied() {
        let (_dir, db) = testing::open();
        let a = make(&db, "A");
        let b = make(&db, "B");
        db.write(|tx| {
            update(
                tx,
                b.id,
                &GalleryPatch {
                    status: Some(GalleryStatus::Hidden),
                    tags: Some(vec!["fox".into()]),
                    ..GalleryPatch::default()
                },
            )?;
            update(
                tx,
                a.id,
                &GalleryPatch {
                    tags: Some(vec!["fox".into(), "snow".into()]),
                    ..GalleryPatch::default()
                },
            )?;
            tx.execute(
                "UPDATE galleries SET owner_id = NULL, item_count = 3 WHERE id = ?1",
                [a.id],
            )?;
            Ok(())
        })
        .unwrap();
        let params = |tag: Option<&str>, hidden, min| ListParams {
            tag: tag.map(str::to_owned),
            include_hidden: hidden,
            min_items: min,
            ..ListParams::new(Sort::New, Page::first(10))
        };
        let get = |p: ListParams| db.read(|c| list(c, &p)).unwrap();
        assert_eq!(titles(&get(params(None, false, 0))), ["A"]);
        assert_eq!(titles(&get(params(None, true, 0))), ["B", "A"]);
        assert_eq!(titles(&get(params(Some("fox"), false, 0))), ["A"]);
        assert_eq!(titles(&get(params(Some("fox"), true, 0))), ["B", "A"]);
        assert_eq!(titles(&get(params(Some("snow"), true, 0))), ["A"]);
        assert!(get(params(Some("nope"), true, 0)).items.is_empty());
        assert_eq!(titles(&get(params(None, true, 2))), ["A"]);
        // Tag counts only include public galleries.
        let fox = db.read(|c| tags::get_by_slug(c, "fox")).unwrap().unwrap();
        assert_eq!(fox.gallery_count, 1);
        db.write(|tx| {
            update(
                tx,
                b.id,
                &GalleryPatch {
                    status: Some(GalleryStatus::Public),
                    ..GalleryPatch::default()
                },
            )
        })
        .unwrap();
        let fox = db.read(|c| tags::get_by_slug(c, "fox")).unwrap().unwrap();
        assert_eq!(fox.gallery_count, 2);
    }

    #[test]
    fn search_matches_text_tags_and_filters() {
        let (_dir, db) = testing::open();
        let fox = make(&db, "Red fox in snow");
        let cat = make(&db, "Sleeping cats");
        let hidden = make(&db, "Secret fox");
        db.write(|tx| {
            update(
                tx,
                fox.id,
                &GalleryPatch {
                    description: Some("Winter photos".into()),
                    tags: Some(vec!["Canis".into()]),
                    ..Default::default()
                },
            )?;
            update(
                tx,
                hidden.id,
                &GalleryPatch {
                    status: Some(GalleryStatus::Hidden),
                    ..Default::default()
                },
            )?;
            tx.execute(
                "UPDATE galleries SET item_count = 5, created_at = 1000 WHERE id = ?1",
                [fox.id],
            )?;
            tx.execute(
                "UPDATE galleries SET item_count = 1, created_at = 500 WHERE id = ?1",
                [cat.id],
            )?;
            Ok(())
        })
        .unwrap();
        let search = |text: &str, tweak: &dyn Fn(&mut SearchParams)| {
            let mut p = SearchParams::new(text, Page::first(10));
            tweak(&mut p);
            db.read(|c| super::search(c, &p)).unwrap()
        };
        assert_eq!(titles(&search("fox", &|_| {})), ["Red fox in snow"]);
        assert_eq!(
            titles(&search("red fo", &|_| {})),
            ["Red fox in snow"],
            "prefix on the last word"
        );
        assert_eq!(
            titles(&search("winter", &|_| {})),
            ["Red fox in snow"],
            "descriptions are indexed"
        );
        assert_eq!(
            titles(&search("canis", &|_| {})),
            ["Red fox in snow"],
            "tags are indexed"
        );
        assert_eq!(search("fox", &|p| p.include_hidden = true).items.len(), 2);
        assert!(
            search("fox OR cats", &|_| {}).items.is_empty(),
            "operators are plain words"
        );
        assert!(search("", &|_| {}).items.is_empty());
        assert!(search("fox", &|p| p.min_images = Some(6)).items.is_empty());
        assert!(search("fox", &|p| p.since = Some(2000)).items.is_empty());
        assert_eq!(
            search("fox", &|p| p.tag = Some("canis".into())).items.len(),
            1
        );
        assert!(
            search("fox", &|p| p.tag = Some("other".into()))
                .items
                .is_empty()
        );
        let all = search("s", &|p| p.sort = SearchSort::New);
        assert_eq!(titles(&all), ["Red fox in snow", "Sleeping cats"]);
        assert_eq!(
            titles(&search("s", &|p| p.sort = SearchSort::Largest)),
            ["Red fox in snow", "Sleeping cats"]
        );
        assert_eq!(
            search("s", &|p| p.sort = SearchSort::Popular).items.len(),
            2
        );
        // An edit is reflected in the index, and a delete removes the row.
        db.write(|tx| {
            update(
                tx,
                cat.id,
                &GalleryPatch {
                    title: Some("Sleeping dogs".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert!(search("cats", &|_| {}).items.is_empty());
        assert_eq!(search("dogs", &|_| {}).items.len(), 1);
        db.write(|tx| delete(tx, cat.id)).unwrap();
        assert!(search("dogs", &|_| {}).items.is_empty());
    }

    #[test]
    fn trending_counts_recent_daily_views() {
        let (_dir, db) = testing::open();
        let a = make(&db, "A");
        let b = make(&db, "B");
        let c = make(&db, "C");
        let today = unix_day(now());
        db.write(|tx| {
            for (id, day, count) in [
                (a.id, today, 3),
                (b.id, today - 2, 10),
                (c.id, today - 30, 99),
                (a.id, today - 1, 4),
            ] {
                tx.execute(
                    "INSERT INTO views_daily VALUES ('g', ?1, ?2, ?3)",
                    [id, day, count],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let trending = db
            .read(|conn| list_page(conn, Sort::Trending, Page::first(10)))
            .unwrap();
        assert_eq!(titles(&trending), ["B", "A"]);
    }

    #[test]
    fn deleting_a_gallery_removes_its_items_and_reports_orphaned_images() {
        let (_dir, db) = testing::open();
        let a = make(&db, "A");
        let b = make(&db, "B");
        let shared = add_item(&db, &a, "shared");
        add_item(&db, &a, "only-a");
        add_item(&db, &b, "shared");
        let orphans = db.write(|tx| delete(tx, a.id)).unwrap();
        assert_eq!(orphans.len(), 1, "the shared image is still shown by B");
        assert_ne!(orphans[0].sha256, shared.image.sha256);
        assert!(db.read(|c| get(c, a.id)).unwrap().is_none());
        let remaining: i64 = db
            .read(|c| Ok(c.query_row("SELECT count(*) FROM items", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(remaining, 1);
        let fts: i64 = db
            .read(|c| Ok(c.query_row("SELECT count(*) FROM items_fts", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(fts, 1);
    }

    #[test]
    fn deleting_with_media_removes_files_only_for_unshared_images() {
        let (dir, db) = testing::open();
        let media = MediaStore::new(dir.path());
        let a = make(&db, "A");
        let b = make(&db, "B");
        let only = add_item(&db, &a, "only-a");
        let shared = add_item(&db, &a, "shared");
        add_item(&db, &b, "shared");
        for view in [&only, &shared] {
            media
                .store_original(&view.image.sha256, "png", b"x")
                .unwrap();
        }
        assert!(delete_with_media(&db, &media, a.id).unwrap());
        assert!(!dir.path().join(only.image.media_path().unwrap()).exists());
        assert!(dir.path().join(shared.image.media_path().unwrap()).exists());
        assert!(!delete_with_media(&db, &media, a.id).unwrap());
    }

    #[test]
    fn cover_follows_public_items() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let first = add_item(&db, &g, "one");
        let second = add_item(&db, &g, "two");
        let g = db.read(|c| get(c, g.id)).unwrap().unwrap();
        assert_eq!((g.cover_item_id, g.item_count), (Some(first.item.id), 2));
        db.write(|tx| {
            update(
                tx,
                g.id,
                &GalleryPatch {
                    cover_item_id: Some(Some(second.item.id)),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert_eq!(
            db.read(|c| get(c, g.id)).unwrap().unwrap().cover_item_id,
            Some(second.item.id)
        );
        // A foreign or missing item cannot be the cover.
        assert!(
            db.write(|tx| update(
                tx,
                g.id,
                &GalleryPatch {
                    cover_item_id: Some(Some(999)),
                    ..Default::default()
                }
            ))
            .is_err()
        );
        let reset = db
            .write(|tx| {
                update(
                    tx,
                    g.id,
                    &GalleryPatch {
                        cover_item_id: Some(None),
                        ..Default::default()
                    },
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(reset.cover_item_id, Some(first.item.id));
    }
}
