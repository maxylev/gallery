# Architecture

`yandex` is a self-hosted, search-engine-indexable image gallery site whose
content is collected from Yandex Images. One static binary runs the public
website, the moderation UI, the JSON API, the background collectors and the
CLI. It is designed for a single VPS behind Caddy (TLS, HTTP/2/3), with data
growing to hundreds of thousands of galleries and up to billions of image pages.

This file is the contract between modules. Keep it current when the design
changes.

## Two modes, one core

1. **Archive mode (the default, unchanged experience).**
   `gallery "query" --output DIR --offline` saves originals plus a JSON index
   into a folder and builds a self-contained offline `index.html` gallery that
   opens from disk with no server. All existing top-level CLI flags keep
   working (`--similar-to`, `--similar-to-file`, `--from-html`,
   `--render-existing`, `--on-challenge`, filters, `--config`). The index
   gains the richer result metadata (source page URL, page title, domain,
   snippet, alt) and the offline gallery shows it.
2. **Site mode (opt-in).** `gallery --serve` / `gallery site serve` runs the
   public, indexable web application described below, backed by SQLite in a
   data directory. Folder archives can be published into a site with
   `gallery site import DIR`, and a site gallery can be exported back to a
   folder archive with `gallery site export SLUG DIR`.

Both modes share discovery, transport (proxy pool, SSRF guard), media
validation, evaluation and LLM enrichment. The collection pipeline writes
through the `archive::Sink` trait with two implementations: `FolderSink`
(`src/storage/`: folder + `index.json` + offline gallery) and `SiteSink`
(`src/archive/site.rs`: database + content-addressed media). The pipeline has
no mode-specific branches; everything that differs is a `Sink` method. When `gallery --serve` binds to a loopback address and no staff users
exist, the local operator is treated as admin, so local use needs no login,
exactly like the old local server.

## Goals and non-goals

- Every gallery and every image in a gallery has a stable, canonical, fully
  server-rendered HTML URL with complete SEO metadata (title, description,
  canonical, hreflang, OpenGraph, Twitter, JSON-LD). JavaScript is progressive
  enhancement only.
- Public visitors never see server actions. Logged-in staff (admins and
  moderators with scoped permissions) see editing and collection controls.
- No user registration and no visible login link: staff open the secret
  `admin.path` URL. Agents use API tokens.
- Bounded resources everywhere: request size, time, concurrency, per-IP rate,
  memory caches, download size, decoded pixel count.
- Not a goal: byte-for-byte compatibility with the 0.1 `index.json` (bump its
  `version` and migrate on open where cheap), or with the old folder-library
  server (replaced by site mode).

## Stack

| Concern | Choice |
| --- | --- |
| HTTP server | `axum` 0.8 on `tokio`, `tower-http` (compression, timeouts, body limits, trace, request ids) |
| Storage | SQLite (`rusqlite`, `bundled`, WAL, FTS5) in `<data_dir>/yandex.db`; one writer connection behind a mutex + a pool of read-only connections; blocking DB calls run in `spawn_blocking` |
| Media | Content-addressed files under `<data_dir>/media` (`ab/cd/<sha256>.<ext>`) and thumbnails under `<data_dir>/thumbs` (`ab/cd/<sha256>-<w>.jpg`, `-<w>.webp` optional) |
| Templates | `minijinja` with embedded defaults; every template and static file can be overridden from `site.theme_dir` |
| i18n | Embedded message catalogs (`src/web/locales/<lang>.toml`), overridable from the theme. Languages: `en` (default), `es`, `hi`, `ar` (RTL), `ja`, `ko`, `ru` |
| Collection | Existing blocking pipeline (`discovery`, `archive`), run on dedicated worker threads, writing through `archive::Sink` (the site uses `SiteSink`) |
| Outbound HTTP | `reqwest` blocking clients built by `net::ClientPool` (proxy pool, SSRF-safe resolver, per-scope settings) |
| LLM | OpenAI-compatible Chat Completions (`llm` module) for evaluation and enrichment |
| Passwords | `argon2` (PHC strings) |
| CLI | `clap` subcommands |

## Module map

