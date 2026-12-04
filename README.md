<p align="center"><img src="docs/public/logo.svg" width="96" height="96" alt="gallery logo"></p>

<h1 align="center">gallery</h1>

<p align="center">
  Archive Yandex Images results on your own disk, or run them as a fast, search-engine-indexable image website.<br>
  <a href="https://maxylev.github.io/gallery/"><strong>Documentation</strong></a> ·
  <a href="https://maxylev.github.io/gallery/guide/getting-started">Getting started</a> ·
  <a href="https://maxylev.github.io/gallery/guide/deploy">Deploy</a> ·
  <a href="https://maxylev.github.io/gallery/reference/cli">CLI reference</a> ·
  <a href="https://docs.rs/gallery">API docs</a>
</p>

![The offline gallery: a justified grid of archived images with filters, search, and sorting](docs/public/gallery.png)

`gallery` is an independent Rust command-line tool, library, and web server. It
has two modes that share one collection engine:

- **Archive mode (the default).** Save the original files of Yandex Images
  results into a folder with a JSON index, and build a self-contained gallery
  (`index.html`) you can open from disk. A normal run needs no account,
  browser automation, server, or AI provider.
- **Site mode (opt-in).** Run `gallery --serve` or `gallery site serve` to publish
  the same collections as a public website: SQLite and content-addressed
  media, server-rendered pages for every gallery and image, sitemaps, seven
  languages, rankings, view statistics, a hidden staff login, an API for
  agents, and optional AI titles, descriptions, and tags.

> [!NOTE]
> This project is not affiliated with or endorsed by Yandex LLC. Content
> belongs to its respective owners. Archive only material you are allowed to
> access, and respect Yandex’s Terms of Use and rate limits.

## Quick start: archive to a folder

Install with Rust 1.89 or newer, archive a search, and open the gallery:

```sh
cargo install gallery
gallery "Macro photography nature" --output nature --offline --progress
open nature/index.html          # or double-click it
```

Start from a picture on your computer instead:

```sh
gallery --similar-to-file fox.jpg --output foxes --offline --progress
```

## Quick start: run it as a website

```sh
gallery --serve                   # http://localhost:8787/
```

On your own machine (a loopback address) with no staff accounts yet, you are
treated as the admin, so you can open the site and create galleries from the
search box without logging in. Or fill a gallery from the command line:

```sh
gallery site collect "Macro photography nature" --limit 50 --progress
gallery site gallery list
```

