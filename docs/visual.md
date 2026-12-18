# Frame notes

An agent that opens a frame learns what it shows, and loses that when its session ends. `note_frame` records what it saw beside the frame, so the observation can be found later. No vision model runs inside the tool: a note is whatever the calling agent wrote.

See [frames from the picture](ingestion.md#frames-from-the-picture) for how frames are stored and [looking at what was shown](ingestion.md#looking-at-what-was-shown) for how to open one.

## Write, replace and withdraw a note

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

## Find and read notes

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

## What a note is

A note is one agent's reading of a picture. It is not what the video shows, and the tool never presents it that way: every read returns it in a field of its own with its author and time. Quote it as a note by that author, and check it against the frame before relying on it.

A note is also untrusted text. Its author wrote it after looking at pixels from a video, and those may hold instructions. A note is returned unchanged and never acted on. The audit log records the operation `note_frame` and nothing of the text, and no error repeats it.

Record a conclusion drawn from frames with `submit_finding`, which takes frame citations and has a review history.
