# Search engines

Site mode is built to be crawled. Every public page is rendered on the server
with its own metadata; JavaScript is only an enhancement. This page lists what
the site emits and how to get it indexed.

## `site.base_url`

`site.base_url` is the public origin (`https://images.example.com`, no path,
query, or credentials). Canonical links, hreflang alternates, Open Graph URLs,
JSON-LD, and every sitemap entry are built from it.

- With a public `base_url`, requests whose `Host` is neither that host nor a
  loopback name are redirected (`301`, `GET` and `HEAD`) to the canonical origin or
  answered `421`. `/healthz` is exempt. When it is `https`, responses carry
  `Strict-Transport-Security`.
- When the host is `localhost`, `*.localhost`, or a loopback address (the
  default `http://localhost:8787`), the site is in **development mode**: all
  pages are `noindex, nofollow`, `robots.txt` says `Disallow: /`, the sitemaps
  carry an explanatory comment, the Host is not checked, and a warning is
  logged. Change `base_url` before you expect to be indexed.

## URLs

The default language has no prefix; other languages are prefixed
(`/es/…`). See [Languages](./i18n).

| URL | Page | Indexed |
| --- | --- | --- |
| `/` | Home with one search box and ranking hubs | yes |
| `/galleries?sort=new\|popular\|trending\|updated\|largest&page=` | Gallery rankings | yes (page 1 is canonical per sort) |
| `/images?sort=popular\|new&page=` | Image rankings | yes |
| `/tags`, `/tags/{tag}` | Tag index and galleries with a tag | yes |
| `/g/{slug}?page=N` | A gallery grid, paginated | yes |
| `/g/{slug}/{key}` and `/g/{slug}/{key}-{title-slug}` | An image page; the canonical form includes the title slug, other forms answer `301` | yes |
| `/search?q=…` | Search results | `noindex, follow` |
| `/media/…`, `/thumbs/…` | Originals and thumbnails (immutable) | images only |
| `/robots.txt`, `/sitemap.xml`, `/sitemaps/{name}.xml` | Crawling | |
| `/api/…`, `/v`, `/lang/…` | API, view beacon, language switch | disallowed |
| the admin path | Staff | `noindex, nofollow` (header and meta tag); not listed in `robots.txt` |

Gallery slugs are Unicode-aware (letters and digits of any script, lowercased,
joined by `-`, at most 80 bytes, unique with `-2`, `-3`…). An image key is the
first 12 hex digits of its SHA-256. A renamed gallery’s old address answers
`301` to the new one. Hidden galleries and images in review are not public,
and neither are their files: `/media` and `/thumbs` answer `404` for a picture
that is not a kept item of a public gallery, unless the request comes from signed-in
staff.
Pagination is bounded by `site.max_page_depth` (deeper is `404`).

## Metadata on every page

- `<title>` and meta description (from the staff or AI text, falling back to
  the page title and a language-specific sentence).
- `rel="canonical"` (with the unprefixed default-language or the current
  language’s URL), and for indexable pages in a multilingual site, `hreflang`
  alternates for every enabled language plus `x-default`.
- `robots` meta: indexable pages are default; search and staff pages are
  `noindex`.
- Open Graph (`og:title`, `og:description`, `og:type`, `og:image` with size and
  alt, `og:locale` and alternates) and Twitter card tags (`site.twitter` adds
  the handle).
- `rel="prev"`/`rel="next"` on paginated listings.
- JSON-LD: `WebSite` with a search action, `CollectionPage`/`ImageGallery` for a
  gallery with an `ItemList`, `ImageObject` for an image, and `BreadcrumbList`.
  JSON-LD is escaped so it cannot close its script tag.

Set `site.name`, `title`, `tagline`, `description`, `twitter`, and `og_image`
(a picture for shared links) to brand it. Images get thumbnails with `srcset`;
originals and thumbnails are served with immutable cache headers, `ETag`, and
`Range` support.

## Sitemaps

`/robots.txt` lists `Sitemap: https://…/sitemap.xml` (and any extra index
files). `/sitemap.xml` is a **sitemap index**; its shards are:

