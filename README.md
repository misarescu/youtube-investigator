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

## Multi-agent workspace in v0.12

Use a separate local database for each group allowed to access the same evidence. Back up before opening an existing index. The earlier commands and stdio tools remain available. Try this in the persistent fixture shell above:

```sh
yt-investigator investigate '{"discovery":["revenue"],"authorized_tracks":{"abcdefghijk":"demo-en"},"origin":"Synthetic demo","search":{"query":"revenue","save":true}}'
yt-investigator research-results '{"query":"revenue","format":"compact","max_tokens":500}'
yt-investigator coordinate '{"action":"create","title":"Check synthetic revenue statements"}'
yt-investigator events '{"after":0,"limit":10}'
```

These CLI commands accept one JSON request or `-` for stdin (256 KiB limit). Prefer stdin for sensitive values. In MCP use the underscore spelling and wrap the object in `{"request": …}`. Set `MCP_PROFILE=essential` for six tools, `research` for investigation and analysis, or `complete` (default) for legacy tools and administration. Set `MCP_TEXT_CONTENT=compact` or `omit` to avoid sending a duplicate pretty-printed text copy alongside `structuredContent`. Profiles reduce advertised schemas, **not** access controls. Use the [authenticated service](docs/remote.md) (with `REMOTE_WAL=true` and `READER_POOL_SIZE`) for concurrent or remote agents. Do not expose the read-only local HTTP API.

- [Search, workflow and review](docs/workspace.md) · [Task coordination](docs/coordination.md) · [Shared requests](docs/shared-provider.md) · [Transcription queue](docs/job-sharing.md)
- [Local semantic search](docs/semantic.md) · [Candidate analysis](docs/analysis.md) · [Anonymous speakers](docs/speakers.md)
- [Monitoring](docs/monitor.md) · [Reports and audits](docs/reports.md) · [Offline benchmark](docs/benchmark.md) · [Maintenance](docs/maintenance.md) · [Portable contracts](docs/contracts.md)

For large groups, use the shared service on local storage. With write-ahead logging enabled, 100 authenticated clients searching 10 million synthetic passages sustained 100 requests per second. Targeted searches took 13.4 ms at p95 and citation lookups took 8.9 ms. Bursts of 100 simultaneous calls took about 286 ms at p95. See the [benchmark](docs/benchmark.md) for reproduction steps, response sizes and the limits of this in-process measurement.

## Connect an agent

Use [examples/mcp.json](examples/mcp.json) with absolute paths and an existing database parent directory. Configure environment variables in the client or its launcher. Use a dedicated, read-only import directory containing only authorized files. Omit IMPORT_ROOT to disable MCP file access. Start `yt-investigator-mcp` as a child process using stdio. Protocol messages use stdout and logs use stderr.

