//! Items (an image placed in a gallery), similar-image links, and seen URLs.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use super::{
    Db, Listing, Page, clean_text, fts, galleries,
    images::{self, Image, Orphan},
    tags::{self, TagSource},
};
use crate::{
    media::MediaStore,
    util::{now, sha256},
};

text_enum! {
    /// `keep` items are public; `review` items are visible to staff only.
    pub enum ItemStatus {
        Keep => "keep",
        Review => "review",
    }
}

text_enum! {
    /// What was decided about a URL.
    pub enum Decision {
        Keep => "keep",
        Review => "review",
        Discard => "discard",
        Deleted => "deleted",
    }
}

impl From<ItemStatus> for Decision {
    fn from(status: ItemStatus) -> Self {
        match status {
            ItemStatus::Keep => Self::Keep,
            ItemStatus::Review => Self::Review,
        }
    }
}

pub const TITLE_MAX_CHARS: usize = 300;
pub const DESCRIPTION_MAX_CHARS: usize = 5_000;
const URL_MAX_CHARS: usize = 2_000;
const SNIPPET_MAX_CHARS: usize = 1_000;
const NOTE_MAX_CHARS: usize = 300;
const MAX_NOTES: usize = 20;
/// The key is this many hex digits of the SHA-256, extended on a collision.
pub const KEY_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    pub id: i64,
    pub gallery_id: i64,
    pub image_id: i64,
    pub key: String,
    pub status: ItemStatus,
    pub position: i64,
    pub added_at: i64,
    pub added_by: Option<i64>,
    /// The URL of the original file.
    pub origin_url: String,
    /// The web page that shows the image.
    pub page_url: Option<String>,
    pub page_title: Option<String>,
    pub page_domain: Option<String>,
    /// Text around the image on its page.
    pub snippet: Option<String>,
    pub alt: Option<String>,
    /// The Yandex results page the image was found on.
    pub listing_url: Option<String>,
    pub query: Option<String>,
    /// Staff-edited title; `None` falls back to AI and page text.
    pub title: Option<String>,
    pub description: Option<String>,
    pub view_count: i64,
    pub notes: Vec<String>,
    pub evaluation: Option<Value>,
}

fn json_column<T: serde::de::DeserializeOwned>(index: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, error.into())
    })
}

impl Item {
    pub(crate) const COLUMNS: &'static str = "i.id, i.gallery_id, i.image_id, i.key, i.status, i.position, i.added_at, i.added_by, \
         i.origin_url, i.page_url, i.page_title, i.page_domain, i.snippet, i.alt, i.listing_url, i.query, \
         i.title, i.description, i.view_count, i.notes, i.evaluation";
    pub(crate) const COLUMN_COUNT: usize = 21;

    pub(crate) fn from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        let notes: String = row.get(first + 19)?;
        let evaluation: Option<String> = row.get(first + 20)?;
        Ok(Self {
            id: row.get(first)?,
            gallery_id: row.get(first + 1)?,
            image_id: row.get(first + 2)?,
            key: row.get(first + 3)?,
            status: row.get(first + 4)?,
            position: row.get(first + 5)?,
            added_at: row.get(first + 6)?,
            added_by: row.get(first + 7)?,
            origin_url: row.get(first + 8)?,
            page_url: row.get(first + 9)?,
            page_title: row.get(first + 10)?,
            page_domain: row.get(first + 11)?,
            snippet: row.get(first + 12)?,
            alt: row.get(first + 13)?,
            listing_url: row.get(first + 14)?,
            query: row.get(first + 15)?,
            title: row.get(first + 16)?,
            description: row.get(first + 17)?,
            view_count: row.get(first + 18)?,
            notes: json_column(first + 19, &notes)?,
            evaluation: evaluation
                .map(|text| json_column(first + 20, &text))
                .transpose()?,
        })
    }
}

/// An item with its picture.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ItemView {
    pub item: Item,
    pub image: Image,
}

impl ItemView {
    fn select() -> String {
        format!(
            "SELECT {}, {} FROM items i JOIN images im ON im.id = i.image_id",
            Item::COLUMNS,
            Image::COLUMNS
        )
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            item: Item::from_row(row, 0)?,
            image: Image::from_row(row, Item::COLUMN_COUNT)?,
        })
    }

    /// The title to show: staff text, then AI text, then the source page's title.
    pub fn title(&self) -> Option<&str> {
        [
            &self.item.title,
            &self.image.ai.title,
            &self.item.page_title,
        ]
        .into_iter()
        .find_map(|text| text.as_deref())
    }

    /// The alt text to show: staff title, the page's alt, then AI text.
    pub fn alt(&self) -> Option<&str> {
        [&self.item.alt, &self.image.ai.alt, &self.item.title]
            .into_iter()
            .find_map(|text| text.as_deref())
    }

    /// The description to show: staff text, AI text, then the text around the image.
    pub fn description(&self) -> Option<&str> {
        [
            &self.item.description,
            &self.image.ai.description,
            &self.item.snippet,
        ]
        .into_iter()
        .find_map(|text| text.as_deref())
    }
}

