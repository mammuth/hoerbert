# Where the binary comes from: `build` compiles it here (default, local builds);
# `prebuilt` takes bin/hoerbert from the context (CI compiles on the runner with a
# cargo cache that survives base image updates).
ARG BIN_STAGE=build

# ---------- frontend ----------
FROM node:26-trixie-slim AS web
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

# ---------- rust ----------
FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends libopus-dev pkg-config cmake libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Dependencies only (stub main): this layer stays cached until Cargo.* change.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src ./src
COPY avatar.jpg ./
COPY --from=web /web/dist ./web/dist
# touch: the stub binary is newer than the checked-out sources
RUN touch src/main.rs && cargo build --release --locked

FROM scratch AS prebuilt
COPY bin/hoerbert /src/target/release/hoerbert

FROM ${BIN_STAGE} AS bin

# ---------- runtime ----------
FROM debian:trixie-slim
ARG DENO_VERSION=v2.9.8
RUN apt-get update && apt-get install -y --no-install-recommends \
      ffmpeg libopus0 ca-certificates curl unzip python3 python3-venv tini \
    && rm -rf /var/lib/apt/lists/*
# Deno: JS runtime yt-dlp needs for YouTube's signature challenges
RUN ARCH="$(uname -m)" && case "$ARCH" in x86_64) DA=x86_64 ;; aarch64) DA=aarch64 ;; *) echo "unsupported arch $ARCH" && exit 1 ;; esac \
    && curl -fsSL "https://github.com/denoland/deno/releases/download/${DENO_VERSION}/deno-${DA}-unknown-linux-gnu.zip" -o /tmp/deno.zip \
    && unzip -q /tmp/deno.zip -d /usr/local/bin && rm /tmp/deno.zip && deno --version
# yt-dlp in its own venv so it can self-update at container start
RUN python3 -m venv /opt/ytdlp && /opt/ytdlp/bin/pip install --no-cache-dir -U pip "yt-dlp[default]" bgutil-ytdlp-pot-provider \
    && ln -s /opt/ytdlp/bin/yt-dlp /usr/local/bin/yt-dlp && yt-dlp --version
# Text to speech: Piper voices on sherpa-onnx (2.x can't phonemize Piper voices yet).
# One `language:voice` each, voices from the sherpa-onnx tts-models release.
ARG PIPER_VOICES="en:en_US-lessac-low de:de_DE-pavoque-low"
RUN python3 -m venv /opt/tts && /opt/tts/bin/pip install --no-cache-dir "sherpa-onnx<2" \
    && mkdir -p /opt/tts/voices && cd /opt/tts \
    && for v in $PIPER_VOICES; do \
         m="vits-piper-${v#*:}"; \
         curl -fsSL "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/$m.tar.bz2" \
           | python3 -c "import sys, tarfile; tarfile.open(fileobj=sys.stdin.buffer, mode='r|bz2').extractall()" \
         && rm -rf espeak-ng-data && mv "$m/espeak-ng-data" . && mv "$m" "voices/${v%%:*}" || exit 1; \
       done
COPY tts/piper_server.py /opt/tts/server.py
COPY --from=bin /src/target/release/hoerbert /usr/local/bin/hoerbert
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh && mkdir -p /data && useradd -r -u 1000 -d /data hoerbert && chown hoerbert /data
ENV DATA_DIR=/data WEB_BIND=0.0.0.0:8080 YTDLP_AUTO_UPDATE=true TTS_URL=http://127.0.0.1:5002 TTS_SPEED=de=1.2
VOLUME ["/data"]
EXPOSE 8080
USER hoerbert
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["hoerbert"]