| MCP tools | Contract |
| --- | --- |
| search_videos, get_channel_videos | Keyword/topic or channel ID (`UC…`) / `@handle`, optional RFC3339 publication bounds, limit 1–50 and page_token. Pass next_page_token back with the same filters. Under `YOUTUBE_PROVIDER=fixture`, only synthetic channel `UC0000000000000000000000` (`@SyntheticResearchChannel`) exists. |
| start_investigation | Save 1–20 distinct queries, optional channel and publication filters, page_size (1–50) and daily_budget. Returns an investigation_id before any API call. |
| resume_investigation | Attempt one page for the saved ID. Check state, message and retry_after before calling again. |
| investigation_status | Inspect per-query progress, daily counters and a page of merged video IDs with their matching queries. |
| get_video_metadata, get_comments | YouTube ID or supported URL. Comments are paged top-level comments in plain text. Note: `contentDetails.caption` can report `"false"` even when transcripts exist in the YouTube panel. |
| list_caption_tracks | List track IDs using authorized OAuth access or the fixture. |
| ingest_video, ingest_batch | Provide video, origin and exactly one of file or track_id (or batch `items`/`files` under IMPORT_ROOT, with optional per-item `chapters`, `languages`, `channel`, `title`, `published_at`, `no_expiry`). Supports JSON, SRT, VTT, YouTube Show transcript TXT (including raw clipboard glued format and `Chapter N:` headings), plain TXT and media. |
| ingest_transcript | Provide video, origin and inline segments. Optional chapters, `language`/`languages`, caller-supplied `channel`/`title`/`published_at`, or `enrich=true` (with optional `no_expiry=true` on local imports). |
| list_languages | Count active indexed segments by language tag (including multi-language sources and per-segment tags). Optionally filter by video or source_id. |
| search_transcripts, find_evidence | Search a query and optional phrase-matched alternatives. Choose match (`all`, `any`, or `phrase`), word_mode (`exact`, `prefix`, `substring`, or `romanian`), `accent_insensitive=true`, and `case_sensitive=true`. Optional video, source_id, channel and language filters. |
| get_transcript, get_context | Page one source version in time order. Context returns segments overlapping [start, end) in seconds. |
| get_evidence | Resolve the exact evidence_id returned by search. |
| list_sources, get_source | Inspect active versions, chapter headings and deadlines. Filter by video, source_id, extraction_method, added_after and added_before. |
| refresh_source | Fetch the authorized caption track or enriched metadata again. Requires the original provider and permissions. |
| delete_source, expire_sources | Delete one source_id with confirm=true, or preview a batch of expired IDs. Applying expiry requires dry_run=false. |
| submit_job, job_status, list_jobs | Queue authorized local media with video, file, origin and optional language. Track a job_id or page by state. |
| acquire_audio | Queue a rights-holder archive recording by video ID or supported URL with confirm=true and optional language. Requires AUDIO_ARCHIVE_ROOT. |
| cancel_job, retry_job | Cancel queued or running work, or explicitly retry a failed job with the same input. |

The v0.1 aliases discover and metadata remain available. Read MCP structuredContent directly for object results and its result field for lists. Use limit 1–100 and zero-based offset for local result pages. Advance by the number returned until a short page. Search accepts 1–30 words in up to 1,024 characters. It treats punctuation as separators and offers no raw FTS syntax. The [example client](examples/offline_mcp.py) demonstrates one-off searches with client-side merging.

### Find words across captions

By default, each result must contain all query words as whole words in one segment (`match="all"`). Use `match="phrase"` to match the primary query and all alternatives as adjacent phrases. With `match="any"`, a standalone query returns segments containing at least one word; when `alternatives` are also provided, both the primary query and each alternative match as adjacent phrases so multilingual multi-word topics (`"far right"` + `["extrême droite", "extremă dreaptă"]`) never split into stray single words. English possessives like `"Anthropic's"` strip `'s` rather than emitting a lone `"s"` token. Set `case_sensitive=true` (CLI `--case-sensitive`) for short all-caps acronyms like `AI` or `IA` to avoid matching lowercase words (e.g. French `j'ai`, Romanian `ai`). Boolean `OR` in query text is rejected with a hint; empty queries return a friendly error. Use `get_context` around a hit to read adjacent captions. The search never combines separate cues into a quote.

For example, pass these arguments to `find_evidence` to find either term in Romanian-language segments.

```json
{"query":"asistent raport","match":"any","word_mode":"romanian","language":"ro","accent_insensitive":true}
```

- `word_mode="exact"` uses SQLite's case and diacritic handling (add `case_sensitive=true` for exact-case acronyms). Use `prefix` to match the beginning of each word.
- `romanian` checks the spelling in the original segment after expanding common noun forms. It matches `primărie` with `primăria` and `primării`, `dizabilitate` with `dizabilități`, and `asistent` with `asistenți`. A search for `primar` includes `primarii` and excludes `primării`. **Recommended for real Romanian transcripts and auto-captions:** pass `accent_insensitive=true` (CLI `--accent-insensitive`) to fold diacritics so mixed spellings like `dreaptă`/`dreapta`, `primărie`/`primarie`, and `dizabilități`/`dizabilitati` all match. Use the independent `language` filter to restrict results to Romanian.
- `substring` finds text inside a longer string, for example `予算` in `政府の予算案`. It ignores case and recognizes canonically equivalent Unicode spellings. Accents remain significant unless `accent_insensitive=true` is set. It scans passages in index order and can be slower than the BM25-ranked modes. Narrow by source or video when possible.
- An unknown, deleted or expired `source_id` returns an error on transcript, context, inventory and search reads (HTTP 404). An active source with no hits or an exhausted page returns an empty list.

