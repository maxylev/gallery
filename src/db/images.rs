//! Pictures: one row per distinct file, shared by every gallery that shows it.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use super::fts;
use crate::{
    media::{self, ImageType},
    util::now,
};

text_enum! {
    /// Progress of AI enrichment of an image.
    pub enum AiStatus {
        None => "none",
        Pending => "pending",
        Done => "done",
        Failed => "failed",
        Skipped => "skipped",
    }
}

impl rusqlite::types::ToSql for ImageType {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl rusqlite::types::FromSql for ImageType {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        match value.as_str()? {
            "still" => Ok(Self::Still),
            "animated" => Ok(Self::Animated),
            other => Err(rusqlite::types::FromSqlError::Other(
                format!("invalid image kind {other:?}").into(),
            )),
        }
    }
}

/// AI-generated text for an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ai {
    pub status: AiStatus,
    pub model: Option<String>,
    pub lang: Option<String>,
    pub at: Option<i64>,
    pub title: Option<String>,
    pub alt: Option<String>,
    pub description: Option<String>,
    pub error: Option<String>,
}

impl Default for Ai {
    fn default() -> Self {
        Self {
            status: AiStatus::None,
            model: None,
            lang: None,
            at: None,
            title: None,
            alt: None,
            description: None,
            error: None,
        }
    }
}

/// A stored picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Image {
    pub id: i64,
    pub sha256: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub bytes: i64,
    pub kind: ImageType,
    pub created_at: i64,
    pub ai: Ai,
}

impl Image {
    pub(crate) const COLUMNS: &'static str = "im.id, im.sha256, im.mime, im.width, im.height, im.bytes, im.kind, im.created_at, \
         im.ai_status, im.ai_model, im.ai_lang, im.ai_at, im.ai_title, im.ai_alt, im.ai_description, im.ai_error";
    pub(crate) const COLUMN_COUNT: usize = 16;

    /// Read an image from columns [`Image::COLUMNS`] starting at `first`.
    pub(crate) fn from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(first)?,
            sha256: row.get(first + 1)?,
            mime: row.get(first + 2)?,
            width: row.get(first + 3)?,
            height: row.get(first + 4)?,
            bytes: row.get(first + 5)?,
            kind: row.get(first + 6)?,
            created_at: row.get(first + 7)?,
            ai: Ai {
                status: row.get(first + 8)?,
                model: row.get(first + 9)?,
                lang: row.get(first + 10)?,
                at: row.get(first + 11)?,
                title: row.get(first + 12)?,
                alt: row.get(first + 13)?,
                description: row.get(first + 14)?,
                error: row.get(first + 15)?,
            },
        })
    }

    /// The file extension of the stored original.
    pub fn extension(&self) -> Result<&'static str> {
        media::extension(&self.mime)
            .with_context(|| format!("unsupported stored MIME type {}", self.mime))
    }

    /// The site-relative path of the original, e.g. `media/ab/cd/<sha256>.jpg`.
    pub fn media_path(&self) -> Result<String> {
        media::original_path(&self.sha256, self.extension()?)
    }

    /// The site-relative path of the thumbnail of width `width`.
    pub fn thumb_path(&self, width: u32) -> Result<String> {
        media::thumb_path(&self.sha256, width)
    }
}

/// What the collector knows about a picture before it has a row.
#[derive(Debug, Clone)]
pub struct NewImage {
    pub sha256: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub bytes: i64,
    pub kind: ImageType,
}

/// An image whose last reference is gone; its files can be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub sha256: String,
    pub extension: &'static str,
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Image>> {
    let sql = format!("SELECT {} FROM images im WHERE im.id = ?1", Image::COLUMNS);
    Ok(conn
        .query_row(&sql, [id], |row| Image::from_row(row, 0))
        .optional()?)
}

