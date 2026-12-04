# Rust library

The crate is also a library. Add it with `cargo add gallery`. The `gallery`
binary is a thin layer over it.

```rust
use gallery::{Config, archive};

fn main() -> anyhow::Result<()> {
    let config = Config::from_toml("[archive]\nlimit = 25\noffline = true")?;
    let report = archive("Macro photography nature", &config)?;
    println!("Saved {} originals", report.saved);
    Ok(())
}
```

The same collection can fill a gallery of the site, which keeps its data in
SQLite and content-addressed media files:

```rust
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

All collection functions are blocking; run them off async executor threads.
Files and index checkpoints stay on disk if a run stops.

## Folder archive functions

| Function | Purpose |
| --- | --- |
| `archive(input, &config)` | Archive a query or URL into `config.archive.output`. |
| `archive_with_progress(input, &config, progress)` | Same, with synchronous `Progress` callbacks. |
| `archive_with_challenge_retry(input, &config, progress, retry)` | Same, with a callback that decides whether to retry a verification challenge. |
| `archive_similar(image_id, url, &config, progress, retry)` | Archive images similar to an archived image (`url` is an optional Yandex viewer or similar-results URL): the viewer’s related images first, then reverse image search. |
| `archive_similar_to_file(path, &config, progress, retry)` | Add a local picture to the archive and archive images similar to it; returns its image ID with the report. |
| `import_picture(path, &config)` | Add a local picture to the archive without searching; returns its image ID. |
| `archive_saved_page(url, html, &config, progress)` | Import a browser-saved results page. |
| `archive_saved_similar_page(image_id, url, html, &config, progress)` | Import saved similar results for an archived image. |
| `generate_offline(dir)` | Rebuild `index.html` from `index.json`. |

## Sink-based functions

The pipeline writes through the `Sink` trait. `FolderSink` (a folder archive)
and `SiteSink` (a database and media files) implement it; `collect`,
`collect_with_progress`, `collect_with_challenge_retry`, `collect_saved_page`,
`collect_saved_similar_page`, `collect_similar`, `collect_similar_to_file`, and
`collect_picture` take `&mut impl Sink`. `gallery_for_input(&db, &config, input,
slug, owner_id)` finds or creates the gallery for an input. `import_folder` and
`export_gallery` convert between folders and galleries.

## Run the website

`gallery::web::run(config)` opens `config.data_dir` and serves until Ctrl+C or
SIGTERM, as `gallery site serve` does. For embedding, build an `AppState` with
`web::AppState::new(config, db)` and use `web::app(state)` (an axum `Router`) or
`web::serve(state, listener, shutdown)`.

## Configuration

`Config::from_toml(text)` parses and validates a settings file (with no
environment overrides), `Config::from_toml_with_env(text, vars)` applies
`YANDEX_*` variables from `vars`, and `Config::load(path)` reads the optional
file and the process environment, as the CLI does. See
[Configuration keys](./configuration).

## Stop a run

An `Interrupt` is a cloneable flag. Give one to a sink with `with_interrupt`
(`FolderSink` and `SiteSink` both have it), then call `trigger()` from another
thread or a signal handler. The run stops after the current request, keeps
everything saved, and returns a `Report` with `Stop::Interrupted`.

```rust
use gallery::{Config, FolderSink, Interrupt, collect};

let config = Config::default();
let stop = Interrupt::new();
let mut sink = FolderSink::for_input(&config, "Macro photography nature")?
    .with_interrupt(stop.clone());
ctrlc::set_handler(move || stop.trigger())?;
let report = collect("Macro photography nature", &mut sink)?;
```

## Types

| Type | Purpose |
| --- | --- |
| `Config` | All settings; `Config::from_toml` parses a settings file. |
| `Db` | The site database (`Db::open(data_dir)`). |
| `Sink`, `FolderSink`, `SiteSink` | Where collected pictures go. |
| `Report`, `Stop` | The result of a run and why it ended. |
| `Progress`, `Outcome` | Progress events and the outcome of each original. |
| `Candidate`, `ResultMeta` | A result: the original URL and the page information. |
| `Challenge` | The error for a verification challenge; downcast to read its URL. |
| `Interrupt` | A shared flag that stops a run at the next safe point. |
| `FileRules`, `SearchFilters`, `Rejection` | Parts of `Config`. |
| `SUPPORTED_DOMAINS` | The sites `--domain` accepts. |

Modules `config`, `db`, `enrich`, `evaluation`, `llm`, `media`, `net`, `slug`,
`util`, and `web` are public. See [docs.rs/gallery](https://docs.rs/gallery) for
the full API.
