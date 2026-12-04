# Configuration keys

Every key of the settings file, with its default and allowed range. Pass the
file with `--config FILE`. Each key can also be set by an environment variable:
`YANDEX_<SECTION>__<KEY>`, with two underscores between the parts. For
nested tables the path continues, for example
`YANDEX_ARCHIVE__SEARCH__COLOR` or `YANDEX_SERVER__RATE_LIMIT__BURST`. The top
level key `data_dir` is `YANDEX_DATA_DIR`. See [Configuration](../guide/configuration)
for the rules. Unknown keys are errors.

The annotated file with the same defaults is
[`config.example.toml`](https://github.com/maxylev/gallery/blob/main/config.example.toml).

## Top level

| Key | Default | Meaning |
| --- | --- | --- |
| `data_dir` | `data` | The site’s data directory: `yandex.db`, `media/`, `thumbs/`, `uploads/`. Environment: `YANDEX_DATA_DIR`. `--data-dir` overrides it. |

## `[archive]`

Collection from Yandex, for the folder archive and for the site.

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `output` | `yandex-archive` | non-empty | The folder written by `gallery "query"`. Separate from `data_dir`. |
| `offline` | `false` | | Also build the offline gallery `index.html` in `output`. |
| `domain` | `yandex.com` | `yandex.ru`, `yandex.com`, `yandex.by`, `yandex.kz`, `yandex.com.tr`, `yandex.co.il` | Site for text queries and generated similar searches. |
| `limit` | `100` | 1–100000 | Distinct new original URLs attempted per run. |
| `max_pages` | `2` | 1–1000 | Result pages loaded per run. |
| `max_image_mib` | `64` | 1–128 | Largest original or uploaded picture, in MiB. Also sets the largest upload body. |
| `max_pixels` | `100000000` | 1000–500000000 | Largest picture, in decoded pixels. |
| `timeout_secs` | `30` | 1–300 | Timeout of each HTTP request. |
| `request_delay_ms` | `500` | 0–60000 | Minimum pause between requests (per proxy when there is a pool). |
| `allow_private_networks` | `false` | | Allow originals on loopback, private, and other non-public addresses. |
| `reencode` | `false` | | Re-encode still JPEG and PNG pictures to drop metadata and trailing data. |
| `nonconforming` | `review` | `review`, `discard` | Where pictures that break `[archive.files]` go. |
| `evaluation_rejected` | `review` | `review`, `discard` | Where pictures the evaluation model rejects go. |
| `evaluation_failed` | `review` | `review`, `discard` | Where pictures the evaluation fails on go. |

### `[archive.search]`

Hints sent to Yandex with every text search; all are optional strings:
`orientation` (`horizontal`, `vertical`, `square`), `kind` (`photo`, `clipart`,
`lineart`, `face`, `demotivator`, …), `color` (`color`, `gray`, `red`,
`orange`, …), `size` (`large`, `medium`, `small`), `format` (`jpg`, `png`,
`gif`).

### `[archive.files]`

Rules checked against the decoded picture.

| Key | Default | Meaning |
| --- | --- | --- |
| `min_width`, `max_width`, `min_height`, `max_height` | none | Inclusive bounds in pixels (not 0, and min ≤ max). |
| `allowed_formats` | `[]` | `png`, `jpeg`, `gif`, `webp`, `bmp`. Empty allows all. |
| `allowed_types` | `[]` | `still`, `animated`. Empty allows all. |

## `[server]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `bind` | `127.0.0.1` | IP address | Listen address. `--bind` overrides it. |
| `port` | `8787` | 0–65535 | Listen port (0 picks a free port). `--port` overrides it. |
| `trusted_proxies` | `[]` | CIDR list | Networks whose `X-Forwarded-For` is believed, such as the reverse proxy. A bare address is a single host. |
| `admin_path` | `/admin` | `/name` or `/a/b`, letters, digits, `-`, `_` | The secret staff address. Must not start with a path the site uses (`g`, `api`, `media`, `thumbs`, `static`, `search`, `galleries`, `images`, `tags`, `v`, `robots.txt`, `sitemap.xml`, `sitemaps`, `favicon.ico`, `healthz`, `lang`, `manifest.webmanifest`) or a language code. |
| `request_timeout_secs` | `30` | 1–600 | Per-request handler timeout (503 when exceeded; uploads get at least 300 s). |
| `max_connections` | `1024` | 1–1000000 | Open connections. |

### `[server.rate_limit]`

Requests per minute and visitor address (IPv6 by /64); `0` turns a limit off.
Each is 0–1000000.

| Key | Default | Applies to |
| --- | --- | --- |
| `pages_per_minute` | `240` | Public pages and sitemaps. |
| `api_per_minute` | `120` | The JSON API. |
| `beacon_per_minute` | `60` | The view beacon `POST /v`. |
| `login_per_minute` | `10` | The staff login. |
| `burst` | `20` | Extra requests allowed at once on top of the rate. |

### `[server.cache]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `max_entries` | `10000` | 0–100000000 | Response cache size (about 16 KiB per entry). |
| `html_max_age_secs` | `60` | 0–86400 | `max-age` of public pages for browsers and CDNs. |

## `[site]`

| Key | Default | Meaning |
| --- | --- | --- |
| `name` | `Image Archive` | The site name (1–100 characters). |
| `title` | none | The home page title; the name when absent. |
| `tagline` | empty | A short line shown with the name. |
| `description` | empty | The home page description. |
| `base_url` | `http://localhost:8787` | The public origin. Required for a real site; see [Search engines](../guide/seo#base-url). |
| `default_language` | `en` | Must be in `languages`. |
| `languages` | all seven | A non-empty subset of `en`, `es`, `hi`, `ar`, `ja`, `ko`, `ru`. |
| `theme_dir` | none | A folder that overrides templates, static files, and translations. |
| `custom_css` | none | A file in `theme_dir` (or a URL), loaded after the default styles. |
| `logo`, `favicon`, `og_image` | none | A file in `theme_dir` (or `theme_dir/static`), or a URL. |
| `twitter` | none | The site’s X/Twitter handle. |
| `head_html` | none | Trusted HTML added to every page’s `<head>`. |
| `footer_html` | none | Trusted HTML added to every page’s footer. |
| `accent_color` | `#d4380d` | `#rgb` or `#rrggbb`. |
| `colors` | `{}` | A table of CSS variables without `--` (lowercase letters, digits, `-`); `dark-` names apply to the dark theme. |
| `items_per_page` | `48` | 1–200. |
| `max_page_depth` | `1000` | 1–10000. Deeper listing pages are 404. |
| `csp` (table `[site.csp]`) | `{}` | Directive name (lowercase letters, `-`) to a list of sources, merged into the Content-Security-Policy: sources are added to the directive of the same name, new directives are added. A source is one token (no spaces, `;`, `,`); `'none'` is refused. |
| `robots_extra` | `[]` | Lines appended to `robots.txt`. |

## `[proxy]` and `[[proxy.servers]]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `strategy` | `round_robin` | `round_robin`, `random`, `sticky` | How requests are spread. |
| `cooldown_secs` | `30` | 1–86400, at most `max_cooldown_secs` | First rest of a failing proxy. |
| `max_cooldown_secs` | `900` | ≤ 86400 | The rest doubles up to this. |
| `failure_threshold` | `3` | 1–100 | Consecutive failures before a proxy rests. |
| `fallback_direct` | `true` | | Connect directly when no healthy proxy is left. |
| `rotate_on_challenge` | `true` | | Move a search to another proxy on a CAPTCHA before pausing. |

Each `[[proxy.servers]]` table:

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `url` | required | `http`, `https`, `socks5`, `socks5h`; no path | The proxy, with optional `user:password@`. |
| `weight` | `1` | 1–1000 | Share of the traffic. |
| `scopes` | `["listing", "original"]` | `listing`, `original`, `llm` | What it may be used for. Not empty. |
| `max_concurrent` | `4` | 1–1000 | Requests in flight. |

## `[llm]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `base_url` | `OPENAI_BASE_URL`, then `https://api.openai.com/v1` | http(s) URL | Any OpenAI-compatible Chat Completions endpoint. |
| `api_key_env` | `OPENAI_API_KEY` | letters, digits, `_` | The environment variable holding the key. |
| `model` | `gpt-4.1-mini` | non-blank | The model identifier. |
| `timeout_secs` | `60` | 1–600 | Per-request timeout. |
| `max_concurrency` | `2` | 1–64 | Requests in flight, process-wide. |
| `requests_per_minute` | `60` | 1–100000 | Process-wide rate. |
| `use_proxy` | `false` | | Send model requests through proxies that have the `llm` scope. |

## `[enrich]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | `false` | | Turns AI text on. |
| `auto` | `false` | | Enrich pictures as they are collected. |
| `language` | `site.default_language` | one of the seven | Language of the generated text. |
| `max_tags` | `8` | 1–30 | Tags per picture. |
| `prompt` | built in | 1–8000 bytes | Replaces the instructions; `{language}`, `{max_tags}`, `{context}` are filled in. |
| `send` | `thumbnail` | `thumbnail`, `original` | What the model sees. |
| `image_max_px` | `1024` | 128–4096 | Longest side of the thumbnail. |

## `[evaluation]`

Absent by default (evaluation off). Present, it uses `[llm]`.

| Key | Meaning |
| --- | --- |
| `goal` | The goal text; the search text when absent. |
| `preset` | `goal_match` (default) or `no_watermark`. |
| `state` | A table of plain text context values. |
| `[evaluation.question]` | An explicit `binary`, `choice`, or `score` question replacing the preset. See [Model evaluation](../guide/evaluation). |

## `[views]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `flush_interval_secs` | `30` | 1–3600 | How often counters are written. |
| `retention_days` | `90` | 7–3650 | Daily counters are kept this long; trending uses seven days. |
| `dedupe_window_secs` | `1800` | 0–86400 | A visitor’s repeated views of a page inside this window count once (effectively one to two times as long). |

## `[collect]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `workers` | `1` | 1–32 | Jobs running at once. |
| `verify_timeout_secs` | `900` | 10–86400 | How long a job waits at a CAPTCHA for staff before it stops. |