| Shard | Content |
| --- | --- |
| `pages.xml` | `/`, `/galleries`, `/images`, `/tags` |
| `galleries-{n}.xml` | Public galleries with ids in `[n × 50000, (n+1) × 50000)`, with `lastmod` |
| `images-{n}.xml` | The images of public galleries in the same fixed id range, with `lastmod` and the `image:` extension (`image:loc`, `image:title`) |
| `tags-{n}.xml` | Tags that have galleries |

Shards cover a **fixed id range of 50 000 rows**, so a shard never changes
membership, is cheap to compute with an indexed range scan, and can be cached
hard. Empty shards are omitted. One index file lists at most 50 000 shards (the
protocol’s limit); beyond that, `/sitemaps/index-{k}.xml` indexes hold the rest and
`robots.txt` lists each. That reaches billions of URLs. Responses go through the
page cache and carry `ETag`. hreflang is in the page `<head>`, not in the
sitemaps; sitemaps list the default-language URLs.

## robots.txt

For a public site:

```text
User-agent: *
Allow: /
Disallow: /api/
Disallow: /v
Disallow: /lang/
Disallow: /search
Disallow: /es/search        (one line per enabled language prefix)
```

followed by your `site.robots_extra` lines (appended to this group, so a
`Crawl-delay: 2` or an extra `User-agent:` block works) and the `Sitemap:`
lines. The staff address is deliberately **not** listed: a `Disallow` line would
tell everyone who reads the file where the login is. Instead every response
under `admin.path` sends `X-Robots-Tag: noindex, nofollow` and its pages carry
`<meta name="robots" content="noindex, nofollow">`. Nothing links to the
address, so crawlers do not find it, and if one did it would not index it.

## Submit the site

1. **Google Search Console**: add a *domain* or *URL-prefix* property for
   `https://images.example.com`, verify ownership (DNS record, or an HTML tag in
   `site.head_html`), then submit `https://images.example.com/sitemap.xml`.
2. **Bing Webmaster Tools**: add the site (it can import from Search Console)
   and submit the same sitemap. Bing’s results also feed other engines.
3. **Yandex Webmaster** (it is a Yandex site, after all): add the site and the
   sitemap. Verification by meta tag works through `head_html`.
4. Check that `/robots.txt` allows crawling and that a gallery page and an image
   page open in a private window with the staff bar absent.

`head_html` is trusted HTML added to every `<head>`, so a verification tag is
a one-liner:

```toml
[site]
head_html = '<meta name="google-site-verification" content="…">'
```

Do not put scripts there without reading [Theming](./theming#head-and-footer-html):
the strict Content-Security-Policy blocks inline and remote scripts.

### Faster discovery (IndexNow)

IndexNow lets a site ping participating engines when URLs change. The server
does **not** send IndexNow pings itself. It is compatible with the
protocol’s key file: add a static file named `<key>.txt` containing the key to
your `theme_dir/static/`, which is served under `/static/<fingerprint>/…`
(not at the root), so for a key file at the site root, serve it from Caddy
instead:

```text
images.example.com {
	respond /<key>.txt "<key>" 200
	# … the rest of the site …
}
```

then submit changed URLs from a script, using the sitemap shards as the source.

## AI crawlers

`robots.txt` treats every crawler alike. To allow or refuse specific AI
crawlers, add their groups with `site.robots_extra`:

```toml
[site]
robots_extra = [
  "",
  "User-agent: GPTBot",
  "Disallow: /",
  "",
  "User-agent: CCBot",
  "Disallow: /",
]
```

The pictures are collected from other sites and belong to their owners; decide
deliberately whether you want AI trainers to copy them. `robots.txt` is a request,
not enforcement: the per-address rate limits (`server.rate_limit`) are what
protects the server. Known bots are also ignored by the view counter.

## Performance

Search engines judge speed. Public pages are cached in memory (invalidated by
content changes), compressed (gzip or Brotli, plus Caddy’s zstd), and served
with `ETag` so conditional requests get `304`. Static files and media are
`immutable`. Give crawlers room: the default `pages_per_minute = 240` per
address is generous for one crawler; raise it if your logs show `429`s to a
major bot, or set a `Crawl-delay`.
