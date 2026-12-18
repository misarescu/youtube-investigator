# Deployment, packages, HTTP API and Docker

## Platform packages

Download [v1.7.1 from GitHub Releases](https://github.com/misarescu/youtube-investigator/releases/tag/v1.7.1). Use the full `v1.7.1` tag for source builds too.

Verify downloads against `SHA256SUMS` before installing (`shasum -a 256 -c SHA256SUMS` on macOS, `sha256sum -c SHA256SUMS` on Linux, or `Get-FileHash` on Windows). To check signed build provenance, run `gh attestation verify <file> --repo misarescu/youtube-investigator`.

- **Debian / Ubuntu (`.deb`)**: `sudo apt install ./youtube-investigator_1.7.1-1_amd64.deb` (or `youtube-investigator_1.7.1-1_arm64.deb`)
- **Fedora / RHEL / openSUSE (`.rpm`)**: `sudo dnf install ./youtube-investigator-1.7.1-1.x86_64.rpm` (or `youtube-investigator-1.7.1-1.aarch64.rpm`)
- **Flatpak (Linux `x86_64` or `aarch64`)**:
  ```sh
  flatpak install --user ./youtube-investigator-1.7.1-x86_64.flatpak   # or -aarch64.flatpak
  flatpak run io.github.misarescu.YoutubeInvestigator --help
  flatpak run --command=yt-investigator-mcp io.github.misarescu.YoutubeInvestigator
  ```
  Pass `--filesystem=/path/to/imports:ro` to grant read-only access to a dedicated `IMPORT_ROOT` directory.
- **Linux portable archives (`.tar.gz`)**: extract `youtube-investigator-1.7.1-x86_64-unknown-linux-gnu.tar.gz` or `youtube-investigator-1.7.1-aarch64-unknown-linux-gnu.tar.gz` onto your `PATH`.
- **macOS (`.tar.gz`)**: extract `youtube-investigator-1.7.1-aarch64-apple-darwin.tar.gz` (Apple Silicon) or `youtube-investigator-1.7.1-x86_64-apple-darwin.tar.gz` (Intel) onto your `PATH`.
- **Windows (`.zip`)**: extract `youtube-investigator-1.7.1-x86_64-pc-windows-msvc.zip` and run `yt-investigator.exe` or `yt-investigator-mcp.exe`.

Building from source requires Rust `1.95` or newer (`rust-version` in [Cargo.toml](../Cargo.toml), checked by CI's `rust-msrv` job). In `.github/workflows/release.yml`, releases are published only for tags; a manual `workflow_dispatch` run without a `tag` input acts as a dry run that builds and uploads every platform's artifacts without creating a release.

## Read-only local HTTP API

Run the read-only API on loopback only. For multi-agent or remote access, use the [authenticated Streamable HTTP MCP service](remote.md) (`yt-investigator remote`).

```sh
# Standalone Rust binary (always binds 127.0.0.1)
yt-investigator api --port 8000
```

On a shared machine, supply a random `LOCAL_API_TOKEN` through the server's environment and give it only to trusted clients. Use at least 32 random bytes encoded as base64url. The token must contain visible ASCII without spaces. Send exactly one `Authorization: Bearer <token>` header on every request. Missing, invalid and duplicate credentials get HTTP 401. Keep secrets out of URLs, shell history and logs. With the variable empty or unset, every local process can read the index and spend provider quota.

The following endpoints are available on loopback.
- `GET /videos`: `query`, `channel_id` (`UC…` or `@handle`), `limit` (1–50, default 10), `page_token`, `published_after`, `published_before`
- `GET /metadata?video=abcdefghijk`
- `GET /search`: `query`, `video`, `limit` (1–100, default 20), `offset` (default 0), `channel`, `language`, `source_id`, `match` (`all`|`any`|`phrase`), `word_mode` (`exact`|`prefix`|`romanian`|`substring`), `accent_insensitive`, `case_sensitive`, `version` (`asr`|`youtube`|`best`), `modality` (`speech`|`ocr`|`notes`|`visual`|`any`, default `speech`) With `modality` `notes`, `visual` or `any` the list also holds the [frame notes](visual.md) that match, after the passages of the page, each with `modality: "notes"`.
- `GET /context`: `source_id`, `start`, `end`, `limit` (1–100, default 100), `offset` (default 0), `modality` (default `speech`: pass `ocr` with a visual source's ID to read its [on-screen text](ingestion.md#reading-on-screen-text))
- `GET /evidence/{evidence_id}`: a passage citation, or a frame citation `SOURCE_ID:fN`
- `GET /timeline`: `video`, `start`, `end`, `modality` (default `any`), `version`, `source_ids` (comma separated), `format` (`compact`|`standard`|`full`, default `compact`), `limit` (1–100, default 100), `offset` (default 0). See [looking at what was shown](ingestion.md#looking-at-what-was-shown)
- `GET /frame/{evidence_id}`: the record of one stored frame, by frame citation or by the citation of an on-screen text passage. Optional `x`, `y`, `width` and `height` name a crop. The answer never holds a path
- `GET /frame/{evidence_id}/image`: the frame, or the crop, as `image/jpeg` scaled to at most 1024 pixels on its longest side

With or without a token, a `Host` other than `127.0.0.1` or `localhost` gets 400 to prevent DNS rebinding. A request carrying `Origin` or a `Sec-Fetch-Site` value other than `same-origin` or `none` gets 403. The browser checks run before authentication.

## Docker

The multi-stage [Dockerfile](../Dockerfile) builds the standalone Rust binaries (`yt-investigator`, including `yt-investigator mcp`, and `yt-investigator-mcp`) with `cargo build --release --locked --bins` and runs as non-root UID `10001`. The default core image (`WITH_MEDIA=0`) is minimal `debian:trixie-slim` with no Python runtime. Build with `--build-arg WITH_MEDIA=1` for FFmpeg and Faster-Whisper, mount authorized files read-only at `/imports` and a local model at `/model` (`WHISPER_MODEL=/model`), and use a separate `/data` volume per investigation. Run `yt-investigator worker` in the media image with the same workspace, roots and model settings as the submitting process. Only this image installs the optional inference binding dependencies from [locks/media.txt](../locks/media.txt). Fetch a model on the host with `yt-investigator models fetch` and mount its directory. Neither image contains yt-dlp, so [URL audio](ingestion.md#url-audio-opt-in) needs an image you extend yourself, with a writable `/imports`.

```sh
docker build -t youtube-investigator:local .
docker run --rm --network none -e YOUTUBE_PROVIDER=fixture youtube-investigator:local yt-investigator discover revenue
docker run --rm -i --network none -e YOUTUBE_PROVIDER=fixture -v yi-demo:/data youtube-investigator:local
```

Keep stdin attached without a TTY for stdio MCP. Live YouTube requests require outbound network access and injected credentials.

## Configuration and upgrades

Settings are read from the process environment (see [.env.example](../.env.example); no `.env` file is auto-loaded). Key defaults:

- Workspace: `YOUTUBE_PROVIDER=youtube` (`.env.example` sets `fixture` for offline trials), `EVIDENCE_DB=evidence.sqlite3`, `IMPORT_ROOT` unset (disabled in MCP; CLI defaults to CWD for `ingest` and `ingest-batch` only), `AGENT_NAME=local`, `MAX_ACTIVE_RUNS=16`
- Transcripts: `MAX_TRANSCRIPT_BYTES=8388608` (8 MiB), `MAX_SEGMENTS=100000`
- Media & worker: `WHISPER_MODEL=./models/tiny`, `MAX_MEDIA_BYTES=268435456` (256 MiB), `MAX_MEDIA_SECONDS=3600`, `DECODE_TIMEOUT=120`, `MAX_QUEUED_JOBS=1000`, `MODEL_DIR=./models`, `WHISPER_DEVICE=cpu`, `WHISPER_VAD=true`, `CHUNK_SECONDS=600`, `CHUNK_OVERLAP_SECONDS=15`, `ALLOW_URL_AUDIO=0`, `KEEP_AUDIO=0`, `ALLOW_URL_VIDEO=0`, `KEEP_VIDEO=0`, `URL_MEDIA_DAILY_DOWNLOADS=20`, `URL_MEDIA_DAILY_BYTES=5368709120` (5 GiB), `URL_MEDIA_PROXY` unset (the worker's [download proxy](ingestion.md#download-proxy))
- Stored media: `MEDIA_ROOT` unset (visual analysis off), `MEDIA_CACHE_DIR` unset (`media-cache` beside a local-only database, `<database>.media-cache` with remote roots), `MEDIA_CACHE_MAX_BYTES=21474836480` (20 GiB, range 1 GiB to 1 TiB), `MAX_VIDEO_BYTES=1073741824` (1 GiB, at most 8 GiB), `OCR_INTERVAL_SECONDS=2` (0.5 to 30), `OCR_MIN_CONFIDENCE=0` (0 to 1), `OCR_DROP_STRAY_GLYPHS=1`, `OCR_THREADS=2` (1 to 32). See [stored media](#stored-media-and-the-working-cache)
- Provider: `YOUTUBE_CACHE_SECONDS=300`, `YOUTUBE_REQUESTS_PER_MINUTE=30`, `YOUTUBE_DAILY_BUDGET=10000` units across all resources, `DISCOVERY_DAILY_BUDGET=100` search calls (OAuth responses bypass cache)
- MCP, remote & audit: `MCP_PROFILE=complete`, `MCP_TEXT_CONTENT=compact`, `READER_POOL_SIZE=4` (`8` in remote mode), `READ_TIMEOUT=30` seconds per pooled read (`10` in remote mode), `REMOTE_PORT=8765`, `REMOTE_WAL=false`, `AUDIT_CALLS=false`, `ACTOR_REQUESTS_PER_MINUTE=0`

On POSIX systems a database created by v1.2 or later is readable by its owner only (mode `0600`, including its journal and WAL files). An existing database keeps its mode, so tighten older files and the directory yourself (`chmod 600` and `chmod 700`). On Windows, access follows the directory's ACL.

Back up existing databases with SQLite's backup API before upgrading. Drain queued jobs and stop all clients and workers before switching binaries or model settings. Opening a v1 schema-12 to schema-17 database upgrades it to schema 18 in one transaction. New databases start at 18. v1.7.0 and earlier binaries refuse a schema-18 database and name both versions, so a rollback needs the backup. Older layouts and unexpected triggers or views are refused. Keep the backup until you have verified citations and [maintenance](maintenance.md) on the upgraded copy. Keep the matching executable and database together for archival access. To roll back, stop all clients and restore the pre-upgrade backup with the previous executable.

### Stored media and the working cache

See [remote storage](storage.md) for permissions, cache sizing and moving a root. Use a distinct prefix for each of `IMPORT_ROOT` and `MEDIA_ROOT`. Supply `_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY`, `_S3_ENDPOINT`, `_S3_REGION`, `_S3_PATH_STYLE` and optionally `_ALLOW_HTTP` separately for each root, with the root variable as prefix. `TRANSFER_TIMEOUT=3600` allows 60 to 86,400 seconds. For example, with the respective key pairs injected, the following configuration reads Scaleway and writes to a self-hosted S3 service.

```sh
export IMPORT_ROOT=s3://example-research/inputs IMPORT_ROOT_S3_REGION=fr-par
export IMPORT_ROOT_S3_ENDPOINT=https://s3.fr-par.scw.cloud IMPORT_ROOT_S3_PATH_STYLE=0
export MEDIA_ROOT=s3://research/outputs MEDIA_ROOT_S3_REGION=us-east-1
export MEDIA_ROOT_S3_ENDPOINT=https://storage.example.org:9000 MEDIA_ROOT_S3_PATH_STYLE=1
yt-investigator storage check
```

For WebDAV, create the two base collections first. Set `IMPORT_ROOT=webdav+https://storage.example.org/recordings/` and `MEDIA_ROOT=webdav+https://storage.example.org/derived/`. Inject `IMPORT_ROOT_USERNAME`, `IMPORT_ROOT_PASSWORD`, `MEDIA_ROOT_USERNAME` and `MEDIA_ROOT_PASSWORD` as service secrets. Use separate accounts and leave `IMPORT_ROOT_ALLOW_HTTP` and `MEDIA_ROOT_ALLOW_HTTP` off. Require a server supporting strong entity tags, ranged GET and MOVE. A WebDAV upload starts over after a disconnect. Allow time for a complete readback when sizing `TRANSFER_TIMEOUT`.

From v1.6 the worker can write files of its own. The database refers to each by a root name (`import` or `media`), a key, a SHA-256 and a size. It never holds a path or the bytes.

| Setting | Default | Purpose |
| --- | ---: | --- |
| `MEDIA_ROOT` | unset | The root for derived media. Local directories are created with mode `0700`, files `0600`. Without it a visual job is refused at submission |
| `MEDIA_CACHE_DIR` | `media-cache` beside a local-only database, `<database>.media-cache` with remote roots | Working files and pending uploads |
| `MEDIA_CACHE_MAX_BYTES` | `21474836480` | Cap on the working cache (1 GiB to 1 TiB), counting space promised to running jobs |
| `MAX_VIDEO_BYTES` | `1073741824` | Largest video file a visual job reads, and largest stream `watch_url` downloads (up to 8 GiB). Audio keeps `MAX_MEDIA_BYTES` |
| `KEEP_VIDEO` | `0` | `1` keeps a video that [`watch_url`](ingestion.md#url-video-opt-in) downloaded, under `MEDIA_ROOT` as `video/…/SHA256.bin`, until the last source that refers to it is deleted or expires. Otherwise the file is deleted when its job completes |
| `MEDIA_ROOT_MAX_BYTES` | `10737418240` | Most that stored frames and kept media may take (1 GiB to 1 TiB). At the cap new visual jobs are refused, and nothing is deleted to make room. See [caps and usage](ingestion.md#caps-and-usage) |
| `OCR_INTERVAL_SECONDS` | `2` | Seconds between samples of the picture when no cut is detected (0.5 to 30). Changing it makes a different job and a different source. See [frames from the picture](ingestion.md#frames-from-the-picture) |
| `OCR_DROP_STRAY_GLYPHS` | `1` | Leave out a recognized line of one or two characters in a script other than the frame's main one, read with a confidence below 0.9. `0` keeps every such line. Changing it makes a different job and a different source. See [on-screen text](ingestion.md#on-screen-text) |
| `OCR_MIN_CONFIDENCE` | `0` | Recognized on-screen lines below this confidence are left out (0 to 1). The default keeps every line. Changing it makes a different job and a different source. See [on-screen text](ingestion.md#on-screen-text) |
| `OCR_THREADS` | `2` | Processor threads the text recognition engine may use (1 to 32). It does not change what is read |

- **Keep `MEDIA_ROOT` and the database on durable storage, and back them up together.** A database without its media has citations that point at nothing. Some hosts drop folders named `dist`, `build`, `out` or `target`, and hidden cache folders such as `.cache`, when a machine is rebuilt or replaced. Never put `MEDIA_ROOT` or the database in one. With remote outputs, the cache must also survive restarts until pending uploads have drained.
- **Keep the three places apart.** `MEDIA_ROOT` must not be inside `IMPORT_ROOT` or `AUDIO_ARCHIVE_ROOT`, nor contain either. The cache must be outside all of them. A process that finds an overlap stops at startup with a fixed message. `IMPORT_ROOT` is only ever read.
- **Names come from content.** A stored file's key is derived from its SHA-256, never from a caller's text, and the local backend opens every component without following a link. A remote server controls its own aliases and links. Two sources that hold the same image share one file, which is deleted when the last of them is deleted or expires.
- **The cache is reserved before use.** A job is promised its full working space before it starts, all or nothing. If the space is taken, the job stays queued, `job_status` and `list_jobs` show `waiting_for_cache` or `waiting_for_upload`, and later jobs are not held up. A `watch_url` job is promised `MAX_VIDEO_BYTES` for its download on top of its staged frames, so the cache must be larger than that. Files that no queued or running job needs are evicted, least recently used first. A job that needs more than the whole cap fails at once. A crashed worker's reservation is released when its lease expires.

## Release checks

```sh
cargo fetch --locked  # once per dependency update
sh scripts/check.sh   # Rust tests and both release binaries, offline
sh scripts/images.sh  # Docker build and network-disabled fixture checks, requires jq
sh scripts/audit.sh   # OSV lookup via curl and jq, sends public package names and versions
```

CI (`.github/workflows/checks.yml`) also checks Rust `1.95.0` (`rust-msrv`) and builds the Docker images with an empty `DOCKER_CONFIG` for anonymous base-image pulls. See [ARCHITECTURE.md](../ARCHITECTURE.md#release-and-rollback) for dependency locks, scanning, and recovery.
