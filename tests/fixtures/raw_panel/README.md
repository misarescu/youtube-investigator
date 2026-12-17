# Raw YouTube panel parity fixtures

Synthetic, fictional "Show transcript" clipboard dumps. Never cite them. Both the
Python parser (`youtube_investigator/parsers.py`) and the Rust parser
(`src/parsers.rs`) must turn each `*.txt` file into exactly the segments in the
matching `*.expected.json`.

- `glued_singular_s.txt`: glued clipboard cues where the spoken label is singular
  ("1 second", "1 minute", "1 hour") and the cue text starts with `s`/`S`, which
  must stay in the text. It also covers plural labels, standalone label lines and
  a `[lang:..]` tag.
- `glued_singular_short.txt`: a three-cue file in the same pattern, which must
  import instead of failing as unparsed timestamped text.

To check real dumps you are authorized to keep locally (for example, retest
dumps of specific videos), point `RAW_PANEL_DUMPS` at a directory of `*.txt`
files whose filename stems are valid 11-character YouTube video IDs, and run
`python -m pytest -q tests/test_rust_parity.py -k raw_panel`.
The test passes each file stem as the video ID to `ingest` and compares the
Python and Rust parsers on every file without committing third-party transcript text.

Regenerate the expected files only after you have checked the parser change:
`python scripts/raw_panel_fixtures.py --write`.
