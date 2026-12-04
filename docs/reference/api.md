# JSON API

The site has a read-only public API and a write API for staff and agents. Both
live under `/api/v1`, return JSON, and send no CORS headers. `robots.txt`
disallows `/api/`.

All examples use `$SITE` for your origin (`https://images.example.com`) and
`$TOKEN` for an API token (`yxt_…`).

## Authentication

| Caller | How |
| --- | --- |
| Visitor | No credentials: the read endpoints only |
| Agent | `Authorization: Bearer yxt_…` (create it with `gallery site token create`); no CSRF |
| Staff in a browser | The session cookie, plus the CSRF token in `X-CSRF-Token` and a same-origin `Origin` on every write (`GET /api/v1/whoami` returns the token) |

An invalid or expired token is always `401`; it is never treated as an
anonymous visitor. A token acts with its user’s role and policy (see
[Staff and moderation](../guide/staff#moderator-policies)). Authenticated
requests also see hidden galleries and images in review in the read endpoints,
and their files under `/media` and `/thumbs`, which answer `404` to everyone else.

Request bodies are JSON (64 KiB at most) with a `Content-Type:
application/json`; unknown fields are rejected. Text is trimmed and refused with
control characters. Responses to writes are `Cache-Control: no-store`.

## Limits

Each visitor address has token-bucket limits (`server.rate_limit`): by default
120 API requests a minute plus a burst of 20. A limited request gets `429`
with `Retry-After`. Search-by-image uploads are limited to `archive.max_image_mib`
and saved results pages to 16 MiB.

## Errors

Read endpoints and the rate limiter answer

```json
{"error": {"status": 404, "message": "Not Found"}}
```

Write endpoints answer

```json
{"error": "slug: another gallery uses this slug", "code": "slug_taken"}
```

| Status | `code` | Meaning |
| --- | --- | --- |
| 400, 415, 422 | `invalid_json`, `invalid_multipart`, `unsupported_media_type`, `invalid_field` | The body or a field is wrong; the message names the field |
| 401 | `unauthenticated` | No or invalid credentials |
| 403 | `account_disabled`, `admin_only`, `action_not_allowed`, `out_of_scope`, `date_bounds` | The policy forbids it (CSRF and origin failures are 403 too) |
| 404 | `not_found` | No such gallery, image, or job |
| 409 | `slug_taken`, `enrich_disabled`, `not_active`, `not_queued`, `not_waiting`, `not_retryable` | The state does not allow it |
| 413 | `too_large` | The upload is too large |
| 429 | `quota_exceeded` | The user’s `max_jobs_per_day` is used up (rate-limit `429`s use the first error shape) |
| 502 | `fetch_failed` | A picture URL could not be downloaded |
| 500 | `internal` | Something went wrong; see the server log |

## Read endpoints

Public, cached, and the same data the HTML pages show. Pages are 1-based;
`per_page` is at most 100 (default 24); a page deeper than `site.max_page_depth`
is `404`.

| Endpoint | Result |
| --- | --- |
| `GET /api/v1/galleries?sort=&tag=&page=&per_page=` | `{page, per_page, has_more, items: [Gallery]}`; `sort` is `new` (default), `popular`, `trending`, `updated`, or `largest` |
| `GET /api/v1/search?q=&tag=&sort=&min_images=&since=&page=&per_page=` | The same shape; `sort` is `relevance` (default), `new`, `popular`, `largest`, or `updated`; `since` is `day`, `week`, `month`, `year`, or a unix time; `q` is at most 200 characters |
| `GET /api/v1/galleries/{slug}` | `Gallery` |
| `GET /api/v1/galleries/{slug}/items?page=&per_page=` | `{page, per_page, has_more, items: [Item]}` in collection order. Staff may add `show=review` or `show=public` |
| `GET /api/v1/galleries/{slug}/items/{key}` | `{item, gallery, prev, next, index, total, similar}`; `prev` and `next` are `{key, path, title, thumb}` or `null` |
| `GET /api/v1/tags?page=&per_page=` | `{…, items: [{slug, name, path, gallery_count}]}` |
| `GET /api/v1/suggest?q=` | `{galleries: [{title, path}], tags: [{name, path}]}` |

`Gallery`: `id`, `slug`, `path`, `url`, `title`, `description`, `excerpt`,
`image_count`, `view_count`, `created_at` and `updated_at` (unix),
`created` and `updated` (`YYYY-MM-DD`), `cover` (`{thumb, alt, path}` or
`null`), `tags` (`[{slug, name, path, gallery_count}]`).

`Item`: `id`, `key`, `path`, `url`, `title`, `has_title`, `alt`,
`description`, `width`, `height`, `mime`, `format`, `bytes`, `size`, `thumb`
(`{src, srcset, width, height, large, large_width, large_height}`),
`original` (`{path, url}`), `srcset`, `animated`, `source` (`{url, domain,
title, snippet}` or `null`: the web page that showed the picture), `tags`,
`view_count`, `position`, `added_at`, `added`, and `gallery` (`{slug, title,
path, url}`).

`path` is root-relative without a language prefix; `url` is absolute. An image
key is the first 12 hex digits of its SHA-256 (longer when two images of a
gallery collide).

```sh
curl -s "$SITE/api/v1/search?q=red+fox&sort=popular&per_page=5"
```

## Write endpoints

All need credentials and an allowed action. `Action` is the policy action that
the call needs.

| Endpoint | Action | Result |
| --- | --- | --- |
| `GET /api/v1/whoami` | any | `{user: {id, name, role, policy}, via, csrf, admin_path, can: {…}}`; `via` is `session`, `token`, or `local` |
| `GET /api/v1/admin/status` | admin | `{totals, ai, jobs, proxies, enrich}` |
| `POST /api/v1/galleries` | `create` + `collect` (`collect` on the gallery for `if_exists: "collect"` on an existing slug) | `202 {gallery, job, created}` |
| `PATCH /api/v1/galleries/{slug}` | `edit` | `{gallery}` |
| `DELETE /api/v1/galleries/{slug}` | `delete` | `{deleted: true}` |
| `POST /api/v1/galleries/{slug}/collect` | `collect` | `202 {gallery: slug, job}` |
| `GET /api/v1/galleries/{slug}/export` | `export` | A JSON download |
| `POST /api/v1/galleries/{slug}/enrich` | `edit` | `202 {job}` |
| `PATCH /api/v1/galleries/{slug}/items/{key}` | `edit` (and `move` for `status`) | `{item, status}` |
| `DELETE /api/v1/galleries/{slug}/items/{key}` | `delete` | `{deleted: true}` |
| `POST /api/v1/galleries/{slug}/items/bulk` | `move` or `delete` | `{done, keys, skipped}` |
| `POST /api/v1/galleries/{slug}/items/{key}/similar` | `collect` | `202 {job}` |
| `POST /api/v1/galleries/{slug}/items/{key}/enrich` | `edit` | `202 {job}` |
| `POST /api/v1/uploads` | `upload` (+ `create`) | `202 {gallery, job}` |
| `GET /api/v1/jobs` | `jobs` | `{page, has_more, items, waiting_for_captcha}` |
| `GET /api/v1/jobs/{id}` | `jobs` | `{job}` |
| `POST /api/v1/jobs/{id}/stop`, `/continue`, `/retry`, `/cancel` | `jobs` | `{job}` |
| `POST /api/v1/jobs/{id}/import` | `jobs` | `{accepted: true}` |

### Create a gallery

`POST /api/v1/galleries`

| Field | Meaning |
| --- | --- |
| `input` | Required. A search text or a Yandex Images URL (at most 2000 characters) |
| `limit` | Distinct new images to attempt, 1–100000 (default `archive.limit`) |
| `max_pages` | Result pages, 1–1000 (default `archive.max_pages`) |
| `title` | The gallery title, at most 200 characters (default: made from the search) |
| `description` | At most 5000 characters |
| `tags` | Up to 30 tags of at most 40 characters |
| `status` | `public` (default) or `hidden` |
| `owner` | A user name (admins only); the caller by default |
| `slug` | The gallery's address: lowercase letters, digits and `-` as the slug rules write them, at most 80 bytes (`422 invalid_field` otherwise). Default: made from the search |
| `if_exists` | What to do when `slug` is taken: `error` (default) answers `409` with the code `gallery_exists` and queues nothing; `collect` enqueues a search job into the existing gallery |

```sh
curl -s -X POST "$SITE/api/v1/galleries" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"input": "red fox in snow", "limit": 60, "tags": ["animals", "fox"]}'
```

The gallery exists immediately; the `job` collects into it. A new gallery
holds the images in the order they were found. `created` is `true` when this
call made the gallery.

With `slug` and `"if_exists": "collect"` the call is idempotent, which suits
daily jobs: the first call creates the gallery, later calls add a collect job to
it and answer `created: false`. Reusing a gallery needs the `collect` action on
that gallery (not `create`), and a gallery outside the token's scope is
refused with `403 out_of_scope`. `title`, `description`, `tags`, `status` and
`owner` apply only when the gallery is created.

### Edit a gallery

`PATCH /api/v1/galleries/{slug}`. Every field is optional: `title`,
`description`, `slug` (lowercase letters, digits, `-`; the old address
redirects), `tags` (replaces the list), `status` (`public`/`hidden`), `cover`
(an image key, or `null` for the first public image).

### Collect more

`POST /api/v1/galleries/{slug}/collect` with optional `input`, `limit`,
`max_pages`. Without `input` the gallery’s own search is repeated.

### Edit an image

`PATCH /api/v1/galleries/{slug}/items/{key}` with any of `title`, `alt`,
`description` (each text, or `null` to clear back to the AI/page fallbacks),
`tags` (replaces), and `status` (`keep` or `review`). Titles and alt text have at
most 300 characters, descriptions 5000.

### Bulk

`POST /api/v1/galleries/{slug}/items/bulk`

```json
{"keys": ["3ffd93ff1a2b", "9a1cb07e55d0"], "action": "move", "to_gallery": "foxes"}
```

`action` is `keep`, `review`, `move` (needs `to_gallery`), or `delete`; 1–500
keys. Keys that do not exist or that the policy does not allow come back in
`skipped` with their `code`.

### Similar images

`POST /api/v1/galleries/{slug}/items/{key}/similar` with optional `limit`,
`max_pages`, and `results_url` (a Yandex viewer or similar-results URL).

### Search by image

`POST /api/v1/uploads`, either `multipart/form-data` with a `file` part and
the optional fields `gallery` (an existing slug; a new gallery without it),
`title`, `limit`, `max_pages`, `status`, `tags` (repeatable), or JSON
`{"url": "https://…/fox.jpg", "gallery": …, "title": …, "limit": …, "max_pages": …, "status": …}`
for a picture the server downloads (only from public addresses).

```sh
curl -s -X POST "$SITE/api/v1/uploads" -H "Authorization: Bearer $TOKEN" \
  -F file=@fox.jpg -F title="Foxes like this" -F limit=40
```

### AI text

`POST …/enrich` (a gallery, or one image) queues an `enrich` job. It answers
`409 enrich_disabled` unless `enrich.enabled` is true. Re-queuing an image
regenerates its text.

### Jobs

`GET /api/v1/jobs?state=&active=1&page=` lists the jobs the caller may see,
newest first (100 per page); `active=1` lists unfinished ones. A job:

```json
{
  "id": 17, "kind": "search", "state": "running",
  "gallery": {"slug": "red-fox", "title": "Red fox", "path": "/g/red-fox"},
  "user_id": 2, "created_at": 1765000000, "started_at": 1765000001,
  "finished_at": null, "attempts": 1, "error": null,
  "params": {"input": "red fox", "limit": 60},
  "progress": {"…": "page, counts, challenge"},
  "challenge": null, "can_retry": false
}
```

`kind` is `search`, `similar`, `upload`, or `enrich`. `state` is `queued`,
`running`, `verifying` (waiting for a CAPTCHA; `challenge` holds the URL to open),
`done`, `failed`, or `cancelled`. `stop` cancels a queued job or interrupts a
running one (what it saved is kept); `cancel` only works on queued jobs;
`continue` answers a CAPTCHA wait; `retry` requeues a failed or cancelled
job. `import` takes `multipart/form-data` with `results_url` and `file` (a
results page saved from the browser, up to 16 MiB) and continues a job waiting at
a CAPTCHA that allows it.

### Export

`GET /api/v1/galleries/{slug}/export` returns `{version, site, exported_at,
truncated, gallery, items}` (up to 50000 items), each item with its URLs, page
information, and image metadata including AI text. To get a folder archive, use
`gallery site export` on the server.