With the persistent demo above, the first command returns both synthetic cues and the second returns just the forecast.

```sh
yt-investigator search 'revenue forecast' --match any
yt-investigator search fore --word-mode prefix
```

### Search in multiple languages

The index accepts UTF-8 transcripts in any script. Language tags are optional. Use two or three letters with up to four hyphenated subtags, for example `ar`, `fil`, `pt-BR` or `zh-Hant-TW`. For mixed-language videos (e.g. French and Polish audio), pass `languages=["fr", "pl"]` (CLI `--languages fr,pl`) so either `language="fr"` or `language="pl"` matches the source, or prefix individual TXT cues with `[lang:fr]` / `[lang:pl]` (or use per-segment `language` in JSON/inline imports). For authorized YouTube captions, use `list_caption_tracks` to see which tracks are available before importing. Note that `get_video_metadata`'s `contentDetails.caption` field can report `"false"` even when transcripts exist in the YouTube panel.

1. Call `list_languages` to see what is already indexed. It counts segments by lowercase tag. Segment tags override the source tag. A null tag means no language was supplied. This tool does no language detection.
2. Supply translations, spelling variants or inflections to `find_evidence` as `alternatives`. The agent chooses these terms. The server searches locally and returns each matching segment once, with its original text, language tag and citation.
3. Omit `language` to search across all tags, including untagged text. Filters ignore tag case and include more specific tags. For example, `pt` includes `pt-BR` and `pt-PT`, while `pt-BR` excludes `pt-PT`.

```json
{
  "query": "public budget",
  "alternatives": ["buget public", "presupuesto público", "الميزانية العامة", "公共预算", "公共予算"],
  "word_mode": "substring"
}
```

With the default `match="all"`, each hit must satisfy one complete query within a segment. Words can appear in any order. For example, “public” alone plus “presupuesto” alone does not satisfy either two-word query. The primary query and up to 29 alternatives share the same 30-word and 1,024-character limits. Split larger searches across calls and merge by evidence ID. Repeat `--alternative` on the CLI or `alternatives` in HTTP query parameters.

```sh
yt-investigator languages --video abcdefghijk
yt-investigator search venituri --alternative revenue --alternative ingresos
```

## Resume a discovery investigation

