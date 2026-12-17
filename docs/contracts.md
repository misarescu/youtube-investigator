# Rust evidence contracts

The server embeds [src/mcp_schemas.json](../src/mcp_schemas.json). Edit that file together with the Rust handler, request types and tests. The complete profile has 42 tools. Each tool has a name, description, input schema for arguments and output schema for `structuredContent`. Resolve local references inside each schema independently. Rust also enforces conditions such as mutually exclusive inputs and positive segment duration.

## Moving to contract 4

| Removed MCP name | Current MCP name | CLI command |
| --- | --- | --- |
| `discover` | `search_videos` | `discover` |
| `metadata` | `get_video_metadata` | `metadata` |
| `search_transcripts` | `find_evidence` | `search` |

The `find_evidence.channel` filter now accepts at most 256 characters, matching the stored channel limit. Refresh cached tool lists. The removed names now return a `Renamed in contract 4: use ...` error hint. `find_evidence`, `get_context`, and `get_transcript` default to `format="compact"` (pass `format="full"` for complete provenance records). Read `structuredContent` directly. Lists appear under `result` or `items`, including empty lists. Successful calls have one matching JSON text block in `compact` (default) or `pretty` mode, and none in `omit` mode. Check `isError` first.

The contract number is independent of the crate version and SQLite schema. Back up the database before changing binaries. A new workspace starts at schema 13. The CLI and servers upgrade v1 schema 12 in one transaction and refuse earlier layouts.

## Reproduce the contract

```sh
cargo test --locked --offline --test contracts
cargo test --locked --offline --test rust_integration
```

[The stdio test](../tests/contracts.rs) launches the actual Rust MCP executable against a temporary database and the [fictional provider](../src/fixture.json). It initializes a session, checks advertised schemas, rejects the removed aliases and sends the calls in [contracts/v4.json](../contracts/v4.json) in order. Never cite the synthetic records.

- Compare errors and structured values including nulls, original whitespace and array order. Only the extraction time varies. The test verifies UTC timestamps agree with the source record before substituting the recorded instant.
- Importing a duplicate preserves the source hash and both simultaneous cues. Search and lookup resolve the same unverified quote. Context uses half-open intervals. Compact rows reconstruct a citation as `sources[source_index]:ordinal`.
- After shutdown the CLI reopens the workspace and must recover the same citation. The suite also checks that opening unsupported databases leaves their records and schema versions intact.

The replay covers a representative workflow. The integration and security tests cover additional tools, profiles and transport limits. Live authorization and speech inference require separate operator checks.
