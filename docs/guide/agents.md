# Agents and automation

Scripts and AI agents can create and curate galleries without a browser, with
an **API token**, or by running the CLI on the server. Both use the same
permission check as the staff interface, so a token should belong to a
dedicated, narrowly scoped moderator.

## 1. A token for the agent

On the server, create a moderator that can only do what the agent needs, and a
token for it:

```sh
# galleryctl is the wrapper from "Deploy on a server"; or add --config yourself
printf '%s\n' 'a long random password' | galleryctl user add agent --password-stdin \
  --actions create,collect,upload,edit,jobs --galleries own --max-jobs-per-day 100
galleryctl token create agent --name "daily generator" --expires-in-days 365
# yxt_9f3a…   (shown once; store it in a secret manager)
```

`--galleries own` limits the agent to galleries it created itself; it cannot
touch yours. `--max-jobs-per-day` bounds a runaway loop (`quota_exceeded`, HTTP
429). Leave out `delete` and `move` unless the agent needs them. Revoke with
`galleryctl token revoke ID`; disable the account with `user edit agent --disable`.

Every call sends the token:

```sh
export SITE=https://images.example.com
export TOKEN=yxt_…
alias api='curl -sS -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json"'
api $SITE/api/v1/whoami
```

`whoami` returns the user, the policy, and a `can` map of what the token may do.
No CSRF token is needed with bearer authentication. The full list of
endpoints, fields, and errors is in the [API reference](../reference/api).

## 2. Create a gallery

```sh
api -X POST $SITE/api/v1/galleries -d '{
  "input": "red fox in snow",
  "limit": 60,
  "max_pages": 3,
  "title": "Red fox in snow",
  "tags": ["animals", "fox", "winter"]
}'
```

The answer is `202` with the gallery (already created, empty) and a `job`:

```json
{"gallery": {"slug": "red-fox-in-snow", "path": "/g/red-fox-in-snow", "…": "…"},
 "job": {"id": 41, "kind": "search", "state": "queued", "…": "…"}}
```

`input` can also be a Yandex Images results URL. `status: "hidden"` creates the
gallery invisible to the public so it can be reviewed first (its pictures are
not served to visitors either).

For a job that runs every day, name the gallery with `slug` and add
`"if_exists": "collect"`. The first call creates the gallery; every later call
enqueues a collect job into the same gallery (`created` is `false` in the
answer) and needs only the `collect` action on it. Without `if_exists` (the
default is `"error"`), a taken slug answers `409` with the code `gallery_exists`.

## 3. Wait for the job

```sh
api $SITE/api/v1/jobs/41 | jq '{state: .job.state, progress: .job.progress, error: .job.error}'
```

