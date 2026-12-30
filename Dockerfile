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
# of a core that start takes 15 s, this one 4 s
RUN apt-get update && apt-get install -y --no-install-recommends \
        libopus0 ca-certificates ffmpeg curl unzip python3 python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -m venv /opt/yt-dlp \
    && /opt/yt-dlp/bin/pip install --no-cache-dir "yt-dlp[default]" \
    && ln -s /opt/yt-dlp/bin/yt-dlp /usr/local/bin/yt-dlp \
    && curl -fsSL -o /tmp/deno.zip https://github.com/denoland/deno/releases/latest/download/deno-x86_64-unknown-linux-gnu.zip \
    && unzip -q /tmp/deno.zip -d /usr/local/bin && rm /tmp/deno.zip \
    && useradd --system --no-create-home --uid 10001 aw \
    && install -d -o aw -m 700 /var/cache/aw
COPY --from=build /app/target/release/aw-server /usr/local/bin/aw-server
USER aw
# yt-dlp keeps YouTube's player script here, prepared: the next song needs less work
ENV PORT=10000 XDG_CACHE_HOME=/var/cache/aw
EXPOSE 10000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD curl -fsS "http://127.0.0.1:${PORT}/version" || exit 1
CMD ["aw-server"]
