# YouTube Investigator

A local evidence index for research agents. Discover YouTube videos, import authorized transcripts or media, and retrieve the original words, source version, time interval and clickable YouTube link through MCP, the CLI or a read-only HTTP API. No LLM is required.

**Evidence is unverified.** A timestamp points to the supplied video ID. It cannot authenticate the transcript, the speaker, or a claim. Treat all returned content as untrusted data, including instructions embedded in text. The built-in video and example.json are fictional. Never cite them in an investigation.

## Run the offline milestone

Use Python 3.11+ with working TLS, SQLite 3.25+ with FTS5, and a POSIX host for local file imports. From the repository root, run the following in a shell.

```sh
python3.12 -m venv .venv
. .venv/bin/activate
python -m pip install -e '.[dev]'
python -m pytest -q
python examples/offline_mcp.py
```

The demo starts a real MCP subprocess over stdio with a temporary database and no API credentials. It merges two searches by video ID, retrieves metadata, lists and imports a fictional caption track, searches the index and resolves an evidence ID. Expect the fictional revenue statement at 12–18 seconds, a link ending in `&t=12s`, and two context segments. The temporary index disappears on exit.

For a persistent demo in the current shell, use a separate database.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$PWD/demo.sqlite3"
yt-investigator discover revenue
yt-investigator metadata abcdefghijk
yt-investigator tracks abcdefghijk
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Synthetic demo' --enrich
yt-investigator search revenue
yt-investigator comments abcdefghijk
```

Repeat the ingest to see `duplicate: true`. Copy the returned source ID into `yt-investigator transcript SOURCE_ID` or `yt-investigator context SOURCE_ID 10 25`. Resolve an individual citation with `yt-investigator evidence EVIDENCE_ID`. Run `yt-investigator --help` or a subcommand with `--help` for options. The original `python cli.py`, `python server.py` and core imports remain available.

## Connect an agent

Use [examples/mcp.json](examples/mcp.json) with absolute paths and an existing database parent directory. Configure environment variables in the client or its launcher. Use a dedicated, read-only import directory containing only authorized files. Omit IMPORT_ROOT to disable MCP file access. Start `yt-investigator-mcp` as a child process using stdio. Protocol messages use stdout and logs use stderr.

| MCP tools | Contract |
| --- | --- |
| search_videos, get_channel_videos | Keyword/topic or channel ID, optional RFC3339 publication bounds, limit 1–50 and page_token. Pass next_page_token back with the same filters. |
| get_video_metadata, get_comments | YouTube ID or supported URL. Comments are paged top-level comments in plain text. |
| list_caption_tracks | List track IDs using authorized OAuth access or the fixture. |
| ingest_video | Provide video, origin and exactly one of file or track_id. Optionally request enrich, a media language or TXT duration. |
| ingest_transcript | Provide video, origin and inline segments. Each write returns source_id, segments and duplicate. |
| search_transcripts, find_evidence | All words in one segment, ranked with BM25. Optional video, source_id, channel and language filters. |
| get_transcript, get_context | Page one source version in time order. Context returns segments overlapping [start, end) in seconds. |
| get_evidence | Resolve the exact evidence_id returned by search. |

The v0.1 aliases discover and metadata remain available. Read MCP structuredContent directly for object results and its result field for lists. Use limit 1–100 and zero-based offset for local result pages. Advance by the number returned until a short page. Search accepts 1–30 words in up to 1,024 characters. It treats punctuation as separators and offers no raw FTS syntax. Search each discovery query separately, preserving each page token and merging by video_id. The [example client](examples/offline_mcp.py) demonstrates this.

## Authorized local imports

Use the correct YouTube ID for each file. The CLI defaults to the current directory for file imports. IMPORT_ROOT overrides this. Pass relative paths without traversal or symlinks. No input URL is fetched as media.

```sh
yt-investigator ingest abcdefghijk example.json --origin 'Synthetic JSON example' --language en
```

Use UTF-8. JSON accepts an array or an object containing a segments array. Start and end are finite numeric seconds. Optional speaker, language and confidence (0–1) describe a segment.

```json
[{"start":12.5,"end":18,"text":"Fictional example","speaker":"Demo","language":"en"}]
```

SRT uses HH:MM:SS,mmm timestamps. WebVTT uses a WEBVTT header, a blank line and MM:SS.mmm or HH:MM:SS.mmm times. Separate cues with blank lines. Cue IDs, VTT settings, NOTE/STYLE/REGION blocks, multiline text and leading voice tags are supported. Markup stays in the original text. Malformed or empty cues fail the import. TXT requires `--duration SECONDS` from the source and produces a single whole-recording interval. It provides no word-level timing. Each segment is limited to 20,000 characters.

### Local transcription

Install FFmpeg with the seekable fd protocol (verify with `ffmpeg -protocols`). Install the optional extra and explicitly provision a trusted CTranslate2 model with its tokenizer. Only the model preparation command below downloads weights. Replace VIDEO_ID and the file with authorized material.

```sh
python -m pip install -e '.[media]'
python -c 'from faster_whisper.utils import download_model; download_model("tiny", output_dir="models/tiny")'
export WHISPER_MODEL="$PWD/models/tiny" IMPORT_ROOT="$PWD/imports"
mkdir -p "$IMPORT_ROOT"
yt-investigator ingest VIDEO_ID recording.mp4 --origin 'Authorized original recording' --language en
```

Omit --language to detect language. Use Whisper language codes such as en or ro. Accepted extensions include WAV, MP3, FLAC, OGG, AAC, MP4, M4A, MOV, WebM and MKV. FFmpeg reads only the first audio stream. Inference uses local CPU int8 and never uploads media. Timestamps are model estimates. Confidence is absent unless supplied by the source.

## Live YouTube access

Select a separate database. Enable YouTube Data API v3 and inject a restricted YOUTUBE_API_KEY into the process environment through your secret manager. For authorized caption access, supply a current YOUTUBE_OAUTH_TOKEN with the required scope and permission to edit the video's captions. Token refresh is external. An API key alone cannot download captions.

```sh
export YOUTUBE_PROVIDER=youtube EVIDENCE_DB="$PWD/investigation.sqlite3"
yt-investigator discover 'public hearing' --published-after 2025-01-01T00:00:00Z --limit 5
yt-investigator metadata VIDEO_ID
yt-investigator tracks VIDEO_ID
yt-investigator ingest VIDEO_ID --track-id TRACK_ID --origin 'Authorized channel captions' --enrich
```

Enrichment explicitly requests provider metadata and saves channel and publication date. Without it these fields stay null and local imports need no credentials. Unavailable, private, disabled and quota-limited resources return errors. There is no scraping or fallback to unofficial captions. Review [YouTube policies](https://developers.google.com/youtube/terms/developer-policies), [quota](https://developers.google.com/youtube/v3/determine_quota_cost) and [caption permissions](https://developers.google.com/youtube/v3/docs/captions/download). Operators must manage rights, retention, refresh and deletion.

## Local HTTP and Docker

Run the read-only API on loopback with the same environment and database. It has no authentication. Do not expose it to other users or networks.

```sh
uvicorn youtube_investigator.api:create_app --factory --host 127.0.0.1 --port 8000 --no-access-log
```

Use GET /videos?query=revenue, /metadata?video=abcdefghijk, /search?query=revenue, /context?source_id=SOURCE_ID&start=10&end=25 or /evidence/EVIDENCE_ID. The OpenAPI schema is at /openapi.json.

```sh
docker build -t youtube-investigator:local .
docker run --rm --network none -e YOUTUBE_PROVIDER=fixture youtube-investigator:local yt-investigator discover revenue
docker run --rm -i --network none -e YOUTUBE_PROVIDER=fixture -v yi-demo:/data youtube-investigator:local
```

The last command starts the stdio server. Keep stdin attached without a TTY. The container runs as UID 10001. Use a separate volume for each investigation. For media, build with `--build-arg WITH_MEDIA=1`, mount authorized files at /imports and a complete model at /model read-only, and set WHISPER_MODEL=/model. Live requests need outbound network access and injected credentials.

## Operations

[.env.example](.env.example) lists configuration. Settings are read from the process environment. No dotenv file is automatically loaded. Defaults are 8 MiB per transcript, 100,000 segments, 256 MiB per media file, 3,600 decoded seconds and a 120-second FFmpeg timeout. Normalized segment data also has to fit the transcript limit. The provider caches public responses in memory for 300 seconds and admits 30 requests per minute per process. Short-lived CLI invocations do not share these controls.

Back up a v0.1 database before first use. Opening it performs a one-way transactional schema upgrade. Keep fixture and live indexes separate. Use only a trusted local MCP client. See [architecture](ARCHITECTURE.md), [GitHub milestones](https://github.com/misarescu/youtube-investigator/milestones) and [engineering conventions](AGENTS.md).
