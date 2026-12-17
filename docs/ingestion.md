# Local imports, transcription and audio archives

All file imports are confined to `IMPORT_ROOT` (the CLI defaults to the current working directory for `ingest` and `ingest-batch` only — `submit-job` requires `IMPORT_ROOT` explicitly; omit `IMPORT_ROOT` to disable MCP file access). Pass relative paths without traversal or symlinks. No URL is ever fetched as media, and no raw media bytes are persisted in SQLite.

## Transcript formats

Use UTF-8. Each segment is limited to 20,000 characters, with finite numeric `0 <= start < end` in seconds. Equal-start cues are all retained in input order and counted in `duplicate_starts`. Malformed or empty cues fail the entire import atomically.

```sh
yt-investigator ingest abcdefghijk example.json \
  --origin 'Synthetic JSON example' --language en \
  --channel 'Example Channel' --title 'Example Video'
```

- **JSON**: an array of segments or `{"chapters": [...], "segments": [...]}`. Each segment supports optional `speaker`, `language`, and `confidence` (0–1). Chapters require up to 100 entries with strictly increasing nonnegative `start` and nonblank `title` (≤256 chars), stored separately from speech and excluded from transcript search.
- **SRT / WebVTT**: SRT uses `HH:MM:SS,mmm`; WebVTT uses a `WEBVTT` header, a blank line, and `MM:SS.mmm` or `HH:MM:SS.mmm`. Cue IDs, VTT settings, `NOTE`/`STYLE`/`REGION` blocks, multiline text, and leading `<v Speaker>` tags are supported. Original markup stays intact.
- **YouTube "Show transcript" TXT**: `.txt` automatically detects YouTube panel copy-pastes — standalone timestamp lines (`0:00\nText`), inline lines (`0:00 Text`), standalone spoken-label lines (`0:10\n10 seconds\nText`), and raw browser clipboard dumps with UI headers (`Transcript`, `Search transcript`, plus Romanian, French, German, and Spanish variants), glued cues (`0:033 secondsText`, `1:091 minute, 9 secondsText`), singular spoken labels (`1 second`, `1 minute`, `1 hour`, and localized equivalents) preserving leading `s`/`S` cue text (e.g. `3:013 minutes, 1 secondson image` keeps `son image`), and `"Chapter N: Title"` headings (EN/RO/FR/DE/ES variants, parsed into `chapters`). Each cue ends at the next strictly greater start; the final cue ends at `--duration` if supplied or `last_start + 1s` otherwise. Optional `[lang:xx]` prefixes set per-segment language tags while preserving original text. Unrecognized timestamped text fails visibly instead of collapsing into one segment. See [raw panel fixtures](../tests/fixtures/raw_panel/README.md) for synthetic cases.
- **Plain untimed TXT**: requires `--duration SECONDS` and produces a single `[0, duration)` segment with no word-level timing.

### Metadata, mixed languages and expiry

- Supply `--channel`, `--title`, and `--published-at` (or the matching MCP parameters) on local imports to store metadata with **no automatic expiry**.
- Set `enrich=true` (`--enrich`) to fetch `channel`, `title`, and `published_at` from the configured provider. By default, enriched local imports carry a 25-day refresh reminder and 30-day expiry; pass `no_expiry=true` (`--no-expiry`) on local imports to opt out (live `youtube_captions` always enforce the 30-day API deadline).
- For mixed-language recordings (for example French and Polish), pass `languages=["fr", "pl"]` (CLI `--languages fr,pl`) so searches filtered by either `language="fr"` or `language="pl"` match the source. For already-indexed sources, call `set_source_languages` (MCP) or `yt-investigator set-languages SOURCE_ID fr pl` to attach multi-language tags without changing `source_id` or citations.

### Bulk local intake

Import 1–100 local files under `IMPORT_ROOT` in one call using `ingest_batch` (MCP) or `yt-investigator ingest-batch` (CLI). Supply either explicit `items` (each supporting `video`, `file`, `origin`, `language`, `languages`, `channel`, `title`, `published_at`, `duration`, `chapters`, `enrich`, `no_expiry`) or `files` whose filename stems are 11-character YouTube video IDs:

```sh
yt-investigator ingest-batch '{
  "origin": "Authorized panel transcripts",
  "channel": "Example Channel",
  "language": "en",
  "items": [
    {"video": "abcdefghijk", "file": "ep1.txt", "chapters": [{"start": 0, "title": "Intro"}]},
    {"video": "bbbbbbbbbbb", "file": "ep2.txt", "languages": ["fr", "pl"]}
  ]
}'
```

Each file is imported atomically; per-item successes, duplicates, and errors are reported in `results` (set `stop_on_error: true` to halt on the first failure).

## Local transcription (Faster-Whisper)