```
src/
  lib.rs            public library API (re-exports)
  config.rs         one TOML file → typed, validated Config (all sections below)
  db/               schema + migrations, connection pool, typed queries
    mod.rs          Db { writer, readers }, open/migrate, with_read / with_write
    schema.sql      migration 1 (later migrations: `schema_2.sql`, … listed in `MIGRATIONS`)
    ai.rs           AI enrichment queries: candidates, storing text/tags, gallery summary
    galleries.rs    gallery CRUD, listings, rankings, FTS search
    items.rs        items (an image placed in a gallery), similar links, seen URLs
    images.rs       pictures (one row per distinct file), AI text, orphan release
    fts.rs          full-text index maintenance and safe MATCH query building
    sitemap.rs      fixed-id-range shard queries
    tags.rs         tags, tag listings
    users.rs        users, sessions, API tokens, permissions
    jobs.rs         persistent job queue rows
    views.rs        batched view counters, daily buckets, rankings
  media.rs          inspect/validate bytes, store originals, thumbnails, safe paths
  discovery.rs      Yandex result parsing → Candidate { url, meta }
  archive/          collection pipeline (search, similar, upload) → Sink
    sink.rs         `Sink` trait, `Disposition`, `Origin`, `Picture`, `Recorded`, `Seed`
    site.rs         `SiteSink`: database + content-addressed media
  storage/          `FolderSink`: folder archive, `index.json` (version 2), atomic writes, lock,
                    manage; `exchange.rs`: `import_folder` / `export_gallery`
  gallery.rs        offline gallery renderer; `gallery/{css,js,page.html}` are embedded into
                    `index.html` (read-only, no server, no remote resources)
  net/              `ClientPool` (clients per egress and scope, `fetch` with fallback), `proxy.rs`
                    (`ProxyPool`, health, stats, redaction), `guard.rs` (SSRF guard)
  llm.rs            OpenAI-compatible client (vision, JSON output, retries, limits)
  evaluation.rs     accept/reject questions (uses llm)
  enrich.rs         `Enricher` (prompt, validation) and `run_site` (the site worker)
  slug.rs           Unicode-aware slugs
  web/              axum app (public site, staff UI, write API, job runner)
    mod.rs          AppState, Site, router `app()`, hyper accept loop `serve()`, `run()`
    gate.rs         the gate middleware (host check, language prefix + negotiation, rate
                    limits, error pages, security headers), the response cache layer,
                    `/lang/{code}`
    security.rs     client IP from trusted proxies, token-bucket `RateLimiter`, bot detection,
                    CSP/security headers
    i18n.rs         catalogs, plural rules, number formatting, Accept-Language negotiation
    locales/*.toml  en (reference), es, hi, ar, ja, ko, ru
    render.rs       minijinja environment (embedded templates + theme overrides, `t`/`asset`/
                    `num` functions), shared page context, generated `theme.css`, error pages
    templates/      base, home, search, galleries, listing, images, tags, tag, gallery, image,
                    error + partials/{header,footer,lang,card,tile,pager,chip,crumbs,seo}
    static/         css/site.css, js/{theme,app,suggest,viewer}.js, img/logo.svg
    assets.rs       embedded + theme static files, one content fingerprint
    data.rs         loaders (DTOs) shared by pages and the JSON API
    pages.rs        public HTML handlers, query parameter parsing, `POST /v`
    seo.rs          `Meta`, head data (canonical, hreflang, OpenGraph, Twitter), JSON-LD
    sitemap.rs      robots.txt, sitemap index and shards
    cache.rs        response cache, generation/epoch tracking
    views.rs        beacon parsing, dedupe, in-memory counters, flush to the database
    files.rs        /media, /thumbs, /static, /favicon.ico, /manifest.webmanifest, /healthz
    api.rs          JSON API v1 (public read)
    auth.rs         sessions, CSRF/origin checks, bearer tokens, login throttle, loopback auto-admin,
                    the `authenticate` middleware (sets `Principal` and `CacheBypass`)
    authz.rs        `authorize(&Principal, Action, &Target)`, the one gate of every write path
    write.rs        the write API under `/api/v1` (galleries, items, bulk, uploads, jobs, export, whoami)
    jobs.rs         the persistent job runner (`Jobs`, `Executor`, `PipelineExecutor`)
    staff.rs        the `staff` template variable, capabilities, the JSON blob for the staff scripts
    admin.rs        dashboard, users and tokens (plain CSRF-checked forms; a created token's secret is stashed
                    in a 5-minute, per-session `AuthState` slot, the POST answers 303 and the dashboard
                    shows it once: Post/Redirect/Get)
    templates/admin/, partials/staff_bar.html, static/{css/staff.css, js/staff*.js}   staff UI
  bin/gallery/       CLI
```

## Data model (SQLite)

All timestamps are UTC unix seconds (`INTEGER`). Text is UTF-8.

```sql
meta(key TEXT PRIMARY KEY, value TEXT)                      -- schema_version, content generation
users(id, name UNIQUE, password_hash, role CHECK(role IN ('admin','moderator')),
      permissions TEXT /* JSON Policy */, disabled, created_at)
sessions(token_hash PRIMARY KEY, user_id, csrf, created_at, expires_at, ip, user_agent)
api_tokens(id, token_hash UNIQUE, user_id, name, created_at, last_used_at, expires_at)

galleries(id, slug UNIQUE, title, description,
          description_source /* staff|ai; AI fills a description only while it is empty or ai */,
          query, source_url, domain, lang,
          status CHECK(status IN ('public','hidden')), owner_id NULL,
          cover_item_id NULL, item_count, view_count, created_at, updated_at)
images(id, sha256 UNIQUE, mime, width, height, bytes, kind /* still|animated */,
       created_at,
       ai_status /* none|pending|done|failed|skipped */, ai_model, ai_lang, ai_at,
       ai_title, ai_alt, ai_description, ai_error)
items(id, gallery_id, image_id, key /* 12 lowercase hex of sha256, unique per gallery */,
      status /* keep|review */, position, added_at, added_by NULL,
      origin_url /* the original file URL */, page_url /* the web page that shows it */,
      page_title, page_domain, snippet /* text around the image on the page */,
      alt /* from the page */, listing_url /* Yandex results page */, query,
      title, description /* staff-edited; NULL = use AI/page fallbacks */,
      view_count, notes /* JSON array */, evaluation /* JSON */,
      UNIQUE(gallery_id, image_id), UNIQUE(gallery_id, key))
seen_urls(gallery_id, url_hash /* sha256(url) blob */, image_id NULL, decision, PRIMARY KEY(gallery_id, url_hash)) WITHOUT ROWID
similar(gallery_id, seed_item_id, item_id, rank, PRIMARY KEY(seed_item_id, item_id)) WITHOUT ROWID
tags(id, slug UNIQUE, name, gallery_count)
gallery_tags(gallery_id, tag_id, PRIMARY KEY(gallery_id, tag_id)) WITHOUT ROWID
item_tags(item_id, tag_id, source /* ai|staff|page */, PRIMARY KEY(item_id, tag_id)) WITHOUT ROWID
views_daily(kind /* 'g'|'i' */, id, day /* unix day */, count, PRIMARY KEY(kind, id, day)) WITHOUT ROWID
jobs(id, kind, params JSON, state, gallery_id, user_id, created_at, started_at,
     finished_at, progress JSON, error, attempts)
slug_redirects(old_slug PRIMARY KEY, gallery_id, created_at)  -- migration 3; WITHOUT ROWID
galleries_fts  FTS5(title, description, query, tags)  -- external content, kept in sync by triggers/code
items_fts      FTS5(title, alt, description, page_title, tags)
```

