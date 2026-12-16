FROM python:3.12-slim-trixie
ARG WITH_MEDIA=0
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 \
    EVIDENCE_DB=/data/evidence.sqlite3 IMPORT_ROOT=/imports
WORKDIR /app
COPY pyproject.toml README.md ./
COPY youtube_investigator ./youtube_investigator
RUN if [ "$WITH_MEDIA" = 1 ]; then \
        apt-get update && apt-get install -y --no-install-recommends ffmpeg libgomp1 && \
        rm -rf /var/lib/apt/lists/* && pip install --no-cache-dir '.[media]' ; \
    else pip install --no-cache-dir . ; fi \
    && useradd --uid 10001 --create-home investigator \
    && mkdir /data /imports && chown investigator /data
USER investigator
VOLUME ["/data"]
CMD ["yt-investigator-mcp"]
