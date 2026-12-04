# Proxies

Collection sends many requests to Yandex and to the sites that host the
originals. A **proxy pool** spreads them over several addresses, rests addresses
that fail or meet a CAPTCHA, and keeps your server’s own address out of it. It
is optional: with no `[[proxy.servers]]`, connections are direct. The pool
applies to the folder archive too, but it matters most for a site collecting
all day.

The environment’s proxy variables (`HTTP_PROXY`, `ALL_PROXY`, …) are ignored on
purpose; proxies come from `[proxy]` only.

## Configure

```toml
[proxy]
strategy = "sticky"          # round_robin (default), random, or sticky
cooldown_secs = 30
max_cooldown_secs = 900
failure_threshold = 3
fallback_direct = false
rotate_on_challenge = true

[[proxy.servers]]
url = "socks5://user:password@proxy-1.example.net:1080"
weight = 1
scopes = ["listing", "original"]
max_concurrent = 4

[[proxy.servers]]
url = "http://user:password@proxy-2.example.net:3128"
weight = 2                    # twice the share of the first
scopes = ["listing", "original", "llm"]
max_concurrent = 8
```

| Key | Meaning |
| --- | --- |
| `url` | `http://`, `https://`, `socks5://`, or `socks5h://` (resolve names at the proxy), optionally with `user:password@`, and no path |
| `weight` | Share of the traffic, 1–1000 |
| `scopes` | What it may carry: `listing` (Yandex results pages), `original` (downloading pictures and search-by-image URLs), `llm` (requests to the model, when `llm.use_proxy` is true). A scope with no proxy goes direct |
| `max_concurrent` | Requests in flight on this proxy, 1–1000 |

Proxy lists are tables, so they can only be written in the file (not in
environment variables). Keep the file readable by the service user only if it
holds credentials.

## Strategies

- `round_robin`: a smooth weighted rotation.
- `random`: weighted random choice.
- `sticky`: a job keeps one proxy per scope while it is healthy, so Yandex
  cookies and a solved CAPTCHA stay on one address. Without a job session it
  behaves like `round_robin`. Use it for long searches.

## Health

A connection error, a timeout, or HTTP 429 is a failure. After
`failure_threshold` failures in a row a proxy **rests** for `cooldown_secs`,
doubling with each further failure up to `max_cooldown_secs`; a success resets
it. A Yandex CAPTCHA, or HTTP 407 (the proxy refuses your login), rests it
immediately.

A request falls back to the next healthy proxy with free capacity. If none is
left it connects directly when `fallback_direct = true` (the default). Set it to
`false` to never reveal your server’s address, at the price of jobs failing
while every proxy rests.

## CAPTCHA and rotation

With `rotate_on_challenge = true`, a Yandex CAPTCHA moves the search to another
proxy with new cookies. Only when none is left, or in the folder archive, does
the usual flow apply: the job pauses (`verifying`) and staff choose **Open the
check**, **Continue**, or **Stop**; see [Staff and moderation](./staff#captcha).

## Pacing and limits

`archive.request_delay_ms` (default 500) is the minimum interval **per proxy**
(or per direct connection), not global, so a pool of four proxies sends about
four times as many requests. `collect.workers` jobs run at once and share the pool’s health
and counters. Use more workers only with more proxies.

## Privacy and security

- Credentials are redacted everywhere: logs, errors, and the dashboard show
  `socks5://***@host:port`.
- Every URL is checked before it leaves: only `http`/`https`, no credentials,
  Yandex requests only on default ports, redirects re-checked (at most 5), and
  every address that is not public is refused, whether it comes from DNS or is
  written as an IP literal, so a collected URL cannot reach your private
  network. The proxy’s own address is exempt, and `archive.allow_private_networks
  = true` turns the address checks off.
- Do not use open proxies you do not trust: they see the plain HTTP originals
  and can alter them (pictures are re-validated, but treat the content as
  untrusted).

## Watch it

Admins see the pool on the dashboard: per proxy the requests, failures,
the time it rests until, and requests in flight. `GET /api/v1/admin/status`
returns the same numbers in `proxies`.