Indexes cover every listing: `galleries(status, created_at)`, `(status, view_count)`,
`(status, updated_at)`, `items(gallery_id, status, position)`,
`items(view_count)`, `images(ai_status)`, `views_daily(day)`, `jobs(state, id)`.
Listings use keyset or bounded-offset pagination (max page depth configurable);
counts are denormalized (`item_count`, `view_count`, `gallery_count`).

Renaming a gallery's slug records the old one in `slug_redirects`; `/g/{old}` and `/g/{old}/{key}…`
answer 301 to the current slug (an old name that is no longer redirecting may be taken by another
gallery: the live slug always wins).

Deleting an item removes the row, keeps a `seen_urls` record (so collection
does not fetch it again), and deletes the media file only when no other item
references the image. Moving = changing `status` (`keep` is public, `review` is
staff-only).

## URLs

The default language has no prefix; others are prefixed: `/es/…`, `/ja/…`.

| URL | Page | Indexable |
| --- | --- | --- |
| `/` | Home: one centered search box | yes |
| `/search?q=&tag=&sort=&min_images=&since=&page=` | Gallery search results | `noindex, follow` |
| `/galleries?sort=new|popular|trending|updated|largest&page=` | Rankings: newest, most viewed, trending (7 d), most viewed images, popular tags | yes (page 1 canonical per sort) |
| `/images?sort=popular|new&page=` | Image rankings | yes |
| `/tags` and `/tags/{tag}` | Tag index and galleries with a tag | yes |
| `/g/{slug}` (`?page=N`) | Gallery grid, server-rendered, paginated | yes |
| `/g/{slug}/{key}` and `/g/{slug}/{key}-{title-slug}` | Image page (canonical includes the title slug; other forms 301) | yes |
| `/media/{ab}/{cd}/{sha}.{ext}` | Original, immutable | images only |
| `/thumbs/{ab}/{cd}/{sha}-{w}.jpg` | Thumbnail, immutable | images only |
| `/static/{fingerprint}/{path}` | CSS/JS/images, immutable | — |
| `/robots.txt`, `/sitemap.xml`, `/sitemaps/{name}.xml` | Crawling | — |
| `/lang/{code}?next=` | Remember the language (cookie) and redirect to `next` in it | disallowed |
| `/favicon.ico`, `/manifest.webmanifest`, `/healthz` | Site icon, web app manifest, health check | — |
| `/v` (POST, beacon) | View counting | disallowed |
| `/api/v1/…` | JSON API | disallowed |
| `{admin.path}/…` | Login, dashboard, jobs, users, tokens | not in `robots.txt` (it would reveal the path); every response has `X-Robots-Tag: noindex, nofollow` (set in the gate) and pages `<meta name=robots content="noindex, nofollow">` |

Image keys are the first 12 hex digits of the SHA-256 (extended on the rare
collision within a gallery). Slugs keep Unicode letters and digits (lowercased,
NFKC), join words with `-`, at most 80 bytes, unique per table (`-2`, `-3`…).

The in-page viewer opens images with `history.pushState` to the image URL, so
every state the user sees has a real, shareable URL.

## Sitemaps (billions of URLs)

- `/robots.txt` lists `/sitemap.xml` and every extra index file.
- `/sitemap.xml` is a sitemap index of shards; each shard covers a **fixed id
  range** of 50 000 rows (`galleries-{n}.xml`, `images-{n}.xml` where `n =
  id / 50000`), so shards are stable, cacheable and computed with an indexed
  range scan. Image shards use the `image:` extension and `lastmod`.
- One index holds at most 50 000 shards; beyond that, `/sitemaps/index-{k}.xml`
  are additional indexes, all listed in `robots.txt`.
- Shards with no public rows are omitted; responses are cached and served with
  `ETag`/`Last-Modified`. Also `tags-{n}.xml` and a small `pages.xml`.
- hreflang alternates are emitted in page `<head>` (not in sitemaps, to keep
  shards small).

## Caching

- Static assets and media: `Cache-Control: public, max-age=31536000, immutable`
  (fingerprinted/content-addressed URLs).
