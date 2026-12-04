-- Migration 3: old gallery slugs keep working. Renaming a gallery's slug records the old
-- one here; the public pages answer it with a permanent redirect to the current slug.
CREATE TABLE slug_redirects (
    old_slug   TEXT PRIMARY KEY,
    gallery_id INTEGER NOT NULL REFERENCES galleries (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX slug_redirects_gallery ON slug_redirects (gallery_id);