Use the same database and provider across restarts. This offline example requires the system IANA time zone database. Run it in a fresh shell with the virtual environment active.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$PWD/discovery.sqlite3"
plan=$(yt-investigator start-investigation revenue 'fictional hearing' --daily-budget 2)
id=$(printf '%s' "$plan" | python -c 'import json,sys; print(json.load(sys.stdin)["investigation_id"])')
yt-investigator resume-investigation "$id"
yt-investigator resume-investigation "$id"
yt-investigator investigation-status "$id" --limit 10 --offset 0
```

Expect one fictional video matching both queries. Each resume advances the pending query with the fewest completed pages, breaking ties in input order. While state is `ready`, resume explicitly for another page. Once `complete`, page through the results in video ID order. Results can move between pages during discovery. Use the resulting IDs with metadata and authorized ingestion tools separately.

The [YouTube quota schedule](https://developers.google.com/youtube/v3/determine_quota_cost) assigns one search call per uncached page in a dedicated daily bucket. Each investigation defaults to 10 calls per Pacific day. Set DISCOVERY_DAILY_BUDGET for the shared cap across investigations in one database and provider (default 100). A lower cap takes effect immediately, increases wait until the next Pacific day. The fixture simulates charges separately. The shared counter includes one-off discovery but excludes other databases, metadata and captions. Allow for other users of the same Google project.

- For `budget_exhausted`, wait until midnight Pacific time. For `cooldown`, respect retry_after in seconds and check upstream quota before retrying. Failed requests can consume quota.
- For `running`, check status again. After an interrupted request, the two-minute lease must expire before another attempt. The original reservation remains charged.
- For `invalid_page_token`, start a new investigation. For `provider_error` or `access_denied`, check credentials, filters and connectivity before resuming. No automatic retries occur.

Saved investigations expire 30 days after creation. The next successful investigation operation removes expired plans, tokens and matches. An idle database needs operator cleanup. This expiry leaves independently imported evidence untouched. Protect queries, tokens, backups and database files as sensitive data.

## Authorized local imports

Use the correct YouTube ID for each file. The CLI defaults to the current directory for file imports. IMPORT_ROOT overrides this. Pass relative paths without traversal or symlinks. No input URL is fetched as media.

```sh
yt-investigator ingest abcdefghijk example.json --origin 'Synthetic JSON example' --language en
```

Use UTF-8. JSON accepts an array or an object containing a segments array. Start and end are finite numeric seconds with `0 <= start < end`. A final cue starting at the video duration has no remaining interval. Check the original timing before retrying. Optional speaker, language and confidence (0–1) describe a segment.

```json
{
  "chapters": [{"start":0,"title":"Introduction"}],
  "segments": [{"start":12.5,"end":18,"text":"Fictional example","speaker":"Demo","language":"en"}]
}
```

Supply up to 100 optional chapter headings in the JSON file or in either MCP ingest call. Use strictly increasing nonnegative starts and nonblank titles of up to 256 characters. Read them with `get_source` or `yt-investigator source SOURCE_ID`. They are stored separately from spoken evidence and excluded from transcript search. Changing headings creates a new source version.

Ingest receipts report `source_id`, segment count, `duplicate` for repeated imports and `duplicate_starts` for extra cues sharing a start time within the input. All simultaneous cues are retained in input order. The receipt also shows `channel`, `title` and `published_at`. Supply `--channel`, `--title` and `--published-at` (or the matching MCP parameters) on local imports to index metadata without triggering the 30-day API expiry, or set `enrich=true` (CLI `--enrich`) to fetch metadata from the provider (pass `no_expiry=true` / `--no-expiry` on local imports to opt out of automatic 30-day expiry; live `youtube_captions` always retain the 30-day API deadline). For multi-file local intake under `IMPORT_ROOT`, use `yt-investigator ingest-batch` or the MCP `ingest_batch` tool with explicit `items` (each item supports `video`, `file`, `origin`, `language`, `languages`, `channel`, `title`, `published_at`, `duration`, `chapters`, `enrich`, `no_expiry`) or `files` named `<VIDEO_ID>.<ext>`. Review [retention](#source-inventory-and-retention) before enabling enrichment. Ingest and refresh receipts include the UTC deadlines `refresh_after` and `expires_at`. Both are null for sources without automatic expiry.

Auto-captions can garble names, punctuation and meaning. Check the recording at the cited time before quoting it. Keep proposed corrections separate, or import an authorized reviewed transcript with a distinct origin. Search always returns the original wording from the selected version.

SRT uses HH:MM:SS,mmm timestamps. WebVTT uses a WEBVTT header, a blank line and MM:SS.mmm or HH:MM:SS.mmm times. Separate cues with blank lines. Cue IDs, VTT settings, NOTE/STYLE/REGION blocks, multiline text and leading voice tags are supported. Markup stays in the original text. Malformed or empty cues fail the import. `.txt` automatically detects YouTube "Show transcript" panel text — including standalone timestamp lines, inline `M:SS text` lines, and raw browser clipboard copy-pastes with `"Search transcript"` headers, glued `0:033 secondsText` / `1:091 minute, 9 secondsText` cues, and `"Chapter N: Title"` chapter lines (converted into source `chapters`). Each cue ends at the next strictly greater timestamp, and the final cue ends at `--duration` if supplied or `last_start + 1s` otherwise. Unrecognized timestamped text fails visibly instead of being stored as one segment. Plain untimed `.txt` still requires `--duration SECONDS` from the source and produces a single whole-recording interval. Each segment is limited to 20,000 characters.

### Local transcription

Install FFmpeg with the seekable fd protocol (verify with `ffmpeg -protocols`). Install the optional extra and explicitly provision a trusted CTranslate2 model with its tokenizer. Only the model preparation command below downloads weights. Replace VIDEO_ID and the file with authorized material.

```sh
python -m pip install -e '.[media]'
python -c 'from faster_whisper.utils import download_model; download_model("tiny", output_dir="models/tiny")'
export WHISPER_MODEL="$PWD/models/tiny" IMPORT_ROOT="$PWD/imports"
mkdir -p "$IMPORT_ROOT"
yt-investigator ingest VIDEO_ID recording.mp4 --origin 'Authorized original recording' --language en
```

Audio language support depends on the provisioned Whisper model. Use a multilingual model for non-English speech. Omit --language for detection or supply a model-supported code such as ar, es, hi, ja or ro. The adapter records one language per recording. For mixed-language material, inline and JSON imports allow individual segment tags. Accepted extensions include WAV, MP3, FLAC, OGG, AAC, MP4, M4A, MOV, WebM and MKV. FFmpeg reads only the first audio stream. Inference uses local CPU int8 and never uploads media. Timestamps are model estimates. Confidence is absent unless supplied by the source.

### Acquire audio for a video without usable captions

The first v0.4 acquisition interface is a **read-only owner archive** on a local POSIX filesystem. Use it when the publisher or rights holder has authorized local acquisition, transcription and indexing. Their publishing workflow can export a catalog that points to existing masters in place. Agents can then queue a discovered ID without staging each recording in IMPORT_ROOT. A public video, API key or caption token alone grants no audio access. This operation makes no YouTube requests and never runs automatically after a caption failure.

Set AUDIO_ARCHIVE_ROOT to a dedicated archive outside the checkout and separate from IMPORT_ROOT. Keep write access with the trusted publisher. Mount the same archive read-only for the CLI, MCP server and worker. If only using the archive, leave IMPORT_ROOT unset. Install the media extra, FFmpeg and a local model as above.

The publisher supplies one UTF-8 JSON file at `catalog/VIDEO_ID.json` under the archive root (16 KiB maximum). This fictional entry illustrates the fields. Replace the illustrative digest with the lowercase SHA-256 of the entire original file.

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

Use the exact case-sensitive video ID, a relative archive path without symlinks, and a non-sensitive origin label. The owner must check that the first decoded audio sample corresponds to video time zero, the entire published cut is present without edits or drift, and the duration in milliseconds comes from the published timeline. Set `alignment` to `unknown` if unsure. The worker rejects uncertain alignment, a mismatched digest, decoded duration more than 50 ms from the declared duration, or any segment extending beyond either duration. Matching lengths cannot independently establish a shared timeline. Wrong owner declarations or later YouTube edits can invalidate links. All evidence remains unverified.

```sh
export AUDIO_ARCHIVE_ROOT=/mnt/owner-archive WHISPER_MODEL="$PWD/models/tiny"
export EVIDENCE_DB="$PWD/archive.sqlite3"
yt-investigator acquire-audio VIDEO_ID --confirm --language en
yt-investigator worker --once
yt-investigator job-status JOB_ID
yt-investigator source SOURCE_ID
yt-investigator search TERM --source-id SOURCE_ID
yt-investigator evidence EVIDENCE_ID
```

Replace placeholders with the requested ID, returned identifiers and a known term. Omit the language to detect it. Confirm only with permission. The archive must independently allow that video. Missing access, missing media and invalid entries return errors. Check the job's `input_kind`, `state` and `error` for worker failures. Source and evidence results carry a separate `acquisition` record with the digest, alignment basis, declared duration and decoded sample count. No media path is returned.

Use the same cancellation, retry and resource controls as background transcription. Retries recheck the original catalog entry. Submit a new job after changing it. The worker reads the original through a file descriptor and holds decoded audio in memory. There is no temporary media copy to clean up. On revocation, disable the entry, cancel outstanding jobs and remove affected sources and backups according to your rights obligations. Catalog changes alone do not delete stored transcripts.

For a redacted end-to-end check, set AUDIO_ARCHIVE_ROOT, WHISPER_MODEL (a directory), SMOKE_VIDEO_ID, SMOKE_TERM and optionally SMOKE_LANGUAGE in the process environment. Run `python examples/audio_smoke.py --confirm` with an authorized captionless recording. It uses a temporary database, real MCP subprocess and local worker, then checks search, provenance and citation resolution. It reports the date, outcome and failing step on error. It does not check live caption availability.

### Background transcription

Use Linux or macOS with the same dedicated IMPORT_ROOT, EVIDENCE_DB and pre-provisioned WHISPER_MODEL in the server and worker. Keep the input directory read-only and stable. Start the worker in a separate terminal with `yt-investigator worker` for continuous processing, or run one queued job as follows.

```sh
yt-investigator submit-job VIDEO_ID recording.mp4 --origin 'Authorized original recording' --language en
yt-investigator worker --once
yt-investigator jobs --state completed --limit 10
yt-investigator job-status JOB_ID
```

Submission returns immediately. The worker claims jobs in order. A successful job returns a source ID, language and SHA-256 model revision. After deletion the job's source ID is null. Use `yt-investigator cancel-job JOB_ID` for queued or running work and `yt-investigator retry-job JOB_ID` after correcting a failure. Changed input files require a new submission. Cancellation is final. A lost worker lease becomes a visible failure on the next queue operation after 30 seconds. The synchronous ingest command remains available.

WORKER_CONCURRENCY defaults to 1 (maximum 8). Configure all supervisors on a database consistently. To keep local machines responsive, `WORKER_NICE` defaults to 10 (POSIX nice level 0–19), `WHISPER_CPU_THREADS` defaults to 2 (1–32), `FFMPEG_THREADS` defaults to 1 (1–16) and optional `JOB_CPU_SECONDS` caps per-job CPU time via `RLIMIT_CPU` (0 disables). JOB_TIMEOUT defaults to 1,800 seconds per job. JOB_MEMORY_MB defaults to 4,096 MiB. Linux limits address space per process and macOS samples process-group resident memory. Sampling can miss transient spikes. Use a container memory limit for a hard aggregate cap. The existing input, duration, decoder timeout, segment and transcript limits still apply. Jobs retain relative paths and origin while queued, running or retryable. The worker writes no intermediate media or transcript files.

## Source inventory and retention

```sh
yt-investigator sources --video abcdefghijk --extraction-method fixture --added-after 2025-01-01T00:00:00Z
yt-investigator source SOURCE_ID
yt-investigator refresh-source SOURCE_ID
yt-investigator expire-sources --limit 50
```

Inventory returns active versions in descending ingestion order. Date bounds are inclusive at the start and exclusive at the end. Use the full version hash as SOURCE_ID. Refresh checks the current authorized track or fetches fresh enrichment metadata. Unchanged input preserves the original ingestion date, source hash and citation IDs. A change creates a separate version. Old citations stay available until their own deadline or explicit deletion.

- Live captions and enriched local imports have a refresh reminder at 25 days and expire at 30 days. Treat the reminder as an operational margin. The whole enriched version expires together. Retain an independent, unenriched import if your rights permit it.
- If continued access is authorized, call `refresh_source` around `refresh_after`, before `expires_at`. Compare the returned source ID with the original. The same ID means the deadline was renewed. A new ID means the previous version still expires on its original schedule.
- Ordinary manual transcripts, local speech recognition without enrichment and built-in fixture tracks have no automatic deadline. Re-import the original local input to update its contents. Apply your own consent and retention rules.
- Follow [YouTube Developer Policies III.E](https://developers.google.com/youtube/terms/developer-policies). Remove data sooner when consent or rights end. Act promptly on deletion requests and in-client revocation, within seven calendar days at most. Check account-level revocations separately. No background service checks consent or automatically charges for refresh.

Expired data is hidden immediately. **Schedule physical cleanup** with `yt-investigator expire-sources --apply --limit 100` and repeat until the returned source_ids list is empty. Without --apply the command is a dry run. For early removal use `yt-investigator delete-source SOURCE_ID --confirm`. This permanently removes that version and its indexed passages. It does not erase original files, other versions, discovery records, exports, or backups. Review all affected versions and copies. Removed citations return an unavailable error. Restoring an older backup can reintroduce manually deleted data, so reconcile deletion requests and purge expired data in isolation before serving a restore.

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

### Check an authorized caption workflow

[The smoke client](examples/caption_smoke.py) uses a temporary database and a real MCP subprocess. With no flags it only prints an estimate. The fixture run is offline.

```sh
python examples/caption_smoke.py
python examples/caption_smoke.py --fixture
```

For an opt-in live check, use a restricted project and a discoverable video on a channel you control. Inject YOUTUBE_API_KEY and a short-lived YOUTUBE_OAUTH_TOKEN with the `https://www.googleapis.com/auth/youtube.force-ssl` scope and permission to edit the video's captions. Supply SMOKE_CHANNEL_ID, SMOKE_VIDEO_ID, SMOKE_QUERY (target must appear in the first 20 results), SMOKE_TRACK_ID, SMOKE_LANGUAGE and SMOKE_TERM (words in one cue) through the process environment. Keep them out of source control, CI and shell history.

