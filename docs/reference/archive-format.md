# Archive format

Two layouts: the **folder archive** written by `gallery "query" --output DIR`,
and the **data directory** of the website.

## Folder archive

```text
nature/
├── index.json    # the index (version 2)
├── index.html    # the offline gallery, if enabled
├── images/       # kept originals
└── review/       # originals to review
```

Files are named by the SHA-256 of their bytes, for example
`images/3ffd93ff…b5.jpg`. A numeric suffix (`-1`) is added only if an unrelated
file already uses the name. Writes are atomic: an interrupted run never leaves a
partial index or image.

### `index.json`

```json
{
  "version": 2,
  "source": "https://yandex.com/images/search?text=Macro+photography+nature",
  "entries": [
    {
      "listing_url": "https://yandex.com/images/search?text=Macro+photography+nature",
      "url": "https://example.com/photo.jpg",
      "sha256": "3ffd93ff…",
      "bytes": 482113,
      "mime": "image/jpeg",
      "width": 1600,
      "height": 1067,
      "image_type": "still",
      "status": "keep",
      "path": "images/3ffd93ff….jpg",
      "page_url": "https://example.com/articles/bee-on-a-flower",
      "page_title": "A bee on a flower",
      "page_domain": "example.com",
      "snippet": "Close-up of a honey bee collecting pollen…",
      "alt": "Honey bee on a yellow flower",
      "reasons": [],
      "notes": [],
      "evaluation": null,
      "ai": {
        "title": "Honey bee on a daisy",
        "alt": "A honey bee collecting pollen from a daisy",
        "description": "A close-up photograph of …",
        "tags": ["bee", "macro", "flower"],
        "model": "gpt-4.1-mini",
        "lang": "en"
      }
    }
  ],
  "aliases": [
    { "listing_url": "…", "url": "https://mirror.example/photo.jpg", "sha256": "3ffd93ff…" }
  ],
  "similar": {
    "3ffd93ff…": ["9a1c…", "b07e…"]
  }
}
```

| Field | Meaning |
| --- | --- |
| `version` | `2`. Version 1 files are read as they are and upgraded on the next write. |
| `source` | The results page the archive was first created from. |
| `entries` | One record per distinct file, in the order they were archived. |
| `entries[].listing_url` | The Yandex results page this original came from (`source` in version 1). Optional. |
| `entries[].url` | The original file’s URL. |
| `entries[].status` | `keep`, `review`, or `discard`. |
| `entries[].path` | The local file, or `null` for discarded entries. |
| `entries[].image_type` | `still` or `animated`. |
| `entries[].page_url` | The web page that shows the picture. Optional. |
| `entries[].page_title`, `page_domain` | That page’s title and domain. Optional. |
| `entries[].snippet` | The text around the picture on its page. Optional. |
| `entries[].alt` | The picture’s alt text on the page. Optional. |
| `entries[].reasons` | Why a file failed the local file rules. |
| `entries[].notes` | Other notes, such as evaluation or enrichment failures, or a deletion in the gallery. |
| `entries[].evaluation` | The model’s answer, when evaluation is enabled. |
| `entries[].ai` | AI text, when [enrichment](../guide/ai) ran: `title`, `alt`, `description`, `tags`, `model`, and `lang` (the language requested). Optional. |
| `aliases` | Other URLs whose bytes matched an existing entry. |
| `similar` | Seed image ID → IDs of its similar images, in discovery order. |

Optional fields are omitted when empty. Known URLs, including aliases and
discarded entries, are skipped on later runs.

Pictures added with [search by image](../guide/similar-images#search-by-image)
have the URL `upload:<id>`, a note with the original file name, and, when they
started the archive, a top-level `source` of `upload:<file name>`.

`gallery site import DIR` reads this format into a gallery, and
`gallery site export SLUG DIR` writes it from one.

## Site data directory

`data_dir` (default `data`) holds everything of the website:

```text
data/
├── yandex.db        # SQLite, WAL mode (with yandex.db-wal and yandex.db-shm while open)
├── media/ab/cd/<sha256>.<ext>          # originals, content-addressed and immutable
├── thumbs/ab/cd/<sha256>-<width>.jpg   # thumbnails
└── uploads/         # pictures waiting for a search-by-image job
```

`ab` and `cd` are the first two and the next two hex digits of the SHA-256.
Extensions come from the decoded format: `jpg`, `png`, `gif`, `webp`
(a BMP is stored as PNG). A picture used by several galleries is stored once.

### Database

Timestamps are UTC unix seconds. The main tables:

| Table | Holds |
| --- | --- |
| `galleries` | `slug`, `title`, `description` (and whether staff or AI wrote it), `query`, `source_url`, `domain`, `lang`, `status` (`public`/`hidden`), `owner_id`, `cover_item_id`, denormalized `item_count` and `view_count` |
| `images` | One row per distinct file: `sha256`, `mime`, size, `kind` (`still`/`animated`), and the AI text (`ai_status`, `ai_model`, `ai_lang`, `ai_title`, `ai_alt`, `ai_description`) |
| `items` | An image placed in a gallery: `key` (12 hex digits of its SHA-256), `status` (`keep`/`review`), `position`, `origin_url`, `page_url`, `page_title`, `page_domain`, `snippet`, `alt`, `listing_url`, staff `title` and `description`, `view_count` |
| `seen_urls` | URLs already tried per gallery, so collection never fetches them again (also deleted images) |
| `similar` | Similar-image links between items |
| `tags`, `gallery_tags`, `item_tags` | Tags (the source of an item tag is `ai`, `staff`, or `page`) |
| `views_daily` | Daily view counters |
| `users`, `sessions`, `api_tokens` | Staff accounts (Argon2 hashes, JSON policy), hashed sessions and tokens |
| `jobs` | The persistent job queue |
| `slug_redirects` | Old gallery addresses |
| `galleries_fts`, `items_fts` | Full-text indexes for search |

The schema is migrated automatically when a process opens the database. Back it
up with `sqlite3 data/yandex.db ".backup 'copy.db'"`, not by copying the file;
see [Deploy on a server](../guide/deploy#backups). Use the CLI or the API for
changes rather than editing it by hand.

## JSON export of a gallery

`GET /api/v1/galleries/{slug}/export` returns a JSON document with the
gallery’s fields and every item (URLs, page information, tags, image metadata,
AI text). It is meant for reading and moving data, not as the folder format;
use `gallery site export` for that.
