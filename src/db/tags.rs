//! Tags on galleries and items.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::Serialize;

use super::{Listing, Page, fts};
use crate::slug::slugify_max;

/// The most tags one gallery or item carries.
pub const MAX_TAGS: usize = 30;
const NAME_MAX_CHARS: usize = 50;

text_enum! {
    /// Where an item tag came from.
    pub enum TagSource {
        Ai => "ai",
        Staff => "staff",
        Page => "page",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tag {
    pub id: i64,
    pub slug: String,
    pub name: String,
    /// Public galleries that carry the tag.
    pub gallery_count: i64,
}

impl Tag {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            slug: row.get(1)?,
            name: row.get(2)?,
            gallery_count: row.get(3)?,
        })
    }
}

/// The URL slug and display name of a tag, or `None` when the text has no
/// letters or digits. Whitespace collapses, controls vanish, and the name is capped.
pub fn normalize(name: &str) -> Option<(String, String)> {
    let display: String = name
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let display: String = display.chars().take(NAME_MAX_CHARS).collect();
    let slug = slugify_max(&display, 60);
    (!slug.is_empty()).then(|| (slug, display.trim().to_owned()))
}

/// Normalize and deduplicate a list of tag names, keeping the first spelling.
fn normalized(names: &[String]) -> Vec<(String, String)> {
    let mut unique = BTreeMap::new();
    let mut order = Vec::new();
    for (slug, name) in names.iter().filter_map(|name| normalize(name)) {
        if let std::collections::btree_map::Entry::Vacant(entry) = unique.entry(slug.clone()) {
            entry.insert(name);
            order.push(slug);
        }
    }
    order
        .into_iter()
        .take(MAX_TAGS)
        .map(|slug| {
            let name = unique
                .remove(&slug)
                .expect("every ordered slug was inserted");
            (slug, name)
        })
        .collect()
}

/// The tag with this name, created when new. The first spelling of a slug wins.
pub fn upsert(conn: &Connection, name: &str) -> Result<Option<Tag>> {
    let Some((slug, display)) = normalize(name) else {
        return Ok(None);
    };
    upsert_normalized(conn, &slug, &display).map(Some)
}

fn upsert_normalized(conn: &Connection, slug: &str, name: &str) -> Result<Tag> {
    conn.execute(
        "INSERT INTO tags (slug, name) VALUES (?1, ?2) ON CONFLICT (slug) DO NOTHING",
        [slug, name],
    )?;
    Ok(conn.query_row(
        "SELECT id, slug, name, gallery_count FROM tags WHERE slug = ?1",
        [slug],
        Tag::from_row,
    )?)
}

pub fn get_by_slug(conn: &Connection, slug: &str) -> Result<Option<Tag>> {
    Ok(conn
        .query_row(
            "SELECT id, slug, name, gallery_count FROM tags WHERE slug = ?1",
            [slug],
            Tag::from_row,
        )
        .optional()?)
}

/// Recompute the public gallery counts of `tag_ids`.
pub fn recount(conn: &Connection, tag_ids: &[i64]) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "UPDATE tags SET gallery_count = (
             SELECT count(*) FROM gallery_tags gt JOIN galleries g ON g.id = gt.gallery_id
             WHERE gt.tag_id = tags.id AND g.status = 'public')
         WHERE id = ?1",
    )?;
    for id in tag_ids {
        stmt.execute([id])?;
    }
    Ok(())
}