- Public HTML/JSON/XML: in-process `moka` cache keyed by (method, language, path,
  normalized query: sorted, de-duplicated `k=v` pairs, at most 16). Values are
  the rendered bytes, headers and an ETag (hash of the body); compression happens in the
  outer `CompressionLayer`, `304` is answered before it. Entries carry the content
  generation they were rendered under and are valid while it is current. The generation is
  `meta.generation`; it is re-read at most once per second, and only when `PRAGMA
  data_version` of a dedicated watcher connection shows that some other connection (this
  process's writer or another process, such as the CLI) committed. `Cache-Control: public,
  max-age=<server.cache.html_max_age_secs>, stale-while-revalidate=600`. Only 200 and 404 are
  cached; entries live at most ten minutes (bounding the staleness of view counts shown on
  content pages) and the cache is sized as `max_entries * 16` KiB.
- Pages that show rankings (home hubs, listings, images, tags, search) are tagged
  `RankingDependent`; their entries also record the *view epoch*, which the view flusher
  advances after every flush that changed counters, so rankings are recomputed once per
  flush, not per request.
- Staff requests (valid session) bypass the cache and get `private, no-store`: the B2
  authentication middleware inserts the `web::CacheBypass` request extension.

## View statistics

- Pages include a tiny script that sends `navigator.sendBeacon('/v', 'g:123' or
  'i:456')` once per page view (no cookies). Crawlers mostly do not run it;
  known bot user agents are ignored server-side as well.
- `/v` is rate-limited per IP, validates the payload, and increments an
  in-memory `HashMap<(kind,id), u32>` with a per-IP+target dedupe window (a
  small time-bucketed set of salted hashes in two buckets, so the effective window is
  one to two times `views.dedupe_window_secs`; at most 200 000 pairs and 100 000 pending
  pages are kept, beyond that views are dropped). Bot user agents and malformed bodies are
  answered `204` and ignored.
- A background task flushes every `views.flush_interval_secs` in one
  transaction (`Db::write_quiet`, which does not bump the content generation):
  `UPDATE … SET view_count = view_count + ?` and
  `INSERT … ON CONFLICT DO UPDATE` into `views_daily`; old daily rows are pruned
  after `views.retention_days`. Trending = sum of last 7 days.

## Security

- Client IP: socket address, or the right-most untrusted entry of
  `X-Forwarded-For` only when the socket is in `server.trusted_proxies`.
- Per-IP token-bucket rate limits (separate buckets for pages, API, beacon,
  login); bounded memory (sharded map, idle eviction). Login failures are
  rate-limited and add delay.
- Timeouts on headers/body/handlers; body limits per route (JSON 64 KiB,
  uploads `archive.max_image_mib`).
- Headers: CSP (`default-src 'self'; img-src 'self' data:; script-src 'self';
  style-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self';
  object-src 'none'`, extended only by `[site.csp]`: `security::content_security_policy` parses
  the base into directive → sources, unions each extra source into its directive once, adds new
  directives alphabetically after the base's and serializes deterministically, so no directive is
  repeated), `X-Content-Type-Options:
  nosniff`, `Referrer-Policy: strict-origin-when-cross-origin`,
  `Permissions-Policy`, `Cross-Origin-Opener-Policy`, HSTS when `base_url` is
  https.
- Media: only verified raster formats (JPEG, PNG/APNG, GIF, WebP, BMP — BMP is
  converted to PNG); content type comes from decoded magic bytes, never from
  the remote server or file name; decoded-pixel and frame limits; served with
  `nosniff`, `Content-Security-Policy: default-src 'none'; sandbox` and a
  correct `Content-Type`. SVG/HTML/anything else is rejected. Optional
  `archive.reencode = true` re-encodes originals to drop trailing data and
  metadata (polyglots).
- Outbound requests (`net::ClientPool::fetch` is the only way out): only
  `http`/`https`, no credentials in URLs, Yandex requests only on default ports,
  every redirect hop re-validated (limit 5), bounded size and time. Direct
  connections use a DNS resolver that drops every non-public address, and URLs
  whose host is an IP literal (the resolver is never asked) are checked
  directly: loopback, private, link-local, CGNAT 100.64/10, unique-local,
  multicast, unspecified, broadcast, documentation, benchmarking 198.18/15 and
  others; IPv4-mapped, 6to4 and NAT64 addresses are judged by the embedded
  IPv4 address. `localhost`, `*.localhost`, `*.local`, `*.internal` names are
  refused as well. Through a proxy the literal host and scheme are still
  checked; the proxy's own address is exempt. `archive.allow_private_networks
  = true` turns the address checks off (not the scheme and credential
  checks). The `llm` scope is operator configuration and is exempt from the
  address checks. Environment proxy variables (`HTTP_PROXY`, …) are ignored;
  proxies come from `[proxy]` only.
- Sessions: random 256-bit tokens, stored hashed (SHA-256), cookie `__Host-yx_session` when
  `base_url` is https (`yx_session` otherwise) with `HttpOnly; SameSite=Strict; Path=/` and `Secure`
  over https. Idle expiry 2 h (extended at most once a minute), absolute expiry 24 h (also checked
  on every request); every login deletes the cookie's previous session and creates a new one;
  logout is a POST. Each session has its own CSRF token (shown to its scripts in the page data and
  by `GET /api/v1/whoami`). State-changing requests from sessions (and the local admin) need the
  token in `X-CSRF-Token` (or the `csrf` form field) **and** a same-origin `Origin` (else
  `Referer`; the site's own origin or the request's Host). The login POST is checked for origin
  only. Bearer API tokens (`Authorization: Bearer yxt_…`) are stored hashed, need no CSRF, update
  `last_used_at` at most once a minute, and a bad token is always a 401 (never a fall back to
  anonymous). Login failures back off exponentially per IP and per name (5 / 10 failures, 5 s
  doubling to 15 min, `429` + `Retry-After`); unknown names still pay for an Argon2 verification.
- Loopback auto-admin (`Via::Local`): only when the listener is bound to a loopback address, no
  enabled user exists, the TCP peer is loopback (IPv4-mapped included, not a trusted proxy), the
  Host is a loopback name and the request has no `X-Forwarded-For`/`Forwarded`/`X-Real-IP`/
  `X-Forwarded-Host` header (forwarded values are never believed). It still needs CSRF and origin
  on writes, and shows no logout button. Creating the first user switches it off.
- Every response for a staff request gets `Cache-Control: private, no-store`, `Vary: Cookie,
  Authorization` and bypasses the response cache; the cached public HTML is rendered without
  `staff`, so it never contains staff markup (tested).
- Templates auto-escape (`& < > " '`); JSON-LD embedded in HTML escapes `<`, `>`, `&` and the
  line separators. Pages contain no inline scripts or styles (`style-src 'self'`,
  `script-src 'self'`); theme colors are generated into `css/theme.css`.
- Request path (as built): hyper accept loop (`server.max_connections` open connections,
  10 s header read timeout, graceful shutdown on Ctrl+C/SIGTERM that flushes views) →
  compression → request id + trace → 64 KiB body limit → gate → panic catching and
  `server.request_timeout_secs` (503) → router. The gate checks the Host (see below), picks the
  language, applies per-IP token buckets (pages, API, beacon; `Retry-After` on 429, IPv6 by
  /64, 16 shards of at most 16 384 buckets with idle eviction), renders error pages (JSON for
  `/api/`), and adds the security headers. `/healthz`, `/media`, `/thumbs`, `/static` are not
  rate limited. Pages and APIs bound `page` (`site.max_page_depth`, deeper is 404, malformed is
  400), `per_page` (≤ 100) and the search text (200 characters).
- Media and thumbnails are served only for paths that `media::parse_*` accept in exactly their
  canonical spelling; every path component is checked with `symlink_metadata` (no symlinks, regular
  file) before `ServeFile` (Range, `Last-Modified`) is used; the `ETag` is the digest. Files of a
  picture that is not a `keep` item of a `public` gallery are 404 (before any 304) unless the request is
  staff: `db::images::is_public` (indexed `images.sha256` → `items.image_id` → gallery) behind
  `files::Visibility`, a moka cache of digest → (content generation, answer) with a 30 s TTL.

## Staff and permissions

Roles: `admin` (everything, including users and tokens) and `moderator`
(a `Policy`):

```json
{
  "actions": ["create", "collect", "upload", "edit", "move", "delete", "export", "jobs"],
  "galleries": "own" | "all" | {"only": ["slug-a", "slug-b"]},
  "added_after": 1764547200, "added_before": null,
  "max_jobs_per_day": 50
}
```

`own` = galleries whose `owner_id` is the user. Date bounds restrict which
items (by `added_at`) the moderator may edit, move or delete. Every write
endpoint calls one `authorize(principal, action, target)` function (`web/authz.rs`). Users and
tokens are managed with the CLI (`gallery site user …`, `gallery site token …`) and in the
admin pages.

`Action` is the eight listed above plus the admin-only `users`, `tokens` and `settings`; `Target` is
`Nothing`, `Gallery`, `Item { gallery, added_at }` (date bounds apply to edit/move/delete only) or
`Job { user_id, gallery }` (a job belongs to its creator, or to whoever may act on its gallery).
Denials are distinct codes (`account_disabled`, `admin_only`, `action_not_allowed`, `out_of_scope`,
`date_bounds`, `quota_exceeded`; the last is HTTP 429, the others 403). `max_jobs_per_day` is
counted in UTC days from the `jobs` table. Buttons in the UI come from the same function
(capabilities in the page data) but the server re-checks every request.

## Collection

- `discovery` returns `Candidate { url, meta: ResultMeta }` where `ResultMeta`
  holds `page_url` (the web page that shows the image — never the Yandex
  results URL), `page_title`, `page_domain`, `snippet`, `alt`, and the reported
  size. Yandex results URLs are kept separately as `listing_url`.
- The pipeline writes through `archive::Sink`: seen-URL checks, dedupe by
  SHA-256, storing with metadata, similar links, seed lookup, uploaded
  pictures, and a final `finish()` (the folder sink publishes its offline
  gallery). `SiteSink` is a gallery-scoped writer (item creation, thumbnails);
  `FolderSink` keeps `index.json`. Both validate pictures with `media::process`
  (one implementation of inspection, BMP to PNG).
- `index.json` version 2 adds `page_url`, `page_title`, `page_domain`,
  `snippet` and `alt` per entry and renames the entry's `source` to
  `listing_url` (version 1 files are read and upgraded on the next write).
- `gallery site import DIR` publishes a folder archive into a gallery;
  `gallery site export SLUG DIR` writes a gallery as a folder archive.
- Jobs (`search`, `similar`, `upload`, `enrich`) are rows in `jobs`; a runner
  thread pool executes them (`collect.workers`, default 1) so they survive
  restarts. CAPTCHA: rotate to another proxy when allowed; if none is left,
  pause the job (`verifying`) until staff Continue or Stop (timeout).

### Job runner (`web/jobs.rs`)

- `collect.workers` blocking threads claim `queued` rows (`claim_next`), run an `Executor`
  (`PipelineExecutor` in production; tests plug in a fake) and write the final state. Progress is kept
  in memory and written to `jobs.progress` at most once a second (immediately for a CAPTCHA) and
  flushed when the run ends.
- Stop interrupts a running job at its next safe point (`cancelled`, what it saved is kept); a queued
  job is cancelled without running; Retry requeues a failed or cancelled job.
- CAPTCHA: first proxy rotation (`proxy.rotate_on_challenge`); if the challenge reaches the job it
  pauses in `verifying` with the challenge URL in `progress.challenge`. Continue repeats the blocked
  request in the same HTTP session, Stop cancels, `POST /api/v1/jobs/{id}/import` continues with a
  results page saved in a browser, and `collect.verify_timeout_secs` (10-86400) without an answer
  stops the wait (the request is not repeated).
- **Restart rule**: at start every `running` or `verifying` row is put back in `queued` with its
  progress reset; a graceful shutdown interrupts running jobs and does the same (`note: restarted`).
  The pipeline remembers saved items (`seen_urls`), so the repeated run only continues the work.
- Search-by-image pictures are stored in `<data_dir>/uploads/` (never held in memory), deleted when
  the job is done or cancelled, kept for retries of failed jobs and swept after seven days.

### Write API (`/api/v1`, session + CSRF or bearer token, JSON, errors `{"error", "code"}`)

| Endpoint | Action |
| --- | --- |
| `GET /whoami`, `GET /admin/status` (admin) | principal, capabilities, csrf; totals, AI queue, proxy stats |
| `POST /galleries` `{input, limit, max_pages, title, description, tags, status, owner, slug, if_exists}` | create + collect (202 `{gallery, job, created}`, search job). `slug` follows the slug rules (422 otherwise); when it is taken, `if_exists` `"error"` (default) answers 409 `gallery_exists`, `"collect"` enqueues a search job into that gallery (authorized as `collect` on it; `create` is needed only when creating) |
| `PATCH /galleries/{slug}` `{title, description, slug, tags, status, cover}` | edit (old slug redirects) |
| `DELETE /galleries/{slug}` | delete (+ media cleanup) |
| `POST /galleries/{slug}/collect` `{input, limit, max_pages}` | collect |
| `GET /galleries/{slug}/export` | export (JSON download) |
| `POST /galleries/{slug}/enrich`, `.../items/{key}/enrich` | edit (needs `enrich.enabled`) |
| `PATCH /galleries/{slug}/items/{key}` `{title, alt, description, tags, status}` | edit (status needs move) |
| `DELETE /galleries/{slug}/items/{key}` | delete |
| `POST /galleries/{slug}/items/bulk` `{keys, action: keep\|review\|move\|delete, to_gallery}` | move / delete |
| `POST /galleries/{slug}/items/{key}/similar` | collect |
| `POST /uploads` (multipart `file` or JSON `{url}`, plus `gallery, title, limit, max_pages, status, tags`) | upload (+ create) |
| `GET /jobs?state=&active=1&page=`, `GET /jobs/{id}`, `POST /jobs/{id}/{stop,continue,retry,cancel,import}` | jobs |

Bodies are bounded (JSON 64 KiB, uploads `archive.max_image_mib`, saved results page 16 MiB), unknown
JSON fields are rejected, text is trimmed, length-limited and refused with control characters, uploads
must decode as a supported picture, `url` uploads go through the SSRF-safe `net` client.

## Proxy pool

`[proxy]` settings plus `[[proxy.servers]]` entries (`url` = http/https/socks5/
socks5h, optionally with credentials, `weight`, `scopes` = `listing`/`original`/
`llm`, `max_concurrent`). Strategy `round_robin` (smooth weighted), `random`
(weighted) or `sticky` (a job's `net::Session` keeps one proxy per scope while
it is healthy, so Yandex cookies and CAPTCHA state stay on one IP; without a
session it behaves like round robin). Credentials are redacted in `Display`,
`Debug`, errors and statistics (`socks5://***@host:port`).

Health: connect errors, timeouts and HTTP 429 count as failures; after
`failure_threshold` consecutive ones the proxy rests for `cooldown_secs`,
doubling per further failure up to `max_cooldown_secs`. A CAPTCHA (`Challenge`)
or a proxy login error (HTTP 407) rests it at once; a success resets the count.
A request falls back to the next healthy proxy with free capacity, then to a
direct connection when `fallback_direct` (the direct connection never rests).
With `rotate_on_challenge`, a Yandex CAPTCHA moves the listing to another
proxy (a new cookie jar, as listing clients are cached per job session and
proxy) before the pipeline falls back to the existing Challenge/pause flow.
Scopes without any configured proxy always go direct.

Clients are cached per (egress, scope), listing clients per job session too.
Request pacing (`archive.request_delay_ms`) is per egress, not global. The
pool is process-wide for one configuration (`ClientPool::shared`), so concurrent
jobs share health, in-flight counts and pacing. `ClientPool::stats()` returns
per-egress requests, failures, `cooling_until` and in-flight counts for the
admin dashboard.

## LLM enrichment

`[llm]`: `base_url` (OpenAI-compatible, default `https://api.openai.com/v1`,
env `OPENAI_BASE_URL`), `api_key_env` (default `OPENAI_API_KEY`), `model`,
`timeout_secs`, `max_concurrency`, `requests_per_minute` (process-wide limits),
`use_proxy`. The key is optional: with the variable unset or empty no `Authorization` header is sent
(local servers), except that a `base_url` on `api.openai.com` or `openrouter.ai` fails early with
"missing API key". The client sends `response_format: json_object` and stops sending
it for a server that rejects it; Markdown fences or chatter around the JSON are
tolerated. HTTP 429 and 5xx are retried with backoff (`Retry-After` honored);
responses are limited to 1 MiB; the key is never logged or put in errors.
`[enrich]`: `enabled`, `auto`, `language` (content language; default
`site.default_language`), `max_tags`, `prompt` override (`{language}`,
`{max_tags}`, `{context}`), `send` = `thumbnail|original`, `image_max_px`
(thumbnail side, default 1024). The model sees the picture as a data URL plus
the gallery title, search text, page title, alt, snippet and domain, and
returns JSON `{title, alt, description, tags[]}`. Results are validated (plain
text without HTML or control characters; title ≤ 110, alt ≤ 160, description
≤ 600 characters; at most `max_tags` unique tags of 1–40 characters) and
otherwise rejected with a reason.

Site: `enrich::run_site` handles images with `ai_status` `none` or `pending`
(and `failed` with retry), by gallery or all, with up to `llm.max_concurrency`
in flight. It stores `images.ai_*`, `item_tags(source='ai')` on every item of
the image, refreshes each gallery's tags (the `max_tags` most common AI tags of
its public items; tags not carried as `ai` are kept) and fills the gallery
description from the cover's (or first public item's) AI description while the
gallery has none or the current one is AI-written (`description_source`; any
staff edit sets `staff`). A failure marks the image `failed` with a reason; a
persistent provider rate limit ends the run and leaves the rest untouched. With
`enrich.enabled` and `enrich.auto`, `SiteSink` marks new images `pending` and
`finish()` queues one `enrich` job per gallery (`gallery site enrich` runs the
backlog and completes queued jobs; the Phase B runner executes them too).

