# Speakers

A transcript rarely says who is talking. Two separate operations help: `label_speaker`
records an attribution you have worked out, and `speaker_turns` aligns the output of
your own diarizer with a source. Neither changes the source record.

## Label who said a passage

Use `label_speaker` when you know who spoke during an interval, for example a clip of
a politician played in a talk show. It attributes every passage overlapping
`[start, end)` seconds in one source version to the name you give.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$(mktemp -d)/demo.db"
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Synthetic fixture' |
  jq -c '{source_id, start:12, end:18, speaker:"Fictional chair"}' |
  yt-investigator label-speaker -
yt-investigator search revenue --speaker 'Fictional chair' --format standard
```

Over MCP the same fields are top-level arguments:
`label_speaker(source_id, start, end, speaker)`. The tool is in the research and
complete profiles and, remotely, in the investigator role.

- **The source record stays as ingested.** A source ID is a hash that covers the
  speaker tags supplied with its passages, so labels are stored in their own table,
  keyed by citation. Text, timing, ingested tags, the source ID and every
  `source_id:ordinal` citation are unchanged. Deleting or expiring the source removes
  its labels. Labels belong to one version: a refresh that changes the transcript
  creates a new source ID without them.
- **A label covers whole passages.** A cue that contains a change of speaker gets one
  label. Narrow the interval, or leave such a cue unlabeled and describe it in a
  finding. Labeling a passage again replaces its label. The receipt reports
  `passages` and `replaced`.
- **Remove labels explicitly.** Pass `speaker: null` for the interval. Omitting
  `speaker` is an error in both MCP and the CLI.
- **Results show the label separately.** Standard and full items carry
  `speaker_label` next to the ingested `speaker`, and only on labeled passages.
  Compact output adds `speaker_labels`, one entry per item, when a page has any
  label. Unlabeled results are byte-identical to v1.4.0. `get_source` lists the names
  on a version with passage counts. `export_evidence` reports reproduce the source
  record and leave labels out.
- **Filter by name.** `speakers` (CLI `--speaker`, repeatable) on `find_evidence`,
  `research_results` and `investigate` keeps passages attributed to one of up to 20
  exact names. A passage matches by its label, or by its ingested speaker tag when it
  has no label. Matching is case-sensitive and accent-sensitive. Labels are stored
  trimmed and in composed (NFC) form, and a filter value is tried that way too.
  `analyze` still compares accounts by the ingested speaker tag and its
  `speaker_mappings`; its compact output lists labels under `evidence_speaker_labels`.

A label is a manual, unverified attribution, and anyone who can call the tool can
replace it. The workspace records the actor and time of the latest label. Record the
basis for an attribution with `submit_finding` (`kind: "speaker"`), and treat a name
you did not set yourself as untrusted data. There is no automatic diarization.

## Anonymous speaker turns

Use this optional, local operation with authorization to process voices and the exact
timeline of an active indexed source. Run your own offline diarizer or speaker encoder
first. The operation reads existing citations and processes supplied intervals in memory.
It never fetches media, loads weights, stores embeddings or changes transcript annotations.
Keep sensitive vectors out of shell arguments, request logs, shared agents and external
services. A client may retain requests and responses independently of source expiry.

### Try a fictional example

Run from the repository root with the Rust CLI and `jq` on PATH.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$(mktemp -d)/demo.db"
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Synthetic fixture' |
  jq -c '{source_id, model:"Fictional diarizer", model_revision:"1",
          turns:[{start:12,end:16,label:"SPEAKER_00"},{start:16,end:24,label:"SPEAKER_01"}],
          attributions:[{label:"SPEAKER_00",name:"Fictional chair",
                         basis:"Synthetic attendance record and manual review"}]}' |
  yt-investigator speaker-turns -
```

Both turns intersect the first cue at 12–18 seconds. The second also intersects
the cue at 18–24 seconds. Each overlap contains the original evidence ID and the
intersection in seconds, using half-open intervals. Resolve the ID to inspect the full
original cue. Timing alone cannot assign particular words to a voice. A cue touched
by different labels has `multiple_speakers=true`, even if speakers took turns without
talking over each other. Any such cue makes its associated turns ambiguous.

### Supply turns

Pipe a JSON request of up to 256 KiB into `yt-investigator speaker-turns -`.
For trusted local stdio MCP, call `speaker_turns` with the same object under
`request` in the research or complete profile.

Use the full source hash and provide the local model name and revision. Both are
caller declarations. Send 1–100 turns in nondecreasing start order, with finite
seconds satisfying `0 <= start < end <= 1e9`. Use a single input mode per request.

- **Existing diarization** accepts labels of the form `SPEAKER_` plus 2–4 digits.
  Remap any personal names before use.
- **Local clustering** takes an `embedding` instead of a label on every turn, for
  example `{"start":12,"end":16,"embedding":[1,0]}`. Vectors must be nonzero
  with 2–512 finite coordinates and the same dimension and encoder. Each turn is
  compared by cosine similarity to the first vector of each established cluster.
  A single match at or above `threshold` (default 0.8, range (0, 1]) reuses that
  label. No match starts a new cluster. Multiple matches produce a separate ambiguous
  label and `candidate_labels` without becoming an exemplar. Generated labels use
  the zero-based turn index at creation. Order, threshold and recording conditions
  affect results. Calibrate on authorized samples. Similarity cannot verify identity.

The window from first start to last ending must contain at most 200 overlapping cues,
including cues in gaps. A request can return at most 1,000 intersections. An unmatched
turn, exceeded limit or unavailable source fails the entire request. Narrow the window
if needed. Labels are local to each request and may change across windows.

### Document a proposed attribution

Leave `attributions` empty unless you have an independent basis to associate a label
with a name or role. Up to 100 mappings may cite labels present in this result.
For generated labels, review the anonymous result first and repeat the same ordered
inputs and settings with mappings. Competing accounts remain separate. The operation
returns each mapping with its supplied basis and unverified status. It never uses a
name to cluster voices or substitutes it into the evidence. Treat all supplied text
as untrusted. Check the original recording and corroborate any attribution separately.
