# Command line

```text
gallery [OPTIONS] [INPUT]            archive mode (the default)
gallery --serve [OPTIONS]            run the website
gallery site [OPTIONS] <COMMAND>     site mode
```

`INPUT` is a text query or a Yandex Images search, viewer, or similar-results
URL. It is optional with `--similar-to` and `--render-existing`, and not used
with `--similar-to-file` or `--serve`. Run `gallery --help` and
`gallery site <command> --help` for the full text.

`site` is a subcommand, so archive options cannot be mixed with it, and a query
that is literally the one word `site` needs another spelling (add a word to it).

## Archive options

| Option | Description |
| --- | --- |
| `-o, --output <DIR>` | Archive folder (default `archive.output`, or `yandex-archive`). |
| `-l, --limit <N>` | Maximum new distinct original URLs attempted (default 100). |
| `--max-pages <N>` | Maximum result pages loaded (default 2). |
| `--domain <DOMAIN>` | Site for text queries and generated similar searches: `yandex.ru`, `yandex.com`, `yandex.by`, `yandex.kz`, `yandex.com.tr`, `yandex.co.il`. |
| `--offline` / `--no-offline` | Build the offline gallery, or override `archive.offline = true` from TOML. |
| `--config <FILE>` | Read a TOML configuration file. |
| `--similar-to <IMAGE_ID>` | Archive images similar to an archived image; `INPUT` may be Yandex’s similar-results URL. |
| `--similar-to-file <FILE>` | Add a picture from your computer and archive images similar to it. |
| `--from-html <FILE>` | Import one browser-saved results page; `INPUT` is its URL. |
| `--on-challenge <auto\|prompt\|stop>` | How to handle verification (default `auto`). |
| `--orientation`, `--kind`, `--color`, `--size`, `--format` | Search hints sent to Yandex. |
| `--nonconforming <review\|discard>` | Where images that fail file rules go. |
| `--no-evaluation` | Disable remote evaluation enabled in TOML. |
| `--enrich` / `--no-enrich` | Write [AI text](../guide/ai) for new images, or turn it off when `enrich.auto` is on. Needs the `[llm]` key. |

## Output options

| Option | Description |
| --- | --- |
| `--progress` | Show progress on stderr. |
| `--json` | Print the final report as JSON, even in a terminal. |

## Gallery and server options

| Option | Description |
| --- | --- |
| `--render-existing` | Rebuild `index.html` from `index.json`, without network access. |
| `--serve` | Run the website. Shorthand for `gallery site serve`; `--output` names its data directory. |
| `--bind <IP>` | Address for `--serve` to listen on (default `server.bind`, `127.0.0.1`; use `0.0.0.0` in a container). |
| `--port <N>` | Port for `--serve` (default `server.port`, 8787; 0 picks a free port). |

`--bind` and `--port` require `--serve`.

## `gallery site`

Options accepted by every site command, before or after the command name:

| Option | Description |
| --- | --- |
| `--config <FILE>` | Read this TOML configuration file. |
| `--data-dir <DIR>` | The data directory (default `data_dir`, or `data`). |
| `--json` | Print results as JSON, even in a terminal (the default when stdout is redirected). |
| `--progress` | Show page and download progress on stderr. |

