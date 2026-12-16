# Architecture and audit

## Starting point

The uncommitted v0.1 tree contained core.py, thin CLI and FastMCP wrappers, a JSON fixture and three unittest cases. All three passed before changes. Useful foundations included source hashing, SQLite FTS5 with BM25, normalized links, API search and metadata, and overlap-based context.

The URL parser accepted unsupported schemes and credentials. Live requests put keys in URLs and lacked bounded responses, caching and quota handling. The CLI opened arbitrary JSON paths. Third-party response shapes, malformed segments and failures lacked consistent validation. V0.1 stored text only inside the FTS virtual table and had no stable per-segment ID. It lacked an offline provider, authorized caption flow, subtitle parsing, media inference, typed MCP outputs and transport tests. Its only declared package was MCP 1.x.

The implementation retained the public entry points and upgraded storage first, then added provider and import boundaries, shared adapters and offline integration tests. See [GitHub milestones](https://github.com/misarescu/youtube-investigator/milestones) for planned work.

## Runtime boundaries

- **Adapters** in youtube_investigator/cli.py, mcp_server.py and api.py handle arguments, transport and presentation. Each process owns an Investigator, provider and Store. Only CLI and MCP expose writes. No global mutable investigation state is shared between processes.
- **Configuration** in config.py reads environment variables using Pydantic Settings. Paths and credentials belong to the operator. Tool callers cannot change endpoints, roots, models or credentials.
- **Providers** implement the Provider protocol in providers/__init__.py. YouTube uses the official [search](https://developers.google.com/youtube/v3/docs/search/list), [videos](https://developers.google.com/youtube/v3/docs/videos/list), [commentThreads](https://developers.google.com/youtube/v3/docs/commentThreads/list) and [captions](https://developers.google.com/youtube/v3/docs/captions/list) resources. Fixture uses packaged synthetic data. An explicit provider choice prevents fallback from a failed live call to fictional evidence.
- **Acquisition** in ingestion.py normalizes the video, validates provenance, optionally enriches metadata and selects exactly one input. parsers.py validates the complete transcript. transcription.py implements a replaceable Transcriber, with FFmpeg decoding and Faster-Whisper CPU inference. A failed parse or lazy model iteration never writes a partial source.
- **Evidence** in evidence.py defines numeric intervals, source and receipt fields, and the unverified evidence contract. Each source records caller origin, ingestion time and optional metadata. Unannotated inline and JSON imports use method import for v0.1 compatibility. TXT has a single supplied interval. Model name and authorized caption track are recorded where applicable. No raw media is persisted.
- **Storage and search** in storage.py and search.py use SQLite per operation, foreign keys, bound parameters, explicit FTS terms and a stable ranking tie-break. intelligence.py defines a future contract for referencing evidence IDs. It runs no analysis and makes no verification decisions.

## Storage invariants

A source is an immutable transcript version. Its SHA-256 digest covers canonical video ID, provenance, ordered numeric intervals, text and optional annotations. Different origins, supplied language, enrichment or extraction metadata can intentionally produce separate versions. Text including whitespace is retained. The v0.1 hash is preserved for identical normalized inputs. Each passage gets a one-based ordinal in timestamp order. Evidence IDs combine source ID and ordinal, independent of SQLite row IDs. The source URL uses the validated ID and timestamp links floor start seconds. Context overlaps half-open intervals, so adjacent cues do not double count at a boundary.

On open, schema version 0 is either empty or checked against the legacy table layout. A single immediate transaction adds source fields, copies legacy segments, builds the index through an insert trigger, removes the old FTS table and advances user_version to 1. Rollback preserves the previous state. Back up before upgrading and keep the old executable away from upgraded databases.

The unique source key resolves concurrent duplicate inserts. Source, relational passages and the external-content FTS5 index are written in one transaction. Raw SQL updates and deletes are unsupported. Introduce corresponding FTS maintenance before adding lifecycle operations. A PostgreSQL migration should retain stable IDs, version snapshots and interval semantics, switch keyword retrieval to a database-specific adapter, and store optional pgvector embeddings separately with model version and passage ID.

## Trust, failures and limits

- Only HTTPS requests to the fixed Google API origin are built. No redirects, user endpoints or environment proxies. Public requests use a key header. Caption requests use OAuth only, check video membership and bypass cache. The operator must supply appropriate authorization.
- Public successful API responses use a process-local 64-entry TTL cache. The request limiter uses a rolling minute, a provider cooldown on quota/rate failures and numeric Retry-After or 60 seconds. No automatic charged retries. Public responses are capped at 2 MiB. HTTP operations use 15-second timeouts. Process restarts reset limits. A pooled or multi-worker deployment needs shared controls.
- File imports pin a configured directory and open every component relative to a descriptor with symlink following disabled. Only regular files are accepted. FFmpeg receives a seekable descriptor with a fixed protocol and demuxer allowlist. It decodes one extra second to detect over-limit audio and rejects the whole job. Resource limits do not sandbox a native decoder. Isolate untrusted media processing and keep FFmpeg patched.
- Logs omit credentials and transcript bodies. Disable HTTP access logs for sensitive queries. Logs, database permissions, backups and model artifacts remain the operator's responsibility. The MCP client has the authority of the local process within its configured boundaries. Do not mount private or unrelated files under IMPORT_ROOT.
- Treat external text as potentially adversarial. Preserve source text as data. Verification, authenticity, permissions, consent and independent corroboration require separate decisions. No upstream or model-derived score implies factual accuracy.

## Dependency review

Checked upstream documentation, package metadata and releases on 2026-12-16. Version ranges live in [pyproject.toml](pyproject.toml). The reviewed environment used Python 3.12.16 and SQLite 3.54.1. The declared minimum Python is 3.11.

| Component | Reviewed release and license | Decision |
| --- | --- | --- |
| [MCP Python SDK](https://py.sdk.modelcontextprotocol.io/v1/) | 1.30.0, MIT | Keep FastMCP on the supported 1.x maintenance line for v0.1 compatibility. Assess stable 2.x separately. |
| [HTTPX](https://www.python-httpx.org/quickstart/) | 0.29.0, BSD-3-Clause | Already used by MCP. A small fixed REST adapter covers the required endpoints. The alternative google-api-python-client 2.204.1 is Apache-2.0 and adds a broader client stack. |
| [Pydantic](https://docs.pydantic.dev/latest/) and [Settings](https://docs.pydantic.dev/latest/concepts/pydantic_settings/) | 2.14.4 and 2.16.4, MIT | Active releases. Shared validation and typed environment settings. |
| [FastAPI](https://fastapi.tiangolo.com/) and [Uvicorn](https://uvicorn.dev/settings/) | 0.168.1 MIT, 0.57.0 BSD-3-Clause | Active releases. Optional local HTTP surface with validated response schemas. |
| [Faster-Whisper](https://github.com/SYSTRAN/faster-whisper) | 1.2.1, MIT | Last PyPI release October 2025, upstream activity November 2026. Optional local inference. Check model licenses independently. |
| [FFmpeg](https://ffmpeg.org/ffmpeg-protocols.html#fd) | Host 9.0.2 GPLv3+, license varies by build | External binary with seekable descriptor input. Review [distribution terms](https://ffmpeg.org/legal.html) for the actual build. |
| [SQLite FTS5](https://sqlite.org/fts5.html) | SQLite public domain | Built into the tested Python runtime. Avoids a separate index service. |
| [pytest](https://docs.pytest.org/en/stable/) | 9.2.0, MIT | Active releases. Test suite uses temporary data, real stdio and mocked upstream HTTP. |

Subtitle alternatives reviewed were [pysubs2](https://pysubs2.readthedocs.io/) 1.9.1, [webvtt-py](https://webvtt-py.readthedocs.io/) 0.9.0 and [srt](https://github.com/cdown/srt) 3.5.3, all MIT. The first two had 2026 releases, the last a 2023 release. Tolerant parsing and formatting transformations complicate evidence preservation. The narrow parser enforces per-block failures and keeps original cue markup. It is not a full subtitle rendering engine.
