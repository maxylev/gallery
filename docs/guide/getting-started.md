# Getting started

`gallery` is an independent Rust command-line tool, library, and web server. It
has two modes that share one collection engine:

- **Archive mode** (the default) saves original files and a JSON index into a
  folder and can build an offline gallery to browse them. A normal run needs no
  account, browser automation, server, or AI provider.
- **Site mode** (opt-in, `gallery --serve` or `gallery site …`) keeps the same
  collections in a database and publishes them as a public website. See
  [Site mode](./site).

::: warning Not affiliated with Yandex
This project is not affiliated with or endorsed by Yandex LLC. Content belongs
to its respective owners. Archive only material you are allowed to access, and
respect Yandex’s Terms of Use and rate limits.
:::

## Install

Install with Cargo, using Rust 1.89 or newer:

```sh
cargo install gallery
```

Or use the [Docker image](./docker), or download the source and run
`cargo build --release`.

## Save your first archive

```sh
gallery "Macro photography nature" --limit 25 --output nature --offline --progress
```

This creates the `nature` folder:

| Path | Contents |
| --- | --- |
| `index.json` | Every attempted original: URLs, page, size, format, and decision |
| `images/` | Originals that were kept |
| `review/` | Originals that need a look (see [Configuration](./configuration)) |
| `index.html` | The [offline gallery](./gallery), created by `--offline` |

Open `nature/index.html` in a browser. `--offline` creates the gallery; it does
**not** turn off the network while archiving.

Each entry also records the **web page** that showed the picture, the page’s
title and domain, the text around the picture, and its alt text, and the
gallery shows them in the image information panel. See
[Archive format](../reference/archive-format).

## Read the result

With `--progress`, a status line on stderr shows the current page, how many
originals were tried, and what happened to them. When the run ends, a terminal
gets a short summary:

```text
gallery: ✓ page 1: 30 results, 26 new
gallery: ✓ page 2: 30 results, 30 new
✓ Read 2 results pages — the --max-pages limit. Raise it to continue.

  Saved                  56
  In review               0
  Duplicates              4  already archived or identical
  Unavailable             0

Gallery  file:///Users/you/nature/index.html
```

When stdout is redirected, or with `--json`, the same report is printed as
JSON. See [Command line](../reference/cli#report) for its fields.

## Run it as a website

```sh
gallery --serve        # then open http://localhost:8787/
```

The site keeps its data in the `data` folder (`data_dir`). On your own machine,
with no staff accounts yet, you are the admin automatically: use **New
gallery** to collect images from a search. Publishing it on the internet is a
few more steps; see [Site mode](./site) and [Deploy on a server](./deploy).

You can also run the same server with [Docker](./docker), without installing
Rust.

## Optional: AI titles, descriptions, and tags

With an OpenAI-compatible key, `--enrich` writes a title, alt text,
description, and tags for each new picture, in the folder gallery and on the
site. See [AI text](./ai).

## Next steps

- Archive a URL instead of a query: [Choose an input](./inputs).
- Raise the limits, resume, or stop early: [Runs, limits, and resuming](./runs).
- Explore results visually: [Offline gallery](./gallery) and
  [Similar images](./similar-images).
- Put a site online: [Deploy on a server](./deploy).
