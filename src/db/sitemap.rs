//! Queries for sitemap shards, each covering a fixed id range.
//!
//! Shard `n` holds rows with `id` in `[n * SHARD_SIZE, (n + 1) * SHARD_SIZE)`.
//! Shards are stable (a row never changes shard), cacheable, and read with an
//! indexed range scan, however many rows exist.

use anyhow::Result;
use rusqlite::Connection;

/// Rows per sitemap shard (the protocol's limit is 50 000 URLs per file).
pub const SHARD_SIZE: i64 = 50_000;

/// The id range `[start, end)` of shard `n`.
pub fn shard_range(n: i64) -> (i64, i64) {
    let start = n.saturating_mul(SHARD_SIZE);
    (start, start.saturating_add(SHARD_SIZE))
}

/// The shard a row id belongs to.
pub fn shard_of(id: i64) -> i64 {
    id.div_euclid(SHARD_SIZE)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryEntry {
    pub id: i64,
    pub slug: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemEntry {
    pub id: i64,
    pub gallery_slug: String,
    pub key: String,
    pub title: Option<String>,
    pub added_at: i64,
    pub sha256: String,
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagEntry {
    pub id: i64,
    pub slug: String,
}

/// The highest gallery id, or 0 when there are none. Public or not: shards past
/// the last public row are simply empty.
pub fn max_gallery_id(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM galleries", [], |row| {
            row.get(0)
        })?,
    )
}

pub fn max_item_id(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM items", [], |row| {
            row.get(0)
        })?,
    )
}

pub fn max_tag_id(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM tags", [], |row| {
            row.get(0)
        })?,
    )
}

/// Public galleries with at least one public image in shard `n`.
pub fn galleries(conn: &Connection, n: i64) -> Result<Vec<GalleryEntry>> {
    let (start, end) = shard_range(n);
    Ok(conn
        .prepare_cached(
            "SELECT id, slug, updated_at FROM galleries
             WHERE id >= ?1 AND id < ?2 AND status = 'public' AND item_count > 0 ORDER BY id",
        )?
        .query_map([start, end], |row| {
            Ok(GalleryEntry {
                id: row.get(0)?,
                slug: row.get(1)?,
                updated_at: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Public images of public galleries in shard `n`.
pub fn items(conn: &Connection, n: i64) -> Result<Vec<ItemEntry>> {
    let (start, end) = shard_range(n);
    Ok(conn
        .prepare_cached(
            "SELECT i.id, g.slug, i.key, COALESCE(i.title, im.ai_title, i.page_title), i.added_at, im.sha256, im.mime
             FROM items i JOIN galleries g ON g.id = i.gallery_id JOIN images im ON im.id = i.image_id
             WHERE i.id >= ?1 AND i.id < ?2 AND i.status = 'keep' AND g.status = 'public' ORDER BY i.id",
        )?
        .query_map([start, end], |row| {
            Ok(ItemEntry {
                id: row.get(0)?,
                gallery_slug: row.get(1)?,
                key: row.get(2)?,
                title: row.get(3)?,
                added_at: row.get(4)?,
                sha256: row.get(5)?,
                mime: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Tags carried by a public gallery in shard `n`.
pub fn tags(conn: &Connection, n: i64) -> Result<Vec<TagEntry>> {
    let (start, end) = shard_range(n);
    Ok(conn
        .prepare_cached("SELECT id, slug FROM tags WHERE id >= ?1 AND id < ?2 AND gallery_count > 0 ORDER BY id")?
        .query_map([start, end], |row| {
            Ok(TagEntry {
                id: row.get(0)?,
                slug: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Whether gallery shard `n` lists anything, so empty shards can be left out of the index.
pub fn galleries_shard_has_rows(conn: &Connection, n: i64) -> Result<bool> {
    let (start, end) = shard_range(n);
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM galleries WHERE id >= ?1 AND id < ?2 AND status = 'public' AND item_count > 0)",
        [start, end],
        |row| row.get(0),
    )?)
}

/// Whether image shard `n` lists anything.
pub fn items_shard_has_rows(conn: &Connection, n: i64) -> Result<bool> {
    let (start, end) = shard_range(n);
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM items i JOIN galleries g ON g.id = i.gallery_id
                        WHERE i.id >= ?1 AND i.id < ?2 AND i.status = 'keep' AND g.status = 'public')",
        [start, end],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        galleries::{GalleryPatch, GalleryStatus, tests::make},
        items::tests::add_item,
        tags::set_gallery_tags,
        testing,
    };

    #[test]
    fn shards_are_fixed_id_ranges() {
        assert_eq!(shard_range(0), (0, 50_000));
        assert_eq!(shard_range(3), (150_000, 200_000));
        assert_eq!((shard_of(0), shard_of(49_999), shard_of(50_000)), (0, 0, 1));
    }

    #[test]
    fn shards_list_only_public_rows_in_their_range() {
        let (_dir, db) = testing::open();
        let public = make(&db, "Public");
        let hidden = make(&db, "Hidden");
        let empty = make(&db, "Empty");
        let item = add_item(&db, &public, "a");
        add_item(&db, &hidden, "b");
        db.write(|tx| {
            crate::db::galleries::update(
                tx,
                hidden.id,
                &GalleryPatch {
                    status: Some(GalleryStatus::Hidden),
                    ..Default::default()
                },
            )?;
            set_gallery_tags(tx, public.id, &["fox".into()])?;
            Ok(())
        })
        .unwrap();
        let (galleries_in, items_in, tags_in, max) = db
            .read(|c| {
                Ok((
                    galleries(c, 0)?,
                    items(c, 0)?,
                    tags(c, 0)?,
                    (max_gallery_id(c)?, max_item_id(c)?, max_tag_id(c)?),
                ))
            })
            .unwrap();
        assert_eq!(
            galleries_in
                .iter()
                .map(|g| g.slug.as_str())
                .collect::<Vec<_>>(),
            ["public"]
        );
        assert_eq!(items_in.len(), 1);
        assert_eq!(
            (items_in[0].id, items_in[0].gallery_slug.as_str()),
            (item.item.id, "public")
        );
        assert_eq!(items_in[0].sha256, item.image.sha256);
        assert_eq!(tags_in.len(), 1);
        assert_eq!(max, (empty.id, 2, 1));

        assert!(db.read(|c| galleries_shard_has_rows(c, 0)).unwrap());
        assert!(db.read(|c| items_shard_has_rows(c, 0)).unwrap());
        assert!(!db.read(|c| galleries_shard_has_rows(c, 1)).unwrap());
        assert!(!db.read(|c| items_shard_has_rows(c, 1)).unwrap());
        assert!(db.read(|c| items(c, 7)).unwrap().is_empty());
        let (_dir, empty_db) = testing::open();
        assert_eq!(empty_db.read(max_gallery_id).unwrap(), 0);
    }
}
