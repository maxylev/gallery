# AI text

With an OpenAI-compatible model, `gallery` can write a **title, alt text,
description, and tags** for each picture. Search engines and visitors get real
text instead of the file names and snippets of the source pages. It is opt-in:
nothing is sent to a model unless you turn it on.

::: warning What is sent
Enrichment sends the picture (a thumbnail by default) and its context (the
gallery title, search text, page title, alt text, snippet, and domain) to the
model provider you configure, and the requests can cost money. Use it only for
material you may share. Model errors happen; review what is published.
:::

## Configure the model

The `[llm]` section is shared by AI text and [evaluation](./evaluation):

```toml
[llm]
base_url = "https://api.openai.com/v1"   # default: $OPENAI_BASE_URL, then OpenAI
api_key_env = "OPENAI_API_KEY"           # the variable that holds the key
model = "gpt-4.1-mini"
timeout_secs = 60
max_concurrency = 2                      # requests in flight, process-wide
requests_per_minute = 60                 # process-wide
use_proxy = false                        # send through proxies with the "llm" scope
```

The key is read from the environment variable named by `api_key_env`; it is
never stored in the file, logged, or put in an error. The key is optional: when
the variable is unset or empty the client sends no `Authorization` header, which
is what local servers expect. If `base_url` points at `api.openai.com` or
`openrouter.ai`, a missing key is an error up front (`missing API key`), before
any request is made. The model must accept
**image input** in Chat Completions and should support JSON output (the client
sends `response_format: json_object` and stops sending it to a server that
rejects it; Markdown fences or chatter around the JSON are tolerated). HTTP
`429` and `5xx` are retried with back-off (honoring `Retry-After`); responses
are limited to 1 MiB.

### Other endpoints

`base_url` is the base of an OpenAI-compatible API; the client calls
`{base_url}/chat/completions`.

| Provider | `base_url` | `api_key_env` / `model` |
| --- | --- | --- |
| OpenAI (default) | `https://api.openai.com/v1` | `OPENAI_API_KEY`, `gpt-4.1-mini` |
| OpenRouter | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY`, `openai/gpt-4.1-mini` or another vision model |
| A local server (Ollama, llama.cpp, vLLM, LM Studio) | `http://127.0.0.1:11434/v1` (Ollama) | no key needed; the name of a **vision** model such as `llava` or `qwen2.5vl` |

For OpenRouter:

```toml
[llm]
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"
model = "openai/gpt-4.1-mini"
```

For a server on your own network leave the variable unset. If the server wants
a key, put it in the variable as usual. The model address is trusted
operator configuration: unlike collected URLs, it may be on a private network.
`OPENAI_BASE_URL` in the environment sets the default `base_url`.

## Turn it on

```toml
[enrich]
enabled = true
auto = true                # enrich every picture as it is collected
language = "en"            # default: site.default_language
max_tags = 8
send = "thumbnail"         # or "original" (JPEG, PNG, WebP, GIF as stored)
image_max_px = 1024        # longest side of the thumbnail
# prompt = "Describe the picture for a photo catalog in {language}. {context}"
```

`prompt` replaces the built-in instructions; `{language}`, `{max_tags}`, and
`{context}` are filled in (the context is appended if the placeholder is
missing). The model always has to answer with JSON `{title, alt, description,
tags}`, and the answer is **validated**: plain text without HTML or control
characters, title at most 110 characters, alt at most 160, description at most
600, and at most `max_tags` unique tags of 1 to 40 characters. Anything else is
rejected with a reason, and the picture is marked failed.

## In site mode

- With `enabled` and `auto`, new pictures are marked `pending` and, when a
  collecting run ends, an `enrich` job is queued for the gallery. The job runner
  of the server runs it (`collect.workers`); from the command line,
  `gallery site enrich --all` also completes queued jobs.
- By hand:

  ```sh
  gallery site enrich --gallery red-fox            # one gallery
  gallery site enrich --all --limit 500            # a backlog, stop after 500 pictures
  gallery site enrich --all --retry-failed         # also try the ones that failed before
  gallery site collect "red fox" --enrich          # enable it for this run: mark new pictures, queue the job
  ```

  Staff can use **Write AI text** on a gallery or an image, and the API has
  `POST /api/v1/galleries/{slug}/enrich` and `…/items/{key}/enrich`; both need
  `enrich.enabled = true`.
- The text is stored once per file and used by every gallery that holds it.
  Each of the picture’s items gets its AI tags, and each gallery’s tags are
  refreshed from the most common AI tags of its public images (tags added by
  staff are kept). The gallery description is filled from the cover’s (or the
  first public image’s) AI description **only while it is empty or AI-written**:
  any staff edit makes it staff-written for good.
- Display order of an image’s text: what staff wrote, then the AI text, then the
  page’s own title, alt text, and snippet.
- A failure marks the picture `failed` with a reason, and the run continues. A
  provider rate limit that does not clear ends the run and leaves the rest
  untouched, so you can run it again later. The dashboard shows the queue by
  status (`none`, `pending`, `done`, `failed`, `skipped`).

## In the folder archive

`--enrich` (it turns on `enrich.enabled` and `enrich.auto` for the run; so does
the same pair in the settings file) asks the model while collecting and stores
`ai: {title, alt, description, tags, model, lang}` on each entry of
`index.json`; a failure adds a note instead. The offline gallery shows the text
and filters by tag. `site import` and `site export` carry it along. Use
`--no-enrich` to turn off `enrich.auto` for one run. The folder archive needs
`enrich.enabled = true` too.

```sh
export OPENAI_API_KEY=sk-...
gallery "Macro photography nature" --output nature --offline --enrich --progress
```

## Evaluation

The same `[llm]` model can accept or reject each downloaded picture against a
goal; see [Model evaluation](./evaluation).
