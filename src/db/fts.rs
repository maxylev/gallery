//! Full-text index maintenance and query building.
//!
//! The index tables keep their own copy of the text, so every code path that
//! changes searchable data calls the `index_*` functions here. Deletes are
//! handled by triggers in the schema.

use anyhow::Result;
use rusqlite::{Connection, params};
use unicode_normalization::char::is_combining_mark;

/// Rebuild the index row of one gallery, including its tags.
pub(crate) fn index_gallery(conn: &Connection, gallery_id: i64) -> Result<()> {
    conn.execute("DELETE FROM galleries_fts WHERE rowid = ?1", [gallery_id])?;
    conn.execute(
        "INSERT INTO galleries_fts (rowid, title, description, query, tags)
         SELECT g.id, g.title, g.description, g.query,
                COALESCE((SELECT group_concat(t.name, ' ')
                          FROM gallery_tags gt JOIN tags t ON t.id = gt.tag_id
                          WHERE gt.gallery_id = g.id), '')
         FROM galleries g WHERE g.id = ?1",
        [gallery_id],
    )?;
    Ok(())
}

/// Rebuild the index row of one item. Staff-edited text wins over AI text.
pub(crate) fn index_item(conn: &Connection, item_id: i64) -> Result<()> {
    conn.execute("DELETE FROM items_fts WHERE rowid = ?1", [item_id])?;
    conn.execute(
        "INSERT INTO items_fts (rowid, title, alt, description, page_title, tags)
         SELECT i.id,
                COALESCE(i.title, im.ai_title, ''),
                COALESCE(i.alt, im.ai_alt, ''),
                COALESCE(i.description, im.ai_description, ''),
                COALESCE(i.page_title, ''),
                COALESCE((SELECT group_concat(t.name, ' ')
                          FROM item_tags it JOIN tags t ON t.id = it.tag_id
                          WHERE it.item_id = i.id), '')
         FROM items i JOIN images im ON im.id = i.image_id WHERE i.id = ?1",
        params![item_id],
    )?;
    Ok(())
}

/// Rebuild the index rows of every item that shows `image_id`.
pub(crate) fn index_items_of_image(conn: &Connection, image_id: i64) -> Result<()> {
    let ids = conn
        .prepare_cached("SELECT id FROM items WHERE image_id = ?1")?
        .query_map([image_id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        index_item(conn, id)?;
    }
    Ok(())
}

/// The most words of a user's query that are searched.
const MAX_TERMS: usize = 8;
const MAX_TERM_CHARS: usize = 64;

/// Turn free text into a safe FTS5 `MATCH` expression: every word must match,
/// and the last one matches as a prefix (search-as-you-type). Returns `None`
/// when the text has no searchable word.
pub(crate) fn match_query(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || is_combining_mark(c)))
        .filter(|word| !word.is_empty())
        .take(MAX_TERMS)
        .map(|word| word.chars().take(MAX_TERM_CHARS).collect())
        .collect();
    let last = words.len().checked_sub(1)?;
    Some(
        words
            .iter()
            .enumerate()
            .map(|(i, word)| {
                let star = if i == last { "*" } else { "" };
                format!("\"{word}\"{star}")
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_quoted_so_syntax_cannot_leak() {
        assert_eq!(match_query("red fox").unwrap(), "\"red\" \"fox\"*");
        assert_eq!(
            match_query("NEAR(a b) OR \"x\" -y*").unwrap(),
            "\"NEAR\" \"a\" \"b\" \"OR\" \"x\" \"y\"*"
        );
        assert_eq!(match_query("лиса").unwrap(), "\"лиса\"*");
        assert_eq!(match_query("नमस्ते").unwrap(), "\"नमस्ते\"*");
        assert!(match_query("  !!! ").is_none());
        assert!(match_query("").is_none());
        let many = (0..20)
            .map(|n| format!("w{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            match_query(&many).unwrap().matches('"').count(),
            MAX_TERMS * 2
        );
    }
}