/// Whether the picture with this digest is a kept item of a public gallery
/// (`images.sha256` and `items.image_id` are indexed; the first hit ends the scan).
pub fn is_public(conn: &Connection, sha256: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM images i
               JOIN items it ON it.image_id = i.id AND it.status = 'keep'
               JOIN galleries g ON g.id = it.gallery_id AND g.status = 'public'
              WHERE i.sha256 = ?1 LIMIT 1",
            [sha256],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub fn get_by_sha256(conn: &Connection, sha256: &str) -> Result<Option<Image>> {
    let sql = format!(
        "SELECT {} FROM images im WHERE im.sha256 = ?1",
        Image::COLUMNS
    );
    Ok(conn
        .query_row(&sql, [sha256], |row| Image::from_row(row, 0))
        .optional()?)
}

/// Add an image, or return the existing row with the same content. The flag
/// is `true` when the row was created.
pub fn insert(conn: &Connection, new: &NewImage) -> Result<(Image, bool)> {
    ensure!(
        crate::util::is_sha256_hex(&new.sha256),
        "an image is identified by a lowercase SHA-256"
    );
    let created = conn.execute(
        "INSERT INTO images (sha256, mime, width, height, bytes, kind, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT (sha256) DO NOTHING",
        params![
            new.sha256,
            new.mime,
            new.width,
            new.height,
            new.bytes,
            new.kind,
            now()
        ],
    )? == 1;
    let image = get_by_sha256(conn, &new.sha256)?.context("image row vanished after insert")?;
    Ok((image, created))
}

/// Replace the AI text of an image and refresh the search index of its items.
pub fn set_ai(conn: &Connection, image_id: i64, ai: &Ai) -> Result<()> {
    let changed = conn.execute(
        "UPDATE images SET ai_status = ?2, ai_model = ?3, ai_lang = ?4, ai_at = ?5,
                ai_title = ?6, ai_alt = ?7, ai_description = ?8, ai_error = ?9
         WHERE id = ?1",
        params![
            image_id,
            ai.status,
            ai.model,
            ai.lang,
            ai.at,
            ai.title,
            ai.alt,
            ai.description,
            ai.error
        ],
    )?;
    ensure!(changed == 1, "no image {image_id}");
    fts::index_items_of_image(conn, image_id)
}

/// Delete the image row when no item or gallery shows it any more. The
/// caller removes the files once the transaction has committed.
pub(crate) fn release_if_unreferenced(conn: &Connection, image_id: i64) -> Result<Option<Orphan>> {
    let referenced: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM items WHERE image_id = ?1)",
        [image_id],
        |row| row.get(0),
    )?;
    if referenced {
        return Ok(None);
    }
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT sha256, mime FROM images WHERE id = ?1",
            [image_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((sha256, mime)) = found else {
        return Ok(None);
    };
    conn.execute("DELETE FROM images WHERE id = ?1", [image_id])?;
    let extension = media::extension(&mime).context("unsupported stored MIME type")?;
    Ok(Some(Orphan { sha256, extension }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{db::testing, util::sha256_hex};

    pub(crate) fn new_image(seed: &str) -> NewImage {
        NewImage {
            sha256: sha256_hex(seed.as_bytes()),
            mime: "image/png".into(),
            width: 640,
            height: 480,
            bytes: 1234,
            kind: ImageType::Still,
        }
    }

    #[test]
    fn images_are_stored_once_per_content() {
        let (_dir, db) = testing::open();
        let (first, created) = db.write(|tx| insert(tx, &new_image("a"))).unwrap();
        assert!(created);
        let (again, created) = db.write(|tx| insert(tx, &new_image("a"))).unwrap();
        assert!(!created);
        assert_eq!(first, again);
        assert_eq!(first.ai, Ai::default());
        assert_eq!(
            first.media_path().unwrap(),
            format!(
                "media/{}/{}/{}.png",
                &first.sha256[..2],
                &first.sha256[2..4],
                first.sha256
            )
        );
        assert!(first.thumb_path(320).unwrap().ends_with("-320.jpg"));
        assert!(first.thumb_path(111).is_err());
        let bad = NewImage {
            sha256: "NOT-HEX".into(),
            ..new_image("b")
        };
        assert!(db.write(|tx| insert(tx, &bad)).is_err());
        let found = db.read(|c| get_by_sha256(c, &first.sha256)).unwrap();
        assert_eq!(found, Some(first));
    }

    #[test]
    fn unreferenced_images_are_released_once() {
        let (_dir, db) = testing::open();
        let (image, _) = db.write(|tx| insert(tx, &new_image("a"))).unwrap();
        let orphan = db
            .write(|tx| release_if_unreferenced(tx, image.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            orphan,
            Orphan {
                sha256: image.sha256,
                extension: "png"
            }
        );
        assert!(
            db.write(|tx| release_if_unreferenced(tx, image.id))
                .unwrap()
                .is_none()
        );
        assert!(db.read(|c| get(c, image.id)).unwrap().is_none());
    }

    #[test]
    fn ai_text_is_saved() {
        let (_dir, db) = testing::open();
        let (image, _) = db.write(|tx| insert(tx, &new_image("a"))).unwrap();
        let ai = Ai {
            status: AiStatus::Done,
            model: Some("m".into()),
            title: Some("A fox".into()),
            ..Ai::default()
        };
        db.write(|tx| set_ai(tx, image.id, &ai)).unwrap();
        let loaded = db.read(|c| get(c, image.id)).unwrap().unwrap();
        assert_eq!(loaded.ai, ai);
        assert!(db.write(|tx| set_ai(tx, 999, &ai)).is_err());
    }
}