pub(crate) fn gallery_tag_ids(conn: &Connection, gallery_id: i64) -> Result<Vec<i64>> {
    Ok(conn
        .prepare_cached("SELECT tag_id FROM gallery_tags WHERE gallery_id = ?1")?
        .query_map([gallery_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Recompute the counts of every tag of a gallery (after its status changed).
pub(crate) fn recount_for_gallery(conn: &Connection, gallery_id: i64) -> Result<()> {
    recount(conn, &gallery_tag_ids(conn, gallery_id)?)
}

/// Replace the tags of a gallery and return them in the order given.
pub fn set_gallery_tags(conn: &Connection, gallery_id: i64, names: &[String]) -> Result<Vec<Tag>> {
    let old = gallery_tag_ids(conn, gallery_id)?;
    let mut tags = Vec::new();
    for (slug, name) in normalized(names) {
        tags.push(upsert_normalized(conn, &slug, &name)?);
    }
    conn.execute(
        "DELETE FROM gallery_tags WHERE gallery_id = ?1",
        [gallery_id],
    )?;
    for tag in &tags {
        conn.execute(
            "INSERT INTO gallery_tags (gallery_id, tag_id) VALUES (?1, ?2)",
            [gallery_id, tag.id],
        )?;
    }
    let mut affected = old;
    affected.extend(tags.iter().map(|tag| tag.id));
    affected.sort_unstable();
    affected.dedup();
    recount(conn, &affected)?;
    fts::index_gallery(conn, gallery_id)?;
    // Re-read so the returned counts are current.
    tags.iter()
        .map(|tag| Ok(get_by_slug(conn, &tag.slug)?.unwrap_or_else(|| tag.clone())))
        .collect()
}

/// The tags of a gallery, alphabetically.
pub fn gallery_tags(conn: &Connection, gallery_id: i64) -> Result<Vec<Tag>> {
    Ok(conn
        .prepare_cached(
            "SELECT t.id, t.slug, t.name, t.gallery_count FROM gallery_tags gt
             JOIN tags t ON t.id = gt.tag_id WHERE gt.gallery_id = ?1 ORDER BY t.name, t.id",
        )?
        .query_map([gallery_id], Tag::from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Replace the item's tags that came from `source`. A tag the item already
/// carries from another source is left as it is.
pub fn set_item_tags(
    conn: &Connection,
    item_id: i64,
    source: TagSource,
    names: &[String],
) -> Result<()> {
    conn.execute(
        "DELETE FROM item_tags WHERE item_id = ?1 AND source = ?2",
        params![item_id, source],
    )?;
    for (slug, name) in normalized(names) {
        let tag = upsert_normalized(conn, &slug, &name)?;
        conn.execute(
            "INSERT INTO item_tags (item_id, tag_id, source) VALUES (?1, ?2, ?3)
             ON CONFLICT (item_id, tag_id) DO NOTHING",
            params![item_id, tag.id, source],
        )?;
    }
    fts::index_item(conn, item_id)
}

/// The tags of an item with their sources, alphabetically.
pub fn item_tags(conn: &Connection, item_id: i64) -> Result<Vec<(Tag, TagSource)>> {
    Ok(conn
        .prepare_cached(
            "SELECT t.id, t.slug, t.name, t.gallery_count, it.source FROM item_tags it
             JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1 ORDER BY t.name, t.id",
        )?
        .query_map([item_id], |row| Ok((Tag::from_row(row)?, row.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Tags carried by public galleries, most used first.
pub fn popular(conn: &Connection, page: Page) -> Result<Listing<Tag>> {
    let rows = conn
        .prepare_cached(
            "SELECT id, slug, name, gallery_count FROM tags WHERE gallery_count > 0
             ORDER BY gallery_count DESC, slug LIMIT ?1 OFFSET ?2",
        )?
        .query_map(
            params_from_iter([page.fetch(), i64::from(page.offset)]),
            Tag::from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Listing::new(rows, page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{galleries::tests::make, items::tests::add_item, testing};

    fn names(tags: &[Tag]) -> Vec<&str> {
        tags.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn names_normalize_to_slugs() {
        assert_eq!(
            normalize("  Red   Fox "),
            Some(("red-fox".into(), "Red Fox".into()))
        );
        assert_eq!(normalize("Лиса!"), Some(("лиса".into(), "Лиса!".into())));
        assert_eq!(normalize("!!!"), None);
        assert_eq!(normalize("a\u{0}b").unwrap().1, "ab");
        assert_eq!(normalize(&"x".repeat(200)).unwrap().1.len(), NAME_MAX_CHARS);
    }

    #[test]
    fn gallery_tags_are_replaced_deduplicated_and_counted() {
        let (_dir, db) = testing::open();
        let a = make(&db, "A");
        let b = make(&db, "B");
        let set = |g: &crate::db::galleries::Gallery, list: &[&str]| {
            let list: Vec<String> = list.iter().map(|s| (*s).to_owned()).collect();
            db.write(|tx| set_gallery_tags(tx, g.id, &list)).unwrap()
        };
        let tags = set(&a, &["Fox", "fox", "Snow", "???"]);
        assert_eq!(names(&tags), ["Fox", "Snow"]);
        set(&b, &["FOX"]);
        let fox = db.read(|c| get_by_slug(c, "fox")).unwrap().unwrap();
        assert_eq!(
            (fox.name.as_str(), fox.gallery_count),
            ("Fox", 2),
            "the first spelling wins"
        );
        set(&a, &["Snow", "Ice"]);
        let fox = db.read(|c| get_by_slug(c, "fox")).unwrap().unwrap();
        assert_eq!(fox.gallery_count, 1);
        assert_eq!(
            names(&db.read(|c| gallery_tags(c, a.id)).unwrap()),
            ["Ice", "Snow"]
        );
        let listing = db.read(|c| popular(c, Page::first(10))).unwrap();
        assert_eq!(listing.items.len(), 3);
        set(&b, &[]);
        let listing = db.read(|c| popular(c, Page::first(10))).unwrap();
        assert_eq!(names(&listing.items), ["Ice", "Snow"]);
        let many: Vec<String> = (0..50).map(|n| format!("tag {n}")).collect();
        assert_eq!(
            db.write(|tx| set_gallery_tags(tx, a.id, &many))
                .unwrap()
                .len(),
            MAX_TAGS
        );
    }

    #[test]
    fn item_tags_track_their_source() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let item = add_item(&db, &g, "one").item;
        let set = |source, list: &[&str]| {
            let list: Vec<String> = list.iter().map(|s| (*s).to_owned()).collect();
            db.write(|tx| set_item_tags(tx, item.id, source, &list))
                .unwrap();
        };
        set(TagSource::Staff, &["fox"]);
        set(TagSource::Ai, &["fox", "snow", "forest"]);
        let tags = db.read(|c| item_tags(c, item.id)).unwrap();
        let summary: Vec<(&str, TagSource)> =
            tags.iter().map(|(t, s)| (t.name.as_str(), *s)).collect();
        assert_eq!(
            summary,
            [
                ("forest", TagSource::Ai),
                ("fox", TagSource::Staff),
                ("snow", TagSource::Ai)
            ]
        );
        // Regenerating AI tags replaces only the AI ones.
        set(TagSource::Ai, &["owl"]);
        let tags = db.read(|c| item_tags(c, item.id)).unwrap();
        let names: Vec<&str> = tags.iter().map(|(t, _)| t.name.as_str()).collect();
        assert_eq!(names, ["fox", "owl"]);
        // Item search finds tags.
        let hits = db
            .read(|c| crate::db::items::search(c, "owl", Page::first(5)))
            .unwrap();
        assert_eq!(hits.items.len(), 1);
    }
}
