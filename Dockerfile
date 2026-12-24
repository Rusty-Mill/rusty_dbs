# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p dbs-cli -p dbs-connector-raindrop -p dbs-connector-reddit -p dbs-connector-youtube \
 && mkdir /out && cp target/release/dbs target/release/dbs-connector-* /out/

FROM python:3.12-slim-bookworm
# Reddit capture needs Playwright + Chromium; YouTube needs yt-dlp (+ node for its JS challenges).
RUN pip install --no-cache-dir "yt-dlp[default]" nodejs-wheel playwright \
 && playwright install --with-deps chromium \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/ /usr/local/bin/
WORKDIR /data
# Default: create a config on first run, then report health (exits 1 until RAINDROP_TOKEN etc. are set).
CMD ["sh", "-c", "test -f dbs.toml || dbs init >/dev/null; exec dbs doctor"]
