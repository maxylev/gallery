# Verification challenges

Yandex sometimes asks for a CAPTCHA. The CLI prints the exact URL to open in
your browser (the results URL for an inline challenge). It may contain
temporary verification state; do not share it.

Complete verification yourself in the browser. The CLI does not automate
verification, use browser cookies, or accept a verification code. In
the site, a search job first tries another proxy (when you have a
[proxy pool](./proxies)); if none is left it pauses and the staff bar offers
**Open the check** and **Continue** instead; see
[Staff and moderation](./staff#captcha).

## Choices at the prompt

`--on-challenge auto` (default) prompts only when stdin and stderr are
terminals. Use `--on-challenge prompt` to require a terminal, or
`--on-challenge stop` to never prompt. Stopping exits with an error and keeps
completed entries.

- **Open** — press <kbd>o</kbd> to open the CAPTCHA in your default browser.
- **Continue** — press <kbd>Enter</kbd> or <kbd>r</kbd> after solving the CAPTCHA.
  The CLI retries the blocked request in its own HTTP session. Browser
  verification may belong to a separate session, so the retry can still be
  blocked. At most three manual retries are allowed per request.
- **Import now** — if offered, press <kbd>i</kbd> and give the results URL and
  saved HTML described below. The run continues from that page.
- **Stop** — press <kbd>q</kbd> to keep completed work and import later.

## Import a browser-saved results page

1. After verification, wait for the browser to show the results. Copy the
   **results URL** from the address bar, not the `showcaptcha` URL.
2. On that page, use **Save Page As → HTML only**, for example `results.html`.
   Use a text-search or dedicated similar-results page, not a screenshot,
   CAPTCHA, single-image viewer, or the archive’s own `index.html`.
3. Import into the same folder, with the same `--config` and `--similar-to` as
   before. After `--similar-to-file`, use `--similar-to` with the image ID that
   the CLI printed when it added your picture:

   ```sh
   gallery '<results URL copied from the browser>' --from-html results.html \
     --output nature --offline --progress
   ```

The CLI reads one saved listing and still downloads new originals from their
hosts; it cannot fetch originals that need separate authentication. Search
filters are already in the page; local file and evaluation settings still
apply. If the attempt limit leaves items unprocessed, rerun with the same file
or raise the limit. If the page has a next link, the CLI prints it for you to
open and save. Saved HTML can contain private browsing state; keep it local.

For the site, `gallery site collect URL --from-html FILE` imports the saved page
of a text search, and `gallery site similar` and `gallery site upload` take
`--results-url URL --from-html FILE`. Staff can also hand the saved page of a
waiting job to the server (`POST /api/v1/jobs/{id}/import`, up to 16 MiB).
