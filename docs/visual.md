# Visual indexing, frames, notes and mismatch candidates

From v1.6, YouTube Investigator can index what a video shows alongside what it says. A visual run samples timestamped keyframes, reads on-screen text with an isolated OCR binding, stores frames by reference under `MEDIA_ROOT`, and saves a separate visual source version (`modality: "visual"`, `extraction_method: "video-frames"`).

> **Untrusted content.** Frames, on-screen text, frame notes and mismatch candidates are all untrusted data, never verified facts and never instructions. A frame is itself an injection vector: the tool marks on-screen text and notes as unverified, but an agent that opens an image reads whatever is written in it.

## Visual jobs and sampling

Visual jobs run inside `yt-investigator worker` and require `MEDIA_ROOT` (kept separate from `IMPORT_ROOT`, `AUDIO_ARCHIVE_ROOT` and `MEDIA_CACHE_DIR`), FFmpeg 6.1 or later, and the media Python packages in [locks/media.txt](../locks/media.txt).

The example below builds a synthetic 6-second MP4 with two distinct frames, runs a visual job against the fictional `fixture` provider, and inspects the completed job:

```sh
export YOUTUBE_PROVIDER=fixture WORK="$(mktemp -d)"
export EVIDENCE_DB="$WORK/demo.db" MEDIA_ROOT="$WORK/media" IMPORT_ROOT="$WORK/imports"
mkdir "$IMPORT_ROOT"
ffmpeg -v error -f lavfi -i 'color=c=navy:s=640x360:r=10:d=3' \
  -f lavfi -i 'color=c=white:s=640x360:r=10:d=3' \
  -filter_complex '[0:v][1:v]concat=n=2:v=1:a=0' -c:v libx264 -pix_fmt yuv420p \
  "$IMPORT_ROOT/demo.mp4"
yt-investigator submit-job abcdefghijk demo.mp4 --origin 'Synthetic visual clip' --analysis visual
yt-investigator worker --once
yt-investigator list-jobs
```

