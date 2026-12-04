# Staff and moderation

The public site has no registration and no visible login. Staff open a secret
address, `server.admin_path` (default `/admin`; change it), and sign in. Scripts
and agents use [API tokens](./agents) instead. The same permission check guards
every write, whether it comes from a button, the API, or a token.

## Log in

Open `https://your.site/<admin_path>/` (it redirects to `<admin_path>/login`
when you are not signed in). Enter the user name and password.

- Sessions use a random token stored hashed on the server. The cookie is
  `__Host-yx_session` over HTTPS (`yx_session` over plain HTTP), `HttpOnly`,
  `SameSite=Strict`.
- A session ends after 2 hours without activity or 24 hours in total, and
  every login replaces the previous session. Sign out with the button in the
  staff bar (a `POST`).
- Failed logins back off per address and per name: after 5 failures a wait of
  5 seconds that doubles up to 15 minutes (`429` with `Retry-After`). The
  login is also limited by `server.rate_limit.login_per_minute`.
- Requests that change something need the session’s CSRF token and a
  same-origin `Origin` (or `Referer`); the staff scripts send them for you.

While you are signed in, every page of the site shows the **staff bar** and
tools: editing, selecting images, collecting. Staff requests bypass the page
cache and are never cached, and visitors never receive staff markup.

## Roles

| Role | Can |
| --- | --- |
| `admin` | Everything: all galleries, users, API tokens, the dashboard with proxy and AI status |
| `moderator` | Only what its **policy** allows |

Manage accounts on the dashboard (`<admin_path>/`) or from the server:

```sh
gallery site user add alice --role moderator --password-stdin \
  --actions edit,move,delete --galleries own --max-jobs-per-day 20
gallery site user list
gallery site user edit alice --disable            # block and end sessions (--enable to undo)
gallery site user edit alice --password-stdin     # new password from stdin
gallery site user remove alice --yes
```

Passwords have at least 8 characters (at most 512 bytes) and are stored as
Argon2id hashes. Deleting an account removes its sessions and tokens.

## Moderator policies

A policy has four parts.

| Part | Meaning | CLI option |
| --- | --- | --- |
| `actions` | A subset of `create`, `collect`, `upload`, `edit`, `move`, `delete`, `export`, `jobs` | `--actions edit,move` |
| `galleries` | `own` (galleries the user owns, such as ones they created), `all`, or a list of slugs | `--galleries own`, `--galleries all`, `--galleries foxes,birds` |
| `added_after`, `added_before` | Only images added in this window (UTC) may be edited, moved, or deleted | `--added-after 2026-12-01`, `--added-before none` |
| `max_jobs_per_day` | Collection jobs per UTC day; `0` is unlimited | `--max-jobs-per-day 10` |

What each action allows:

| Action | Allows |
| --- | --- |
| `create` | Start a new gallery (needs `collect` as well to fill it) |
| `collect` | Start search jobs, “Collect more”, “Find similar” |
| `upload` | Search by image (a new gallery also needs `create`) |
| `edit` | Change titles, descriptions, slugs, tags, cover, and alt text; write AI text |
| `move` | Change an image between public and review, and move images to another gallery |
| `delete` | Delete images and galleries |
| `export` | Download a gallery as JSON |
| `jobs` | See, stop, continue, retry, and cancel jobs (own jobs, and jobs on galleries the user may act on) |

Examples:

```sh
# A reviewer who only curates one gallery.
gallery site user add rita --password-stdin --actions edit,move --galleries foxes

# A collector who creates and fills their own galleries, ten jobs a day.
gallery site user add dan --password-stdin \
  --actions create,collect,upload,edit --galleries own --max-jobs-per-day 10

# A trainee who may only fix text and may not touch anything older than December 2026.
gallery site user add sam --password-stdin --actions edit \
  --galleries all --added-after 2026-12-01

# Read-only access to jobs and exports on every gallery.
gallery site user add ops --password-stdin --actions jobs,export --galleries all
```

Rules worth knowing:

- Date bounds apply to editing, moving, and deleting **images** by the time
  they were added. A moderator with bounds cannot delete a whole gallery that
  holds images outside them.