The Rust worker handles authorization, decoding, job limits, validation and storage. For inference only, it starts an isolated Python binding to Faster-Whisper. No inference packages are needed for transcript imports, caption tracks, search or MCP. Use Linux or macOS with FFmpeg supporting the seekable `fd` protocol and a trusted local CTranslate2 model directory containing `model.bin` and `tokenizer.json`. The worker never downloads models. Provision the directory separately and mount it read-only.

```sh
python3.12 -m venv .venv
.venv/bin/python3 -m pip install 'faster-whisper==1.2.1'
export PATH="$PWD/.venv/bin:$PATH"
export WHISPER_MODEL="$PWD/models/tiny" IMPORT_ROOT="$PWD/imports"
ffmpeg -hide_banner -protocols | grep -w fd
```

Use a fresh virtual environment containing only inference dependencies. The worker resolves `python3` and `ffmpeg` using absolute directories on the operator's `PATH`. Keep writable import roots off that path. The optional [Docker image](deployment.md#docker) supplies both tools.

The worker accepts WAV, MP3, FLAC, OGG, AAC, MP4, M4A, MOV, WebM and MKV files. For both local jobs and owner archives, FFmpeg reads an open file descriptor and decodes only the first audio stream. That stream must use a supported codec. The decoder allowlist covers integer PCM (8, 16, 24 or 32 bits), floating-point PCM (32 or 64 bits), G.711 A-law and μ-law, MP3, FLAC, Vorbis, Opus, AAC, ALAC, AC-3 and E-AC-3. For example, an MP4 with AAC audio works even with video decoding disabled. A WAV with ADPCM audio fails the job.

Inference runs locally on CPU (`int8`), never uploads media, and produces model-estimated timestamps. Omit `--language` for automatic detection or use a multilingual model for non-English audio.

## Background transcription queue

Set the same `IMPORT_ROOT`, `EVIDENCE_DB` and `WHISPER_MODEL` for submission and execution. Start `yt-investigator worker` separately to watch the queue, or use `--once` to process at most one waiting job. The worker reports how many attempts it started. Read the job status to check success.

```sh
yt-investigator submit-job VIDEO_ID recording.mp4 --origin 'Authorized original recording' --language en
yt-investigator worker --once
yt-investigator jobs --state completed --limit 10
yt-investigator job-status JOB_ID
```

Use `yt-investigator cancel-job JOB_ID` to stop queued or running work and `yt-investigator retry-job JOB_ID` after correcting a failure. Resource controls:

| Variable | Default | Purpose |
| --- | ---: | --- |
| `WORKER_CONCURRENCY` | `1` | Parallel worker children (1–8) |
| `WORKER_NICE` | `10` | POSIX scheduling nice level (0–19, lower CPU priority) |
| `WHISPER_CPU_THREADS` | `2` | CTranslate2 / OpenMP threads per worker (1–32) |
| `FFMPEG_THREADS` | `1` | FFmpeg decode threads (1–16) |
| `JOB_CPU_SECONDS` | `0` | Optional `RLIMIT_CPU` cap in seconds (0–86400; 0 disables) |
| `JOB_TIMEOUT` | `1800` | Wall-clock job timeout in seconds (1–86400) |
| `JOB_MEMORY_MB` | `4096` | Linux `RLIMIT_AS` / macOS sampled RSS cap in MiB (128–131072) |
| `DECODE_TIMEOUT` | `120` | FFmpeg decode timeout in seconds (1–600) |
| `MAX_QUEUED_JOBS` | `1000` | Distinct waiting worker attempts (1–100000) |

See [job sharing](job-sharing.md) for multi-agent deduplication and priorities.

## Rights-holder owner audio archive

For authorized captionless videos, a publisher can mount a read-only local archive via `AUDIO_ARCHIVE_ROOT` (separate from `IMPORT_ROOT`) with one UTF-8 JSON catalog file per video at `catalog/VIDEO_ID.json` (≤16 KiB):

```json
{
  "video_id": "abcdefghijk",
  "file": "masters/hearing.mp4",
  "origin": "Fictional publisher, final upload master",
  "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
  "authorized": true,
  "alignment": "same_timeline",
  "video_duration_ms": 612340
}
```

The worker verifies the exact video ID, file SHA-256, `authorized: true`, `alignment: "same_timeline"`, and decoded duration within 50 ms of `video_duration_ms` before saving. No YouTube audio is ever downloaded, and no automatic fallback occurs after a caption failure.

```sh
export AUDIO_ARCHIVE_ROOT=/mnt/owner-archive WHISPER_MODEL="$PWD/models/tiny" EVIDENCE_DB="$PWD/archive.sqlite3"
yt-investigator acquire-audio VIDEO_ID --confirm --language en
yt-investigator worker --once
```

For an offline check, use a temporary workspace and a synthetic recording with an authorized archive entry. Confirm that `job-status` returns a completed source, then use `yt-investigator search TERM` and `yt-investigator evidence SOURCE_ID:1` to check the original text, model revision, archive digest and timestamps. Keep all media and output private.