/// An item with its gallery's identity, for site-wide listings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PublicItem {
    pub view: ItemView,
    pub gallery_slug: String,
    pub gallery_title: String,
}

impl PublicItem {
    pub(crate) fn select() -> String {
        format!(
            "SELECT {}, {}, g.slug, g.title FROM items i
             JOIN galleries g ON g.id = i.gallery_id JOIN images im ON im.id = i.image_id",
            Item::COLUMNS,
            Image::COLUMNS
        )
    }

    pub(crate) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let last = Item::COLUMN_COUNT + Image::COLUMN_COUNT;
        Ok(Self {
            view: ItemView::from_row(row)?,
            gallery_slug: row.get(last)?,
            gallery_title: row.get(last + 1)?,
        })
    }
}

/// An item to add to a gallery.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub gallery_id: i64,
    pub image_id: i64,
    pub status: ItemStatus,
    pub added_by: Option<i64>,
    pub origin_url: String,
    pub page_url: Option<String>,
    pub page_title: Option<String>,
    pub page_domain: Option<String>,
    pub snippet: Option<String>,
    pub alt: Option<String>,
    pub listing_url: Option<String>,
    pub query: Option<String>,
    pub notes: Vec<String>,
    pub evaluation: Option<Value>,
}

impl NewItem {
    pub fn new(gallery_id: i64, image_id: i64, origin_url: impl Into<String>) -> Self {
        Self {
            gallery_id,
            image_id,
            status: ItemStatus::Keep,
            added_by: None,
            origin_url: origin_url.into(),
            page_url: None,
            page_title: None,
            page_domain: None,
            snippet: None,
            alt: None,
            listing_url: None,
            query: None,
            notes: Vec::new(),
            evaluation: None,
        }
    }
}

/// The result of [`insert`].
#[derive(Debug, Clone, PartialEq)]
pub enum Inserted {
    Created(ItemView),
    /// The gallery already shows this image; nothing was changed.
    Existing(ItemView),
}

impl Inserted {
    pub fn view(&self) -> &ItemView {
        match self {
            Self::Created(view) | Self::Existing(view) => view,
        }
    }
}

fn text(value: &Option<String>, max_chars: usize) -> Option<String> {
    value
        .as_deref()
        .and_then(|text| clean_text(text, max_chars))
}

/// Add an image to a gallery, unless it is already there.
pub fn insert(conn: &Connection, new: &NewItem) -> Result<Inserted> {
    if let Some(existing) = find_by_image(conn, new.gallery_id, new.image_id)? {
        return Ok(Inserted::Existing(existing));
    }
    let sha256: String = conn
        .query_row(
            "SELECT sha256 FROM images WHERE id = ?1",
            [new.image_id],
            |row| row.get(0),
        )
        .optional()?
        .with_context(|| format!("no image {}", new.image_id))?;
    let mut key_len = KEY_LEN;
    let key = loop {
        let candidate = &sha256[..key_len.min(sha256.len())];
        let taken: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM items WHERE gallery_id = ?1 AND key = ?2)",
            params![new.gallery_id, candidate],
            |row| row.get(0),
        )?;
        if !taken {
            break candidate.to_owned();
        }
        // Only distinct images collide, and the full digest is unique among them.
        key_len += 1;
    };
    let position: i64 = conn.query_row(
        "SELECT COALESCE(MAX(position), 0) + 1 FROM items WHERE gallery_id = ?1",
        [new.gallery_id],
        |row| row.get(0),
    )?;
    let notes: Vec<String> = new
        .notes
        .iter()
        .filter_map(|note| clean_text(note, NOTE_MAX_CHARS))
        .take(MAX_NOTES)
        .collect();
    let now = now();
    conn.execute(
        "INSERT INTO items (gallery_id, image_id, key, status, position, added_at, added_by, origin_url,
                            page_url, page_title, page_domain, snippet, alt, listing_url, query, notes, evaluation)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            new.gallery_id,
            new.image_id,
            key,
            new.status,
            position,
            now,
            new.added_by,
            clean_text(&new.origin_url, URL_MAX_CHARS).context("an item needs an origin URL")?,
            text(&new.page_url, URL_MAX_CHARS),
            text(&new.page_title, TITLE_MAX_CHARS),
            text(&new.page_domain, 253),
            text(&new.snippet, SNIPPET_MAX_CHARS),
            text(&new.alt, TITLE_MAX_CHARS),
            text(&new.listing_url, URL_MAX_CHARS),
            text(&new.query, 300),
            serde_json::to_string(&notes)?,
            new.evaluation.as_ref().map(serde_json::to_string).transpose()?,
        ],
    )?;
    let id = conn.last_insert_rowid();
    if new.status == ItemStatus::Keep {
        conn.execute(
            "UPDATE galleries SET item_count = item_count + 1,
                    cover_item_id = COALESCE(cover_item_id, ?2), updated_at = ?3 WHERE id = ?1",
            params![new.gallery_id, id, now],
        )?;
    } else {
        galleries::touch(conn, new.gallery_id)?;
    }
    fts::index_item(conn, id)?;
    Ok(Inserted::Created(
        get(conn, id)?.context("item vanished after insert")?,
    ))
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<ItemView>> {
    let sql = format!("{} WHERE i.id = ?1", ItemView::select());
    Ok(conn.query_row(&sql, [id], ItemView::from_row).optional()?)
}

