# Deployment, packages, HTTP API and Docker

## Platform packages (v1.0)

Download release assets from [GitHub Releases](https://github.com/misarescu/youtube-investigator/releases/tag/v1.0) and verify them against `SHA256SUMS` before installing (`shasum -a 256 -c SHA256SUMS` on macOS, `sha256sum -c SHA256SUMS` on Linux, or `Get-FileHash` on Windows):

- **Debian / Ubuntu (`.deb`)**: `sudo apt install ./youtube-investigator_1.1.0-1_amd64.deb` (or `youtube-investigator_1.1.0-1_arm64.deb`)
- **Fedora / RHEL / openSUSE (`.rpm`)**: `sudo dnf install ./youtube-investigator-1.1.0-1.x86_64.rpm` (or `youtube-investigator-1.1.0-1.aarch64.rpm`)
- **Flatpak (Linux `x86_64` or `aarch64`)**:
  ```sh
  flatpak install --user ./youtube-investigator-1.1.0-x86_64.flatpak   # or -aarch64.flatpak
  flatpak run io.github.misarescu.YoutubeInvestigator --help
  flatpak run --command=yt-investigator-mcp io.github.misarescu.YoutubeInvestigator
  ```
  Pass `--filesystem=/path/to/imports:ro` to grant read-only access to a dedicated `IMPORT_ROOT` directory.
- **Linux portable archives (`.tar.gz`)**: extract `youtube-investigator-1.1.0-x86_64-unknown-linux-gnu.tar.gz` or `youtube-investigator-1.1.0-aarch64-unknown-linux-gnu.tar.gz` onto your `PATH`.
- **macOS (`.tar.gz`)**: extract `youtube-investigator-1.1.0-aarch64-apple-darwin.tar.gz` (Apple Silicon) or `youtube-investigator-1.1.0-x86_64-apple-darwin.tar.gz` (Intel) onto your `PATH`.
- **Windows (`.zip`)**: extract `youtube-investigator-1.1.0-x86_64-pc-windows-msvc.zip` and run `yt-investigator.exe` or `yt-investigator-mcp.exe`.
- **Python compatibility wheel**: `python -m pip install ./youtube_investigator-1.1.0-py3-none-any.whl` (preserves v0.1–v0.13 Python wrappers and the optional Whisper `media` extra).

## Read-only local HTTP API

Run the optional unauthenticated read-only API on loopback only — never expose it to other users or networks. For multi-agent or remote access, use the [authenticated Streamable HTTP MCP service](remote.md) (`yt-investigator remote`).

```sh
# Standalone Rust binary (v1.0)
yt-investigator api --host 127.0.0.1 --port 8000

# Python compatibility wrapper
uvicorn youtube_investigator.api:create_app --factory --host 127.0.0.1 --port 8000 --no-access-log
```

Endpoints: `GET /videos?query=revenue` (or `channel_id=@handle`), `/metadata?video=abcdefghijk`, `/search?query=revenue`, `/context?source_id=SOURCE_ID&start=10&end=25`, `/evidence/EVIDENCE_ID`, and `/openapi.json`.

## Docker

The multi-stage [Dockerfile](../Dockerfile) builds the standalone Rust binaries (`yt-investigator` and `yt-investigator-mcp`) with `cargo build --release --locked --bins` and runs as non-root UID `10001`. The default core image (`WITH_MEDIA=0`) is minimal `debian:trixie-slim` with no Python runtime. Build with `--build-arg WITH_MEDIA=1` for FFmpeg and Faster-Whisper, mount authorized files read-only at `/imports` and a local model at `/model` (`WHISPER_MODEL=/model`), and use a separate `/data` volume per investigation.

```sh
docker build -t youtube-investigator:local .
docker run --rm --network none -e YOUTUBE_PROVIDER=fixture youtube-investigator:local yt-investigator discover revenue
docker run --rm -i --network none -e YOUTUBE_PROVIDER=fixture -v yi-demo:/data youtube-investigator:local
```

Keep stdin attached without a TTY for stdio MCP. Live YouTube requests require outbound network access and injected credentials.

## Configuration and upgrades

Settings are read from the process environment (see [.env.example](../.env.example); no `.env` file is auto-loaded). Key defaults:

- Transcripts: `MAX_TRANSCRIPT_BYTES=8388608` (8 MiB), `MAX_SEGMENTS=100000`
- Media: `MAX_MEDIA_BYTES=268435456` (256 MiB), `MAX_MEDIA_SECONDS=3600`, `DECODE_TIMEOUT=120`
- Provider: `YOUTUBE_CACHE_SECONDS=300`, `YOUTUBE_REQUESTS_PER_MINUTE=30`, `DISCOVERY_DAILY_BUDGET=100` (OAuth responses bypass cache)
- MCP & concurrency: `MCP_PROFILE=complete`, `MCP_TEXT_CONTENT=compact`, `READER_POOL_SIZE=4` (`8` in remote mode), `REMOTE_WAL=false`

Back up existing databases with SQLite's backup API before upgrading. Opening an older database (schemas 0–11) performs a one-way transactional upgrade to schema 12 without altering existing source hashes or citations. To roll back, stop all clients and restore the pre-upgrade backup with the previous executable.

## Release checks

```sh
sh scripts/check.sh   # pytest, unittest, Ruff, offline MCP & fixture caption smoke
sh scripts/matrix.sh  # isolated Linux core checks across Python 3.11–3.15
sh scripts/images.sh  # offline core and media container checks
```

See [ARCHITECTURE.md](../ARCHITECTURE.md#release-and-rollback) for dependency locks, scanning, and recovery.
