# Runs, limits, and resuming

## Watch a run

`--progress` shows a live status line on stderr: the page, a progress bar
toward `--limit`, and counts of saved, reviewed, duplicate, and unavailable
originals. When stderr is not a terminal, each event is printed on its own
line instead.

With `--offline`, the gallery is rewritten after every saved image. Open
`index.html` while the run is going and refresh it to see new images; a small
**Archiving** indicator shows when the page was last updated.

## Stop early

Press **Ctrl+C**. The CLI finishes the current download, saves the index and
gallery, prints the summary with `stop: "interrupted"`, and exits with
status 130.

Press Ctrl+C again to quit immediately. Completed images and the last
checkpointed gallery are already on disk. Rerun the same command to continue.

## Limits

| Setting | Default | Allowed | What it counts |
| --- | ---: | ---: | --- |
| `archive.limit` / `--limit` | 100 | 1–100,000 | New distinct original URLs attempted per run, including failed downloads, reviewed or discarded files, and content duplicates. Already indexed URLs and URLs already tried in the run do not count. |
| `archive.max_pages` / `--max-pages` | 2 | 1–1,000 | Result-page loads per online run, not image downloads. |
| `archive.max_image_mib` | 64 | 1–128 | Maximum bytes per original, in MiB. |
| `archive.timeout_secs` | 30 | 1–300 | Timeout for a listing or original download, in seconds. |
| `archive.request_delay_ms` | 500 | 0–60,000 | Minimum interval between HTTP request starts, in milliseconds. |

Downloads are sequential. Listing bodies and saved HTML files are capped at
16 MiB. Decoding has bounds: 32,768 pixels per side, `archive.max_pixels`
decoded pixels per image (default 100 million), and at most 256 frames and 64 Mi
cumulative canvas pixels for animations. Raising `max_image_mib` does not raise
the other bounds.

Supported formats are JPEG, PNG/APNG, GIF, WebP, and BMP (a BMP is converted to
PNG). Originals are not resized. They are stored as downloaded unless you set
`archive.reencode = true`, which re-encodes still JPEG and PNG files to drop
metadata and trailing data (lossy for JPEG, and it drops color profiles).
Unavailable, invalid, unsupported, or oversized originals are counted and
skipped; a preview is **never** substituted.

Originals on loopback, private, link-local, and other non-public network
addresses are refused (also after redirects and DNS answers), so a collected
URL cannot reach your local network. Set `archive.allow_private_networks =
true` only to collect from servers you run yourself.

## Pagination

Online runs follow recognized next links. For text and dedicated similar
searches without a next-link chain, the CLI can advance the URL’s page
parameter. Pagination stops at an ended chain, at an empty page or one that
only repeats earlier URLs (when there is no next link), or at a repeated page
URL.

Ordinary redirects are followed within the allowed sites for listings and over
HTTP(S) for originals. HTTP 429 from a listing or original stops the run; wait
for any `Retry-After` before running again.

## Resume and deduplicate

The index is checkpointed as the run proceeds. Rerun with the same `--output`
to keep completed entries and skip known URLs. SHA-256 also detects identical
bytes from different URLs; different encodings of the same image are not
deduplicated. Unavailable originals are retried on a later run.

Use a new output folder to apply changed file or evaluation rules to content
that is already indexed. Use one writer per archive folder, on a local
filesystem that supports hard links and advisory locks.

## Runs of the site

`gallery site collect`, `similar`, and `upload` run in the foreground with the
same limits, progress, and Ctrl+C behavior, and write into a gallery of the
site. Searches started from the website or the API are **jobs**: they are
queued in the database, run by `collect.workers` background threads, survive a
restart (a stopped job is queued again and continues, because saved items are
remembered), and pause at a CAPTCHA. See [Staff and moderation](./staff#jobs).
