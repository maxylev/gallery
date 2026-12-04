-- Migration 1: the complete initial schema. Timestamps are UTC unix seconds.
-- `meta.schema_version` is maintained by the migration runner.

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- Bumped by every write transaction; response caches compare it.
INSERT INTO meta (key, value) VALUES ('generation', '0');

CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    name          TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    role          TEXT NOT NULL CHECK (role IN ('admin', 'moderator')),
    permissions   TEXT NOT NULL DEFAULT '{}',
    disabled      INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
    created_at    INTEGER NOT NULL
);

-- Only the SHA-256 of a session or API token is stored.
CREATE TABLE sessions (
    token_hash BLOB PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    csrf       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    ip         TEXT,
    user_agent TEXT
) WITHOUT ROWID;
CREATE INDEX sessions_user ON sessions (user_id);
CREATE INDEX sessions_expires ON sessions (expires_at);

CREATE TABLE api_tokens (
    id           INTEGER PRIMARY KEY,
    token_hash   BLOB NOT NULL UNIQUE,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    expires_at   INTEGER
);
CREATE INDEX api_tokens_user ON api_tokens (user_id);

CREATE TABLE galleries (
    id            INTEGER PRIMARY KEY,
    slug          TEXT NOT NULL UNIQUE,
    title         TEXT NOT NULL,
    description   TEXT NOT NULL DEFAULT '',
    query         TEXT NOT NULL DEFAULT '',
    source_url    TEXT,
    domain        TEXT,
    lang          TEXT,
    status        TEXT NOT NULL DEFAULT 'public' CHECK (status IN ('public', 'hidden')),
    owner_id      INTEGER REFERENCES users (id) ON DELETE SET NULL,
    cover_item_id INTEGER,
    item_count    INTEGER NOT NULL DEFAULT 0,
    view_count    INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX galleries_new ON galleries (status, created_at);
CREATE INDEX galleries_popular ON galleries (status, view_count);
CREATE INDEX galleries_updated ON galleries (status, updated_at);
CREATE INDEX galleries_largest ON galleries (status, item_count);
CREATE INDEX galleries_owner ON galleries (owner_id);

-- A picture, stored once however many galleries show it.
CREATE TABLE images (
    id             INTEGER PRIMARY KEY,
    sha256         TEXT NOT NULL UNIQUE,
    mime           TEXT NOT NULL,
    width          INTEGER NOT NULL,
    height         INTEGER NOT NULL,
    bytes          INTEGER NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('still', 'animated')),
    created_at     INTEGER NOT NULL,
    ai_status      TEXT NOT NULL DEFAULT 'none'
                   CHECK (ai_status IN ('none', 'pending', 'done', 'failed', 'skipped')),
    ai_model       TEXT,
    ai_lang        TEXT,
    ai_at          INTEGER,
    ai_title       TEXT,
    ai_alt         TEXT,
    ai_description TEXT,
    ai_error       TEXT
);
CREATE INDEX images_ai_status ON images (ai_status);

-- An image placed in a gallery.
CREATE TABLE items (
    id          INTEGER PRIMARY KEY,
    gallery_id  INTEGER NOT NULL REFERENCES galleries (id) ON DELETE CASCADE,
    image_id    INTEGER NOT NULL REFERENCES images (id),
    key         TEXT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('keep', 'review')),
    position    INTEGER NOT NULL,
    added_at    INTEGER NOT NULL,
    added_by    INTEGER REFERENCES users (id) ON DELETE SET NULL,
    origin_url  TEXT NOT NULL,
    page_url    TEXT,
    page_title  TEXT,
    page_domain TEXT,
    snippet     TEXT,
    alt         TEXT,
    listing_url TEXT,
    query       TEXT,
    title       TEXT,
    description TEXT,
    view_count  INTEGER NOT NULL DEFAULT 0,
    notes       TEXT NOT NULL DEFAULT '[]',
    evaluation  TEXT,
    UNIQUE (gallery_id, image_id),
    UNIQUE (gallery_id, key)
);
CREATE INDEX items_gallery ON items (gallery_id, status, position);
CREATE INDEX items_views ON items (view_count);
CREATE INDEX items_image ON items (image_id);

-- URLs already decided on in a gallery, so collection never fetches them again.
CREATE TABLE seen_urls (
    gallery_id INTEGER NOT NULL REFERENCES galleries (id) ON DELETE CASCADE,
    url_hash   BLOB NOT NULL,
    image_id   INTEGER REFERENCES images (id) ON DELETE SET NULL,
    decision   TEXT NOT NULL CHECK (decision IN ('keep', 'review', 'discard', 'deleted')),
    PRIMARY KEY (gallery_id, url_hash)
) WITHOUT ROWID;
CREATE INDEX seen_urls_image ON seen_urls (image_id) WHERE image_id IS NOT NULL;

-- Items found by a similar-image search from a seed item.
CREATE TABLE similar (
    gallery_id   INTEGER NOT NULL REFERENCES galleries (id) ON DELETE CASCADE,
    seed_item_id INTEGER NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    item_id      INTEGER NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    rank         INTEGER NOT NULL,
    PRIMARY KEY (seed_item_id, item_id)
) WITHOUT ROWID;
CREATE INDEX similar_item ON similar (item_id);

CREATE TABLE tags (
    id            INTEGER PRIMARY KEY,
    slug          TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    gallery_count INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX tags_popular ON tags (gallery_count);

CREATE TABLE gallery_tags (
    gallery_id INTEGER NOT NULL REFERENCES galleries (id) ON DELETE CASCADE,
    tag_id     INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (gallery_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX gallery_tags_tag ON gallery_tags (tag_id, gallery_id);

CREATE TABLE item_tags (
    item_id INTEGER NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    tag_id  INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    source  TEXT NOT NULL CHECK (source IN ('ai', 'staff', 'page')),
    PRIMARY KEY (item_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX item_tags_tag ON item_tags (tag_id);

CREATE TABLE views_daily (
    kind  TEXT NOT NULL CHECK (kind IN ('g', 'i')),
    id    INTEGER NOT NULL,
    day   INTEGER NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY (kind, id, day)
) WITHOUT ROWID;
CREATE INDEX views_daily_day ON views_daily (day);

CREATE TABLE jobs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL,
    params      TEXT NOT NULL DEFAULT '{}',
    state       TEXT NOT NULL DEFAULT 'queued'
                CHECK (state IN ('queued', 'running', 'verifying', 'done', 'failed', 'cancelled')),
    gallery_id  INTEGER REFERENCES galleries (id) ON DELETE SET NULL,
    user_id     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at  INTEGER NOT NULL,
    started_at  INTEGER,
    finished_at INTEGER,
    progress    TEXT NOT NULL DEFAULT '{}',
    error       TEXT,
    attempts    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX jobs_state ON jobs (state, id);
CREATE INDEX jobs_user ON jobs (user_id, created_at);

-- Full-text indexes hold their own copy of the text. Rows are written by the
-- Rust code (which also folds in tags and AI text); deletes are triggers so
-- that cascades from a deleted gallery are covered too.
CREATE VIRTUAL TABLE galleries_fts USING fts5 (
    title, description, query, tags,
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE VIRTUAL TABLE items_fts USING fts5 (
    title, alt, description, page_title, tags,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER galleries_fts_delete AFTER DELETE ON galleries BEGIN
    DELETE FROM galleries_fts WHERE rowid = old.id;
END;
CREATE TRIGGER items_fts_delete AFTER DELETE ON items BEGIN
    DELETE FROM items_fts WHERE rowid = old.id;
END;
