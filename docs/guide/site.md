# Site mode

Site mode turns collected images into a public website that search engines can
index. It is opt-in: the default `gallery "query"` command keeps writing
folders. One static binary runs the website, the staff pages, the JSON API,
the background collectors, and the CLI.

```sh
gallery --serve                  # same as: gallery site serve
```

## What you get

- A **search-engine-like home page** with one search box, and rankings:
  newest, most viewed, trending (last seven days), recently updated, and
  largest galleries; popular images; and tags.
- A **server-rendered page for every gallery and every image**, with complete
  metadata: title, description, canonical URL, hreflang, Open Graph, Twitter
  card, and JSON-LD. JavaScript only enhances (the in-page viewer, search
  suggestions). See [Search engines](./seo).
- **Seven languages**: English (default), Spanish, Hindi, Arabic (right to
  left), Japanese, Korean, and Russian. See [Languages](./i18n).
- **View statistics** from a cookie-less beacon, cached rankings, and a
  response cache.
- **Rate limiting and security headers** for every visitor address, with a
  strict Content-Security-Policy.
- **No registration and no visible login.** Staff open a secret address;
  scripts use [API tokens](./agents). See [Staff and moderation](./staff).
- **Background jobs** with a [proxy pool](./proxies) and a CAPTCHA pause.
- Optional **AI titles, alt texts, descriptions, and tags** through any
  OpenAI-compatible endpoint. See [AI text](./ai).
- **Full theming** from `[site]` and a `theme_dir`. See [Theming](./theming).

## First run on your machine

```sh
gallery --serve
# Serving on http://127.0.0.1:8787
```

Open the printed address. The site is empty, and the staff bar is visible
because of the **loopback shortcut** (below). Choose **New gallery**, enter a
search text or a Yandex Images URL, and the gallery fills in the background;
the progress is shown in the toolbar.

Or collect from the command line into the same data directory:

```sh
gallery site collect "red fox" --limit 40 --progress
gallery site collect "red fox pup" --gallery red-fox      # add to a gallery
gallery site gallery list
gallery site gallery edit red-fox --title "Red foxes" --tags animals,fox,wildlife
```

While `site.base_url` is still `http://localhost:8787` (the default), the site is
in development mode: every page is `noindex, nofollow`, `robots.txt` says
`Disallow: /`, the Host header is not checked, and a warning is logged at
startup. This protects you from being indexed by accident. Set `site.base_url`
to your public address to turn it off; see [Deploy on a server](./deploy).

### Loopback shortcut

When the server listens on a loopback address (the default `127.0.0.1`) and
**no enabled staff account exists**, a request from the same machine is
treated as the admin, so local use needs no login. It is deliberately narrow.
It applies only when:

- the TCP peer is loopback and is not a trusted proxy,
- the Host is a loopback name (`localhost`, `127.0.0.1`, …),
- the request has no `X-Forwarded-For`, `Forwarded`, `X-Real-IP`, or
  `X-Forwarded-Host` header (forwarded values are never believed).

Writes still need CSRF and a same-origin check, and no logout button is shown.
**Creating the first staff user switches the shortcut off**, and a server bound
to any other address (such as `0.0.0.0` in a container) never has it.

## Create the first admin

```sh
printf '%s\n' 'a long password' | gallery site user add admin --role admin --password-stdin
```

Passwords have at least 8 characters. Then open `http://localhost:8787/admin`
(`server.admin_path`), sign in, and the staff bar appears on every page. See
[Staff and moderation](./staff).

## The data directory

Everything lives in `data_dir` (default `./data`, set it with `data_dir`,
`YANDEX_DATA_DIR`, or `--data-dir`):

| Path | Contents |
| --- | --- |
| `yandex.db` (and `-wal`, `-shm`) | The SQLite database: galleries, items, tags, users, sessions, tokens, jobs, view counters |
| `media/ab/cd/<sha256>.<ext>` | Original pictures, content-addressed, immutable |
| `thumbs/ab/cd/<sha256>-<width>.jpg` | Thumbnails |
| `uploads/` | Pictures waiting for a search-by-image job; deleted when the job ends |

A picture that appears in several galleries is stored once. Deleting an image
removes its file only when no other gallery uses it. Back up the database with
`sqlite3 … .backup` and the `media/` folder; see
[Deploy on a server](./deploy#backups).

The CLI and the server can use the same data directory at the same time (for
example `gallery site collect` next to a running `gallery site serve`): the
database uses WAL mode and the server notices commits made by other processes.

## Folders and galleries

Folder archives and site galleries convert both ways:

```sh
gallery site import nature --gallery nature        # a folder archive into a gallery
gallery site export nature exported/               # a gallery as a folder archive (with offline gallery)
```

`import` reads version 1 and 2 `index.json` files and carries the page
information and AI text along. `export` refuses a folder that already holds an
archive.

## Public and hidden

A gallery is **public** or **hidden** (staff only). Within a gallery, an image
is **kept** (public) or **in review** (staff only). Pictures that break your
file rules or the evaluation go to review by default
(`archive.nonconforming`, `archive.evaluation_rejected`); see
[Configuration](./configuration). Hidden means hidden all the way: the files
(`/media`, `/thumbs`) of a picture that is not a kept item of a public gallery
answer `404` to visitors and are served only to signed-in staff.

## Operating notes

- Pages are cached in memory. Staff requests bypass the cache and are never
  stored, so editing shows at once for staff and within
  `server.cache.html_max_age_secs` for everyone else (the cache is also
  refreshed when content changes).
- `GET /healthz` answers `ok` when the database responds.
- Stop with Ctrl+C or SIGTERM: in-flight requests finish (10 s), counters are
  flushed, and running jobs go back to the queue for the next start.
- Set `YANDEX_LOG=debug` for more log output.
