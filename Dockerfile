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
RUN apt-get update && apt-get install -y --no-install-recommends \
        libopus0 ca-certificates ffmpeg curl unzip \
    && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL -o /usr/local/bin/yt-dlp https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux \
    && chmod 755 /usr/local/bin/yt-dlp \
    && curl -fsSL -o /tmp/deno.zip https://github.com/denoland/deno/releases/latest/download/deno-x86_64-unknown-linux-gnu.zip \
    && unzip -q /tmp/deno.zip -d /usr/local/bin && rm /tmp/deno.zip \
    && useradd --system --no-create-home --uid 10001 aw
COPY --from=build /app/target/release/aw-server /usr/local/bin/aw-server
USER aw
ENV PORT=10000
EXPOSE 10000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD curl -fsS "http://127.0.0.1:${PORT}/version" || exit 1
CMD ["aw-server"]
