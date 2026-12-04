# Docker

A small Alpine-based image runs the website ([site mode](./site)), so you can
host or try it without installing Rust. It is a static musl binary running as
a non-root user, published to GitHub Packages for `linux/amd64` and
`linux/arm64`.

```sh
docker run --rm -p 127.0.0.1:8787:8787 \
  -v "$PWD/data:/data" \
  ghcr.io/maxylev/gallery
```

Open <http://localhost:8787/>. The database, media, and thumbnails are stored in
`./data` on your machine.

::: tip Staff accounts
Inside a container the server listens on `0.0.0.0`, so the
[loopback shortcut](./site#loopback-shortcut) does not apply: the site is
read-only until you create an admin. Do that with `docker exec`:

```sh
printf '%s\n' 'a long password' | \
  docker exec -i <container> gallery site user add admin --role admin --password-stdin
```

Then sign in at `/admin` (or your `server.admin_path`).
:::

## Details

| | |
| --- | --- |
| Image | `ghcr.io/maxylev/gallery`: tags `latest`, versions such as `0.1.6`, and commit SHAs |
| Data | `/data` (a volume), owned by user `10001`; `YANDEX_DATA_DIR=/data` is preset, so `docker exec … gallery site …` uses the same data |
| Port | `8787` |
| Entry point | `gallery` |
| Default command | `site serve --bind 0.0.0.0 --data-dir /data` |
| Health check | `GET /healthz` on `127.0.0.1` inside the container, every 30 s |

The container stops cleanly on `docker stop` (SIGTERM): requests finish, view
counters are flushed, and running jobs are queued again for the next start.

If the mounted folder belongs to another user, run the container as yourself
so it can write there:

```sh
docker run --rm --user "$(id -u):$(id -g)" -p 127.0.0.1:8787:8787 \
  -v "$PWD/data:/data" ghcr.io/maxylev/gallery
```

## Configure with environment variables

Every key of the [configuration](../reference/configuration) has an environment
variable, `YANDEX_<SECTION>__<KEY>`. For a public site:

```sh
docker run -d --name gallery --restart unless-stopped \
  -p 127.0.0.1:8787:8787 -v yandex-data:/data \
  -e YANDEX_SITE__BASE_URL=https://images.example.com \
  -e YANDEX_SITE__NAME="Example Images" \
  -e YANDEX_SERVER__ADMIN_PATH=/staff-9f2c71b4 \
  -e YANDEX_SERVER__TRUSTED_PROXIES='["172.17.0.0/16"]' \
  -e OPENAI_API_KEY \
  ghcr.io/maxylev/gallery
```

`trusted_proxies` must contain the address your reverse proxy connects from
(here Docker’s default bridge network). Values are read as TOML, so lists are
JSON-like arrays and booleans are `true`/`false`. Secrets are passed as
variables (the model key by `-e OPENAI_API_KEY`), never in the file.

## Mount a settings file

Mount the file and pass `--config` (the default command is replaced, so repeat
the server options):

```sh
docker run -d -p 127.0.0.1:8787:8787 \
  -v yandex-data:/data -v "$PWD/config.toml:/etc/yandex/config.toml:ro" \
  ghcr.io/maxylev/gallery \
  site serve --bind 0.0.0.0 --data-dir /data --config /etc/yandex/config.toml
```

Use `data_dir = "/data"` in the file, or leave it out: `YANDEX_DATA_DIR`
already points there. To use a theme, mount its folder and set
`site.theme_dir`:

```sh
-v "$PWD/theme:/etc/yandex/theme:ro"      # theme_dir = "/etc/yandex/theme"
```

## Docker Compose with HTTPS

[`deploy/docker-compose.yml`](https://github.com/maxylev/gallery/blob/main/deploy/docker-compose.yml)
runs the app and Caddy together, with automatic certificates, a fixed network
for `server.trusted_proxies`, and volumes for the data. See
[Deploy on a server](./deploy) for the checklist.

## Run a command-line archive

The entry point is `gallery`, so any command works, including the folder
archive mode:

```sh
docker run --rm -v "$PWD/galleries:/data" ghcr.io/maxylev/gallery \
  "Macro photography nature" --output /data/nature --offline --progress
```

and site commands against the same data directory:

```sh
docker exec gallery gallery site collect "red fox" --limit 40
docker exec gallery gallery site gallery list
```

## Build it yourself

```sh
docker build -t gallery .
```

The build compiles a static musl binary in `rust:alpine`. It needs a C
toolchain (`build-base`) because SQLite is compiled from its bundled sources.
The final image is `alpine` with the root certificates, one user, and the
binary.