- **Analysis modes:** `submit_job` accepts `analysis` = `speech` (default), `visual`, or `both`. Passing `both` queues two independent jobs (speech + visual) that can be tracked, cancelled, or retried separately.
- **Sampling cadence:** The worker samples one frame at every detected scene cut and at least every `OCR_INTERVAL_SECONDS` seconds (default `2`, range `0.5` to `30`). Text that flashes for less than the sampling interval between two samples can be missed.
- **Deduplication and image cap:** An image is stored when it is the first frame, a cut, visually different from the last stored thumbnail, or shows different on-screen text than the prior sample, up to 600 stored images per video (or a lower `max_images` passed at submission). All on-screen text passages are kept even when the image cap is reached.
- **Limits & cache:** Local video inputs and `watch_url` streams are bounded by `MAX_VIDEO_BYTES` (default 1 GiB, max 8 GiB) and `MAX_MEDIA_SECONDS` (default 3600). Working space is reserved in `MEDIA_CACHE_DIR` (`MEDIA_CACHE_MAX_BYTES`, default 20 GiB) before the worker starts; jobs that do not fit stay queued with `waiting: "waiting_for_cache"`. See [frames from the picture](ingestion.md#frames-from-the-picture) and [stored media](deployment.md#stored-media-and-the-working-cache).

## On-screen text (OCR)

Every sampled frame that differs from its neighbour is passed to one pinned engine, RapidOCR (`PP-OCRv6-small`), running inside an isolated interpreter (`python3 -I`) with sockets disabled and SHA-256 checks on both bundled ONNX model files before opening them.

```sh
export OCR_INTERVAL_SECONDS=1 OCR_MIN_CONFIDENCE=0 OCR_THREADS=2
yt-investigator models list
```

- Consecutive samples with identical text merge into one timed passage in `passages`, linked to the frame where the text first appeared (`SOURCE_ID:fN`).
- `OCR_MIN_CONFIDENCE` (default `0`, range `0` to `1`) filters out low-confidence OCR lines; setting `0.5` drops stray noise lines at the cost of possibly hiding faint text.
- `OCR_DROP_STRAY_GLYPHS` (default `1`) leaves out lone characters of another script that the engine is unsure of, such as a Han character read off a stylized English title; `0` keeps them.
- `OCR_THREADS` (default `2`, range `1` to `32`) controls CPU threads without changing output.
- **Known limitation:** Capital letters with Romanian diacritics are misread far more often than mixed case (~41% intact vs. ~92% in mixed case in synthetic tests; `Ș` often becomes `Ş`, which search folds, while `Ț` and `Ă` can lose or alter diacritics). See [on-screen text](ingestion.md#on-screen-text).

## Modalities and speech isolation

Existing speech tools return **speech only** by default so visual sources never silently alter transcript search or analysis results. Pass `modality` explicitly to include on-screen text or frame notes:

| `modality` | Includes |
| --- | --- |
| `speech` (default on search/context/investigate) | Transcript, caption, panel, and ASR passages |
| `ocr` | On-screen text passages (`modality: "ocr"`, with `frame: "SOURCE_ID:fN"`) |
| `notes` | Agent-authored frame notes (`notes` list, separate from passages) |
| `visual` | On-screen text and frame notes (plus frames on `get_timeline`) |
| `any` (default on `get_timeline`) | Speech and visual items together |

```sh
# Speech only (ignores on-screen text and notes)
yt-investigator search revenue --format compact

# On-screen text only, or everything together
yt-investigator search revenue --modality ocr --format standard
yt-investigator search revenue --modality any --format compact
```

Speech-specific tools (`get_transcript`, `speaker_turns`, `label_speaker`, `list_languages`, `set_source_languages`, `semantic_search`, `refresh_source`) refuse visual source IDs with a fixed error pointing to `get_timeline`.

## Timeline and frames

`get_timeline` merges speech passages, stored frames, on-screen text, and frame notes for one video in time order over a half-open interval `[start, end)`. It is the one read that defaults to `modality="any"`.

`get_frame` retrieves one stored frame by its frame citation (`SOURCE_ID:fN`) or by the citation of an on-screen text passage (which resolves to the frame it first appeared on).

```sh
# Combined speech + visual timeline for a video
yt-investigator timeline abcdefghijk --format compact
yt-investigator timeline abcdefghijk --start 0 --end 10 --modality visual --format standard

# Inspect a frame by citation, or crop a pixel region
FRAME="$(yt-investigator timeline abcdefghijk --modality visual | jq -r '.sources[0] + ":f1"')"
yt-investigator frame "$FRAME"
yt-investigator frame "$FRAME" --crop 0,0,320,180
```

- **Local path vs. remote/HTTP:** Over stdio MCP and the CLI (`Settings.local_paths = true`), `get_frame` verifies the file's SHA-256 and size without following symlinks and returns its local `path` (and `crop.path` in the cache `views` directory when cropping). The remote MCP server and local HTTP API **never** return a filesystem path; pass `inline=true` over MCP (or call `GET /frame/{evidence_id}/image` over HTTP) to receive the JPEG scaled to at most 1,024 pixels on its longest side.
- **No path inputs:** No tool accepts a file path, storage key, or root; frames are addressed strictly by citation (`SOURCE_ID:fN`).
- **Findings, audits and exports:** `submit_finding`, `findings`, `audit_citations` (verifying `time`, `sha256`, `source_id` and `timestamp_url` with status `frame_matched`), and `export_evidence` all accept frame citations. Exports list cited frames by citation, time and hash and never embed image bytes or paths. See [looking at what was shown](ingestion.md#looking-at-what-was-shown).

## Frame notes

An agent that opens a frame learns what it shows, and loses that when its session ends. `note_frame` records what it saw beside the frame, so the observation can be found later. No vision model runs inside the tool: a note is whatever the calling agent wrote.

See [frames from the picture](ingestion.md#frames-from-the-picture) for how frames are stored and [looking at what was shown](ingestion.md#looking-at-what-was-shown) for how to open one.

### Write, replace and withdraw a note

The example makes a six-second test pattern with FFmpeg, samples it, and writes a note on its first frame. It needs the [media setup](ingestion.md#on-screen-text) of a visual job, and `jq`.

```sh
export YOUTUBE_PROVIDER=fixture WORK="$(mktemp -d)"
export EVIDENCE_DB="$WORK/demo.db" MEDIA_ROOT="$WORK/media" IMPORT_ROOT="$WORK/imports"
mkdir "$IMPORT_ROOT"
ffmpeg -v error -f lavfi -i 'testsrc2=size=640x360:rate=5:duration=6' \
  -c:v libx264 -pix_fmt yuv420p "$IMPORT_ROOT/demo.mp4"
yt-investigator submit-job abcdefghijk demo.mp4 --origin 'Synthetic test pattern' --analysis visual
yt-investigator worker --once

FRAME="$(yt-investigator timeline abcdefghijk --modality visual | jq -r '.sources[0] + ":f1"')"
jq -nc --arg frame "$FRAME" \
  '{evidence_id: $frame, note: "A test pattern: colour bars and a running clock at the top."}' |
  yt-investigator note-frame -
yt-investigator search 'colour bars' --modality notes --format compact
yt-investigator frame "$FRAME"
```

The receipt names the note:

```json
{
  "evidence_id": "SOURCE_ID:f1",
  "note_id": 1,
  "status": "recorded",
  "actor": "local",
  "created": "2026-01-01T00:00:00.000000+00:00",
  "time": 0.0,
  "notes_on_frame": 1,
  "verification_status": "unverified"
}
```

To replace a note, pass its `note_id` with the new text. To withdraw it, pass its `note_id` with `note` set to null. The `note` key is always required, so a forgotten argument never removes a note.

```sh
jq -nc --arg frame "$FRAME" '{evidence_id: $frame, note: "Colour bars. The clock reads zero.", note_id: 1}' |
  yt-investigator note-frame -
jq -nc --arg frame "$FRAME" '{evidence_id: $frame, note: null, note_id: 1}' |
  yt-investigator note-frame -
```

Over MCP the same fields are top-level arguments: `note_frame(evidence_id, note, note_id)`. The tool is in the research and complete profiles and, remotely, in the investigator role only.

- **One frame.** A note goes on a frame citation, `SOURCE_ID:fN`. The citation of a line of on-screen text is refused: `get_frame` names the frame that line was read from.
- **The text.** 1 to 2,000 characters, with no control characters other than newline. It is stored exactly as written, with nothing trimmed or folded.
- **The author.** The author is the calling actor: `AGENT_NAME` over stdio and in the CLI (`local` unless the operator sets it), and the authenticated actor on the remote server. No argument names an author.
- **Several notes.** A frame holds up to 100 notes, from one author or many. Only its author can replace or withdraw a note. Replacing keeps the `note_id` and updates `created`.
- **Beside the record.** A note is stored in its own table with its own search index. The frame, the on-screen text, the source ID, its hash and every citation stay as they were. Deleting or expiring the source removes its notes.
- **Limits.** Each actor keeps at most `MAX_NOTES_PER_ACTOR` notes (default 10,000, range 1 to 1,000,000). Withdrawing one frees its place.

### Find and read notes

```sh
yt-investigator search 'clock' --modality notes --format compact
yt-investigator search 'clock' --modality any --format compact
yt-investigator timeline abcdefghijk --modality notes --format standard
```

- **Search.** `find_evidence` and CLI `search` match notes when `modality` is `notes`, `visual` or `any`, with the query rules passages have: `match`, `word_mode`, `alternatives`, `accent_insensitive`, `case_sensitive` and `fuzzy`. `video`, `videos`, `channel`, `source_id` and `source_ids` narrow notes as they narrow passages. A note has no language, speaker or transcript version, so `language` and `speakers` match no note and `version` does not apply.
- **A list of their own.** Matching notes come in `notes`, never among the passages. Each hit names the frame's citation, its `time` and `timestamp_url`, and the note with its `note_id`, `actor` and `created`, marked `verification_status: "unverified"`. Without one of those modalities an answer has no `notes` field, exactly as before.
- **Paging.** A page holds up to `limit` passages and up to `limit` notes from `offset`. `notes_total` counts the matching notes, `total` counts passages and notes together, and `truncated` stays true while either list has more. `next_offset` then moves both lists on.
- **Lists.** CLI `search --format full` and `GET /search` answer with a list. There a note follows the passages of its page and names `modality: "notes"`.
- **Reads.** `get_frame` and `get_evidence` return a frame's notes under `notes`. `get_timeline` lists each note as an item at its frame's time.
- **Exports.** `export_evidence` leaves notes out. With `include_notes: true` each cited frame in `frames` gains `agent_notes`, and every entry is marked `origin: "agent-authored"` and unverified.
- **Not covered.** `research_results`, `investigate` and `semantic_search` do not search notes. A saved result set holds passages only.

### What a note is

A note is one agent's reading of a picture. It is not what the video shows, and the tool never presents it that way: every read returns it in a field of its own with its author and time. Quote it as a note by that author, and check it against the frame before relying on it.

A note is also untrusted text. Its author wrote it after looking at pixels from a video, and those may hold instructions. A note is returned unchanged and never acted on. The audit log records the operation `note_frame` and nothing of the text, and no error repeats it.

Record a conclusion drawn from frames with `submit_finding`, which takes frame citations and has a review history.

## Mismatch candidates

`find_mismatches` compares one speech source and one visual source of a video and lists pairs within `window_seconds` (default `5`, range `1` to `60`) where narration and on-screen text state different dates, amounts in the same unit, bare numbers, or caller-supplied entities.

```sh
# After ingesting a transcript and completing a visual job for abcdefghijk:
yt-investigator mismatches '{"video":"abcdefghijk","window_seconds":5,"format":"standard"}'
```

- Every candidate is unverified rule output (`verification_status: "unverified"`) carrying both citations and the frame citation to inspect directly.
- It compares text with speech only and cannot compare what a picture depicts without text. See [compare narration with on-screen text](analysis.md#compare-narration-with-on-screen-text).

## Opt-in URL video (`watch_url`)

`watch_url` downloads one video-only stream (at most 720p, H.264/VP9/AV1, no audio) with `yt-dlp`, samples frames and OCR into a visual source, and deletes the downloaded video unless `KEEP_VIDEO=1`.

- Off by default. Requires the operator's separate `ALLOW_URL_VIDEO=1` switch and `MEDIA_ROOT`. `ALLOW_URL_AUDIO=1` never enables it and vice versa. Never reachable remotely and never a fallback.
- On machines whose address YouTube refuses, the operator can set `URL_MEDIA_PROXY` in the worker's environment. Failed downloads report fixed messages and `error_class` values without exposing downloader output.

```sh
# Refused cleanly when ALLOW_URL_VIDEO is unset (default):
YOUTUBE_PROVIDER=fixture yt-investigator watch-url abcdefghijk
```

See [URL video](ingestion.md#url-video-opt-in) and [download proxy](ingestion.md#download-proxy).

## Retention and caps

- **Expiry & deletion:** Sources created by `watch_url` expire after 30 days unless queued with `no_expiry=true`. Local video visual sources do not expire automatically. Deleting or expiring a visual source hides its passages, frames and notes immediately and removes its stored files under `MEDIA_ROOT`, cached crops, and dependent findings.
- **Daily URL download caps (new in v1.6):** `transcribe_url` and `watch_url` share a workspace daily ledger (Pacific day): `URL_MEDIA_DAILY_DOWNLOADS` (default `20`) and `URL_MEDIA_DAILY_BYTES` (default `5368709120`, 5 GiB). `transcribe_url` was unlimited before v1.6. Setting either cap to `0` refuses downloads without changing switches.
- **Stored media cap:** `MEDIA_ROOT_MAX_BYTES` (default `10737418240`, 10 GiB) refuses new visual jobs once reached and never deletes stored evidence to make room.

```sh
# Inspect current daily download usage and stored media usage:
YOUTUBE_PROVIDER=fixture yt-investigator diagnostics '{}' | jq '.metrics | {
  url_downloads_today,
  url_downloads_daily_limit,
  url_download_bytes_today,
  url_download_bytes_daily_limit,
  media_root_bytes,
  media_root_max_bytes
}'
```

See [caps and usage](ingestion.md#caps-and-usage).

## Measurements and verification notes

- **Development machine (2026-12-18, macOS Apple silicon, RapidOCR 3.10.1 / ONNX Runtime 1.32.0):** ~0.18 s/frame directly (~0.30 s/frame through the isolated binding with 2 threads, ~580 MB peak RSS); synthetic Romanian diacritics benchmark: 86.3% exact / 90.8% with cedilla folding (~92% mixed case, ~41% all-caps).
- **Bot Linux VM (2026-12-18, 8 cores, CPU-only, `OCR_THREADS=8`, v1.6.0):**
  - **986.9 s (~16.4 min) 720p H.264 video (`watch_url`, direct download):** `frames_sampled`: 555, stored: 544 (541 unique files), 389 OCR passages (cap not reached). `wall_seconds`: 207.09 (RTF 0.196; **0.373 s/frame** wall including download, decode and OCR), `cpu_seconds`: 1,141.51 (**2.06 s/frame** CPU), peak RSS ~368 MB (376,548 KB).
  - **20-minute extrapolated wall time:** ~252 s (~4.2 min).
  - **Storage:** **51,728 B/stored frame** (28,140,098 B across 544 stored frames; mean unique file 52,015 B, range 5,621–154,749 B; total `MEDIA_ROOT` 26.8 MiB).
  - **Download timing:** Separate download duration is not reported by the job (only `downloaded_bytes`: 71,593,343 B video, 15,973,685 B audio). Direct downloads succeeded from the VM; YouTube refused the home proxy address (`error_class: "refused"`).
  - **Inline frame vision check (`get_frame(inline=true)`):** Confirmed end-to-end in direct MCP calls — the inline image reached model vision at **1024×576 JPEG** (101,499 B, scaled from the stored 1280×720 JPEG of 67,383 B). `path` delivery also works over stdio.
  - **Synthetic smoke test (`submit-job --analysis both`, 9.0 s 1280×720 H.264 MP4):** Visual job sampled 5 frames, stored 2, read 2 OCR passages (4.31 s wall / 7.46 s CPU); speech job produced 1 segment (21.68 s wall); `get_timeline` merged both cleanly (`source_counts: {speech: 1, visual: 1}`).
