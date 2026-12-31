# ---------- build stage ----------
FROM rust:1.100-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential cmake pkg-config libopus-dev clang \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY . .
RUN cargo build --release --locked -p aw-server

# ---------- runtime stage ----------
FROM debian:bookworm-slim
# ffmpeg = encoder for the hi-fi output (AAC / FLAC / ALAC / WAV); curl = health check
# yt-dlp is installed unpacked and compiled: the single file (yt-dlp_linux) unpacks 85 MB at every start. With a tenth
# of a core that start takes 15 s, this one 4 s. Everything from outside Debian has a fixed version and checksum. When
# YouTube stops working, a newer yt-dlp is the first thing to try: docker/yt-dlp.in says how.
ARG DENO_VERSION=2.9.10
ARG DENO_SHA256=8ce63c0f2940d01c56d01c24669876398f2308ace98791f0648e882e09cb2b63
COPY docker/yt-dlp.txt /opt/yt-dlp.txt
RUN apt-get update && apt-get install -y --no-install-recommends \
        libopus0 ca-certificates ffmpeg curl unzip python3 python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -m venv /opt/yt-dlp \
    && /opt/yt-dlp/bin/pip install --no-cache-dir --require-hashes --only-binary :all: -r /opt/yt-dlp.txt \
    && ln -s /opt/yt-dlp/bin/yt-dlp /usr/local/bin/yt-dlp \
    && curl -fsSL -o /tmp/deno.zip "https://github.com/denoland/deno/releases/download/v${DENO_VERSION}/deno-x86_64-unknown-linux-gnu.zip" \
    && echo "${DENO_SHA256}  /tmp/deno.zip" | sha256sum -c - \
    && unzip -q /tmp/deno.zip -d /usr/local/bin && rm /tmp/deno.zip \
    && useradd --system --no-create-home --uid 10001 aw \
    && install -d -o aw -m 700 /var/cache/aw
COPY --from=build /app/target/release/aw-server /usr/local/bin/aw-server
USER aw
# yt-dlp keeps YouTube's player script here, prepared: the next song needs less work. The songs that were found are kept
# here too (the folder the server starts in is not its own); with a volume on it they outlive a new container.
ENV PORT=10000 XDG_CACHE_HOME=/var/cache/aw AW_MATCH_FILE=/var/cache/aw/aw-matches.json
EXPOSE 10000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD curl -fsS "http://127.0.0.1:${PORT}/version" || exit 1
CMD ["aw-server"]
