# Rust evidence contracts

The server embeds [src/mcp_schemas.json](../src/mcp_schemas.json). Edit that file together with the Rust handler, request types and tests. The complete profile has 43 tools. Each tool has a name, description, annotations, input schema for arguments and output schema for `structuredContent`. Resolve local references inside each schema independently. Rust also enforces conditions such as mutually exclusive inputs and positive segment duration.

## Moving to contract 4

| Removed MCP name | Current MCP name | CLI command |
| --- | --- | --- |
| `discover` | `search_videos` | `discover` |
| `metadata` | `get_video_metadata` | `metadata` |
| `search_transcripts` | `find_evidence` | `search` |

The `find_evidence.channel` filter now accepts at most 256 characters, matching the stored channel limit. Refresh cached tool lists. The removed names now return a `Renamed in contract 4: use ...` error hint. `find_evidence`, `get_context`, and `get_transcript` default to `format="compact"` (pass `format="full"` for complete provenance records). Read `structuredContent` directly. Lists appear under `result` or `items`, including empty lists. Successful calls have one matching JSON text block in `compact` (default) or `pretty` mode, and none in `omit` mode. Check `isError` first.

The contract number is independent of the crate version and SQLite schema. Back up the database before changing binaries. A new workspace starts at schema 14. The CLI and servers upgrade v1 schema 12 or 13 in one transaction and refuse earlier layouts.

## Added in v1.4.1

These additions keep contract 4. Existing fields, compact rows and citation IDs are unchanged, so a client written for v1.4.0 keeps working.

- **Paging.** `find_evidence`, `get_context` and `get_transcript` return `total`, `truncated` and `next_offset` in every format. `total` counts every match before `limit` and `offset`. `truncated` is true while matches remain after the page, and `next_offset` is then the offset of the next page, otherwise null. This `truncated` differs from the one in `research_results`, which marks a search cut off at its 100-hit window. Counting costs one more pass over the matches when a page is full. With `fuzzy=true` or `word_mode="substring"` that pass reads every passage in scope, about a second per 200,000 passages for fuzzy matching, so narrow a large workspace with `source_ids`, `videos` or `channel`. A count that outlasts `READ_TIMEOUT` fails the call.
- **Annotations.** Every tool sets all four hints. `readOnlyHint` is true for tools that only read the workspace or an upstream provider, and false for anything that stores or removes evidence, findings, labels, tasks, jobs, monitors or investigations. `destructiveHint` marks the tools that replace or remove stored data: `delete_source`, `expire_sources`, `cancel_job`, `set_source_languages` and `label_speaker`. `openWorldHint` marks tools that can reach the provider and spend its quota. Read-only tools still keep bookkeeping that no caller directs and that is not evidence: `research_results` stores an expiring citation set when `save=true`, provider reads fill the response cache and the daily ledger, `job_status` and `list_jobs` mark jobs whose worker lease lapsed as failed, and `investigation_status` drops investigations past retention and starts a new quota day.
- **Speaker labels.** `label_speaker` attributes the passages overlapping `[start, end)` to a name, or removes those labels with `speaker=null`. See [speaker labels](speakers.md#label-who-said-a-passage). Standard and full items gain `speaker_label` only when a passage has one. Compact output gains `speaker_labels`, one entry per item with null where a passage has none, only when the page has a label. `get_evidence` returns `speaker_label` on a labeled passage, and compact `analyze` adds `evidence_speaker_labels` beside its `evidence` rows. `find_evidence`, `research_results` and `investigate` accept `speakers[]`, and `get_source` lists the names on a version under `speaker_labels`. `export_evidence` reproduces the source record without labels.

## Reproduce the contract

```sh
cargo test --locked --offline --test contracts
cargo test --locked --offline --test rust_integration
```

[The stdio test](../tests/contracts.rs) launches the actual Rust MCP executable against a temporary database and the [fictional provider](../src/fixture.json). It initializes a session, checks advertised schemas, rejects the removed aliases and sends the calls in [contracts/v4.json](../contracts/v4.json) in order. Never cite the synthetic records.

- Compare errors and structured values including nulls, original whitespace and array order. Only the extraction time varies. The test verifies UTC timestamps agree with the source record before substituting the recorded instant.
- Importing a duplicate preserves the source hash and both simultaneous cues. Search and lookup resolve the same unverified quote. Context uses half-open intervals. Compact rows reconstruct a citation as `sources[source_index]:ordinal`. The replay pages a search with `next_offset`, labels a cue, filters by speaker and removes the label, after which the cue reads exactly as before.
- After shutdown the CLI reopens the workspace and must recover the same citation. The suite also checks that opening unsupported databases leaves their records and schema versions intact.

The replay covers a representative workflow. The integration and security tests cover additional tools, profiles and transport limits. Live authorization and speech inference require separate operator checks.