pub fn get_by_key(conn: &Connection, gallery_id: i64, key: &str) -> Result<Option<ItemView>> {
    let sql = format!(
        "{} WHERE i.gallery_id = ?1 AND i.key = ?2",
        ItemView::select()
    );
    Ok(conn
        .query_row(&sql, params![gallery_id, key], ItemView::from_row)
        .optional()?)
}

pub fn find_by_image(
    conn: &Connection,
    gallery_id: i64,
    image_id: i64,
) -> Result<Option<ItemView>> {
    let sql = format!(
        "{} WHERE i.gallery_id = ?1 AND i.image_id = ?2",
        ItemView::select()
    );
    Ok(conn
        .query_row(&sql, params![gallery_id, image_id], ItemView::from_row)
        .optional()?)
}

/// The items of a gallery in collection order; all of them when `status` is `None`.
pub fn list(
    conn: &Connection,
    gallery_id: i64,
    status: Option<ItemStatus>,
    page: Page,
) -> Result<Listing<ItemView>> {
    let sql = format!(
        "{} WHERE i.gallery_id = ?1 AND (?2 IS NULL OR i.status = ?2)
         ORDER BY i.position LIMIT ?3 OFFSET ?4",
        ItemView::select()
    );
    let rows = conn
        .prepare_cached(&sql)?
        .query_map(
            params![gallery_id, status, page.fetch(), page.offset],
            ItemView::from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Listing::new(rows, page))
}

/// How many items of a gallery have `status`.
pub fn count(conn: &Connection, gallery_id: i64, status: ItemStatus) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM items WHERE gallery_id = ?1 AND status = ?2",
        params![gallery_id, status],
        |row| row.get(0),
    )?)
}

/// Edits to an item. Outer `None` leaves a field alone; `Some(None)` clears text.
#[derive(Debug, Clone, Default)]
pub struct ItemPatch {
    pub title: Option<Option<String>>,
    pub description: Option<Option<String>>,
    /// The alt text (from the page by default).
    pub alt: Option<Option<String>>,
    /// Moving between `keep` and `review` publishes or hides the item.
    pub status: Option<ItemStatus>,
    /// Replaces the staff-assigned tags.
    pub tags: Option<Vec<String>>,
}

/// Apply `patch`; `None` if the item does not exist.
pub fn update(conn: &Connection, id: i64, patch: &ItemPatch) -> Result<Option<ItemView>> {
    let Some(current) = get(conn, id)? else {
        return Ok(None);
    };
    let clean = |value: &Option<Option<String>>, current: &Option<String>, max| match value {
        Some(Some(text)) => clean_text(text, max),
        Some(None) => None,
        None => current.clone(),
    };
    let status = patch.status.unwrap_or(current.item.status);
    conn.execute(
        "UPDATE items SET title = ?2, description = ?3, status = ?4, alt = ?5 WHERE id = ?1",
        params![
            id,
            clean(&patch.title, &current.item.title, TITLE_MAX_CHARS),
            clean(
                &patch.description,
                &current.item.description,
                DESCRIPTION_MAX_CHARS
            ),
            status,
            clean(&patch.alt, &current.item.alt, TITLE_MAX_CHARS),
        ],
    )?;
    if let Some(names) = &patch.tags {
        tags::set_item_tags(conn, id, TagSource::Staff, names)?;
    }
    if status != current.item.status {
        galleries::refresh(conn, current.item.gallery_id)?;
    }
    galleries::touch(conn, current.item.gallery_id)?;
    fts::index_item(conn, id)?;
    get(conn, id)
}

/// What [`move_to_gallery`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    /// The item now belongs to the target gallery.
    Moved,
    /// The target already showed the picture; the item was folded into that one.
    Merged,
}

