# syntax=docker/dockerfile:1
# A small image that runs the website (site mode) from a data directory:
#   docker run --rm -p 127.0.0.1:8787:8787 -v "$PWD/data:/data" ghcr.io/maxylev/gallery
#
# Settings come from environment variables (YANDEX_SITE__BASE_URL, ...) or a
# mounted file passed with --config; see docs/guide/docker.md.

FROM rust:1-alpine3.23 AS build
# rusqlite compiles the bundled SQLite C sources, so the build needs a C
# toolchain (build-base: gcc, make, libc headers) next to musl-dev.
RUN apk add --no-cache build-base musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY docs/public/logo.svg docs/public/logo.svg
# musl targets link statically, so the binary needs nothing from the base image.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin gallery \
    && cp target/release/gallery /usr/local/bin/gallery

FROM alpine:3.23
LABEL org.opencontainers.image.title="gallery" \
      org.opencontainers.image.description="Archive Yandex Images results, or run them as a searchable, indexable image website" \
      org.opencontainers.image.source="https://github.com/maxylev/gallery" \
      org.opencontainers.image.documentation="https://maxylev.github.io/gallery/" \
      org.opencontainers.image.licenses="MIT"
# The base image already has the root certificate bundle that HTTPS needs.
RUN adduser -D -H -u 10001 gallery && mkdir /data && chown gallery:gallery /data
COPY --from=build /usr/local/bin/gallery /usr/local/bin/gallery
# The database, media, and thumbnails live in /data. Setting it in the
# environment keeps `docker exec ... gallery site user add` on the same data.
ENV YANDEX_DATA_DIR=/data
USER gallery
WORKDIR /data
VOLUME /data
EXPOSE 8787
# /healthz answers for loopback hosts whatever site.base_url says.
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s CMD \
    wget -q -O /dev/null "http://127.0.0.1:${YANDEX_SERVER__PORT:-8787}/healthz" || exit 1
ENTRYPOINT ["gallery"]
# The server listens on all container interfaces; publish it on 127.0.0.1 only
# (or put a reverse proxy in front). Set YANDEX_SITE__BASE_URL for a public site.
CMD ["site", "serve", "--bind", "0.0.0.0", "--data-dir", "/data"]
