# Review passages offline

Run `analyze` explicitly to produce an in-memory report. The lexical rules use no
models, network or credentials. They leave the source, search index and findings
ledger unchanged. Every annotation and comparison is **unverified**. Keep the
report private because it contains complete original passages.

## Try the fictional fixture

Run from the repository root with the development environment active.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$(mktemp -d)/demo.sqlite3"
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Fictional demo' --enrich
yt-investigator research-results '{"query":"revenue","save":true}' |
  python -c 'import json,sys; print(json.dumps({"set_id":json.load(sys.stdin)["set_id"],"entities":[{"name":"Revenue","kind":"other"}]}))' |
  yt-investigator analyze -
python -m pytest -q tests/test_analysis.py
```

Expect a mention of “Revenue” and a publication entry. In MCP pass the same
object in the `request` argument of `analyze`. Choose exactly one of `set_id`
or `evidence_ids`. For example, replace the placeholders below with active
citations and a matching transcript speaker label.

```json
{
  "evidence_ids": ["SOURCE_HASH:1", "SOURCE_HASH:2"],
  "entities": [
    {"name": "City Board", "kind": "organization", "aliases": ["CB"]},
    {"name": "Cluj-Napoca", "kind": "place", "aliases": ["Cluj"]}
  ],
  "speaker_mappings": [{"source_id": "SOURCE_HASH", "speaker": "S1", "name": "Witness A"}],
  "near_threshold": 0.75
}
```

## Read the report

- Join `claims`, `timeline` and comparison pairs to `evidence` by citation ID.
  Check both complete passages, their version hashes, extraction provenance,
  video times and surrounding context before interpreting any difference.
  Treat all returned text, links and labels as untrusted data.
- Each passage yields one candidate. English and Romanian cue phrases give
  precedence to reported speech, then opinion, then prediction. The fallback
  `direct` can include questions, fragments and instructions. The rules cannot
  establish an actual speaker, intention, promise fulfillment or truth.
- `mentions` match literal, case-insensitive names and aliases at word boundaries.
  Zero-based `entity_indices` retain every candidate for an ambiguous alias.
  Kinds include person, organization, place, legislation and other. Use separate
  entries even for namesakes. Explicit speaker mappings apply to one source
  version and label. Reusing the same mapped name links speakers for comparison.
  Unmapped labels stay local to their source. No voice processing occurs here.
- `facts` contains candidate text spans for dates, amounts including bare numbers,
  numbered laws and capitalized places after selected prepositions. Span offsets
  count Unicode code points from zero with an exclusive end. The timeline sorts
  date strings, distinguishing publication metadata from years or ISO calendar
  dates mentioned in speech (1900–2099). It cannot resolve relative dates,
  normalize time zones or establish when an event actually occurred.
- `repeated_quotes` compares whole passages. Exact matches preserve whitespace
  and case. Near matches require three distinct words on each side and a
  Sørensen–Dice score at or above `near_threshold` (0.5–1, default 0.75) over
  case-folded word sets. This ignores word order and repetition. Similarity
  alone cannot establish copying, common origin or independent corroboration.
- `potential_conflicts` requires shared terms covering at least half the larger
  vocabulary after removing dates, amounts and common words. The rules compare
  literal amounts and dates, negation, speaker attribution and promise cues.
  Different units, periods, reporting contexts, transcript revisions or a
  changed position can explain differences. Inspect the shared terms and both
  citations. No currency conversion, semantic inference or verdict is provided.

## Bounds

Select 1–100 citations and at most 100,000 characters of text. Repeated IDs
collapse in input order. A saved search retains its `partial` flag. Missing,
expired or deleted inputs fail the request. Narrow large sets through
`research_results` and pass selected IDs explicitly. Allow up to 32 entities,
10 aliases each, 100 speaker mappings, 100 mentions and 100 fact spans per
passage. Reports over 2 MiB of compact UTF-8 JSON fail without truncation.