/// Move an item to another gallery, keeping its text, tags and picture. The
/// links to similar images are gallery-scoped and are dropped. If the target
/// already shows the picture the item is removed (the target's copy stays).
/// `None` if the item or the target does not exist.
pub fn move_to_gallery(conn: &Connection, id: i64, target_id: i64) -> Result<Option<Moved>> {
    let Some(view) = get(conn, id)? else {
        return Ok(None);
    };
    if galleries::get(conn, target_id)?.is_none() {
        return Ok(None);
    }
    let source_id = view.item.gallery_id;
    if source_id == target_id {
        return Ok(Some(Moved::Moved));
    }
    conn.execute(
        "DELETE FROM similar WHERE seed_item_id = ?1 OR item_id = ?1",
        [id],
    )?;
    let outcome = if find_by_image(conn, target_id, view.item.image_id)?.is_some() {
        conn.execute("DELETE FROM views_daily WHERE kind = 'i' AND id = ?1", [id])?;
        conn.execute("DELETE FROM items WHERE id = ?1", [id])?;
        Moved::Merged
    } else {
        let sha256 = &view.image.sha256;
        let mut key_len = KEY_LEN;
        let key = loop {
            let candidate = &sha256[..key_len.min(sha256.len())];
            let taken: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM items WHERE gallery_id = ?1 AND key = ?2)",
                params![target_id, candidate],
                |row| row.get(0),
            )?;
            if !taken {
                break candidate.to_owned();
            }
            key_len += 1;
        };
        let position: i64 = conn.query_row(
            "SELECT COALESCE(MAX(position), 0) + 1 FROM items WHERE gallery_id = ?1",
            [target_id],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE items SET gallery_id = ?2, key = ?3, position = ?4 WHERE id = ?1",
            params![id, target_id, key, position],
        )?;
        fts::index_item(conn, id)?;
        Moved::Moved
    };
    for gallery_id in [source_id, target_id] {
        galleries::refresh(conn, gallery_id)?;
        galleries::touch(conn, gallery_id)?;
    }
    Ok(Some(outcome))
}

/// What [`delete`] removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub gallery_id: i64,
    /// The image, if no other item shows it; delete its files after commit.
    pub orphan: Option<Orphan>,
}

/// Delete an item. The URL stays in `seen_urls`, so collection will not fetch
/// it again. `None` if the item does not exist.
pub fn delete(conn: &Connection, id: i64) -> Result<Option<Deleted>> {
    let found: Option<(i64, i64)> = conn
        .query_row(
            "SELECT gallery_id, image_id FROM items WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((gallery_id, image_id)) = found else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE seen_urls SET decision = 'deleted' WHERE gallery_id = ?1 AND image_id = ?2",
        [gallery_id, image_id],
    )?;
    conn.execute("DELETE FROM views_daily WHERE kind = 'i' AND id = ?1", [id])?;
    conn.execute("DELETE FROM items WHERE id = ?1", [id])?;
    galleries::refresh(conn, gallery_id)?;
    galleries::touch(conn, gallery_id)?;
    let orphan = images::release_if_unreferenced(conn, image_id)?;
    Ok(Some(Deleted { gallery_id, orphan }))
}

/// [`delete`] in its own transaction, then remove the image files when nothing
/// shows the image any more. Returns whether the item existed.
pub fn delete_with_media(db: &Db, media: &MediaStore, id: i64) -> Result<bool> {
    let Some(deleted) = db.write(|tx| delete(tx, id))? else {
        return Ok(false);
    };
    if let Some(orphan) = deleted.orphan {
        media.remove(&orphan)?;
    }
    Ok(true)
}

/// A neighbour of an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Neighbor {
    pub id: i64,
    pub key: String,
    pub position: i64,
}

/// The previous and next item in a gallery among items with `status`.
pub fn prev_next(
    conn: &Connection,
    gallery_id: i64,
    status: ItemStatus,
    position: i64,
) -> Result<(Option<Neighbor>, Option<Neighbor>)> {
    let neighbor = |comparison: &str, order: &str| -> Result<Option<Neighbor>> {
        let sql = format!(
            "SELECT id, key, position FROM items
             WHERE gallery_id = ?1 AND status = ?2 AND position {comparison} ?3
             ORDER BY position {order} LIMIT 1"
        );
        Ok(conn
            .query_row(&sql, params![gallery_id, status, position], |row| {
                Ok(Neighbor {
                    id: row.get(0)?,
                    key: row.get(1)?,
                    position: row.get(2)?,
                })
            })
            .optional()?)
    };
    Ok((neighbor("<", "DESC")?, neighbor(">", "ASC")?))
}

/// Link `item_id` as a result of a similar-image search from `seed_item_id`.
/// Returns `false` when the link exists or would link an item to itself.
pub fn link_similar(
    conn: &Connection,
    gallery_id: i64,
    seed_item_id: i64,
    item_id: i64,
) -> Result<bool> {
    if seed_item_id == item_id {
        return Ok(false);
    }
    let rank: i64 = conn.query_row(
        "SELECT COALESCE(MAX(rank), 0) + 1 FROM similar WHERE seed_item_id = ?1",
        [seed_item_id],
        |row| row.get(0),
    )?;
    Ok(conn.execute(
        "INSERT INTO similar (gallery_id, seed_item_id, item_id, rank) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO NOTHING",
        [gallery_id, seed_item_id, item_id, rank],
    )? == 1)
}