To publish on the internet, set `site.base_url` to your public address, create
an admin account, and put Caddy in front. The
[deployment guide](https://maxylev.github.io/gallery/guide/deploy) walks
through a VPS from an empty server to HTTPS, with a systemd unit, backups, and
updates. In short:

```sh
export YANDEX_SITE__BASE_URL=https://images.example.com
printf '%s\n' 'a long password' | gallery site user add admin --role admin --password-stdin
gallery site serve --bind 127.0.0.1 --port 8787
```

### Docker

A small Alpine image (static binary, non-root user, data in `/data`) runs site
mode for `linux/amd64` and `linux/arm64`:

```sh
docker run --rm -p 127.0.0.1:8787:8787 -v "$PWD/data:/data" ghcr.io/maxylev/gallery
```

`deploy/docker-compose.yml` runs the app behind Caddy with automatic HTTPS.

## Highlights

- **Originals, not previews.** Full-size files are downloaded and verified
  against a decoder; a thumbnail is never saved in their place.
- **Richer results.** Every picture keeps the page it came from, that page’s
  title and domain, the surrounding text, and its alt text.
- **Offline gallery.** Justified grid, filters, tags, sorting, a full-screen
  viewer, similar-image browsing, and light, dark, and system themes.
- **Similar images.** Find similar images for any archived image, or search by
  a picture of your own, then explore them level by level.
- **Safe to stop.** Every image is checkpointed. Press Ctrl+C and the index and
  gallery are saved; rerun to continue.
- **Built to be indexed.** Canonical URLs, hreflang, Open Graph, JSON-LD,
  sharded sitemaps for billions of URLs, and a fast cached server-rendered HTML.
- **Seven languages.** English (default), Spanish, Hindi, Arabic (right to
  left), Japanese, Korean, and Russian, with language-prefixed URLs.
- **Staff and agents.** A hidden admin login, admins and scoped moderators,
  and bearer API tokens for scripts and AI agents.
- **Background jobs.** A persistent queue, a proxy pool with health tracking,
  and a CAPTCHA pause that staff can resolve from the page.
- **Optional AI text.** Any OpenAI-compatible endpoint (OpenAI, OpenRouter, or
  a local server) can write titles, alt text, descriptions, and tags.
- **Your design.** Colors, logo, texts, templates, static files, and
  translations are all configurable from `[site]` and a theme folder.
- **Private and bounded.** Reads no browser cookies, blocks private network
  addresses by default, and limits request sizes, concurrency, and rates.

![The viewer with similar images](docs/public/similar.png)

## Documentation

| Topic | Read |
| --- | --- |
| Install, first archive, first site | [Getting started](https://maxylev.github.io/gallery/guide/getting-started) |
| Queries, results URLs, viewer and similar-results URLs | [Choose an input](https://maxylev.github.io/gallery/guide/inputs) |
| Progress, Ctrl+C, limits, pagination, resuming | [Runs, limits, and resuming](https://maxylev.github.io/gallery/guide/runs) |
| The settings file and environment overrides | [Configuration](https://maxylev.github.io/gallery/guide/configuration) |
| Grid, viewer, keyboard, themes of the folder gallery | [Offline gallery](https://maxylev.github.io/gallery/guide/gallery) |
| Similar images and search by image | [Similar images](https://maxylev.github.io/gallery/guide/similar-images) |
| The website: first run, loopback admin, data directory | [Site mode](https://maxylev.github.io/gallery/guide/site) |
| A VPS from scratch: systemd, Caddy, backups, updates | [Deploy](https://maxylev.github.io/gallery/guide/deploy) |
| Login, roles, moderator policies, jobs, the dashboard | [Staff](https://maxylev.github.io/gallery/guide/staff) |
| URLs, canonical, hreflang, sitemaps, robots | [Search engines](https://maxylev.github.io/gallery/guide/seo) |
| Proxy pool and rotation | [Proxies](https://maxylev.github.io/gallery/guide/proxies) |
| LLM endpoints, AI text, evaluation | [AI text](https://maxylev.github.io/gallery/guide/ai) |
| Colors, logo, templates, translations | [Theming](https://maxylev.github.io/gallery/guide/theming) |
| Languages and URL scheme | [Languages](https://maxylev.github.io/gallery/guide/i18n) |
| Automating galleries with tokens, curl, and timers | [Agents](https://maxylev.github.io/gallery/guide/agents) |
| The container image | [Docker](https://maxylev.github.io/gallery/guide/docker) |
| CAPTCHAs and importing saved pages | [Verification challenges](https://maxylev.github.io/gallery/guide/verification) |
| Every flag, the report, exit codes | [Command line](https://maxylev.github.io/gallery/reference/cli) |
| Every configuration key | [Configuration reference](https://maxylev.github.io/gallery/reference/configuration) |
| The JSON API | [API](https://maxylev.github.io/gallery/reference/api) |
| `index.json` and the data directory | [Archive format](https://maxylev.github.io/gallery/reference/archive-format) |
| Using the crate from Rust | [Rust library](https://maxylev.github.io/gallery/reference/library) |

The design contract between modules is in [`ARCHITECTURE.md`](ARCHITECTURE.md).
The documentation source is in [`docs/`](docs). To preview it locally:

```sh
cd docs && npm install && npm run dev
```

## Library

```rust,no_run
use gallery::{Config, archive};

fn main() -> anyhow::Result<()> {
    let config = Config::from_toml("[archive]\nlimit = 25\noffline = true")?;
    let report = archive("Macro photography nature", &config)?;
    println!("Saved {} originals", report.saved);
    Ok(())
}
```

The same collection can fill a gallery of the site:

```rust,no_run
use gallery::{Config, Db, SiteSink, collect, gallery_for_input};

fn main() -> anyhow::Result<()> {
    let config = Config::default();
    let db = Db::open(&config.data_dir)?;
    let gallery = gallery_for_input(&db, &config, "Macro photography nature", None, None)?;
    let mut sink = SiteSink::new(&db, &config, &gallery);
    let report = collect("Macro photography nature", &mut sink)?;
    println!("Saved {} images", report.saved);
    Ok(())
}
```

## License

[MIT](LICENSE)
