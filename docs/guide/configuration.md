# Configuration

Settings come from these places, in this order of precedence:

**command-line flags > environment variables `YANDEX_*` > the `--config` file > built-in defaults**

No TOML or `.env` file is loaded automatically: pass the file with `--config`.
The same file configures both modes.

## Use a settings file

Copy the [example configuration](https://github.com/maxylev/gallery/blob/main/config.example.toml)
and edit it. It starts with the built-in defaults, with AI text and remote
evaluation off.

```sh
cp config.example.toml settings.toml
gallery "Macro photography nature" --config settings.toml --output nature --offline
gallery site serve --config settings.toml
```

For a production file, see
[`deploy/config.example.toml`](https://github.com/maxylev/gallery/blob/main/deploy/config.example.toml).
Unknown keys are errors, so a typo is reported at startup instead of ignored.

## Sections

| Section | What it controls |
| --- | --- |
| `data_dir` | Where the site keeps its database, media, and thumbnails (default `data`). |
| `[archive]` | Collection from Yandex, shared by both modes: limits, timeouts, file rules, the folder archive's `output` and `offline`. |
| `[archive.search]`, `[archive.files]` | Search hints sent to Yandex, and rules checked against each decoded picture. |
| `[server]` | The web server: address, port, trusted proxies, the staff `admin_path`, rate limits, cache. |
| `[site]` | The public site: name, texts, `base_url`, languages, theme, colors, CSP and robots extras. |
| `[proxy]`, `[[proxy.servers]]` | The outbound [proxy pool](./proxies). |
| `[llm]`, `[enrich]`, `[evaluation]` | The OpenAI-compatible model, [AI text](./ai), and [evaluation](./evaluation). |
| `[views]` | View counting. |
| `[collect]` | Background collection jobs. |

Every key, with its default and range, is listed in the
[configuration reference](../reference/configuration).

## Environment variables

Any key can be set by `YANDEX_<SECTION>__<KEY>`, with two underscores between
the parts, for example:

```sh
YANDEX_DATA_DIR=/var/lib/gallery
YANDEX_SITE__BASE_URL=https://images.example.com
YANDEX_SERVER__TRUSTED_PROXIES='["127.0.0.1/32"]'
YANDEX_ARCHIVE__SEARCH__COLOR=color
```

Values are read as TOML (numbers, `true`/`false`, `["lists"]`); anything else is
text. Lists of tables, such as `[[proxy.servers]]`, can only be written in the
file. Other `YANDEX_*` variables (such as `YANDEX_CONFIG`) are ignored, while an
unknown key in a known section is an error. `YANDEX_LOG` (`error`, `warn`,
`info`, `debug`, `trace`) sets the server’s log level; it is not a
configuration key.

Secrets are never stored in the file: the model’s API key is read from the
environment variable named by `llm.api_key_env` (default `OPENAI_API_KEY`).

## What you can set for the folder archive

| Setting | What it controls |
| --- | --- |
| `archive.output` / `--output` | The archive folder (default `yandex-archive`). |
| `archive.domain` / `--domain` | The site for a text query or generated similar search. Pasted URLs use their own host. |
| `[archive.search]` / search flags | Hints sent to Yandex: `orientation`, `kind`, `color`, `size`, `format`. Explicit hints override matching parameters in text-search URLs; viewer and similar-results links are not rewritten. |
| `[archive.files]` | Local rules checked against the decoded original: inclusive width and height bounds, allowed formats, and `still` or `animated` type. Empty lists impose no restriction. |
| `archive.nonconforming` / `--nonconforming` | What happens to a valid image that fails `[archive.files]`: keep it for review (default) or record `"discard"` without the file. |
| `archive.offline` / `--offline` | Build the offline gallery. |
| `[evaluation]` | Optional [model evaluation](./evaluation). |
| Limits | See [Runs, limits, and resuming](./runs#limits). |

Use `--no-offline`, `--no-evaluation`, or `--no-enrich` to override those
settings from TOML for one run.

Search filters are hints, not guarantees about the files you get. Local file
types are `still` and `animated`, not content categories like `photo`.

::: tip Settings moved
Collection settings now live in `[archive]`; in 0.1 they were at the top level
of the file. `--output` still names the archive folder.
:::
