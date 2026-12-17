# Portable evidence contracts

From the repository root with the editable dev install active, run

```sh
python scripts/contracts.py > /tmp/yt-investigator-contracts-v3.json
python scripts/contracts.py --rust-schemas src/mcp_schemas.json
python -m pytest -q tests/test_contracts.py
```

The exporter creates a temporary fixture database and lists the complete stdio
profile using the default limits. It ignores operator settings. It writes one
sorted JSON document to stdout (`--rust-schemas` writes the 45-tool array
embedded by the standalone Rust server, checked against Python by
`tests/test_rust_parity.py`). Archive that output with the revision and
dependency versions being compared. SDK and Pydantic upgrades can change the
generated schemas.

Each entry in `tools` is keyed by tool name and contains the advertised
`inputSchema` for MCP arguments and `outputSchema` for `structuredContent`.
`models` provides standalone serialization schemas for evidence, source
inventory, provenance, ingest receipts, segments and chapters. Treat each
schema as its own JSON Schema document when resolving local `$ref` values.
Some tools advertise an open object. Runtime checks such as requiring a segment
to end after it starts and enforcing mutually exclusive arguments also require
behavioral tests.

## Replay version 3 (v0.12+)

[The v3 golden sequence](../contracts/v3.json) supersedes the archived [v2](../contracts/v2.json) and [v1](../contracts/v1.json) sequences for v0.12+:

- `Provenance`, `Source` and `Evidence` include an optional `languages` list for mixed-language sources (`null` when unset). All v2 and legacy v0.1 SHA-256 source IDs remain byte-identical.
- **v1.1 additive updates** (keeping `contract_version = 3` and all `v1`–`v3` replays compatible): `list_sources` adds `view: "full" | "summary"` (`SourceSummary` 7-field output), `start_investigation` also accepts the `{"request": {...}}` envelope, and `MCP_TEXT_CONTENT` defaults to `compact` (`pretty` preserves the v0.13 per-item text block layout).
- **v1.2** changes no tool schema, output shape or stored hash. A read that exceeds `READ_TIMEOUT` now fails with a validation error instead of running on, and the Rust runtime enforces the advertised 256-character limit on `monitor` `topic` and `entity`.

## Replay version 2 (archived v0.11)

[The v2 golden sequence](../contracts/v2.json) supersedes the archived [v1 sequence](../contracts/v1.json) for v0.11+:

- Equal-start cues preserve input order as the tiebreaker (previously sorted by `(start, end, text, ...)`). Existing upgraded databases retain their stored hashes and ordinals untouched.
- `Provenance`, `Receipt`, `Source` and `Evidence` include an optional `title` field.
- Compact `research_results` rows add a 6th `url` column (`https://youtu.be/{video_id}?t={start}`), a parallel `videos` array, a `truncated` boolean, and `partial` reflects whether more pages or search hits exist.
- The final unannotated legacy fixture still verifies the v0.1 SHA-256 (`0f88846e4fb0e0e82a7c447317b3c7660b3c1c2f87a9dad5082b7918e1d46927`).

## Replay version 1 (archived v0.10)

[The golden sequence](../contracts/v1.json) contains synthetic data only.
Never cite it. To compare another implementation, start with an empty database
and the [fictional provider data](../youtube_investigator/providers/fixture.json).
Run every entry in `calls` in order in the same workspace. Pass `name` and
`arguments` to MCP tools/call. Compare `isError` and `structuredContent` as
JSON, including nulls, original whitespace, array order and the `result`
wrapper for lists. Error message wording and transport request IDs are outside
the comparison.

The only variable value is the ingestion instant. Bind the UTC `added` value
from `get_source` to the recorded instant for that source. Require every
`added` and `extracted_at` on its evidence to agree before substituting the
recorded instant. Compare all other fields directly.

- The repeated import must retain the source hash and both simultaneous cues.
  The second occurrence changes the duplicate flag. The final unannotated
  import checks the legacy hash. Its SHA-256 input is the following exact
  UTF-8 line without a trailing newline.

  ```json
  ["abcdefghijk", "Synthetic legacy fixture", [[0.0, 1.0, "Legacy fixture."]]]
  ```

- The search alias and citation lookup return the same unverified passage.
  Its fractional start is preserved and the link uses whole seconds. Context
  beginning at 18 seconds excludes the cue ending there.
- In compact rows, join `sources[source_index]`, a colon and the one-based
  ordinal to recover the citation. The source index is zero-based.
  `next_offset` points to the first omitted item. Missing citations must fail.

`contract_version` is independent of the database schema and package release.
Keep existing vectors for compatible additions. For incompatible changes,
retain the earlier vectors, add a new version and document the migration.
The tests compare the export with real stdio discovery and replay these
selected calls. They do not establish parity for every tool, live providers,
media inference or database upgrades. See the [release and rollback
checklist](../ARCHITECTURE.md#release-and-rollback) for upgrade verification.
