# Offline multilingual retrieval

The operator can provide a small dictionary of aligned word and phrase vectors. The same coordinates must have the same meaning across languages. Use licensed vectors for your domain and check coverage against known passages. The ordinary lexical search works independently. Semantic search raises an error if its model is missing, invalid or lacks a usable query embedding.

## Reproduce a cross-language search

Run from the repository root with the Rust CLI on PATH. This synthetic two-dimensional example places English and Romanian terms on the same axis. It demonstrates ranking only.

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
export IMPORT_ROOT="$demo" YOUTUBE_PROVIDER=fixture
cat > "$demo/cues.json" <<'JSON'
[
  {"start": 2, "end": 4, "text": "Venituri fiscale", "language": "ro"},
  {"start": 7, "end": 8, "text": "Revenue profits", "language": "en"}
]
JSON
yt-investigator ingest abcdefghijk cues.json --origin 'Fictional example'
yt-investigator semantic-search '{"query":"revenue","mode":"semantic"}'
yt-investigator semantic-search '{"query":"revenue","translate_to":"ro","rerank":true}'
```

The first search finds both cues with cosine similarities of about 0.707 and 0.6. The second explicitly adds the Romanian query to both ranking methods. The translated text appears separately in `query_translation`. Only the nested `evidence` object records the original words, timestamp, citation, provenance and unverified status. Treat both source and dictionary text as untrusted data.

The CLI prints the full second result. For MCP, call `semantic_search` with the same JSON object inside the `request` argument.

## Provision a small multilingual model

To convert aligned local word vectors, supply one or more UTF-8 `.vec` files to the Rust example. Each row has a word followed by coordinates separated by whitespace. A leading row count and dimension are optional. The converter splits the word budget across files. Choose licensed inputs that share one coordinate space.

```sh
cargo run --locked --offline --example build_semantic_model -- \
  --output /tmp/en-ro.json --name "Aligned EN+RO" --revision "1" \
  --vec /path/to/english.vec /path/to/romanian.vec --max-words 4000
export SEMANTIC_MODEL=/tmp/en-ro.json
```

For a custom encoder, generate the vectors separately with your local model tooling and write the JSON format above. The converter does not read your evidence database or download models.

## Model format and limits

Set `SEMANTIC_MODEL` in the serving process to a trusted local UTF-8 JSON file outside the repository. Use a regular file up to 16 MiB (confined with `O_NOFOLLOW` on POSIX and symlink/reparse-point checks on Windows; the final path component cannot be a symlink). No caller path, model download, upload, persistent vector index or extra package is involved. The standalone Rust server caches parsed and unit-normalized models in-process keyed by file metadata (reloading automatically if the file changes) and reports the operator's name, revision, dimension, and SHA-256 of the exact file bytes.

- Provide nonblank `name` and `revision` strings and 1–50,000 entries in `vectors`. Each phrase has 1–8 words. All vectors must be nonzero, with 1–1,024 finite numeric coordinates in a common dimension.
- The optional `translations` maps up to 10,000 complete queries to language tags and their translations. Set `translate_to` to an exact target tag, ignoring tag case. Missing translations fail explicitly. The original and translation share the existing 30-word, 1,024-character search budget. The dictionary only translates queries.
- Model labels, phrases and translated strings each allow up to 256 characters. Duplicate keys, duplicate normalized phrases, unexpected fields and malformed vectors fail validation.

## Reading the ranking

1. Filter active segments by optional `video`, `source_id` and `language`, including regional subtags. Score the first `candidate_limit` in passage insertion order (default 250, maximum 500). If `partial` is true, later passages were excluded and may contain better matches. Narrow the scope before drawing conclusions. `total` counts hits in that pool before `limit` (default 20, maximum 100). Winners are checked again for deletion and expiry before return.
2. Case-fold, normalize to NFC and split into words. At each position take the longest known phrase and skip unknown words. Normalize each distinct matched phrase vector and normalize their sum. Compare with cosine, keeping the better similarity across original and translated queries. Only positive similarities receive a semantic rank. Unknown passages have null cosine. Homonyms, inflections, scripts without word boundaries and missing vocabulary can impair recall.
3. Use `mode="semantic"` for cosine alone. The default `hybrid` also ranks pool members using SQLite FTS5 any-word BM25 with index-wide statistics. Each available one-based rank contributes `1 / (60 + rank)` to reciprocal rank fusion (`rrf`). A lexical match can qualify by itself. Equal scores retain passage order.
4. With `rerank=true`, sort hits first by the fraction of distinct query words present, taking the better coverage across original and translated queries. The previous score breaks ties. This favors literal wording and can demote good cross-language matches. No ranking score measures truth or transcription confidence.

Run `cargo test --locked --offline --test rust_integration semantic` for the offline fixtures.