/// The items already linked to a seed.
pub fn similar_item_ids(conn: &Connection, seed_item_id: i64) -> Result<HashSet<i64>> {
    Ok(conn
        .prepare_cached("SELECT item_id FROM similar WHERE seed_item_id = ?1")?
        .query_map([seed_item_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Items found similar to a seed, best first; `status` limits them to public or review items.
pub fn list_similar(
    conn: &Connection,
    seed_item_id: i64,
    status: Option<ItemStatus>,
    limit: u32,
) -> Result<Vec<ItemView>> {
    let sql = format!(
        "{} JOIN similar s ON s.item_id = i.id
         WHERE s.seed_item_id = ?1 AND (?2 IS NULL OR i.status = ?2) ORDER BY s.rank LIMIT ?3",
        ItemView::select()
    );
    Ok(conn
        .prepare_cached(&sql)?
        .query_map(
            params![seed_item_id, status, limit.min(Page::MAX_LIMIT)],
            ItemView::from_row,
        )?
        .collect::<rusqlite::Result<_>>()?)
}

/// What is known about a URL in a gallery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub image_id: Option<i64>,
    pub decision: Decision,
}

/// The fixed-size key of a URL; fragments never matter.
fn url_key(url: &Url) -> [u8; 32] {
    let mut url = url.clone();
    url.set_fragment(None);
    sha256(url.as_str())
}

/// The decision recorded for `url` in a gallery, if any.
pub fn seen(conn: &Connection, gallery_id: i64, url: &Url) -> Result<Option<Seen>> {
    Ok(conn
        .prepare_cached(
            "SELECT image_id, decision FROM seen_urls WHERE gallery_id = ?1 AND url_hash = ?2",
        )?
        .query_row(params![gallery_id, url_key(url).as_slice()], |row| {
            Ok(Seen {
                image_id: row.get(0)?,
                decision: row.get(1)?,
            })
        })
        .optional()?)
}

/// Remember that `url` was decided on, replacing an earlier decision.
pub fn record_seen(
    conn: &Connection,
    gallery_id: i64,
    url: &Url,
    image_id: Option<i64>,
    decision: Decision,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO seen_urls (gallery_id, url_hash, image_id, decision) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (gallery_id, url_hash) DO UPDATE SET image_id = excluded.image_id, decision = excluded.decision",
    )?
    .execute(params![gallery_id, url_key(url).as_slice(), image_id, decision])?;
    Ok(())
}

/// How public items are ranked site-wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemSort {
    Popular,
    New,
}

fn public_items(
    conn: &Connection,
    filter: &str,
    order: &str,
    extra: Vec<rusqlite::types::Value>,
    page: Page,
) -> Result<Listing<PublicItem>> {
    use rusqlite::types::Value;
    let mut values = extra;
    values.push(Value::Integer(page.fetch()));
    values.push(Value::Integer(i64::from(page.offset)));
    let n = values.len();
    let sql = format!(
        "{} WHERE i.status = 'keep' AND g.status = 'public' {filter} ORDER BY {order} LIMIT ?{} OFFSET ?{n}",
        PublicItem::select(),
        n - 1
    );
    let rows = conn
        .prepare_cached(&sql)?
        .query_map(params_from_iter(values), PublicItem::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Listing::new(rows, page))
}

/// Public items of public galleries across the site.
pub fn list_public(conn: &Connection, sort: ItemSort, page: Page) -> Result<Listing<PublicItem>> {
    let order = match sort {
        ItemSort::Popular => "i.view_count DESC, i.id DESC",
        ItemSort::New => "i.id DESC",
    };
    public_items(conn, "", order, Vec::new(), page)
}

/// Full-text search over public items' titles, alt texts, descriptions, page titles and tags.
pub fn search(conn: &Connection, text: &str, page: Page) -> Result<Listing<PublicItem>> {
    let Some(query) = fts::match_query(text) else {
        return Ok(Listing {
            items: Vec::new(),
            has_more: false,
        });
    };
    let filter = "AND i.id IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?1)";
    public_items(
        conn,
        filter,
        "i.view_count DESC, i.id DESC",
        vec![rusqlite::types::Value::Text(query)],
        page,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::{
        galleries::{Gallery, GalleryPatch, tests::make},
        images::tests::new_image,
        testing,
    };

    pub(crate) fn add_item(db: &Db, gallery: &Gallery, seed: &str) -> ItemView {
        add_with(db, gallery, seed, ItemStatus::Keep)
    }

    fn add_with(db: &Db, gallery: &Gallery, seed: &str, status: ItemStatus) -> ItemView {
        db.write(|tx| {
            let (image, _) = images::insert(tx, &new_image(seed))?;
            let new = NewItem {
                status,
                ..NewItem::new(
                    gallery.id,
                    image.id,
                    format!("https://example.com/{seed}.png"),
                )
            };
            Ok(insert(tx, &new)?.view().clone())
        })
        .unwrap()
    }

    fn count(db: &Db, sql: &str) -> i64 {
        db.read(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    }

    #[test]
    fn items_get_keys_positions_and_gallery_counters() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let a = add_item(&db, &g, "a");
        let b = add_with(&db, &g, "b", ItemStatus::Review);
        let c = add_item(&db, &g, "c");
        assert_eq!(a.item.key, a.image.sha256[..KEY_LEN]);
        assert_eq!(
            (a.item.position, b.item.position, c.item.position),
            (1, 2, 3)
        );
        let g = db.read(|conn| galleries::get(conn, g.id)).unwrap().unwrap();
        assert_eq!((g.item_count, g.cover_item_id), (2, Some(a.item.id)));
        let by_key = db.read(|conn| get_by_key(conn, g.id, &b.item.key)).unwrap();
        assert_eq!(by_key, Some(b.clone()));
        assert!(
            db.read(|conn| get_by_key(conn, g.id, "nope"))
                .unwrap()
                .is_none()
        );

        let public = db
            .read(|conn| list(conn, g.id, Some(ItemStatus::Keep), Page::first(10)))
            .unwrap();
        assert_eq!(
            public.items.iter().map(|v| v.item.id).collect::<Vec<_>>(),
            [a.item.id, c.item.id]
        );
        let all = db
            .read(|conn| list(conn, g.id, None, Page::first(2)))
            .unwrap();
        assert_eq!((all.items.len(), all.has_more), (2, true));
        let review = db
            .read(|conn| list(conn, g.id, Some(ItemStatus::Review), Page::first(10)))
            .unwrap();
        assert_eq!(review.items.len(), 1);
        assert_eq!(
            db.read(|conn| super::count(conn, g.id, ItemStatus::Keep))
                .unwrap(),
            2
        );
        assert_eq!(
            db.read(|conn| super::count(conn, g.id, ItemStatus::Review))
                .unwrap(),
            1
        );
    }

    #[test]
    fn the_same_image_is_added_to_a_gallery_once() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let other = make(&db, "H");
        let first = add_item(&db, &g, "a");
        let outcome = db
            .write(|tx| {
                insert(
                    tx,
                    &NewItem::new(g.id, first.image.id, "https://other.example/a.png"),
                )
            })
            .unwrap();
        assert!(matches!(&outcome, Inserted::Existing(view) if *view == first));
        // Another gallery shows the same stored image under its own item.
        let shared = db
            .write(|tx| {
                insert(
                    tx,
                    &NewItem::new(other.id, first.image.id, "https://example.com/a.png"),
                )
            })
            .unwrap();
        assert!(matches!(shared, Inserted::Created(_)));
        assert_eq!(count(&db, "SELECT count(*) FROM images"), 1);
        assert!(
            db.write(|tx| insert(tx, &NewItem::new(g.id, 999, "https://x")))
                .is_err()
        );
        assert!(
            db.write(|tx| insert(tx, &NewItem::new(g.id, first.image.id, "  ")))
                .is_ok(),
            "existing wins"
        );
    }

    #[test]
    fn keys_extend_on_collision() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let a = add_item(&db, &g, "a");
        // Fabricate a second image whose digest starts like the first one's.
        let sha = format!("{}{}", &a.image.sha256[..KEY_LEN], "0".repeat(64 - KEY_LEN));
        let second = db
            .write(|tx| {
                let image = NewImageForTest::sha(&sha);
                let (image, _) = images::insert(tx, &image)?;
                insert(
                    tx,
                    &NewItem::new(g.id, image.id, "https://example.com/b.png"),
                )
            })
            .unwrap();
        assert_eq!(second.view().item.key.len(), KEY_LEN + 1);
        assert!(sha.starts_with(&second.view().item.key));
    }

    struct NewImageForTest;
    impl NewImageForTest {
        fn sha(sha: &str) -> images::NewImage {
            images::NewImage {
                sha256: sha.into(),
                ..new_image("x")
            }
        }
    }

    #[test]
    fn text_is_cleaned_and_display_falls_back() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let view = db
            .write(|tx| {
                let (image, _) = images::insert(tx, &new_image("a"))?;
                let new = NewItem {
                    page_title: Some("  Page title\u{0} ".into()),
                    snippet: Some("Around the image".into()),
                    alt: Some("   ".into()),
                    notes: vec!["width 3 is below minimum 100".into(), " ".into()],
                    evaluation: Some(serde_json::json!({"accepted": false})),
                    ..NewItem::new(g.id, image.id, "https://example.com/a.png")
                };
                Ok(insert(tx, &new)?.view().clone())
            })
            .unwrap();
        assert_eq!(view.item.page_title.as_deref(), Some("Page title"));
        assert_eq!(view.item.alt, None);
        assert_eq!(view.item.notes, ["width 3 is below minimum 100"]);
        assert_eq!(view.item.evaluation.as_ref().unwrap()["accepted"], false);
        assert_eq!(
            (view.title(), view.alt(), view.description()),
            (Some("Page title"), None, Some("Around the image"))
        );

        let ai = images::Ai {
            status: images::AiStatus::Done,
            title: Some("AI title".into()),
            alt: Some("AI alt".into()),
            description: Some("AI description".into()),
            ..Default::default()
        };
        db.write(|tx| images::set_ai(tx, view.image.id, &ai))
            .unwrap();
        let view = db.read(|c| get(c, view.item.id)).unwrap().unwrap();
        assert_eq!(
            (view.title(), view.alt(), view.description()),
            (Some("AI title"), Some("AI alt"), Some("AI description"))
        );
        let edited = db
            .write(|tx| {
                update(
                    tx,
                    view.item.id,
                    &ItemPatch {
                        title: Some(Some("Staff title".into())),
                        description: Some(Some("Staff text".into())),
                        ..Default::default()
                    },
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            (edited.title(), edited.description()),
            (Some("Staff title"), Some("Staff text"))
        );
        let cleared = db
            .write(|tx| {
                update(
                    tx,
                    view.item.id,
                    &ItemPatch {
                        title: Some(None),
                        ..Default::default()
                    },
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(cleared.title(), Some("AI title"));
        assert_eq!(cleared.item.description.as_deref(), Some("Staff text"));
    }

    #[test]
    fn moving_items_updates_counts_and_cover() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let a = add_item(&db, &g, "a");
        let b = add_item(&db, &g, "b");
        let state = |db: &Db| {
            let g = db.read(|c| galleries::get(c, g.id)).unwrap().unwrap();
            (g.item_count, g.cover_item_id)
        };
        assert_eq!(state(&db), (2, Some(a.item.id)));
        let patch = |status| ItemPatch {
            status: Some(status),
            tags: Some(vec!["fox".into()]),
            ..Default::default()
        };
        db.write(|tx| update(tx, a.item.id, &patch(ItemStatus::Review)))
            .unwrap();
        assert_eq!(
            state(&db),
            (1, Some(b.item.id)),
            "the cover moves to a public item"
        );
        db.write(|tx| update(tx, a.item.id, &patch(ItemStatus::Keep)))
            .unwrap();
        assert_eq!(state(&db), (2, Some(b.item.id)));
        db.write(|tx| update(tx, b.item.id, &patch(ItemStatus::Review)))
            .unwrap();
        db.write(|tx| update(tx, a.item.id, &patch(ItemStatus::Review)))
            .unwrap();
        assert_eq!(state(&db), (0, None));
        assert!(
            db.write(|tx| update(tx, 999, &ItemPatch::default()))
                .unwrap()
                .is_none()
        );
        let tags = db.read(|c| tags::item_tags(c, a.item.id)).unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].1, TagSource::Staff);
        let _ = GalleryPatch::default();
    }

    #[test]
    fn deleting_keeps_the_url_and_frees_unshared_images() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let h = make(&db, "H");
        let a = add_item(&db, &g, "a");
        let shared = add_item(&db, &g, "shared");
        let shared_in_h = add_item(&db, &h, "shared");
        assert_eq!(shared.image.id, shared_in_h.image.id);
        let url = Url::parse("https://example.com/a.png#frag").unwrap();
        db.write(|tx| record_seen(tx, g.id, &url, Some(a.image.id), Decision::Keep))
            .unwrap();
        db.write(|tx| link_similar(tx, g.id, a.item.id, shared.item.id))
            .unwrap();

        let deleted = db.write(|tx| delete(tx, a.item.id)).unwrap().unwrap();
        assert_eq!(deleted.gallery_id, g.id);
        assert_eq!(deleted.orphan.unwrap().sha256, a.image.sha256);
        assert!(db.read(|c| get(c, a.item.id)).unwrap().is_none());
        assert!(db.read(|c| images::get(c, a.image.id)).unwrap().is_none());
        let kept = db.read(|c| seen(c, g.id, &url)).unwrap().unwrap();
        assert_eq!((kept.image_id, kept.decision), (None, Decision::Deleted));
        assert_eq!(
            count(&db, "SELECT count(*) FROM similar"),
            0,
            "links go with the item"
        );

        let deleted = db.write(|tx| delete(tx, shared.item.id)).unwrap().unwrap();
        assert!(
            deleted.orphan.is_none(),
            "another gallery still shows the image"
        );
        assert!(db.write(|tx| delete(tx, shared.item.id)).unwrap().is_none());
        let g = db.read(|c| galleries::get(c, g.id)).unwrap().unwrap();
        assert_eq!((g.item_count, g.cover_item_id), (0, None));
        assert_eq!(count(&db, "SELECT count(*) FROM items_fts"), 1);
    }

    #[test]
    fn deleting_with_media_removes_files_of_unreferenced_images() {
        let (dir, db) = testing::open();
        let media = MediaStore::new(dir.path());
        let g = make(&db, "G");
        let a = add_item(&db, &g, "a");
        media
            .store_original(&a.image.sha256, "png", b"bytes")
            .unwrap();
        let path = dir.path().join(a.image.media_path().unwrap());
        assert!(path.is_file());
        assert!(delete_with_media(&db, &media, a.item.id).unwrap());
        assert!(!path.exists());
        assert!(!delete_with_media(&db, &media, a.item.id).unwrap());
    }

    #[test]
    fn neighbors_skip_other_statuses() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let a = add_item(&db, &g, "a");
        let hidden = add_with(&db, &g, "r", ItemStatus::Review);
        let b = add_item(&db, &g, "b");
        let (prev, next) = db
            .read(|c| prev_next(c, g.id, ItemStatus::Keep, a.item.position))
            .unwrap();
        assert_eq!((prev, next.map(|n| n.id)), (None, Some(b.item.id)));
        let (prev, next) = db
            .read(|c| prev_next(c, g.id, ItemStatus::Keep, b.item.position))
            .unwrap();
        assert_eq!((prev.map(|n| n.id), next), (Some(a.item.id), None));
        let (prev, next) = db
            .read(|c| prev_next(c, g.id, ItemStatus::Review, hidden.item.position))
            .unwrap();
        assert_eq!((prev, next), (None, None));
    }

    #[test]
    fn similar_links_are_ranked_unique_and_listed() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let seed = add_item(&db, &g, "seed");
        let x = add_item(&db, &g, "x");
        let y = add_with(&db, &g, "y", ItemStatus::Review);
        let z = add_item(&db, &g, "z");
        let link = |item: &ItemView| {
            db.write(|tx| link_similar(tx, g.id, seed.item.id, item.item.id))
                .unwrap()
        };
        assert!(link(&z) && link(&x) && link(&y));
        assert!(!link(&x), "a link is made once");
        assert!(!link(&seed), "an item is not similar to itself");
        let ids = db.read(|c| similar_item_ids(c, seed.item.id)).unwrap();
        assert_eq!(ids.len(), 3);
        let public = db
            .read(|c| list_similar(c, seed.item.id, Some(ItemStatus::Keep), 10))
            .unwrap();
        assert_eq!(
            public.iter().map(|v| v.item.id).collect::<Vec<_>>(),
            [z.item.id, x.item.id]
        );
        assert_eq!(
            db.read(|c| list_similar(c, seed.item.id, None, 10))
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            db.read(|c| list_similar(c, seed.item.id, None, 1))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn seen_urls_ignore_fragments_and_update_decisions() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let h = make(&db, "H");
        let url = Url::parse("https://example.com/a.png").unwrap();
        assert!(db.read(|c| seen(c, g.id, &url)).unwrap().is_none());
        db.write(|tx| record_seen(tx, g.id, &url, None, Decision::Discard))
            .unwrap();
        let with_fragment = Url::parse("https://example.com/a.png#x").unwrap();
        let found = db.read(|c| seen(c, g.id, &with_fragment)).unwrap().unwrap();
        assert_eq!((found.image_id, found.decision), (None, Decision::Discard));
        assert!(
            db.read(|c| seen(c, h.id, &url)).unwrap().is_none(),
            "decisions are per gallery"
        );
        let item = add_item(&db, &g, "a");
        db.write(|tx| record_seen(tx, g.id, &url, Some(item.image.id), Decision::Keep))
            .unwrap();
        let found = db.read(|c| seen(c, g.id, &url)).unwrap().unwrap();
        assert_eq!(
            (found.image_id, found.decision),
            (Some(item.image.id), Decision::Keep)
        );
    }

    #[test]
    fn site_wide_listings_only_show_public_items_of_public_galleries() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let h = make(&db, "Hidden");
        let a = add_item(&db, &g, "a");
        let b = add_item(&db, &g, "b");
        add_with(&db, &g, "r", ItemStatus::Review);
        add_item(&db, &h, "hidden");
        db.write(|tx| {
            galleries::update(
                tx,
                h.id,
                &GalleryPatch {
                    status: Some(galleries::GalleryStatus::Hidden),
                    ..Default::default()
                },
            )?;
            tx.execute(
                "UPDATE items SET view_count = 10 WHERE id = ?1",
                [a.item.id],
            )?;
            update(
                tx,
                b.item.id,
                &ItemPatch {
                    title: Some(Some("A red fox".into())),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .unwrap();
        let ids =
            |l: Listing<PublicItem>| l.items.iter().map(|i| i.view.item.id).collect::<Vec<_>>();
        let popular = db
            .read(|c| list_public(c, ItemSort::Popular, Page::first(10)))
            .unwrap();
        assert_eq!(popular.items[0].gallery_slug, "g");
        assert_eq!(ids(popular), [a.item.id, b.item.id]);
        let new = db
            .read(|c| list_public(c, ItemSort::New, Page::first(10)))
            .unwrap();
        assert_eq!(ids(new), [b.item.id, a.item.id]);
        let found = db.read(|c| search(c, "fox", Page::first(10))).unwrap();
        assert_eq!(ids(found), [b.item.id]);
        assert!(
            db.read(|c| search(c, "hidden", Page::first(10)))
                .unwrap()
                .items
                .is_empty()
        );
    }
}
