ARG WITH_MEDIA=0

FROM rust:1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock README.md LICENSE ./
COPY youtube_investigator/providers/fixture.json ./youtube_investigator/providers/fixture.json
COPY src ./src
RUN cargo build --release --locked --bins

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS runtime-0
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates \
        libc-bin=2.41-12+deb13u6 libc6=2.41-12+deb13u6 \
    && rm -rf /var/lib/apt/lists/*

FROM python:3.12-slim-trixie@sha256:5b5fe805d367f8f5a359ded6ab2652b7f9a206453ee6ee789c0045ba6ec15016 AS runtime-1
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
WORKDIR /app
# Security updates newer than the pinned Python base, plus pinned media tooling for optional Whisper worker.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        libc-bin=2.41-12+deb13u6 libc6=2.41-12+deb13u6 \
        libssl3t64=3.5.10-1~deb13u1 openssl=3.5.10-1~deb13u1 \
        openssl-provider-legacy=3.5.10-1~deb13u1 \
        ffmpeg=7:7.1.6-0+deb13u1 libgomp1=14.2.0-19 \
    && rm -rf /var/lib/apt/lists/*
COPY locks/ ./locks/
RUN python -m pip install --no-cache-dir --require-hashes --only-binary=:all: \
        -r locks/build.txt -r locks/media.txt
COPY pyproject.toml README.md LICENSE ./
COPY youtube_investigator ./youtube_investigator
RUN python -m pip install --no-index --no-build-isolation --no-deps . \
    && python -m pip check

FROM runtime-${WITH_MEDIA} AS final
ENV EVIDENCE_DB=/data/evidence.sqlite3 IMPORT_ROOT=/imports
WORKDIR /app
COPY --from=builder /build/target/release/yt-investigator /build/target/release/yt-investigator-mcp /usr/local/bin/
RUN useradd --uid 10001 --create-home investigator \
    && mkdir -p /data /imports && chown investigator /data
USER investigator
VOLUME ["/data"]
CMD ["yt-investigator-mcp"]
