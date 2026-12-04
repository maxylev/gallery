//! AI enrichment in the database: which pictures need text, and storing the
//! result on the picture, its items and their galleries.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use super::{
    clean_text, fts,
    galleries::{self, DESCRIPTION_MAX_CHARS},
    images::{self, Ai, AiStatus},
    tags::{self, TagSource},
};
use crate::util::now;

/// A picture that needs AI text, with what the database knows about where it
/// was found (taken from its first item in scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub image_id: i64,
    pub sha256: String,
    pub mime: String,
    pub gallery_id: i64,
    pub gallery_title: String,
    /// The gallery's search text, or the item's.
    pub query: Option<String>,
    pub lang: Option<String>,
    pub page_title: Option<String>,
    pub alt: Option<String>,
    pub snippet: Option<String>,
    pub domain: Option<String>,
}

/// Mark a picture that has no AI text yet as waiting for it. Returns whether it changed.
pub fn mark_pending(conn: &Connection, image_id: i64) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE images SET ai_status = 'pending' WHERE id = ?1 AND ai_status = 'none'",
        [image_id],
    )? == 1)
}

/// Pictures with status `none` or `pending` (and `failed` with `include_failed`),
/// in id order after `after_id`, optionally only those shown in one gallery.
pub fn candidates(
    conn: &Connection,
    gallery_id: Option<i64>,
    include_failed: bool,
    after_id: i64,
    limit: usize,
) -> Result<Vec<Candidate>> {
    let mut stmt = conn.prepare_cached(
        "SELECT im.id, im.sha256, im.mime, g.id, g.title,
                COALESCE(NULLIF(i.query, ''), NULLIF(g.query, '')), g.lang,
                i.page_title, i.alt, i.snippet, i.page_domain
         FROM images im
         JOIN items i ON i.id = (SELECT MIN(id) FROM items
                                 WHERE image_id = im.id AND (?1 IS NULL OR gallery_id = ?1))
         JOIN galleries g ON g.id = i.gallery_id
         WHERE im.id > ?2
           AND (im.ai_status IN ('none', 'pending') OR (?3 AND im.ai_status = 'failed'))
         ORDER BY im.id LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(
            params![gallery_id, after_id, include_failed, limit as i64],
            |row| {
                Ok(Candidate {
                    image_id: row.get(0)?,
                    sha256: row.get(1)?,
                    mime: row.get(2)?,
                    gallery_id: row.get(3)?,
                    gallery_title: row.get(4)?,
                    query: row.get(5)?,
                    lang: row.get(6)?,
                    page_title: row.get(7)?,
                    alt: row.get(8)?,
                    snippet: row.get(9)?,
                    domain: row.get(10)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// How many pictures [`candidates`] would find.
pub fn count_candidates(
    conn: &Connection,
    gallery_id: Option<i64>,
    include_failed: bool,
) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM images im
         WHERE (im.ai_status IN ('none', 'pending') OR (?2 AND im.ai_status = 'failed'))
           AND EXISTS (SELECT 1 FROM items i
                       WHERE i.image_id = im.id AND (?1 IS NULL OR i.gallery_id = ?1))",
        params![gallery_id, include_failed],
        |row| row.get(0),
    )?)
}

/// Validated AI text for a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generated {
    pub title: String,
    pub alt: String,
    pub description: String,
    pub tags: Vec<String>,
    pub model: String,
    pub lang: String,
}

/// Store the AI text of a picture: on the picture, as `ai` tags of each of its
/// items, and in the tags and description of their galleries. Staff text is
/// never replaced. Returns the ids of the galleries that were refreshed.
pub fn store_done(
    tx: &Connection,
    image_id: i64,
    generated: &Generated,
    max_tags: usize,
) -> Result<Vec<i64>> {
    images::set_ai(
        tx,
        image_id,
        &Ai {
            status: AiStatus::Done,
            model: Some(generated.model.clone()),
            lang: Some(generated.lang.clone()),
            at: Some(now()),
            title: Some(generated.title.clone()),
            alt: Some(generated.alt.clone()),
            description: Some(generated.description.clone()),
            error: None,
        },
    )?;
    let items: Vec<(i64, i64)> = tx
        .prepare_cached("SELECT id, gallery_id FROM items WHERE image_id = ?1 ORDER BY id")?
        .query_map([image_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut galleries_seen = Vec::new();
    for (item_id, gallery_id) in items {
        tags::set_item_tags(tx, item_id, TagSource::Ai, &generated.tags)?;
        if !galleries_seen.contains(&gallery_id) {
            galleries_seen.push(gallery_id);
        }
    }
    for &gallery_id in &galleries_seen {
        refresh_gallery(tx, gallery_id, max_tags)?;
    }
    Ok(galleries_seen)
}

/// Record that enrichment of a picture failed, with a short reason.
pub fn store_failed(
    tx: &Connection,
    image_id: i64,
    model: &str,
    lang: &str,
    reason: &str,
) -> Result<()> {
    images::set_ai(
        tx,
        image_id,
        &Ai {
            status: AiStatus::Failed,
            model: Some(model.to_owned()),
            lang: Some(lang.to_owned()),
            at: Some(now()),
            title: None,
            alt: None,
            description: None,
            error: Some(reason.chars().take(500).collect()),
        },
    )
}

/// Whether the description of a gallery was written by AI (`true`) or by staff.
pub fn description_is_ai(conn: &Connection, gallery_id: i64) -> Result<bool> {
    let source: Option<String> = conn
        .query_row(
            "SELECT description_source FROM galleries WHERE id = ?1",
            [gallery_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(source.as_deref() == Some("ai"))
}

/// Recompute what AI contributes to a gallery.
///
/// * Tags: the `max_tags` most common AI tags of its public items, next to the
///   gallery tags that do not come from AI (the ones no item carries as `ai`).
/// * Description: filled from the AI description of the cover (or the first
///   public item with one) while the gallery has none or the current one is
///   itself from AI. A description written by staff is left alone.
pub fn refresh_gallery(tx: &Connection, gallery_id: i64, max_tags: usize) -> Result<()> {
    let ai_tag_ids: HashSet<i64> = tx
        .prepare_cached(
            "SELECT DISTINCT it.tag_id FROM item_tags it JOIN items i ON i.id = it.item_id
             WHERE i.gallery_id = ?1 AND it.source = 'ai'",
        )?
        .query_map([gallery_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let current = tags::gallery_tags(tx, gallery_id)?;
    let mut names: Vec<String> = current
        .iter()
        .filter(|tag| !ai_tag_ids.contains(&tag.id))
        .map(|tag| tag.name.clone())
        .collect();
    let top: Vec<String> = tx
        .prepare_cached(
            "SELECT t.name FROM item_tags it
             JOIN items i ON i.id = it.item_id AND i.status = 'keep'
             JOIN tags t ON t.id = it.tag_id
             WHERE i.gallery_id = ?1 AND it.source = 'ai'
             GROUP BY t.id ORDER BY count(*) DESC, t.name LIMIT ?2",
        )?
        .query_map(params![gallery_id, max_tags as i64], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    names.extend(top);
    let mut before: Vec<&str> = current.iter().map(|tag| tag.name.as_str()).collect();
    before.sort_unstable();
    let mut after: Vec<&str> = names.iter().map(String::as_str).collect();
    after.sort_unstable();
    after.dedup();
    if before != after {
        tags::set_gallery_tags(tx, gallery_id, &names)?;
    }

    let (description, source): (String, String) = tx
        .query_row(
            "SELECT description, description_source FROM galleries WHERE id = ?1",
            [gallery_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("the gallery does not exist")?;
    if description.is_empty() || source == "ai" {
        let found: Option<String> = tx
            .query_row(
                "SELECT im.ai_description FROM items i JOIN images im ON im.id = i.image_id
                 JOIN galleries g ON g.id = i.gallery_id
                 WHERE i.gallery_id = ?1 AND i.status = 'keep' AND im.ai_status = 'done'
                   AND im.ai_description IS NOT NULL
                 ORDER BY (i.id = g.cover_item_id) DESC, i.position, i.id LIMIT 1",
                [gallery_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(text) = found.and_then(|text| clean_text(&text, DESCRIPTION_MAX_CHARS))
            && text != description
        {
            tx.execute(
                "UPDATE galleries SET description = ?2, description_source = 'ai' WHERE id = ?1",
                params![gallery_id, text],
            )?;
        }
    }
    galleries::touch(tx, gallery_id)?;
    fts::index_gallery(tx, gallery_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        galleries::{GalleryPatch, tests::make},
        items::{ItemStatus, tests::add_item},
        testing,
    };

    fn generated(title: &str, tags: &[&str]) -> Generated {
        Generated {
            title: title.into(),
            alt: format!("{title} alt"),
            description: format!("{title} description."),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            model: "m".into(),
            lang: "en".into(),
        }
    }

    #[test]
    fn candidates_follow_status_and_scope() {
        let (_dir, db) = testing::open();
        let a = make(&db, "A");
        let b = make(&db, "B");
        let one = add_item(&db, &a, "one");
        let two = add_item(&db, &b, "two");
        db.write(|tx| {
            images::set_ai(
                tx,
                two.image.id,
                &Ai {
                    status: AiStatus::Failed,
                    ..Ai::default()
                },
            )
        })
        .unwrap();
        let ids = |gallery, failed| {
            db.read(|c| candidates(c, gallery, failed, 0, 10))
                .unwrap()
                .into_iter()
                .map(|c| c.image_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(None, false), vec![one.image.id]);
        assert_eq!(ids(None, true), vec![one.image.id, two.image.id]);
        assert_eq!(ids(Some(b.id), false), Vec::<i64>::new());
        assert_eq!(ids(Some(b.id), true), vec![two.image.id]);
        assert_eq!(db.read(|c| count_candidates(c, None, true)).unwrap(), 2);
        db.write(|tx| mark_pending(tx, one.image.id)).unwrap();
        assert_eq!(ids(None, false), vec![one.image.id]);
        // Paging by id.
        let rest = db
            .read(|c| candidates(c, None, true, one.image.id, 10))
            .unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].gallery_title, "B");
        assert_eq!(rest[0].sha256, two.image.sha256);
    }

    #[test]
    fn results_reach_the_image_items_and_gallery() {
        let (_dir, db) = testing::open();
        let g = make(&db, "Foxes");
        let h = make(&db, "Other");
        let a = add_item(&db, &g, "a");
        let b = add_item(&db, &g, "b");
        // The same picture also sits in another gallery.
        let shared = db
            .write(|tx| {
                crate::db::items::insert(
                    tx,
                    &crate::db::items::NewItem::new(h.id, a.image.id, "https://x.example/a2"),
                )
            })
            .unwrap();
        let shared = shared.view().clone();
        db.write(|tx| {
            store_done(
                tx,
                a.image.id,
                &generated("Red fox", &["fox", "red", "snow"]),
                2,
            )
        })
        .unwrap();
        db.write(|tx| {
            store_done(
                tx,
                b.image.id,
                &generated("Grey fox", &["fox", "forest"]),
                2,
            )
        })
        .unwrap();

        let image = db.read(|c| images::get(c, a.image.id)).unwrap().unwrap();
        assert_eq!(image.ai.status, AiStatus::Done);
        assert_eq!(image.ai.title.as_deref(), Some("Red fox"));
        assert_eq!(image.ai.model.as_deref(), Some("m"));
        // Item tags exist on both items showing the picture.
        for item_id in [a.item.id, shared.item.id] {
            let tags = db.read(|c| tags::item_tags(c, item_id)).unwrap();
            assert_eq!(tags.len(), 3);
            assert!(tags.iter().all(|(_, source)| *source == TagSource::Ai));
        }
        // The gallery carries the two most common tags: fox (2 items), then the
        // alphabetically first of the rest.
        let names: Vec<String> = db
            .read(|c| tags::gallery_tags(c, g.id))
            .unwrap()
            .into_iter()
            .map(|tag| tag.name)
            .collect();
        assert_eq!(names, vec!["forest", "fox"]);
        let gallery = db.read(|c| galleries::get(c, g.id)).unwrap().unwrap();
        assert_eq!(gallery.description, "Red fox description.");
        assert!(db.read(|c| description_is_ai(c, g.id)).unwrap());
        // The search index knows the AI text.
        let hits = db
            .read(|c| {
                galleries::search(
                    c,
                    &galleries::SearchParams::new("forest", crate::db::Page::first(10)),
                )
            })
            .unwrap();
        assert_eq!(hits.items.len(), 1);
    }

    #[test]
    fn staff_descriptions_and_tags_are_kept() {
        let (_dir, db) = testing::open();
        let g = make(&db, "Foxes");
        let a = add_item(&db, &g, "a");
        db.write(|tx| {
            galleries::update(
                tx,
                g.id,
                &GalleryPatch {
                    description: Some("Written by staff".into()),
                    tags: Some(vec!["wildlife".into()]),
                    ..GalleryPatch::default()
                },
            )
        })
        .unwrap();
        db.write(|tx| store_done(tx, a.image.id, &generated("Red fox", &["fox"]), 5))
            .unwrap();
        let gallery = db.read(|c| galleries::get(c, g.id)).unwrap().unwrap();
        assert_eq!(gallery.description, "Written by staff");
        assert!(!db.read(|c| description_is_ai(c, g.id)).unwrap());
        let names: Vec<String> = db
            .read(|c| tags::gallery_tags(c, g.id))
            .unwrap()
            .into_iter()
            .map(|tag| tag.name)
            .collect();
        assert_eq!(names, vec!["fox", "wildlife"]);
        // Running again does not duplicate or drop anything.
        db.write(|tx| store_done(tx, a.image.id, &generated("Red fox", &["fox", "snow"]), 5))
            .unwrap();
        let names: Vec<String> = db
            .read(|c| tags::gallery_tags(c, g.id))
            .unwrap()
            .into_iter()
            .map(|tag| tag.name)
            .collect();
        assert_eq!(names, vec!["fox", "snow", "wildlife"]);
    }

    #[test]
    fn an_ai_description_follows_the_cover_and_staff_edits_take_over() {
        let (_dir, db) = testing::open();
        let g = make(&db, "Foxes");
        let a = add_item(&db, &g, "a");
        let b = add_item(&db, &g, "b");
        db.write(|tx| store_done(tx, a.image.id, &generated("First", &["x"]), 5))
            .unwrap();
        db.write(|tx| store_done(tx, b.image.id, &generated("Second", &["x"]), 5))
            .unwrap();
        let description = || {
            db.read(|c| galleries::get(c, g.id))
                .unwrap()
                .unwrap()
                .description
        };
        assert_eq!(description(), "First description.");
        db.write(|tx| {
            galleries::update(
                tx,
                g.id,
                &GalleryPatch {
                    cover_item_id: Some(Some(b.item.id)),
                    ..GalleryPatch::default()
                },
            )
        })
        .unwrap();
        db.write(|tx| refresh_gallery(tx, g.id, 5)).unwrap();
        assert_eq!(description(), "Second description.");
        // Staff text, even if empty-ish edits happen later, wins from then on.
        db.write(|tx| {
            galleries::update(
                tx,
                g.id,
                &GalleryPatch {
                    description: Some("Mine".into()),
                    ..GalleryPatch::default()
                },
            )
        })
        .unwrap();
        db.write(|tx| refresh_gallery(tx, g.id, 5)).unwrap();
        assert_eq!(description(), "Mine");
        assert_eq!(a.item.status, ItemStatus::Keep);
    }

    #[test]
    fn failures_are_recorded_with_a_short_reason() {
        let (_dir, db) = testing::open();
        let g = make(&db, "Foxes");
        let a = add_item(&db, &g, "a");
        db.write(|tx| store_failed(tx, a.image.id, "m", "en", &"x".repeat(900)))
            .unwrap();
        let image = db.read(|c| images::get(c, a.image.id)).unwrap().unwrap();
        assert_eq!(image.ai.status, AiStatus::Failed);
        assert_eq!(image.ai.error.unwrap().chars().count(), 500);
        assert_eq!(db.read(|c| count_candidates(c, None, false)).unwrap(), 0);
    }
}