Folder archive: with `enrich.enabled` and `enrich.auto` (or `--enrich`),
`FolderSink` asks while collecting and stores `ai: {title, alt, description,
tags, model, lang}` on each entry of `index.json` (optional field of version 2;
a failure adds a note instead). The offline gallery shows it (title, alt text,
description, tags) and filters by tag. `site import`/`site export` carry the
AI text along. Evaluation (`[evaluation]`) reuses the same client.

## Site customization

`[site]`: `name` (default "Image Archive"; every footer adds a localized "Not affiliated with Yandex" note, `footer.notice`), `title`, `tagline`, `description`, `base_url` (required for
canonical URLs and sitemaps), `default_language`, `languages`, `theme_dir`
(overrides templates, static files and locale strings), `custom_css`, `logo`,
`favicon`, `og_image`, `twitter`, `head_html`, `footer_html`, `accent_color`,
`colors` (CSS variable map), `items_per_page`, `max_page_depth`, `csp` (the `[site.csp]` table), `robots_extra`. Any key can be overridden by
environment variables `YANDEX_<SECTION>__<KEY>` (e.g. `YANDEX_SITE__BASE_URL`)
or `YANDEX_<TOPLEVELKEY>` (`YANDEX_DATA_DIR`). Other `YANDEX_*` variables
(`YANDEX_CONFIG`) are ignored; an unknown key in a known section is an error.
`head_html` and `footer_html` are trusted operator HTML inserted unescaped. The strict CSP
blocks inline and remote scripts, so a script there only runs when the operator lists its source
in `[site.csp]` (for example `script-src = ["https://stats.example"]`; sources are merged into the
directive of the same name, new directives are added). The table is validated at load: directive
names are `[a-z-]+`, a source is one token without whitespace, `;`, `,` or control characters, and
`'none'` is refused; other values are trusted operator input. `colors` entries become CSS custom properties in the generated
`css/theme.css` (`--bg`, `--fg`, `--surface`, `--muted`, `--border`, `--link`, `--accent`…); names with the prefix `dark-` apply to the
dark theme only (`dark-bg` sets `--bg` there). `accent_color` sets `--accent` and a readable `--accent-fg`.
`custom_css`, `logo`, `favicon` and `og_image` are URLs (`https://…` or `/path`) or file names
in `theme_dir` (or `theme_dir/static`), which are published as static files.

