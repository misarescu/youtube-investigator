FROM python:3.12-slim-trixie@sha256:5b5fe805d367f8f5a359ded6ab2652b7f9a206453ee6ee789c0045ba6ec15016
ARG WITH_MEDIA=0
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 \
    EVIDENCE_DB=/data/evidence.sqlite3 IMPORT_ROOT=/imports
WORKDIR /app
COPY locks/ ./locks/
RUN set -eu; case "$WITH_MEDIA" in \
    0) profile=core ;; \
    1) profile=media; apt-get update; \
       apt-get install -y --no-install-recommends ffmpeg=7:7.1.6-0+deb13u1 libgomp1=14.2.0-19; \
       rm -rf /var/lib/apt/lists/* ;; \
    *) exit 2 ;; esac; \
    python -m pip install --no-cache-dir --require-hashes --only-binary=:all: \
        -r locks/build.txt -r "locks/$profile.txt"
COPY pyproject.toml README.md LICENSE ./
COPY youtube_investigator ./youtube_investigator
RUN python -m pip install --no-index --no-build-isolation --no-deps . \
    && python -m pip check \
    && useradd --uid 10001 --create-home investigator \
    && mkdir /data /imports && chown investigator /data
USER investigator
VOLUME ["/data"]
CMD ["yt-investigator-mcp"]