| Command | What it does |
| --- | --- |
| `site serve [--bind IP] [--port N]` | Run the web server until Ctrl+C or SIGTERM. Prints `Serving on http://…`. |
| `site collect INPUT [--gallery SLUG] [OPTIONS]` | Collect images for a text query or Yandex URL into a gallery (created if missing; a new one by default). |
| `site similar --gallery SLUG --image KEY [--results-url URL [--from-html FILE]] [OPTIONS]` | Collect images similar to a picture of a gallery. |
| `site upload FILE [--gallery SLUG] [--results-url URL [--from-html FILE]] [OPTIONS]` | Add a picture to a gallery and collect similar images. |
| `site import DIR [--gallery SLUG]` | Publish a folder archive as a gallery (reads `index.json` versions 1 and 2). |
| `site export SLUG DIR` | Write a gallery as a folder archive with an offline gallery page; `DIR` must not hold an archive yet. |
| `site enrich (--gallery SLUG \| --all) [-l N] [--retry-failed]` | Write AI text for images that have none; completes queued `enrich` jobs. |
| `site gallery list [--sort S] [--tag T] [--page N] [--per-page N]` | List galleries (`new`, `popular`, `trending`, `updated`, `largest`; 50 per page). Includes hidden ones. |
| `site gallery show SLUG` | Show a gallery’s details. |
| `site gallery edit SLUG [--title T] [--description D] [--status public\|hidden] [--tags a,b] [--cover KEY]` | Change a gallery. `--tags` with no value removes all tags. |
| `site gallery delete SLUG --yes` | Delete a gallery with its images. |
| `site user add NAME [--role admin\|moderator] [--password-stdin] [POLICY]` | Add a staff account (role defaults to `moderator`; the password is read from one line of stdin). |
| `site user list` | List accounts. |
| `site user edit NAME [--role R] [--password-stdin] [POLICY] [--disable \| --enable]` | Change an account. |
| `site user remove NAME --yes` | Delete an account with its sessions and tokens. |
| `site token create USER --name LABEL [--expires-in-days N]` | Create an API token; shown once. |
| `site token list [--user NAME]` | List tokens (never their secrets). |
| `site token revoke ID` | Revoke a token. |

`OPTIONS` of the collecting commands (`collect`, `similar`, `upload`):

| Option | Description |
| --- | --- |
| `-l, --limit <N>` | Maximum new distinct original URLs attempted (default `archive.limit`). |
| `--max-pages <N>` | Maximum result pages loaded (default `archive.max_pages`). |
| `--on-challenge <auto\|prompt\|stop>` | How to handle verification. |
| `--nonconforming <review\|discard>` | Where images that fail file rules go. |
| `--no-evaluation` | Disable the `[evaluation]` check. |
| `--enrich` / `--no-enrich` | Mark new images for AI text and queue the enrichment job, or turn it off. |

`site collect` also takes `--domain`, `--from-html FILE`, and the search hints
`--orientation`, `--kind`, `--color`, `--size`, `--format`.

`POLICY` of `user add` and `user edit`:

| Option | Description |
| --- | --- |
| `--actions a,b` | Any of `create`, `collect`, `upload`, `edit`, `move`, `delete`, `export`, `jobs`. |
| `--galleries X` | `own`, `all`, or comma-separated slugs. |
| `--added-after DATE`, `--added-before DATE` | UTC date `YYYY-MM-DD`, or `none` to clear. |
| `--max-jobs-per-day N` | Jobs per UTC day (`0` for no limit). |

## Environment

| Variable | Meaning |
| --- | --- |
| `YANDEX_<SECTION>__<KEY>`, `YANDEX_DATA_DIR` | Override any configuration key; see [Configuration](../reference/configuration). |
| `YANDEX_LOG` | Server log level: `error`, `warn`, `info` (default), `debug`, `trace`. |
| `OPENAI_API_KEY` (or the variable named by `llm.api_key_env`) | The model key. |
| `OPENAI_BASE_URL` | The default `llm.base_url`. |

## Report

In a terminal, a collecting run ends with a readable summary. When stdout is
redirected, or with `--json`, it prints a JSON report:

| Field | Meaning |
| --- | --- |
| `stop` | Why the run ended: `limit`, `page_limit`, `saved_page`, `exhausted`, `repeated_page`, or `interrupted`. |
| `pages` | Result pages read. |
| `attempted` | New originals tried. |
| `saved`, `review`, `discarded` | Outcomes of new originals. |
| `duplicates` | Results already archived, or identical to an archived file. |
| `unavailable` | Failed, invalid, unsupported, or oversized originals. |
| `evaluation_failures` | Evaluation requests that failed. |
| `warnings` | Up to ten examples of problems. |
| `next_page` | For a saved page: the next results URL to open and save. |

## Exit status

| Status | Meaning |
| --- | --- |
| 0 | The run finished. |
| 1 | An error, including a verification challenge or HTTP 429. Completed work is kept. |
| 130 | Interrupted with Ctrl+C. Completed work is kept. |
