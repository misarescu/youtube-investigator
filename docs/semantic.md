# Offline multilingual retrieval

The operator can provide a small dictionary of aligned word and phrase vectors. The same coordinates must have the same meaning across languages. Use licensed vectors for your domain and check coverage against known passages. The ordinary lexical search works independently. Semantic search raises an error if its model is missing, invalid or lacks a usable query embedding.

## Reproduce a cross-language search

Run from the repository root with the virtual environment active. This synthetic two-dimensional example places English and Romanian terms on the same axis. It demonstrates ranking only.

```sh
demo=$(mktemp -d)
export SEMANTIC_MODEL="$demo/vectors.json" EVIDENCE_DB="$demo/evidence.sqlite3"
cat > "$SEMANTIC_MODEL" <<'JSON'
{
  "name": "Synthetic example",
  "revision": "1",
  "vectors": {
    "revenue": [1, 0],
    "venituri": [1, 0],
    "venituri fiscale": [3, 4],
    "profits": [0, 1]
  },
  "translations": {"revenue": {"ro": "venituri"}}
}
JSON
python - <<'PY'
from youtube_investigator.storage import Store
from youtube_investigator.semantic import SemanticRequest, semantic_search
store = Store()
store.ingest("abcdefghijk", [
    {"start": 2, "end": 4, "text": "Venituri fiscale", "language": "ro"},
    {"start": 7, "end": 8, "text": "Revenue profits", "language": "en"}
], "Fictional example")
for options in ({"mode": "semantic"}, {"translate_to": "ro", "rerank": True}):
    result = semantic_search(store, SemanticRequest(query="revenue", **options))
    for item in result["items"]:
        print(item["evidence"]["text"], item["cosine"], item["rrf"])
PY
yt-investigator semantic-search '{"query":"revenue","translate_to":"ro","rerank":true}'
```

The first search finds both cues with cosine similarities of about 0.707 and 0.6. The second explicitly adds the Romanian query to both ranking methods. The translated text appears separately in `query_translation`. Only the nested `evidence` object records the original words, timestamp, citation, provenance and unverified status. Treat both source and dictionary text as untrusted data.

The CLI prints the full second result. For MCP, call `semantic_search` with the same JSON object inside the `request` argument.

## Model format and limits

Set `SEMANTIC_MODEL` in the serving process to a trusted local UTF-8 JSON file outside the repository. Use a regular file up to 16 MiB on a POSIX host. The final path component cannot be a symlink. No caller path, model download, upload, persistent vector index or extra package is involved. Each request reads the file again and reports the operator's name and revision, dimension and SHA-256 of the exact file bytes.

- Provide nonblank `name` and `revision` strings and 1–50,000 entries in `vectors`. Each phrase has 1–8 words. All vectors must be nonzero, with 1–1,024 finite numeric coordinates in a common dimension.
- The optional `translations` maps up to 10,000 complete queries to language tags and their translations. Set `translate_to` to an exact target tag, ignoring tag case. Missing translations fail explicitly. The original and translation share the existing 30-word, 1,024-character search budget. The dictionary only translates queries.
- Model labels, phrases and translated strings each allow up to 256 characters. Duplicate keys, duplicate normalized phrases, unexpected fields and malformed vectors fail validation.

## Reading the ranking

1. Filter active segments by optional `video`, `source_id` and `language`, including regional subtags. Score the first `candidate_limit` in passage insertion order (default 250, maximum 500). If `partial` is true, later passages were excluded and may contain better matches. Narrow the scope before drawing conclusions. `total` counts hits in that pool before `limit` (default 20, maximum 100). Winners are checked again for deletion and expiry before return.
2. Case-fold, normalize to NFC and split into words. At each position take the longest known phrase and skip unknown words. Normalize each distinct matched phrase vector and normalize their sum. Compare with cosine, keeping the better similarity across original and translated queries. Only positive similarities receive a semantic rank. Unknown passages have null cosine. Homonyms, inflections, scripts without word boundaries and missing vocabulary can impair recall.
3. Use `mode="semantic"` for cosine alone. The default `hybrid` also ranks pool members using SQLite FTS5 any-word BM25 with index-wide statistics. Each available one-based rank contributes `1 / (60 + rank)` to reciprocal rank fusion (`rrf`). A lexical match can qualify by itself. Equal scores retain passage order.
4. With `rerank=true`, sort hits first by the fraction of distinct query words present, taking the better coverage across original and translated queries. The previous score breaks ties. This favors literal wording and can demote good cross-language matches. No ranking score measures truth or transcription confidence.

Run `python -m pytest -q tests/test_semantic.py` for the offline fixtures.