### Themes

`theme_dir` is read once at startup (restart to apply changes): `templates/<name>.html`
replaces an embedded template of the same name (or adds one; subfolders such as
`partials/footer.html` use `/`), `static/<path>` replaces or adds a static file (served under the
fingerprinted `/static/<fp>/<path>`), `locales/<lang>.toml` is merged over the embedded catalog of
that language (keys may be added; missing keys fall back to the default language, then English).
Templates receive a `staff` variable (null for visitors); `base.html` fills its `staff_bar` block (and
loads `css/staff.css`, the `<script type="application/json" id="staff-data">` blob and the module
`js/staff.js`) only when it is set, and `gallery.html` / `image.html` add a tools container in their
`gallery_tools` / `image_tools` blocks. All staff behaviour is in ES modules (no inline code); text
for them comes from `staff.js.*` catalog keys in the blob. The static fingerprint is a hash of all
file paths and contents, so one `/static/<fp>/` prefix serves everything and ES module imports
stay relative.

### `site.base_url` rule

`base_url` is always set (default `http://localhost:8787`). Canonical, hreflang, OpenGraph and
sitemap URLs are always built from it. When its host is `localhost`, `*.localhost` or a loopback
address (development), every page is `noindex, nofollow`, `robots.txt` says `Disallow: /`,
sitemaps carry an explanatory XML comment, the Host header is not checked, and a startup warning
is logged. Otherwise a request whose Host is neither the base host nor loopback is redirected
(301, GET/HEAD) to the canonical origin or answered 421, and HSTS is sent when the scheme is https.

