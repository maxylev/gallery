# Optional image evaluation

By default, collecting does not need an AI account or contact an AI provider.
Adding `[evaluation]` to an explicitly loaded settings file opts in to sending
each new image that passes local file rules to your configured model. You can
override it with `--no-evaluation`. It works in the folder archive and in site
mode, and complements [AI text](./ai), which writes titles and tags.

**Remote evaluation sends the original image bytes and your evaluation goal,
state, instructions, and criteria to a third party.** Depending on the provider,
an upstream model operator may also receive them, and requests can cost money.
Only enable this for material you are allowed to share. Do not put secrets in
the evaluation context. Model errors are possible even for valid images; a
positive watermark or category result is not a legal or safety judgment.

## The model

Evaluation uses the shared `[llm]` section (endpoint, model, key, limits);
there are no evaluation-specific provider settings. See [AI text](./ai#configure-the-model)
for OpenAI, OpenRouter, and local servers.

```toml
[llm]
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"
model = "openai/gpt-4.1-mini"
```

Export the key via your shell, systemd `EnvironmentFile`, or secret manager
before starting the program. No credential is accepted in TOML; a `.env` file
is not loaded automatically. A missing key or an invalid configuration prevents
an enabled evaluator from starting.

Choose a model that supports **image input and JSON object output in Chat
Completions**. The evaluator uploads the image as a base64 data URL, not a
source URL. It accepts JPEG, PNG, WebP, and GIF data; the provider and model can
impose stricter format (for example, non-animated GIF), size, or content
limits. Requests use `llm.timeout_secs`, `llm.max_concurrency`, and
`llm.requests_per_minute`, and are retried by the client on HTTP 429 and 5xx.

## Presets and goals

With a text query, the default `goal_match` preset uses that query as the goal.
With a Yandex URL, it uses the `text` parameter when present and nonblank.
Without query text, the default goal is a clear, identifiable subject.
For more specific filtering on related-image URLs, supply an explicit
`goal` as below or use a task-specific preset or question. The goal is just
text: the seed image of a related-image search is not uploaded.

```toml
# settings.toml
[archive]
evaluation_rejected = "review"
evaluation_failed = "review"

[evaluation]
goal = "A close-up photograph of a wild insect on a flower"
preset = "goal_match"

[evaluation.state]
collection = "Field macro photography"
exclude = "Illustrations and indoor product shots"
```

Run `gallery "Macro photography nature" --config settings.toml` (or `gallery site
collect … --config settings.toml`) or pass a quoted Yandex results URL as the input. `goal` overrides the input-derived
goal for either input mode. `state` is an optional map of plain text context
values. With `preset = "no_watermark"`, the evaluator asks if there is a
visible watermark, creator signature, or stock-photo overlay, and accepts
`false`; ordinary writing or logos in the photographed scene do not count.

## Custom questions

An explicit `[evaluation.question]` replaces the preset. Configure one question
with one of the following types. The model returns an object with one typed
`answer`; validity and acceptance are checked locally. The type and criteria
define what a valid answer is, and the acceptance rule determines retention.

### Binary

```toml
[evaluation.question]
type = "binary"
instructions = "Is the primary subject visibly in focus?"
criteria = { true = "The primary subject is sharp.", false = "The subject is blurred or unclear." }
accept = true
```

The answer must be a JSON boolean. `accept` defaults to `true`; set it to
`false` to keep images whose valid answer is `false`.

### Choice

```toml
[evaluation.question]
type = "choice"
instructions = "Choose the main fruit category depicted in the image."
criteria = { apples = "Mostly apples.", citrus = "Mostly citrus fruits.", other = "Mixed, other, or no identifiable fruit." }
accept = ["apples", "citrus"]
```

The answer must equal an option key exactly, including case. `accept` is a
nonempty list of keys from `criteria`. A known but unaccepted key is a
rejection; an unknown key is a failure.

### Score

```toml
[evaluation.question]
type = "score"
instructions = "How useful is the image as a field-identification reference?"
criteria = ["Not identifiable", "Identifiable with some features obscured", "Clear diagnostic features"]
min_score = 2
```

Score criteria are ordered lowest to highest and numbered from 1. The answer
must be an integer in that range. Scores at or above `min_score` are accepted.

## Retention and failures

| Evaluation result | Behavior |
| --- | --- |
| Valid, accepted answer | The picture is kept (public in the site, `images/` in a folder). |
| Valid, unaccepted answer | Apply `archive.evaluation_rejected`. |
| Per-image evaluation failure | Record a failure and apply `archive.evaluation_failed`. |

Both policies default to `"review"` (the picture is kept for review, so staff
decide). Set either to `"discard"` to record the decision without retaining the
bytes. Valid answers are recorded with the model. Unsupported inputs, HTTP
errors, timeouts, refusals, incomplete completions, and malformed or
out-of-criteria answers are evaluation failures, never negative answers. Raw
provider response bodies are not put in logs. After the provider keeps
answering HTTP 429, further evaluation requests of that run are skipped and
follow the failure policy.

Turn evaluation off for a run with `--no-evaluation`.

## Protocol

The client follows the public OpenAI Chat Completions specification, which
OpenRouter and most compatible servers implement: text and `image_url` content
parts, and JSON object output. The local `binary`, `choice`, and `score` types
are this tool’s own configuration. Unit tests use local JSON completions and do
not contact a provider or incur charges.
