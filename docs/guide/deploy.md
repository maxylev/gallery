# Deploy on a server

This guide takes an empty Linux VPS (Debian or Ubuntu commands; any systemd
distribution works) to a public HTTPS site: a dedicated user, directories, the
binary, a systemd unit, Caddy with automatic certificates, the first admin,
backups, log rotation, and updates. A 1 vCPU / 1 GB server runs a small site;
the server is built for one machine with data growing to hundreds of thousands
of galleries.

The files used here are in the repository's
[`deploy/`](https://github.com/maxylev/gallery/tree/main/deploy) folder:
`gallery.service`, `Caddyfile`, `config.example.toml`, and `docker-compose.yml`.

## Before you start

- A domain name whose `A` (and `AAAA`) record points at the server, such as
  `images.example.com`.
- Ports 80 and 443 open (Caddy needs both to get certificates).
- The site’s public address decides `site.base_url`. Use `https://` and the
  exact host people visit.

## 1. Create a user and directories

```sh
sudo useradd --system --home-dir /var/lib/gallery --shell /usr/sbin/nologin gallery
sudo install -d -m 0750 -o gallery -g gallery /var/lib/gallery     # data_dir
sudo install -d -m 0750 -o root   -g gallery /etc/gallery          # configuration
```

| Path | Purpose |
| --- | --- |
| `/usr/local/bin/gallery` | The binary |
| `/etc/gallery/config.toml` | Settings (readable by the service user) |
| `/etc/gallery/gallery.env` | Secrets, such as `OPENAI_API_KEY` (mode 0640) |
| `/var/lib/gallery` | `data_dir`: database, media, thumbnails |
| `/etc/gallery/theme` | Optional `theme_dir` |

## 2. Get the binary

Pick one.

**From the container image** (a static musl binary that runs on any Linux of
the same architecture, no Rust needed):

```sh
id=$(docker create ghcr.io/maxylev/gallery:latest)
docker cp "$id":/usr/local/bin/gallery ./gallery && docker rm "$id"
sudo install -m 0755 gallery /usr/local/bin/gallery
```

**With Cargo** (needs Rust 1.89 or newer and a C compiler, because SQLite is
compiled from its bundled sources; compiling wants about 2 GB of RAM, so build
on a bigger machine if yours is small and copy the binary over):

```sh
sudo apt install build-essential
cargo install gallery --root /tmp/yandex-install --locked
sudo install -m 0755 /tmp/yandex-install/bin/gallery /usr/local/bin/gallery
```

Check it: `gallery --version`.

## 3. Configure

```sh
sudo curl -o /etc/gallery/config.toml \
  https://raw.githubusercontent.com/maxylev/gallery/main/deploy/config.example.toml
sudo chown root:gallery /etc/gallery/config.toml && sudo chmod 0640 /etc/gallery/config.toml
sudoedit /etc/gallery/config.toml
```

The keys that matter first:

| Key | Set it to |
| --- | --- |
| `data_dir` | `/var/lib/gallery` |
| `site.base_url` | `https://images.example.com`: used for every canonical URL, hreflang, Open Graph URL, and sitemap entry. While it points at `localhost`, the whole site is `noindex` |
| `server.trusted_proxies` | `["127.0.0.1/32", "::1/128"]` when Caddy runs on the same machine. Only then is `X-Forwarded-For` believed; without it, every visitor appears to come from the proxy and per-address rate limits and view counts treat the world as one visitor |
| `server.admin_path` | A random address such as `/staff-9f2c71b4`. There is no link to it from the site (but see the note below) |
| `site.name`, `tagline`, `description` | Your branding |
| `site.languages` | The languages you want (see [Languages](./i18n)) |

Secrets go in the environment file, not the config:

```sh
sudo install -m 0640 -o root -g gallery /dev/null /etc/gallery/gallery.env
echo 'OPENAI_API_KEY=sk-...' | sudo tee -a /etc/gallery/gallery.env >/dev/null
```

Check the file without starting the server: any `gallery site …` command
validates it and names the offending key, for example
`gallery site --config /etc/gallery/config.toml gallery list`.

::: warning The admin path is obscurity, not authentication
`robots.txt` does not mention `admin.path`, and every staff response carries
`X-Robots-Tag: noindex, nofollow` (the pages also have a `robots` meta tag), so
well-behaved crawlers do not list the login. Access is protected by passwords
(Argon2), login throttling, and sessions; treat the secret address as one more
layer, not the lock.
:::

## 4. Run it with systemd

```sh
sudo curl -o /etc/systemd/system/gallery.service \
  https://raw.githubusercontent.com/maxylev/gallery/main/deploy/gallery.service
sudo systemctl daemon-reload
sudo systemctl enable --now gallery
sudo systemctl status gallery
curl -s http://127.0.0.1:8787/healthz        # ok
```

The unit runs `gallery site serve --config /etc/gallery/config.toml` as the
`gallery` user. It reads `/etc/gallery/gallery.env`, may write only
`/var/lib/gallery` (`ProtectSystem=strict`, `ReadWritePaths`), and is hardened
with `NoNewPrivileges`, `PrivateTmp`, `PrivateDevices`, restricted address
families and system calls, no capabilities, and `MemoryDenyWriteExecute`. If a
hardening option does not suit your kernel, the journal shows the failing
call; remove that line. Shutdown (`SIGTERM`) waits for in-flight requests,
flushes the view counters, and queues running jobs again.

Logs go to the journal: `journalctl -u gallery -f`. Set `YANDEX_LOG=debug` in the
unit (or the env file) for more.

## 5. Put Caddy in front

Install Caddy from its [official packages](https://caddyserver.com/docs/install),
then:

```sh
sudo curl -o /etc/caddy/Caddyfile \
  https://raw.githubusercontent.com/maxylev/gallery/main/deploy/Caddyfile
sudoedit /etc/caddy/Caddyfile            # replace images.example.com
sudo systemctl reload caddy
```

The example `Caddyfile` does four things: it terminates HTTPS with automatic
certificates (and HTTP/2 and HTTP/3), `reverse_proxy`s to `127.0.0.1:8787`,
compresses with `encode zstd gzip`, and limits the request body
(`request_body max_size 65MiB`, which matches the largest upload the app accepts:
`archive.max_image_mib` plus 1 MiB, and at least 17 MiB). Keep it at or above
the app’s limit if you raise `archive.max_image_mib`.

Caddy is deliberately not asked to add security headers: the app already sends
`Content-Security-Policy`, `X-Content-Type-Options`, `Referrer-Policy`,
`Permissions-Policy`, `Cross-Origin-Opener-Policy`, and, for an `https`
`base_url`, `Strict-Transport-Security`. Caching headers (`immutable` media and
static files, `max-age` and `ETag` for pages) are also the app’s; do not
override them.

Caddy puts the real client address in `X-Forwarded-For` and the app believes it
only because Caddy’s address is in `server.trusted_proxies`. Requests whose
`Host` is not the host of `site.base_url` are redirected to it (or answered
`421`), so the server answers on one name only.

Visit `https://images.example.com/`: the home page appears. `robots.txt` and
`/sitemap.xml` now use your address.

## 6. Create the first admin

On a server there is no loopback shortcut once Caddy is in front (and none at
all after the first account exists). Create the admin with the CLI as the
service user, with the same configuration:

```sh
printf '%s\n' 'a long, unique password' | sudo -u gallery gallery site \
  --config /etc/gallery/config.toml user add admin --role admin --password-stdin
```

Open `https://images.example.com/staff-9f2c71b4/` (your `admin_path`), sign in,
and the staff bar appears on every page. See [Staff and moderation](./staff) to
add moderators and tokens.

For commands that need the API key (`site enrich`, `collect --enrich`), load
the environment file too:

```sh
sudo tee /usr/local/bin/galleryctl >/dev/null <<'SH'
#!/bin/sh
# Run the gallery CLI against the production site as the service user.
exec sudo -u gallery sh -c 'set -a; . /etc/gallery/gallery.env; exec /usr/local/bin/gallery site --config /etc/gallery/config.toml "$@"' sh "$@"
SH
sudo chmod +x /usr/local/bin/galleryctl
galleryctl gallery list
```

## 7. Collect, then submit the sitemap

Create a few galleries (from the staff bar or `galleryctl collect "red fox"
--limit 60`) and open one in a private window to check it. Then tell search
engines about the site; see [Search engines](./seo).

## Backups

The data is the database plus `media/` (thumbnails can be regenerated by
re-collecting but are cheap to include). Back up the database with SQLite’s
online backup, which is safe while the server runs (the database is in WAL
mode), never by copying `yandex.db` alone:

```sh
sudo install -d -m 0750 -o gallery -g gallery /var/backups/gallery
sudo -u gallery sqlite3 /var/lib/gallery/yandex.db ".backup '/var/backups/yandex/yandex-$(date +%F).db'"
sudo -u gallery rsync -a /var/lib/gallery/media/ /var/backups/yandex/media/
```

Media files are immutable and named by their hash, so `rsync` (or any
incremental tool) only copies new ones. Run both from a systemd timer or cron,
keep several generations of the database, and copy them off the machine
(`rsync`, `restic`, `rclone`, your provider’s snapshots).

For continuous replication of the database, [Litestream](https://litestream.io)
can stream the SQLite file to object storage; point it at
`/var/lib/gallery/yandex.db`. It works with WAL mode, which the server uses.

**Restore:** stop the service, put the backed-up database at
`/var/lib/gallery/yandex.db` (remove any old `yandex.db-wal` and `yandex.db-shm`),
restore `media/`, fix the owner with `chown -R gallery:gallery /var/lib/gallery`, and
start the service.

## Log rotation

- **yandex** logs to stdout, so journald rotates it. Cap its size in
  `/etc/systemd/journald.conf` (`SystemMaxUse=500M`, `MaxRetentionSec=1month`).
- **Caddy**: the example `Caddyfile` writes an access log with Caddy’s built-in
  rotation (`roll_size`, `roll_keep`, `roll_keep_for`); nothing else is needed.
  To skip access logs, remove the `log` block.

## Update

1. Read the release notes.
2. Back up the database (above).
3. Replace the binary and restart:

   ```sh
   sudo install -m 0755 yandex-new /usr/local/bin/gallery
   sudo systemctl restart gallery
   ```

The database is migrated when the server (or any CLI command) opens it; the
cached pages follow the content, so nothing needs to be cleared. A restart
queues running jobs again and they continue where they stopped. If you changed
`theme_dir` files, restart as well: the theme is read once at startup.

To go back, restore the previous binary and, if the new version migrated the
database, the backup made before.

## Docker Compose instead

[`deploy/docker-compose.yml`](https://github.com/maxylev/gallery/blob/main/deploy/docker-compose.yml)
runs the app and Caddy as containers, with a fixed network so that
`server.trusted_proxies` can name it. See [Docker](./docker).

## Checklist

- [ ] `site.base_url` is the public `https://` address; `/robots.txt` does not say `Disallow: /`.
- [ ] `server.trusted_proxies` contains the proxy (otherwise all visitors share one rate limit).
- [ ] `server.admin_path` is changed from `/admin`.
- [ ] An admin account exists; the loopback shortcut is off.
- [ ] Backups run and a restore has been tried once.
- [ ] The sitemap is submitted to Google Search Console and Bing Webmaster Tools.
