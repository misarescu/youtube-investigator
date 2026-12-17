# Deployment, packages, HTTP API and Docker

## Platform packages (v1.2)

Download release assets from [GitHub Releases](https://github.com/misarescu/youtube-investigator/releases/tag/v1.2) and verify them against `SHA256SUMS` before installing (`shasum -a 256 -c SHA256SUMS` on macOS, `sha256sum -c SHA256SUMS` on Linux, or `Get-FileHash` on Windows). From v1.2 each asset also has a signed build provenance attestation: `gh attestation verify <file> --repo misarescu/youtube-investigator` confirms it was built by this repository's release workflow:

- **Debian / Ubuntu (`.deb`)**: `sudo apt install ./youtube-investigator_1.2.0-1_amd64.deb` (or `youtube-investigator_1.2.0-1_arm64.deb`)
- **Fedora / RHEL / openSUSE (`.rpm`)**: `sudo dnf install ./youtube-investigator-1.2.0-1.x86_64.rpm` (or `youtube-investigator-1.2.0-1.aarch64.rpm`)
- **Flatpak (Linux `x86_64` or `aarch64`)**:
  ```sh
  flatpak install --user ./youtube-investigator-1.2.0-x86_64.flatpak   # or -aarch64.flatpak
  flatpak run io.github.misarescu.YoutubeInvestigator --help
  flatpak run --command=yt-investigator-mcp io.github.misarescu.YoutubeInvestigator
  ```
  Pass `--filesystem=/path/to/imports:ro` to grant read-only access to a dedicated `IMPORT_ROOT` directory.
- **Linux portable archives (`.tar.gz`)**: extract `youtube-investigator-1.2.0-x86_64-unknown-linux-gnu.tar.gz` or `youtube-investigator-1.2.0-aarch64-unknown-linux-gnu.tar.gz` onto your `PATH`.
- **macOS (`.tar.gz`)**: extract `youtube-investigator-1.2.0-aarch64-apple-darwin.tar.gz` (Apple Silicon) or `youtube-investigator-1.2.0-x86_64-apple-darwin.tar.gz` (Intel) onto your `PATH`.
- **Windows (`.zip`)**: extract `youtube-investigator-1.2.0-x86_64-pc-windows-msvc.zip` and run `yt-investigator.exe` or `yt-investigator-mcp.exe`.
- **Python compatibility wheel**: `python -m pip install ./youtube_investigator-1.2.0-py3-none-any.whl` (preserves v0.1–v0.13 Python wrappers and the optional Whisper `media` extra).

Building from source requires Rust `1.89` or newer (`rust-version` in [Cargo.toml](../Cargo.toml), checked by CI's `rust-msrv` job). In `.github/workflows/release.yml`, releases are published only for tags; a manual `workflow_dispatch` run without a `tag` input acts as a dry run that builds and uploads every platform's artifacts without creating a release.

## Read-only local HTTP API

Run the optional unauthenticated read-only API on loopback only — never expose it to other users or networks. For multi-agent or remote access, use the [authenticated Streamable HTTP MCP service](remote.md) (`yt-investigator remote`).

```sh
# Standalone Rust binary (always binds 127.0.0.1)
yt-investigator api --port 8000

# Python compatibility wrapper
uvicorn youtube_investigator.api:create_app --factory --host 127.0.0.1 --port 8000 --no-access-log
```

Endpoints (all bound to `localhost` / `127.0.0.1`):
- `GET /videos`: `query`, `channel_id` (`UC…` or `@handle`), `limit` (1–50, default 10), `page_token`, `published_after`, `published_before`
- `GET /metadata?video=abcdefghijk`
- `GET /search`: `query`, `video`, `limit` (1–100, default 20), `offset` (default 0), `channel`, `language`, `source_id`, `match` (`all`|`any`|`phrase`), `word_mode` (`exact`|`prefix`|`romanian`|`substring`), `accent_insensitive`, `case_sensitive` (repeatable `alternatives` is supported by the Python FastAPI wrapper only)
- `GET /context`: `source_id`, `start`, `end`, `limit` (1–100, default 100), `offset` (default 0)
- `GET /evidence/{evidence_id}`

The Python FastAPI wrapper also exposes `/openapi.json`, which the standalone Rust binary does not serve. Since v1.2 neither runtime serves `/docs` or `/redoc`.

The API has no credentials, so it refuses what a web page could send: a `Host` other than `127.0.0.1` or `localhost` gets 400 (this stops DNS rebinding), and a request with an `Origin` header, or with `Sec-Fetch-Site` other than `same-origin` or `none`, gets 403. Command-line clients send neither header and are unaffected. A script running in a browser page cannot call this API, by design. Any local process still can, so do not run it on a machine shared with users who must not read the index.

## Docker

The multi-stage [Dockerfile](../Dockerfile) builds the standalone Rust binaries (`yt-investigator`, including `yt-investigator mcp`, and `yt-investigator-mcp`) with `cargo build --release --locked --bins` and runs as non-root UID `10001`. The default core image (`WITH_MEDIA=0`) is minimal `debian:trixie-slim` with no Python runtime. Build with `--build-arg WITH_MEDIA=1` for FFmpeg and Faster-Whisper, mount authorized files read-only at `/imports` and a local model at `/model` (`WHISPER_MODEL=/model`), and use a separate `/data` volume per investigation. Inside a `WITH_MEDIA=1` container, `/usr/local/bin/yt-investigator` is the Rust binary (use it to queue jobs via `submit-job`/`acquire-audio`, and run the Faster-Whisper worker with `python -c "from youtube_investigator.cli import main; raise SystemExit(main())" worker`).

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
- Media & worker: `WHISPER_MODEL=tiny`, `MAX_MEDIA_BYTES=268435456` (256 MiB), `MAX_MEDIA_SECONDS=3600`, `DECODE_TIMEOUT=120`, `MAX_QUEUED_JOBS=1000`
- Provider: `YOUTUBE_CACHE_SECONDS=300`, `YOUTUBE_REQUESTS_PER_MINUTE=30`, `DISCOVERY_DAILY_BUDGET=100` (OAuth responses bypass cache)
- MCP, remote & audit: `MCP_PROFILE=complete`, `MCP_TEXT_CONTENT=compact`, `READER_POOL_SIZE=4` (`8` in remote mode), `READ_TIMEOUT=30` seconds per pooled read (`10` in remote mode), `REMOTE_PORT=8765`, `REMOTE_WAL=false`, `AUDIT_CALLS=false`, `ACTOR_REQUESTS_PER_MINUTE=0`

On POSIX systems a database created by v1.2 or later is readable by its owner only (mode `0600`, including its journal and WAL files). An existing database keeps its mode, so tighten older files and the directory yourself (`chmod 600` and `chmod 700`). On Windows, access follows the directory's ACL.

Back up existing databases with SQLite's backup API before upgrading. Opening an older database (schemas 0–11) performs a one-way transactional upgrade to schema 12 without altering existing source hashes or citations. To roll back, stop all clients and restore the pre-upgrade backup with the previous executable.

## Release checks

```sh
cargo test --offline --locked
cargo build --release --offline --locked --bins
sh scripts/check.sh   # pytest (including Rust parity when built), unittest, Ruff, offline examples
sh scripts/matrix.sh  # isolated Linux core checks across Python 3.11–3.15
sh scripts/images.sh  # offline core and media container checks
python scripts/audit.py  # locked crates and wheels against OSV (needs network; sends names and versions only)
```

CI (`.github/workflows/checks.yml`) also checks Rust `1.89.0` (`rust-msrv`) and builds the Docker images with an empty `DOCKER_CONFIG` for anonymous base-image pulls. See [ARCHITECTURE.md](../ARCHITECTURE.md#release-and-rollback) for dependency locks, scanning, and recovery.
