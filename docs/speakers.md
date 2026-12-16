# Anonymous speaker turns

Use this optional, local operation with authorization to process voices and the exact
timeline of an active indexed source. Run your own offline diarizer or speaker encoder
first. The operation reads existing citations and processes supplied intervals in memory.
It never fetches media, loads weights, stores embeddings or changes transcript annotations.
Keep sensitive vectors out of shell arguments, request logs, shared agents and external
services. A client may retain requests and responses independently of source expiry.

## Try a fictional example

Run from the repository root with the development environment active.

```sh
python - <<'PY'
from pathlib import Path
from tempfile import TemporaryDirectory

from youtube_investigator.config import Settings
from youtube_investigator.ingestion import Investigator
from youtube_investigator.speakers import SpeakerRequest, speaker_turns

with TemporaryDirectory() as directory:
    app = Investigator(Settings(youtube_provider="fixture", evidence_db=Path(directory) / "demo.db"))
    source = app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")
    request = SpeakerRequest(
        source_id=source.source_id, model="Fictional diarizer", model_revision="1",
        turns=[
            {"start": 12, "end": 16, "label": "SPEAKER_00"},
            {"start": 16, "end": 24, "label": "SPEAKER_01"},
        ],
        attributions=[{"label": "SPEAKER_00", "name": "Fictional chair",
                       "basis": "Synthetic attendance record and manual review"}],
    )
    print(speaker_turns(app.store, request))
PY
```

Both turns intersect the first cue at 12–18 seconds. The second also intersects
the cue at 18–24 seconds. Each overlap contains the original evidence ID and the
intersection in seconds, using half-open intervals. Resolve the ID to inspect the full
original cue. Timing alone cannot assign particular words to a voice. A cue touched
by different labels has `multiple_speakers=true`, even if speakers took turns without
talking over each other. Any such cue makes its associated turns ambiguous.

## Supply turns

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

## Document a proposed attribution

Leave `attributions` empty unless you have an independent basis to associate a label
with a name or role. Up to 100 mappings may cite labels present in this result.
For generated labels, review the anonymous result first and repeat the same ordered
inputs and settings with mappings. Competing accounts remain separate. The operation
returns each mapping with its supplied basis and unverified status. It never uses a
name to cluster voices or substitutes it into the evidence. Treat all supplied text
as untrusted. Check the original recording and corroborate any attribution separately.
