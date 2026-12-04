# Choose an input

The positional argument is a text query or a Yandex Images URL. The same input
works for `gallery "…"` (folder archive) and `gallery site collect "…"`
(gallery of the site).

## Text query

Pass it as one shell argument. Search filters are sent to Yandex as hints:

```sh
gallery "Macro photography nature" --orientation vertical --kind photo \
  --color orange --size large --format png --output nature-filtered --offline
```

Use `--domain` to search another supported site: `yandex.com` (default),
`yandex.ru`, `yandex.by`, `yandex.kz`, `yandex.com.tr`, or `yandex.co.il`.
The defaults can be set in the settings file as `archive.domain` and
`[archive.search]`; see [Configuration](./configuration).

## Results URL

Paste a results URL to keep the search and filters you used in the browser.
Quote it so the shell does not interpret `&` or `?`:

```sh
gallery 'https://yandex.com.tr/gorsel/search?from=tabbar&text=Macro+photography+nature' \
  --output nature --offline
```

Pasted URLs use their own host; `www.` variants are accepted. Explicit search
flags override matching parameters in text-search URLs.

## Single-image viewer or similar-results URL

Copy and quote the **whole URL**, including its query parameters (for example
`rpt=simage` for a viewer, or `cbir_page=similar` for dedicated similar
results). These inputs archive the related results, not the image itself.

To link the results to an image you already archived, use
[`--similar-to`](./similar-images#from-the-command-line) (folder archive) or
[`gallery site similar`](./similar-images#in-the-site) (site).

## What each result keeps

Besides the original file, every result keeps what the results page says about
it: the **page** that shows the picture (never the Yandex results URL, which is
kept separately), the page title and domain, a text snippet, and the alt text.
The site uses them for image titles, descriptions, and the “source” link.

## How discovery works

Discovery reads results embedded in the page and can follow a same-site
related-results feed advertised by a viewer page. These web formats are
undocumented and may change. The CLI does not run browser scripts or read
browser cookies. If a listing needs browser-only state or verification, use the
[saved-page workflow](./verification#import-a-browser-saved-results-page).