### Languages

The default language has no prefix; other enabled languages use `/{lang}/…`. `/{default}/…`
301-redirects to the unprefixed URL; disabled languages 404. For unprefixed page URLs (`/`,
`/g/…`, `/search`, `/galleries`, `/images`, `/tags…`) a GET from a browser (not a bot, see
`security::is_bot`) is redirected (302, `Vary: Accept-Language, Cookie`) to the prefixed URL when
the `lang` cookie names another enabled language, or, without a `lang` cookie, when the best
`Accept-Language` match (q-values, primary subtags) is one. The switcher links to
`/lang/{code}?next=<unprefixed path>`, which sets the cookie (`lang`, one year, `SameSite=Lax`) and
answers 303 to the same page in that language; `next` must be a single-slash relative path (no
scheme, `//`, backslashes, whitespace or controls) and falls back to `/`. Messages use `{name}`
placeholders; plural messages are tables of CLDR categories (`zero one two few many other`) chosen by
`count`, which is also formatted with the language's digit grouping. A test checks that every
catalog has exactly the message ids and placeholders of `en.toml`.

### JSON API (`/api/v1`, read-only, cached, no CORS)

| Endpoint | Result |
| --- | --- |
| `GET /galleries?sort=new\|popular\|trending\|updated\|largest&tag=&page=&per_page=` | `{page, per_page, has_more, items: [Gallery]}` |
| `GET /search?q=&tag=&sort=relevance\|new\|popular\|largest\|updated&min_images=&since=day\|week\|month\|year\|<unix>&page=` | same as above |
| `GET /galleries/{slug}` | `Gallery` |
| `GET /galleries/{slug}/items?page=&per_page=` | `{page, per_page, has_more, items: [Item]}` (public images, collection order) |
| `GET /galleries/{slug}/items/{key}` | `{item: Item, gallery: Gallery, prev, next: {key, path, title, thumb}\|null, index, total, similar: [Item]}` |
| `GET /tags?page=&per_page=` | `{…, items: [{slug, name, path, gallery_count}]}` |
| `GET /suggest?q=` | `{galleries: [{title, path}], tags: [{name, path}]}` |