- Changing an image’s text needs `edit`; changing its public/review status
  needs `move`.
- Only admins can choose another owner (`owner`) for a new gallery, manage
  users and tokens, and see the proxy and AI status.
- Buttons in the UI come from the same check as the server uses, but the server
  re-checks every request. A refused action returns one of these codes:
  `account_disabled`, `admin_only`, `action_not_allowed`, `out_of_scope`,
  `date_bounds` (all HTTP 403), or `quota_exceeded` (HTTP 429).

## Edit galleries and images

On a gallery page, staff can:

- **Edit** the title, description, address (slug), tags, visibility (public or
  hidden), and cover. Renaming a gallery keeps the old address working: it
  answers `301` to the new one.
- **Collect more**: search again with the gallery’s own query or another text;
  pictures already saved or deleted are skipped.
- **Search by image**, **Write AI text** (when `enrich.enabled`), and
  **Download JSON**.
- **Select** images to send to review or make visible, to **move** them to
  another gallery, or to delete them.
- **Delete the gallery.**

On an image page: edit the title, alt text, description, and tags; send it to
review or make it visible; use it as the cover; **Find similar**; write AI text;
delete it. An empty title falls back to the AI text, then to the page title.
Deleting an image removes its file only when no other gallery uses it, and
remembers its URL so a later collection does not fetch it again.

Images **in review** are visible to staff only. By default pictures that break
your file rules, or that the evaluation model rejects, land there; staff decide.

## Jobs

Searches, similar-image searches, searches by image, and AI text runs are
**jobs** in the database, run by `collect.workers` background threads. The
toolbar shows the running jobs with their progress (page, saved, duplicates,
and so on). States: `queued`, `running`, `verifying` (waiting for a CAPTCHA),
`done`, `failed`, `cancelled`.

- **Stop** interrupts a running job at its next safe point (what it saved is
  kept) and cancels a queued one. **Retry** requeues a failed or cancelled job.
- A job survives restarts: when the server starts, jobs that were running or
  waiting return to the queue, and the repeated run only continues the work.
- Pictures for search by image are kept in `data_dir/uploads/` until the job is
  done or cancelled (failed jobs keep them for retries; leftovers are swept
  after seven days).

### CAPTCHA

When Yandex asks for a check, the job first moves to another proxy if you have
a [pool](./proxies) (`proxy.rotate_on_challenge`). If none is left, the job
pauses as **waiting for a check** and the toolbar offers:

1. **Open the check**: opens the Yandex verification in your browser; solve it
   yourself.
2. **Continue**: repeats the blocked request in the server’s own HTTP session.
   The browser’s verification may belong to another session, so it can still be
   blocked; then use a [saved results page](./verification) (the API accepts it
   with `POST /api/v1/jobs/{id}/import`).
3. **Stop** to give up.

If nobody answers within `collect.verify_timeout_secs` (default 15 minutes) the
job stops.

## Dashboard

`<admin_path>/` shows, for admins: the jobs now running, totals (galleries,
hidden galleries, public images, images in review, users), the AI enrichment
queue by status (`none`, `pending`, `done`, `failed`, `skipped`), the proxy
pool (requests, failures, resting until, in flight; credentials are redacted),
and the users and API tokens with forms to add, edit, disable, and revoke.
Moderators with the `jobs` action see their jobs. The same numbers are in
`GET /api/v1/admin/status`.

## API tokens

Tokens act as the user they belong to, with that user’s policy. Create them in
the dashboard or on the server, and see them shown once. In the dashboard the
form redirects (`303`) to the page, which shows the new token one time, to the
session that created it, for up to five minutes. Reloading shows neither the
token nor a second one, so copy it right away:

```sh
gallery site token create alice --name "nightly script" --expires-in-days 90
gallery site token list
gallery site token revoke 3
```

A token is `yxt_` followed by 64 hex digits, is stored only as a hash, and is
sent as `Authorization: Bearer yxt_…`. An invalid token is always a `401`; it is
never treated as an anonymous visitor. See [Agents and automation](./agents)
and the [API reference](../reference/api).