Poll every 5 to 10 seconds. `queued` and `running` mean wait; `done` is the end;
`failed` and `cancelled` can be requeued with `POST /api/v1/jobs/41/retry`.
`verifying` means Yandex asked for a CAPTCHA and a person has to answer it (an
agent should stop and report, not loop): see [CAPTCHA](./staff#captcha). The
job stops on its own after `collect.verify_timeout_secs`.

## 4. Edit and publish

```sh
# Better title, description, and tags; change the address (the old one redirects).
api -X PATCH $SITE/api/v1/galleries/red-fox-in-snow -d '{
  "title": "Red fox in the snow: 60 winter photographs",
  "description": "Red foxes hunting, resting, and playing in fresh snow.",
  "tags": ["animals", "fox", "winter"],
  "status": "public"
}'

# Fix one image (the key is in its URL and in GET …/items).
api $SITE/api/v1/galleries/red-fox-in-snow/items | jq -r '.items[0].key'
api -X PATCH $SITE/api/v1/galleries/red-fox-in-snow/items/3ffd93ff1a2b -d '{
  "title": "A red fox mousing in deep snow",
  "alt": "A red fox jumping to dive its nose into the snow"
}'

# Send images to review (staff only) in bulk.
api -X POST $SITE/api/v1/galleries/red-fox-in-snow/items/bulk -d '{
  "keys": ["3ffd93ff1a2b", "9a1cb07e55d0"], "action": "review"
}'
```

## 5. AI text, more pictures, similar images

```sh
# Write AI titles, alt texts, descriptions, and tags (needs enrich.enabled).
api -X POST $SITE/api/v1/galleries/red-fox-in-snow/enrich

# Collect more into the gallery with the same search, or another text.
api -X POST $SITE/api/v1/galleries/red-fox-in-snow/collect -d '{"limit": 40}'

# Find images similar to one of them.
api -X POST $SITE/api/v1/galleries/red-fox-in-snow/items/3ffd93ff1a2b/similar -d '{"limit": 30}'

# Search by a picture on disk, into a new gallery.
curl -sS -H "Authorization: Bearer $TOKEN" -F file=@fox.jpg -F title="Foxes like mine" $SITE/api/v1/uploads
```

Each of these returns `202` and a job to poll as above. Before creating
something, you can look it up without a token:
`curl -s "$SITE/api/v1/search?q=red+fox&per_page=3"`.

## The CLI alternative

On the server, the CLI needs no token and no network round trips. It uses the
same data directory as the running service (the database is WAL-mode SQLite;
the server notices commits made by other processes):

```sh
galleryctl collect "red fox in snow" --limit 60 --gallery red-fox-in-snow --progress
galleryctl gallery edit red-fox-in-snow --title "Red fox in the snow" --tags animals,fox,winter
galleryctl enrich --gallery red-fox-in-snow
galleryctl gallery list --json | jq -r '.items[].slug'
```

`--json` output (the default when stdout is not a terminal) is meant for
scripts. A CLI run in the foreground that meets a CAPTCHA stops with an error
and keeps what it saved (`--on-challenge stop`); a run through the API pauses
instead and waits for staff.

## Example: a daily timer

This generates galleries from a list of popular searches in several languages
and tops them up every day. The list is a tab-separated file, one search per
line: the gallery's slug (your own stable name for it), the search text in the
language of the gallery, and tags.

`/etc/gallery/popular-queries.tsv`:

```text
red-fox-in-snow	red fox in snow	animals,fox
zorro-rojo	zorro rojo en la nieve	animales,zorro
雪の中のキツネ	雪の中のキツネ	動物,キツネ
рыжая-лиса	рыжая лиса на снегу	животные,лиса
fox-hi	बर्फ में लोमड़ी	जानवर
```

`/usr/local/bin/gallery-daily` (needs `curl` and `jq`):

```bash
#!/usr/bin/env bash
# One call per search: it creates the gallery the first time and tops it up later.
set -euo pipefail
: "${SITE:?}" "${TOKEN:?}"
LIST=${LIST:-/etc/gallery/popular-queries.tsv}
LIMIT=${LIMIT:-40}

call() {  # call METHOD PATH [JSON]; prints the body, fails on HTTP errors, honors 429
  local out code wait args
  out=$(mktemp)
  while :; do
    args=(-sS -o "$out" -D "$out.h" -w '%{http_code}' -X "$1" "$SITE$2"
      -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json')
    if [ -n "${3:-}" ]; then args+=(-d "$3"); fi
    code=$(curl "${args[@]}" || true)
    if [ "$code" = 429 ]; then
      wait=$(awk 'tolower($1) == "retry-after:" {print $2 + 0}' "$out.h")
      sleep "${wait:-60}"
      continue
    fi
    break
  done
  if [ "${code:0:1}" != 2 ]; then cat "$out" >&2; rm -f "$out" "$out.h"; return 1; fi
  cat "$out"; rm -f "$out" "$out.h"
}

wait_job() {  # wait_job ID: 0 when done
  local id=$1 state
  for _ in $(seq 1 360); do                          # up to one hour
    state=$(call GET "/api/v1/jobs/$id" | jq -r .job.state)
    case $state in
      done) return 0 ;;
      failed|cancelled) echo "job $id $state" >&2; return 1 ;;
      verifying) echo "job $id needs a CAPTCHA; leaving it to staff" >&2; return 2 ;;
    esac
    sleep 10
  done
  return 1
}

while IFS=$'\t' read -r slug query tags; do
  [ -z "${query:-}" ] && continue
  # "if_exists": "collect" makes the call idempotent: the first run creates the
  # gallery, later runs add a collect job to it (the title, tags and status only
  # apply when it is created).
  body=$(jq -n --arg q "$query" --arg s "$slug" --arg t "$tags" --argjson limit "$LIMIT" \
    '{input: $q, slug: $s, if_exists: "collect", limit: $limit,
      tags: ($t | split(",")), status: "public"}')
  reply=$(call POST /api/v1/galleries "$body") || continue
  wait_job "$(jq -r .job.id <<<"$reply")" || true
  echo "$slug -> $SITE/g/$(jq -r .gallery.slug <<<"$reply")"
  sleep 60                                           # be gentle between searches
done < "$LIST"
```

`/etc/systemd/system/gallery-daily.service`:

```ini
[Unit]
Description=Generate and top up galleries from the daily list
After=network-online.target gallery.service

[Service]
Type=oneshot
User=gallery
EnvironmentFile=/etc/gallery/agent.env        # SITE=https://images.example.com  TOKEN=yxt_…
ExecStart=/usr/local/bin/gallery-daily
TimeoutStartSec=6h
```

`/etc/systemd/system/gallery-daily.timer`:

```ini
[Unit]
Description=Run the daily gallery generator

[Timer]
OnCalendar=*-*-* 03:30:00
RandomizedDelaySec=20min
Persistent=true

[Install]
WantedBy=timers.target
```

```sh
sudo install -m 0640 -o root -g gallery /dev/null /etc/gallery/agent.env
sudo sh -c 'printf "SITE=https://images.example.com\nTOKEN=yxt_…\n" >> /etc/gallery/agent.env'
sudo chmod +x /usr/local/bin/gallery-daily
sudo systemctl daemon-reload && sudo systemctl enable --now gallery-daily.timer
systemctl list-timers gallery-daily.timer
sudo systemctl start gallery-daily.service          # a first run now
```

The galleries’ language: the interface follows each visitor’s language, while a
gallery’s own text is in the language of the search and of `enrich.language`
(one language per site). To publish AI text in several languages, run separate
sites or choose the language that suits most of your audience.

## Etiquette and limits

- **Go slowly.** Yandex rate-limits and shows CAPTCHAs to fast clients. Collection
  already waits `archive.request_delay_ms` between requests (per proxy). Queue
  one search at a time, keep `limit` moderate (30 to 100), sleep between
  searches, and run at off-peak hours with a randomized start.
- **Use `collect.workers = 1`** unless you have a [proxy pool](./proxies) with
  enough addresses for more.
- **Respect `429`.** API calls are limited per client address
  (`server.rate_limit.api_per_minute`, default 120) and a token’s user by
  `max_jobs_per_day`. Wait for the `Retry-After` header; do not retry in a tight loop.
- **Poll politely**: every 5 to 10 seconds, with a timeout, not in a busy loop.
- **Do not duplicate.** Give each recurring search a fixed `slug` and
  `"if_exists": "collect"` (as the script does), so every run adds to the same
  gallery instead of creating a new one.
- **Stay within the rules**: collect only material you may publish, and respect
  Yandex’s Terms of Use. Review new galleries (create them `hidden`, publish after
  a check) if the content matters.
- **Protect the token**: keep it in a secret store, give it the fewest actions, set
  an expiry, and revoke it when unused.