`Gallery`: `id, slug, path, url, title, description, excerpt, image_count, view_count,
created_at, updated_at (unix), created, updated (YYYY-MM-DD), cover: {thumb, alt, path}\|null, tags:
[{slug, name, path, gallery_count}]`. `Item`: `id, key, path, url, title, has_title, alt,
description, width, height, mime, format, bytes, size, thumb: {src, srcset, width, height, large,
large_width, large_height}, original: {path, url}, srcset, animated, source: {url, domain, title,
snippet}\|null, tags, view_count, position, added_at, added, gallery: {slug, title, path, url}`.
`path` is root-relative without a language prefix; `url` is absolute. Errors are
`{"error": {"status", "message"}}` with the HTTP status; 429 carries `Retry-After`. The same
loaders feed the HTML pages, and the in-page viewer reads `/galleries/{slug}/items/{key}`.

The folder archive reads `[archive]` (`archive.output`, default `yandex-archive`,
and `archive.offline`), distinct from the site's `data_dir`.

## CLI

The top-level command is the archive mode and stays as it was:

```
gallery "<query or Yandex URL>" --output DIR [--offline] [--limit N] …
gallery --similar-to IMAGE_ID --output DIR
gallery --similar-to-file FILE --output DIR
gallery --render-existing --output DIR
gallery "<query>" --enrich | --no-enrich  # AI text for new entries / force it off
gallery --serve [--output DATA_DIR]      # shorthand for `gallery site serve --data-dir DATA_DIR`
```

`gallery site` is a clap subcommand (`args_conflicts_with_subcommands`), so a
query that is literally `site` needs a different spelling.

Site mode lives under `gallery site`:

```
gallery site serve [--config FILE] [--data-dir DIR] [--bind IP] [--port N]
gallery site collect "<query or Yandex URL>" [--gallery SLUG] [--limit N] [--max-pages N] [--enrich|--no-enrich]
gallery site similar --gallery SLUG --image KEY
gallery site upload FILE [--gallery SLUG]
gallery site import DIR [--gallery SLUG]   /  gallery site export SLUG DIR
gallery site gallery list|show|edit|delete
gallery site enrich (--gallery SLUG | --all) [--limit N] [--retry-failed]
gallery site user add|list|edit|remove
gallery site token create|list|revoke
```

Agents can use either the CLI on the server or the JSON API with a bearer token
(`Authorization: Bearer …`).