```sh
python examples/caption_smoke.py --live
```

Budget one search call plus 551 general units for one metadata lookup, three caption lists and two downloads. The client checks the selected channel, video, track, language, unverified citation, time interval, timestamp link and duplicate import. It prints a dated outcome with the failing step on error. Keep only the redacted outcome. A repeat with changed captions will fail the duplicate check.

On 2026-12-16 a separate live, API-key-only check passed through MCP. All 15 recent channel results matched the public uploads list. The latest published video's timestamp matched, and lookup by ID and URL returned identical metadata. YouTube reported no captions for that video. The fixture and mocked multilingual workflows passed. Live caption ingestion and citation resolution still require an authorized captioned video and OAuth access.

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

[.env.example](.env.example) lists configuration. Settings are read from the process environment. No dotenv file is automatically loaded. Defaults are 8 MiB per transcript, 100,000 segments, 256 MiB per media file, 3,600 decoded seconds and a 120-second FFmpeg timeout. Normalized segment data also has to fit the transcript limit. The built-in YouTube provider caches public responses in SQLite for 300 seconds and admits 30 requests per minute across processes sharing the database. OAuth responses are not cached.

Back up existing databases, including schema 4–11 indexes, before first use. Opening one performs a one-way transactional upgrade to schema 12. To roll back, stop all clients and restore the pre-upgrade backup with the previous executable. Keep fixture and live indexes separate. Use only a trusted local MCP client. See [architecture](ARCHITECTURE.md), [GitHub milestones](https://github.com/misarescu/youtube-investigator/milestones) and [engineering conventions](AGENTS.md).


## Release checks and license

Run `sh scripts/check.sh` in the dev environment, `sh scripts/matrix.sh` for isolated Python 3.11–3.15 checks and `sh scripts/images.sh` for both deployment profiles. See [release and rollback](ARCHITECTURE.md#release-and-rollback) for dependency updates, scanning and recovery. YouTube Investigator is licensed under [Apache-2.0](LICENSE). Third-party software, model weights and imported content retain their own terms.
