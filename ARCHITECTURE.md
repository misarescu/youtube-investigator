# Architecture and audit

## Starting point

The uncommitted v0.1 tree contained core.py, thin CLI and FastMCP wrappers, a JSON fixture and three unittest cases. All three passed before changes. Useful foundations included source hashing, SQLite FTS5 with BM25, normalized links, API search and metadata, and overlap-based context.

The URL parser accepted unsupported schemes and credentials. Live requests put keys in URLs and lacked bounded responses, caching and quota handling. The CLI opened arbitrary JSON paths. Third-party response shapes, malformed segments and failures lacked consistent validation. V0.1 stored text only inside the FTS virtual table and had no stable per-segment ID. It lacked an offline provider, authorized caption flow, subtitle parsing, media inference, typed MCP outputs and transport tests. Its only declared package was MCP 1.x.

The implementation retained the public entry points and upgraded storage first, then added provider and import boundaries, shared adapters and offline integration tests. See [GitHub milestones](https://github.com/misarescu/youtube-investigator/milestones) for planned work.

## Runtime boundaries

The primary v1.0+ runtime is standalone Rust (`src/`, see [Standalone Rust runtime](#standalone-rust-runtime-v10v12)), maintaining full cross-implementation parity with the Python modules described below:

- **Adapters** in youtube_investigator/cli.py, mcp_server.py and api.py handle arguments, transport and presentation. Each process owns an Investigator, provider and Store. Only CLI and MCP expose writes. No global mutable investigation state is shared between processes.
- **Configuration** in config.py reads environment variables using Pydantic Settings. Paths and credentials belong to the operator. Tool callers cannot change endpoints, roots, models or credentials.
- **Providers** implement the Provider protocol in providers/__init__.py. YouTube uses the official [search](https://developers.google.com/youtube/v3/docs/search/list), [videos](https://developers.google.com/youtube/v3/docs/videos/list), [commentThreads](https://developers.google.com/youtube/v3/docs/commentThreads/list) and [captions](https://developers.google.com/youtube/v3/docs/captions/list) resources. Fixture uses packaged synthetic data. An explicit provider choice prevents fallback from a failed live call to fictional evidence.
- **Acquisition** in ingestion.py normalizes the video, validates provenance, optionally enriches metadata and selects exactly one input. parsers.py validates the complete transcript. transcription.py implements a replaceable Transcriber, with FFmpeg decoding and Faster-Whisper CPU inference. A failed parse or lazy model iteration never writes a partial source.
- **Evidence** in evidence.py defines numeric intervals, source and receipt fields, and the unverified evidence contract. Each source records caller origin, ingestion time and optional metadata. Unannotated inline and JSON imports use method import for v0.1 compatibility. Plain untimed TXT has a single supplied interval; YouTube "Show transcript" TXT auto-parses timestamped cues, glued spoken labels, chapter headings, and optional `[lang:xx]` tags. Model name and authorized caption track are recorded where applicable. No raw media is persisted.
- **Storage and search** in storage.py and search.py use SQLite per operation, foreign keys, bound parameters, explicit FTS terms and a stable ranking tie-break. The optional analysis, semantic and speaker operations run only on request. Derived findings and review history never modify evidence.
- **Resumable discovery** in investigations.py saves query plans, provider identity, per-query cursors, page counts, video ID associations and search budgets. The CLI and MCP share this service. Titles and descriptions stay out of the discovery tables. Importing evidence is a separate authorized operation.

## Storage invariants

A source is an immutable transcript version. Its SHA-256 digest covers canonical video ID, provenance, ordered numeric intervals, text and optional annotations. Different origins, supplied language, enrichment or extraction metadata can intentionally produce separate versions. Text including whitespace is retained. The v0.1 hash is preserved for identical normalized inputs. Each passage gets a one-based ordinal in timestamp order. Evidence IDs combine source ID and ordinal, independent of SQLite row IDs. The source URL uses the validated ID and timestamp links floor start seconds. Context overlaps half-open intervals, so adjacent cues do not double count at a boundary.

On open, schema version 0 is either empty or checked against the legacy table layout. A single immediate transaction adds source fields, copies legacy segments, builds the index through an insert trigger, removes the old FTS table and advances user_version to 1. The next step in the same transaction adds the discovery tables and advances user_version to 2. A v0.2 database starts at version 1 and skips the evidence migration. Schema 3 adds lifecycle fields, the deletion trigger, a cache generation and the local job queue. Existing API deadlines are computed from the original ingestion date. Missing or invalid legacy dates on managed sources fail closed. None of these upgrades recompute source hashes or citation ordinals. Rollback preserves the previous state. Back up before upgrading and keep the old executable away from upgraded databases.

The unique source key resolves concurrent duplicate inserts. Source, relational passages and the external-content FTS5 index are written in one transaction. A passage deletion trigger issues the FTS5 external-content delete command with the original text. Scoped deletion and expiry select IDs under an immediate write lock, delete passages before sources, compact the FTS index and advance the cache generation atomically. The cache_epoch trigger invalidates the shared public response cache and outstanding cache leases immediately. OAuth responses bypass the cache. Raw SQL mutations remain unsupported. SQLite secure_delete and index compaction do not guarantee forensic erasure of files, journals or backups.

The evidence join and source inventory both enforce absolute UTC expiry independently of cleanup. A 25-day reminder leaves five days for a manual refresh under the [30-day API data rule](https://developers.google.com/youtube/terms/developer-policies). A fresh authorized acquisition that produces the same digest renews deadlines without changing extraction time. Different content produces a separate immutable version. A concurrent deletion or expiry invalidates the refresh before commit. Enriched local imports share a deadline with their provider metadata. Unenriched files and synthetic caption tracks have no platform deadline.

A PostgreSQL migration should retain stable IDs, version snapshots and interval semantics, switch keyword retrieval to a database-specific adapter, and store optional pgvector embeddings separately with model version and passage ID.

Schema 4 adds nullable acquisition JSON to sources and an input kind to media jobs in the same migration transaction. Previous jobs default to local file imports. Previous sources have no acquisition record and retain their original hashes. The digest of a new archive source includes the recording checks alongside the existing provenance. Different recording bytes produce distinct versions even when the recognized words and model match.

Schema 5 adds a bounded JSON array of supplied chapter starts and titles to each source. Existing rows default to an empty array. Only nonempty headings contribute to the version digest. Refresh carries the original headings forward. Deleting the source removes its headings. Headings have no passage ordinal or FTS entry. Simultaneous cues remain distinct passages with deterministic ordinals. The receipt counts repeated starts separately from whole-source deduplication.

Reads scoped to a source ID check availability and retrieve results in one SQLite read transaction using the same expiry cutoff. A concurrent removal yields either a consistent page or an unavailable error. A valid source can still have an empty result page. Citation lookup retains its own evidence-not-found response.

Search keeps combining marks and joiners with the surrounding query letters. The primary query and caller-supplied translations or other variants share one input budget. `match="all"` and `match="any"` join words with AND or OR, while `match="phrase"` uses FTS5 `+` adjacency; multi-word `alternatives` always match as adjacent phrases, and `match="any"` with alternatives phrase-matches the primary query too. The groups are joined with OR in a single search, so each matching passage appears once. FTS5 receives a bound expression of quoted words. Prefix mode adds a wildcard after each quoted word (or after the final word only in phrase mode).

Romanian mode expands the `-ărie` and `-itate` families and selected consonant stems, and remains **accent-sensitive by default** (`accent_insensitive=false`) so a connection-local function checks each candidate's original words against the same variant groups before pagination, distinguishing `primarii` from `primării`. Setting `accent_insensitive=true` folds diacritics (matching SQLite's `unicode61` tokenizer when `case_sensitive=false`, which lets the Rust runtime skip the per-row UDF). Setting `case_sensitive=true` enforces exact letter case (and respects `accent_insensitive` in `exact`/`prefix` modes). Comparisons normalize case, NFC and legacy Romanian cedillas. Search leaves the index, stored spelling, citation and verification status unchanged.

Substring mode bypasses the FTS5 word boundaries for scripts without spaces. A connection-local SQLite function applies Unicode case folding and NFC normalization to each candidate and tests the same groups before pagination. It scans in passage ID order, without BM25 ranking. Language inventory and filters use segment tags with a source fallback. Inventory groups by the full lowercased tag. Search matches that tag and descendants separated by a hyphen. Neither operation infers language or requests translations from an external service.

## Multi-agent migrations in v0.10–v0.12

The core search, lookup, transcript and context readers admit `READER_POOL_SIZE`
simultaneous SQLite connections per process per absolute database path (default
4, and default 8 in `RemoteSettings`, up to 32), with up to 256 FIFO waiters and
a 15-second queue timeout. A completed read rolls back its snapshot and clears
any query-specific matcher before handing its `query_only` connection to a
waiting reader. Inside the shared HTTP servers (`src/remote.rs`, `src/api.rs`,
`remote.py`, and `api.py`) and stdio MCP servers (`yt-investigator-mcp` and
`mcp_server.py`), `Readers.pooled()` keeps idle `query_only` connections warm
for the server lifespan and closes them on shutdown. Outside a managed server
lifespan, the last reader closes its connection immediately. No result or
transaction is reused.
Other paths, including writes, still use per-operation connections. Stop clients
before restoring or replacing a database. This optimization does not pool across
stdio subprocesses or provide a shared filesystem protocol.

Schema 6 adds subscriber handles for existing job IDs, shared provider coordination and citation-only result sets. Schema 7 adds bounded runs, cooperative tasks, dependencies and history. Schema 8 adds findings and independent reviews. Deleting any referenced source removes the entire dependent interpretation and review history. Reads check all referenced deadlines. Schema 9 adds monitor state, deltas and a transactional metadata change feed. Schema 10 adds audit records and counters. Schema 11 adds nullable `title` and `enriched` (default 0, backfilled to 1 for previously enriched expiring non-caption sources) to `sources`, allowing local imports to carry caller-supplied `channel`/`title`/`published_at` without triggering the 30-day API deadline. Schema 12 adds nullable JSON `languages` to `sources` for mixed-language recordings; `search.py`, `sources.py` and `semantic.py` match both `s.language` and `json_each(s.languages)` when no per-segment `p.language` override is present. All upgrades run in the same migration transaction without recomputing source hashes or citation ordinals. Keep a pre-upgrade backup; there is no downgrade command.

New v0.11 imports sort segments stably by `start` only so equal-start cues preserve input order; existing upgraded databases keep their stored ordinals and hashes unchanged. Search phrase-matches multi-word alternatives even with `match="any"`, strips English possessives (`'s`), rejects uppercase boolean `OR` with a hint, returns friendly empty-query errors, and adds `accent_insensitive=true` for `romanian` and `substring` modes. Local-only `investigate` persists a zero-budget completed run row so `run_id`, resume, cancel and `coverage` work uniformly. `MCP_TEXT_CONTENT` (`pretty`, `compact`, `omit`) defaults to `compact` as of v1.1 (`pretty` keeps the v0.13 layout; `omit` skips text blocks) and controls duplicate text blocks alongside `structuredContent`. Worker children apply `WORKER_NICE`, `WHISPER_CPU_THREADS`, `FFMPEG_THREADS` and optional `JOB_CPU_SECONDS`.

A workspace is an operator-selected database and source trust group. No tool accepts a database path. Separate services need separate quota planning. Remote MCP is stateless HTTP behind a trusted TLS terminator; stdio remains a local trusted interface. One lease bounds an active run, with shorter per-page discovery leases. Do not advance the underlying discovery ID separately. Cooperative cancellation fences future steps but cannot undo a dispatched request or a committed import.

## Discovery transactions and recovery

Start commits the plan before any network call. Resume claims one pending query using a unique lease for the investigation. The provider checks its cache and shared limits first. Immediately before an uncached dispatch it calls back into the service to reserve one search call against both daily counters in a short SQLite immediate transaction. The database lock is released before HTTP. The shared cap is keyed by provider within one database. Quota days use America/Los_Angeles, including daylight saving transitions. A failed or interrupted dispatch retains its reservation because upstream usage is uncertain.

The final transaction checks lease ownership, inserts all video-to-query matches and advances the cursor together. A digest of each next token detects pagination cycles. Failed writes leave the previous cursor intact. A replacement worker can claim an abandoned lease after 120 seconds. A late response cannot overwrite a newer worker's page. A provider cooldown during discovery is persisted across processes. Status reads the counters, query progress and matches in one transaction. Investigation operations also roll daily counters forward and prune 30-day-old plans and associated discovery data on commit. This housekeeping does not manage source retention or backups.

## Transcription queue

The CLI and MCP enqueue a validated relative path and a file identity from an open descriptor. A separate supervisor claims work under a SQLite write lock, bounds concurrency and launches one isolated Python child per job. It passes only local settings, a lease and a small environment allowlist. The child reopens the input through the same confined path checks, compares the descriptor identity before and after inference, and uses the Transcriber contract. The model revision covers local weights, tokenizer, configuration and available vocabulary files. Keep the model directory trusted, immutable and mounted read-only.

Cancellation invalidates the lease before the supervisor stops the process group, including FFmpeg. A worker that loses its supervisor watches for reparenting. Failed heartbeats leave a 30-second recovery window, then queue access marks the job failed. Retries are explicit. Source insertion, FTS indexing and a lease-checked completion update share one transaction. Failure of any step rolls the transaction back. A successful duplicate can reference the existing source. Deleting the source clears completed job references. Input names and origins are cleared on success or cancellation.

Linux uses a per-process address-space limit and macOS monitors group RSS. The supervisor checks deadlines and cancellation while the child runs. Decoder, memory and runtime limits are independent. Jobs use pipes and memory for decoded data. Failures contain fixed diagnostic messages. Both the synchronous v0.2 media path and the `worker` supervisor remain in the Python `media` runtime (the standalone Rust binary handles queue submission and job management only).

### Owner archive acquisition

The operator configures a trusted, read-only local catalog and master recordings through AUDIO_ARCHIVE_ROOT. The publisher binds an exact video ID to an authorized file digest, origin, zero-offset timeline declaration and video duration. The catalog is the authority for that binding. It must come from the rights holder independently of public metadata. No external video text can supply a file root, grant permission or select an executable. Use a case-sensitive filesystem if two IDs differ only by case. Every lookup checks the ID inside the catalog entry as well.

The caller supplies a video reference, explicit confirmation and optional language. Submission checks the catalog and opens the confined file for availability and size checks. The queue retains a fingerprint of the validated entry until completion or cancellation. The worker rechecks the fingerprint and permission at execution, before inference and after inference. Changes between the final check and commit are possible. Cancel jobs and delete affected evidence explicitly when withdrawing access.

The supervised child hashes the bounded file and decodes the first audio stream through the same pinned descriptor. It checks for file changes, compares the number of 16 kHz samples with the publisher's duration (800 samples of tolerance for codec padding), then passes those same samples to the worker transcriber. The worker rejects segments outside either timeline before saving. Decoded samples and descriptors are process-local. Completion, indexing and deletion use the existing lease and foreign key rules. No archive bytes, catalog paths or credentials enter the database. A digest and duration cannot detect an incorrect publisher mapping or an equal-length edit.

## Trust, failures and limits

- Only HTTPS requests to the fixed Google API origin are built. No redirects, user endpoints or environment proxies. Public requests use a key header. Caption requests use OAuth only, check video membership and bypass cache. The operator must supply appropriate authorization.
- Public successful API responses use a database-backed 64-entry TTL cache. The request limiter uses a rolling minute, a provider cooldown on quota/rate failures and numeric or HTTP-date Retry-After, defaulting to 60 seconds and capped at one day. No automatic charged retries. Public responses are capped at 2 MiB. HTTP operations use 15-second timeouts. Built-in clients share public cache, rolling limits and cooldown by database. One-off and saved searches use the shared daily search budget. Other databases require separate quota planning.
- File imports in imports.py pin a configured directory and open every component relative to a descriptor with symlink following disabled. Only regular files are accepted. FFmpeg receives a seekable descriptor with a fixed protocol and demuxer allowlist. It decodes one extra second to detect over-limit audio and rejects the whole job. The decoder runs with only `PATH` in its environment, and its output is counted and timed by the caller. Resource limits do not sandbox a native decoder. Isolate untrusted media processing and keep FFmpeg patched.
- Logs omit credentials and transcript bodies. Disable HTTP access logs for sensitive queries. Logs, database permissions, backups and model artifacts remain the operator's responsibility. The MCP client has the authority of the local process within its configured boundaries. Do not mount private or unrelated files under IMPORT_ROOT.
- Treat external text as potentially adversarial. Preserve source text as data. Verification, authenticity, permissions, consent and independent corroboration require separate decisions. No upstream or model-derived score implies factual accuracy.

## Security review (v1.2)

v1.2 is the result of a security review of both runtimes, the packaging and the release pipeline. Schema 12, source hashes, citations and all 45 tool schemas are unchanged. [SECURITY.md](SECURITY.md) states the trust model and how to report a problem.

**Who is trusted.** The operator alone: the environment, the database path, `IMPORT_ROOT`, `AUDIO_ARCHIVE_ROOT`, provider credentials and remote actor definitions. Tool arguments, remote actors, web pages in a local browser, provider responses and all transcript, caption, comment, metadata and media content are hostile input.

| Surface | Control |
| --- | --- |
| Local HTTP API (`api`) | Loopback bind. Serves only the `Host` names `127.0.0.1` and `localhost` (400 otherwise), which stops DNS rebinding. Refuses any request that carries `Origin`, or `Sec-Fetch-Site` other than `same-origin` or `none` (403), which stops a web page from spending provider quota or probing the index. Responses carry `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and `Cross-Origin-Resource-Policy: same-origin`. The Python wrapper no longer serves `/docs` or `/redoc`. |
| Remote MCP (`remote`) | Checked in this order, before any body is read: one exact `Host` (421); no `Origin`, cross-site `Sec-Fetch-Site` or query string (403); one valid bearer key, compared in constant time (401); `POST` (405); a declared `Content-Length` (411) of at most 2 MiB (413); the actor's window of `4 × requests_per_minute + 60` requests a minute (429); at most `max(2, READER_POOL_SIZE / 2)` calls in flight per actor (429). |
| HTTP servers | Rust: at most 256 connections, 30 seconds to send a request head and 30 seconds to send a body. Python remote server: at most 256 connections. |
| Stdio MCP (Rust) | One message is limited to six times `MAX_TRANSCRIPT_BYTES` plus 1 MiB. An oversized or undecodable message gets a parse error and the server keeps running. |
| Tool calls | In Rust a panic inside one call becomes an error result. In both runtimes only known, permitted tool names reach the audit log. Any other attempt is recorded as operation `refused` inside the actor's request window, so a caller cannot write chosen text into `diagnostics`. |
| Evidence reads | Pooled reads stop after `READ_TIMEOUT` seconds (default 30, 10 for the remote server, range 1–3600) with an error that asks for a narrower query. This bounds deep offsets and broad scans. Read connections are `query_only` and never create a database file. |
| Database files | On POSIX a new database is created with mode `0600`, and SQLite gives its journal and WAL files the same mode. An existing file keeps its mode. Backup verification snapshots live in a `0700` directory. Every connection sets `trusted_schema=OFF`. |
| Parsers | Linear time on all input. The v1.1 Python parser could be held for minutes by an unclosed WebVTT voice tag, by many cues sharing a start time or by many distinct timestamps. |
| Media decoding | FFmpeg is resolved to an absolute path, started with only `PATH`, read up to one byte past `MAX_MEDIA_SECONDS` of audio and stopped at `DECODE_TIMEOUT`. A file with frozen timestamps can no longer fill memory. |
| File imports | Rust opens every path component with `O_NOFOLLOW` and `O_CLOEXEC`. On Windows the opened handle is checked for reparse points and its final path must lie under the root, so a link swapped in after the path checks is refused. |
| Provider | `Retry-After` is capped at 86,400 seconds, so one response cannot close the shared provider for longer. The Python client asks for an uncompressed body and applies one 15-second deadline to the whole response, as the Rust client already did. |
| Credentials | Rust holds keys and tokens in a type whose debug output is `Secret(***)`. Panic reports print a source location only. The Python remote server drops log records emitted by the MCP SDK, which quote request arguments. |
| Release pipeline | Workflows default to read-only permissions. Every action and build tool is pinned to a commit or exact version. No workflow value is expanded inside a shell script. The version and tag are validated. Each asset gets a signed build provenance attestation. `.github/workflows/audit.yml` checks every locked crate and wheel against OSV weekly and on lock changes (`python scripts/audit.py`), and Dependabot proposes updates for actions, crates and base images. |

**Findings fixed.** The review found no way to read outside the configured roots, to bypass a remote role or to inject SQL. It found and fixed:

- A panic on video references such as `http:a`, which ended the Rust stdio server and made the remote server acknowledge the call without running it.
- Cross-site request forgery and DNS rebinding against the unauthenticated local API. The Rust API also accepted the test host name `testserver`.
- No connection, header-time or body limits on the Rust servers, and body reads before authentication.
- Caller-chosen operation names in the Rust audit log.
- Unbounded read time for broad or deep-offset queries.
- The three Python parser slowdowns and the Python decoder memory growth described above.
- World-readable new databases and backup snapshots under a permissive umask.
- Bundled SQLite 3.46.0, now 3.55.0, which clears RUSTSEC-2026-0459.
- Script injection paths and broad token permissions in the release workflow.

**Accepted limits.**

- `chrono` and `chrono-tz` are flagged unmaintained (RUSTSEC-2026-0543, RUSTSEC-2026-0555) with no known vulnerability. They are listed as accepted in `scripts/audit.py` until replaced ([#19](https://github.com/misarescu/youtube-investigator/issues/19)).
- In rollback-journal mode one long read can delay writers for up to the 15-second busy timeout. The 10-second remote read limit stays below it. `REMOTE_WAL=true` removes the contention.
- An authenticated actor can still add rows (findings, tasks, runs, result sets) at its granted request rate. Size `requests_per_minute` and disk for that and run `maintenance` cleanup ([#21](https://github.com/misarescu/youtube-investigator/issues/21)).
- Only `search` requests count against `DISCOVERY_DAILY_BUDGET`. Other provider calls are bounded by the per-minute limiter ([#20](https://github.com/misarescu/youtube-investigator/issues/20)).
- The local API has no authentication. Any local process can read the index through it. Do not run it on a machine shared with users who must not see the index.
- The decoder limits are not a sandbox. Process untrusted media in an isolated environment and keep FFmpeg patched.

Smaller follow-ups are collected in [#22](https://github.com/misarescu/youtube-investigator/issues/22).

## Dependency review

Checked upstream documentation, package metadata and releases on 2026-12-16. Version ranges live in [pyproject.toml](pyproject.toml). The reviewed environment used Python 3.12.16 and SQLite 3.54.1. The declared minimum Python is 3.11.

| Component | Reviewed release and license | Decision |
| --- | --- | --- |
| [MCP Python SDK](https://py.sdk.modelcontextprotocol.io/v1/) | 1.30.0, MIT | Retain the supported 1.x maintenance line for Python compatibility wrappers and test harnesses. See the migration trial below. |
| [HTTPX](https://www.python-httpx.org/quickstart/) | 0.29.0, BSD-3-Clause | Already used by MCP. A small fixed REST adapter covers the required endpoints. The alternative google-api-python-client 2.204.1 is Apache-2.0 and adds a broader client stack. |
| [Pydantic](https://docs.pydantic.dev/latest/) and [Settings](https://docs.pydantic.dev/latest/concepts/pydantic_settings/) | 2.14.4 and 2.16.4, MIT | Active releases. Shared validation and typed environment settings. |
| [FastAPI](https://fastapi.tiangolo.com/) and [Uvicorn](https://uvicorn.dev/settings/) | 0.168.1 MIT, 0.57.0 BSD-3-Clause | Active releases. Optional local HTTP surface with validated response schemas. |
| [Faster-Whisper](https://github.com/SYSTRAN/faster-whisper) | 1.2.1, MIT | Last PyPI release October 2025, upstream activity November 2026. Optional local inference. Check model licenses independently. |
| [FFmpeg](https://ffmpeg.org/ffmpeg-protocols.html#fd) | Host 9.0.2 GPLv3+, license varies by build | External binary with seekable descriptor input. Review [distribution terms](https://ffmpeg.org/legal.html) for the actual build. |
| [SQLite FTS5](https://sqlite.org/fts5.html) | SQLite public domain | Built into the tested Python runtime. Avoids a separate index service. |
| [pytest](https://docs.pytest.org/en/stable/) | 9.2.0, MIT | Active releases. Test suite uses temporary data, real stdio and mocked upstream HTTP. |

Subtitle alternatives reviewed were [pysubs2](https://pysubs2.readthedocs.io/) 1.9.1, [webvtt-py](https://webvtt-py.readthedocs.io/) 0.9.0 and [srt](https://github.com/cdown/srt) 3.5.3, all MIT. The first two had 2026 releases, the last a 2023 release. Tolerant parsing and formatting transformations complicate evidence preservation. The narrow parser enforces per-block failures and keeps original cue markup. It is not a full subtitle rendering engine.

## Standalone Rust runtime (v1.0–v1.2)

In v1.0+, the primary production runtime is a compiled standalone Rust codebase ([Cargo.toml](Cargo.toml), locked by [Cargo.lock](Cargo.lock), edition 2024, `rust-version = "1.89"` verified by CI's `rust-msrv` job) producing two self-contained stripped binaries:

- **`yt-investigator`** (`src/bin/yt_investigator.rs`): CLI (including `mcp` stdio), `remote` multi-core `axum` Streamable HTTP MCP server (`src/remote.rs`), and `api` read-only local HTTP server (`src/api.rs`).
- **`yt-investigator-mcp`** (`src/bin/yt_investigator_mcp.rs`): stdio MCP `2025-11-25` JSON-RPC 2.0 server (`src/mcp.rs`) embedding the exact 45-tool schemas exported from Python FastMCP via `scripts/contracts.py --rust-schemas` (`src/mcp_schemas.json`; `contracts/v3.json` holds the golden call replay sequence).

The Rust runtime uses bundled SQLite/FTS5 (`rusqlite 0.44` with `bundled`, `functions`, `backup`, `hooks`, `vtab`; SQLite 3.55.0), native Rust SQLite `matches_query` UDFs with `unicode61` fast-path bypass (`src/search.rs`), confined file imports via POSIX `openat`/`O_NOFOLLOW` and Windows symlink/reparse-point and reserved-device-name checks (`src/imports.rs`), persistent mutex-serialized WAL `synchronous=NORMAL` audit writes (`src/operations.rs`), O(N) `yt_transcript` parsing (`src/parsers.rs`), cached semantic model loading with bounded FTS5 range scans (`src/semantic.rs`), and exact bit-for-bit v0.1–v0.13 SHA-256 hashing (`src/evidence.rs`) plus transactional schema 0–12 migrations (`src/db/migrate.rs`). The Python package (`youtube_investigator/`) and v0.1 entry points (`core.py`, `cli.py`, `server.py`) remain intact for compatibility, test/benchmark harnesses, and optional local Whisper media inference (`locks/media.txt`).

v1.1 fixes v1.0 retest findings while keeping schema 12, source hashes, and citations unchanged:

- **Raw panel parser**: singular spoken labels (`1 second`, `1 minute`, `1 hour`) now take precedence when the following cue text starts with `s`/`S` (tested with `tests/fixtures/raw_panel/` and opt-in `RAW_PANEL_DUMPS` parity checks), using a per-shape `OnceLock` cache in Rust.
- **Validation & ergonomics**: `serde_path_to_error` names failing JSON field paths (`src/error.rs`); numeric bounds, allowed choices, hex IDs, and `EVIDENCE_ID_ERROR` report descriptive errors; `start_investigation` accepts `{"request": {...}}`; `list_sources(view="summary")` (CLI `sources --view summary`) returns a slim 7-field inventory; `MCP_TEXT_CONTENT` defaults to `compact` (`pretty` keeps v0.13 per-item blocks); all CLI subcommands include `--help` descriptions.
- **Export & audit parity**: all 7 export formats match v0.13 byte for byte, `audit_citations` preserves top-level and first-seen `counts` key order, and `examples/stdio_load.rs` measures sustained multi-client `stdio` throughput.

### Rust crate dependency review (v1.0–v1.2)

Checked crate releases and licenses via [Cargo.lock](Cargo.lock) (`edition 2024`, MSRV `1.89`):

| Crate | Version and license | Role |
| --- | --- | --- |
| `rusqlite` / `libsqlite3-sys` | 0.44.0 / 0.41.0, MIT (SQLite 3.55.0, public domain) | Bundled SQLite/FTS5, custom UDFs, online backup API, progress handler for the read time limit |
| `axum` / `tokio` | 0.8.9 / 1.54.2, MIT | Multi-core Streamable HTTP MCP (`remote`) and local read-only REST API (`api`) |
| `hyper` / `hyper-util` | 1.13.1 / 0.1.22, MIT | Already required by `axum`. Used directly since v1.2 to serve with a connection cap and a request-head timeout (`src/http.rs`) |
| `reqwest` / `rustls` | 0.12.28 / 0.23.49, MIT OR Apache-2.0 | HTTPS-only YouTube Data API v3 client (no OpenSSL dependency) |
| `serde` / `serde_json` | 1.0.230 / 1.0.157, MIT OR Apache-2.0 | Strict boundary validation and key-order-preserving JSON |
| `serde_path_to_error` | 0.1.20, MIT OR Apache-2.0 | Field-path reporting for JSON validation errors |
| `clap` | 4.6.10, MIT OR Apache-2.0 | CLI argument parsing |
| `chrono` / `chrono-tz` | 0.4.46 / 0.10.4, MIT OR Apache-2.0 | UTC timestamps and `America/Los_Angeles` quota day boundaries. Flagged unmaintained in December 2026 with no known vulnerability; see [Security review](#security-review-v12) |
| `regex` / `unicode-normalization` | 1.13.2 / 0.1.26, MIT OR Apache-2.0 | Subtitle/transcript parsers, analysis cues, NFC/NFD normalization |
| `sha2` / `hex` / `subtle` | 0.10.9 / 0.4.3 / 2.6.1, MIT OR Apache-2.0 / BSD-3-Clause | Immutable v0.1–v0.13 source SHA-256 digests and constant-time bearer comparison |
| `libc` / `csv` / `httpdate` / `url` / `uuid` / `thiserror` | Locked in `Cargo.lock`, MIT OR Apache-2.0 | POSIX `openat`/`O_NOFOLLOW`, CSV export, `Retry-After`, URL parsing, job/run IDs |

## Release and rollback

**Build inputs.** Development targets CPython 3.11 through 3.15 and Rust 1.89+. The multi-stage [Dockerfile](Dockerfile) uses a digest-pinned `rust:1-slim-trixie` builder; the default core image (`WITH_MEDIA=0`, `youtube-investigator:v1-0`) uses `debian:trixie-slim` with zero Python runtime and pins `ca-certificates`, `libc-bin`, and `libc6`, while the optional media image (`WITH_MEDIA=1`, `youtube-investigator:v1-1`) uses `python:3.12-slim-trixie` with pinned glibc, OpenSSL, FFmpeg, `libgomp1`, and `locks/build.txt` + `locks/media.txt`. Standalone Python environments use `locks/core.txt` and `locks/media.txt`. Linux arm64 and amd64 wheel hashes live under [locks](locks/). Build isolation is disabled only after installing the locked build backend. Debian transitive dependencies still resolve from the configured archive. Rebuilds can differ as the archive changes or fail when a pin is retired. Preserve tested image digests for exact rollback. In CI, `.github/workflows/release.yml` publishes releases only on tags; manual `workflow_dispatch` runs without a `tag` input build and upload artifacts as a dry run without creating a release. Since v1.2 the publish job attests the build provenance of every asset before it creates the release.

**Dependency updates.** Review upstream release activity, supported interpreters, license files and security advisories. Run `python scripts/audit.py` to check every locked crate and wheel against OSV; it sends package names and versions only, and CI runs it weekly and on lock changes. Update the base digest, package ranges and Debian pins deliberately. Regenerate the locks with `python scripts/lock.py` from the repository root using Docker and Python 3.11+. The script resolves wheels with the pinned image's pip and rejects differing architecture version sets. Inspect the diff, compare wheel SHA-256 values with PyPI and run the complete matrix and both image tests. Use `docker run --rm --network none youtube-investigator:v1-1 python -m pip inspect` for installed Python metadata in the media profile (the `v1-0` core image contains no Python interpreter) and review bundled licenses when metadata is missing. Review Debian copyright files, FFmpeg build flags, source distribution obligations and the model license before redistributing. Apache-2.0 applies to this project's own code. Setuptools 84.2.1 (MIT) supports the SPDX package metadata. The CI checkout and Python setup actions are MIT licensed and pinned by commit.

**SDK decision, 2026-12-16.** An isolated [MCP 2.3.0 migration trial](https://py.sdk.modelcontextprotocol.io/migration/) failed before initialization because the FastMCP import was removed. Substituting MCPServer allowed initialization and legacy tool discovery. The unchanged schema test then failed on outputSchema. Updating Python client access to input_schema, output_schema, structured_content and is_error in the temporary copy passed the real stdio workflow, including aliases and structured list results. Keep 1.30.0 in the deployment locks and the supported 1.x range in the package for this release. Move server, example clients and in-memory test helpers together in a separate migration with wire-schema comparisons.

### Checklist

1. Review the [milestone](https://github.com/misarescu/youtube-investigator/milestones), working tree, migration tests and license inventory. Keep the development version until release criteria are met.
2. Run `cargo test --offline --locked`, `cargo build --release --offline --locked --bins`, `sh scripts/check.sh` with the dev and media extras, `sh scripts/matrix.sh` for the five clean core environments and `sh scripts/images.sh` for both builds. The matrix installs dependencies before disabling networking for tests. The image checks verify UID 10001, offline discovery, ingestion, retrieval and media imports. CI never needs channel credentials, private media or model downloads.
3. Exercise WAV and MP4 with authorized local speech and a read-only model. Run the separate permissioned caption check per [docs/youtube-live.md](docs/youtube-live.md#authorized-caption-smoke-check). Record only the date, outcome and any unverified cases.
4. Scan both images before promotion using an approved scanner, for example `trivy image --severity HIGH,CRITICAL --exit-code 1 youtube-investigator:v1-0` and the same command for `youtube-investigator:v1-1`. Review findings, patch the affected base or dependency, regenerate locks and retest. Document any accepted exception, owner and review date. Rebuild on security advisories. Never silently loosen a pin.
5. Stop writers and workers. Make an encrypted, access-controlled SQLite backup with the SQLite backup API. Record the previous image digest and schema. Validate the upgrade on a copy, including citation resolution, expiry preview, FTS integrity and pending job state. Review the new release metadata before tagging.
6. For rollback, stop new processes and restore a matching pre-upgrade backup and executable in isolation. Reconcile all deletions and revocations since backup, remove expired data and review queued jobs before reconnecting clients. Older binaries lack expiry enforcement. Never point them at an upgraded database or serve an unreviewed backup.

### v0.3 local verification on 2026-12-16

CPython 3.12.16 on macOS passed all 103 pytest cases, the original three unittests, Ruff and the stdio examples. The Linux arm64 core matrix passed 100 tests per interpreter on 3.11–3.15. The two FFmpeg tests and the NumPy adapter test skipped in each minimal environment. FastAPI's TestClient reported an upstream HTTPX deprecation warning. The media-enabled host ran all three optional tests. Both non-root container profiles passed network-disabled fixture checks. Synthetic WAV and MP4 jobs completed on the host and in the offline media image using a pre-provisioned tiny model. A longer synthetic recording also passed cancellation during real decode and inference, and killing the supervisor resulted in a failed job after lease expiry with no partial evidence. The installed package reported Apache-2.0 and included LICENSE.

Live public discovery and metadata passed through a temporary MCP server. The first handle lookup led to an unavailable uploads playlist. Channel search identified the active publisher, and all 15 MCP results matched its recent uploads. The newest video's publication time and metadata agreed across lookups. The API reported no captions. No transcript or evidence source was stored. Live authorized caption verification, hosted CI, native amd64 execution and vulnerability scans remain outstanding.

### v0.4 local verification on 2026-12-16

CPython 3.12.16 on macOS passed all 128 pytest cases, three unittests, Ruff and the offline MCP examples. In the Linux arm64 matrix, each of Python 3.11–3.15 passed 125 cases and skipped the two FFmpeg cases and one NumPy case. The TestClient deprecation warning remains. Both image profiles passed network-disabled fixture checks.

The release wheel was built offline with the locked build backend. Installation in an isolated target passed fixture ingestion and search. A SQLite backup made with the v0.3 release and upgraded by the installed wheel preserved the source hash, citation and queued local job. Duplicate detection, expiry preview, SQLite integrity, foreign keys and FTS integrity passed.

The redacted archive smoke client passed on macOS with synthetic speech in WAV and captionless MP4, a local tiny model, real stdio MCP and the supervised worker. It resolved search hits and timestamped citations for both formats. A rights-holder recording independently matched to a live captionless YouTube video remains unverified.

**Container security review, 2026-12-16.** Docker Scout on Linux arm64 identified five high-severity findings with available fixes in each profile. The pinned glibc and OpenSSL updates cleared those five on rebuild. Running `docker scout cves --only-severity critical,high local://youtube-investigator:v04-0` and repeating for v04-1 found zero critical findings. One high remained in core (Perl) and 20 in media (Perl, FFmpeg, Expat, Kerberos and Speex). Scout listed no fixed version for these findings. The release distributes the Python wheel and checksums only. Keep the images out of deployment pending remediation or a documented risk review. Rebuild and rescan before deployment, and isolate media decoding.

### v0.5 local verification on 2026-12-16

CPython 3.12.16 on macOS passed all 175 tests, the three compatibility unittests, Ruff and the offline MCP and caption examples. The Linux arm64 matrix passed 172 tests on each of Python 3.11–3.15. The minimal environments skipped two FFmpeg cases and one NumPy case and reported the upstream TestClient deprecation warning. The host ran all three optional tests. Live captions, a fresh pre-provisioned speech model run and native amd64 execution were not verified in this release.

The release wheel was built offline with the locked backend. The packaged CLI and stdio server opened a SQLite backup created by the published v0.4 wheel. The upgrade preserved the existing source ID, duplicate detection, timestamped citation and queued job. Chapter import, repeated starts, language inventory, multilingual search, unknown source errors and SQLite, foreign key and FTS integrity checks passed. The previous wheel could still resolve the citation in the untouched original.

Both local profiles passed network-disabled fixture checks. Docker Scout reported zero critical findings in either Linux arm64 image. Core had one high finding in Perl. Media had ten high findings across Expat, Kerberos, Perl and Speex. Scout listed no fixed version for these findings. The release distributes the wheel and checksum only. Keep both images out of deployment pending remediation or a documented risk review.

### v0.5.1 local verification on 2026-12-16

CPython 3.12.16 on macOS passed all 177 tests, three compatibility unittests, Ruff and the offline MCP and caption examples. Each Linux arm64 core environment on Python 3.11–3.15 passed 174 tests, skipped two FFmpeg cases and one NumPy case and reported the upstream TestClient deprecation warning. The three optional tests passed on the host. Live captions, fresh speech-model inference and native amd64 execution were not verified.

The wheel built offline with the locked backend. Its CLI and stdio server opened a SQLite backup created by the published v0.5 wheel. Schema 5, existing citations, chapters, deadlines and a queued job were preserved. All 29 MCP tools were discoverable. Both search names passed the Romanian spelling and inflection checks. Reimporting the same enriched input renewed the deadlines without changing its source ID or citations. SQLite, foreign key and FTS integrity checks passed.

Both local profiles passed network-disabled fixture checks. Docker Scout reported no critical findings on Linux arm64. Core had one high finding in Perl. Media had ten high findings across Expat, Kerberos, Perl and Speex. No fixed versions were listed. The images remain local pending remediation or a documented risk review. The release includes the wheel and checksum.

### v0.10 local verification on 2026-12-16

On macOS arm64 with Python 3.12.16 and SQLite 3.54.1, `sh scripts/check.sh` passed
288 pytest cases, three compatibility unittests, both Ruff checks and the offline
MCP and caption examples. Python 3.11–3.15 each passed 285 tests in Linux arm64
core containers with three optional skips and the upstream TestClient warning.
Both FFmpeg cases and the NumPy case passed on the host. A separate offline
WAV and MP4 smoke test used synthetic speech and a read-only Whisper tiny model.
Eight local and archive submissions shared four worker attempts. The CLI and
stdio MCP resolved timestamped citations.

The wheel built offline with the locked backend. Its installed CLI and stdio
server upgraded a SQLite backup made with the published v0.5.1 wheel from
schema 5 to 10. All 43 tools advertised output schemas. Existing hashes,
chapters, citations, Romanian searches, duplicate detection, deadline renewal
and pending job state survived. SQLite, foreign key, FTS and backup checks
passed. The previous wheel read the untouched original. Migration tests also
verified rollback after a failed schema change.

The [shared service benchmark](docs/benchmark.md#shared-service) met steady
latency and compact response targets for 100 authenticated clients on 10 million
synthetic passages with WAL enabled. One of three subsequent installed-wheel
runs missed the steady search target. Both repeat runs passed. Simultaneous
bursts exceeded the steady latency targets. Network latency, model quality, live YouTube authorization,
external notifications and a deployed TLS proxy remain unverified.

Both non-root image profiles passed network-disabled fixture checks locally.
There was no new vulnerability scan for v0.10. Keep both images out of
deployment pending a fresh approved scan and review of outstanding findings.
The release distributes the wheel and checksum only.

### v0.11 local verification on 2026-12-16

On macOS arm64 with Python 3.12.16 and SQLite 3.54.1, `sh scripts/check.sh` passed
299 pytest cases (including both FFmpeg fd cases and the NumPy Whisper adapter
case, zero skips), three compatibility unittests, both Ruff checks, and the
offline MCP and fixture caption smoke examples. All 44 MCP tools advertised
structured output schemas and replayed `contracts/v2.json` cleanly while
retaining `contracts/v1.json` and the legacy v0.1 SHA-256 vector.

Schema upgrade tests verified transactional upgrades from schemas 3, 4, 5 and 10
to schema 11, preserving existing citations, hashes and `enriched` flags, and
verified rollback on failure. The [pooled HTTP benchmark](docs/benchmark.md#v011-pooled-http-concurrency-check)
passed all steady targets over in-process ASGI with WAL and an 8-connection read
pool (80.6 calls/s at 8 clients, 160.5 calls/s at 32 clients, 82.8% compact byte
reduction with clickable `youtu.be` URLs and zero errors). Docker matrix, container image builds, loopback TCP `--http` benchmarks outside
the sandbox, live YouTube OAuth caption downloads, fresh speech-model inference
and container vulnerability scans remain unverified in this run.

### v0.12 local verification on 2026-12-16

On macOS arm64 with Python 3.12.16 and SQLite 3.54.1, `sh scripts/check.sh` passed
303 pytest cases (including both FFmpeg `fd` cases and the NumPy Whisper adapter
case, zero skips), three compatibility unittests, both Ruff checks, and the
offline MCP and fixture caption smoke examples. All 44 MCP tools advertised
structured output schemas and replayed `contracts/v3.json` cleanly while
preserving `contracts/v2.json`, `contracts/v1.json`, and all v0.1/v0.11 source
hashes. Schema upgrade tests verified transactional migrations from schemas
3, 4, 5 and 10 to schema 12. Live YouTube `@handle` resolution, container builds,
live OAuth captions, fresh speech-model inference and container vulnerability
scans remain unverified in this run.

### v0.13 local verification on 2026-12-16

On macOS arm64 with Python 3.12.16 and SQLite 3.54.1, `sh scripts/check.sh` passed
304 pytest cases (including both FFmpeg `fd` cases and the NumPy Whisper adapter
case, zero skips), three compatibility unittests, both Ruff checks, and the
offline MCP and fixture caption smoke examples. All 45 MCP tools advertised
structured output schemas (including explicit `accent_insensitive` and
`case_sensitive` schema descriptions) and replayed `contracts/v3.json` cleanly.
Direct row materialization in `Store.evidence()`, fast-path full-page budgeting
in `results.page()`, and stdio reader pooling in `mcp_server.main()` cut the
400-call search/`research_results` micro-profile from 0.863 s to 0.451 s (1.9×).
Live YouTube `@handle` calls, container builds, live OAuth captions, fresh
speech-model inference and container vulnerability scans remain unverified in
this run.

### v1.0 local verification on 2026-12-16

On macOS arm64 (Apple M1 Pro, 10 logical CPUs, 16 GiB RAM) with Rust `1.100.1`,
Python `3.12.16`, and SQLite `3.54.1`:

- `cargo test --offline` passed all 9 Rust unit and integration tests (0 warnings).
- `sh scripts/check.sh` passed **317 pytest cases (0 skips)** — including all 13
  cross-implementation Rust parity tests (`tests/test_rust_parity.py`: exact 45-tool
  MCP schema match against `scripts/contracts.py`, full `contracts/v3.json`, `v2.json`,
  and `v1.json` stdio replays, bit-for-bit v0.1–v0.13 SHA-256 parity, schema 0/3/4/5/10 → 12
  transactional upgrades and broken-migration rollbacks, Romanian/substring/case-sensitive
  native Rust UDF checks, and loopback TCP Streamable HTTP MCP with bearer auth, RBAC,
  Origin rejection, WAL, and `MCP_TEXT_CONTENT=omit`), both FFmpeg `fd` tests, the NumPy
  Whisper adapter test, 3 legacy compatibility unittests, Ruff check/format, and both
  offline MCP and fixture caption examples.
- `sh scripts/matrix.sh` passed 301 core tests, 3 compatibility unittests, Ruff, and both
  offline examples on each of **Python 3.11, 3.12, 3.13, 3.14, and 3.15** in network-disabled
  Linux arm64 containers (16 expected skips per minimal Python container: 2 FFmpeg, 1 NumPy,
  13 Rust-binary parity tests).
- `sh scripts/images.sh` built and verified both digest-pinned multi-stage Linux arm64
  containers under `--network none` as UID 10001:
  - `youtube-investigator:v1-0` (pure Rust core, `debian:trixie-slim`, zero Python runtime,
    56 MB compressed / 134 MB uncompressed, 112 packages) passed all fixture CLI checks.
  - `youtube-investigator:v1-1` (Rust binaries + pinned `ffmpeg` `fd` + `libgomp1` + locked
    `locks/media.txt` `faster-whisper`/`numpy`, 370 MB compressed / 907 MB uncompressed,
    536 packages) passed all fixture CLI and media checks.
- **Container vulnerability scan (`docker scout cves --only-severity critical,high`)**:
  - `youtube-investigator:v1-0`: **0 Critical, 0 fixable High, 0 Rust crate CVEs** (after
    pinning `libc-bin=2.41-12+deb13u6 libc6=2.41-12+deb13u6` in `runtime-0`); 1 unfixed
    High remains in Debian base `perl 5.40.1-6+deb13u1` (`CVE-2026-148636`).
  - `youtube-investigator:v1-1`: **0 Critical, 0 fixable High, 0 Rust crate CVEs**; 10
    unfixed Highs remain in Debian packages (`expat`, `krb5`, `perl`, `speex`).
- **Benchmarks**: Full before/after measurements across 100k, 1M, and 10M synthetic passages
  (including 100-client 10M-passage loopback TCP Streamable HTTP MCP, 32-client 100k loopback
  TCP, 8-client `stdio`, native Rust UDFs, parsers, semantic search, and analysis) are
  recorded in [docs/v1-evaluation.md](docs/v1-evaluation.md) and [docs/benchmark.md](docs/benchmark.md).
- **Explicitly unverified in this run**: live YouTube Data API / `@handle` calls, live OAuth
  caption downloads, fresh local Whisper model inference on speech audio, native `linux/amd64`
  container execution, and hosted CI runs.

### v1.1 verification on 2026-12-17

On macOS arm64 (release binaries `yt-investigator` / `yt-investigator-mcp` `1.1.0`, Python `3.12.16`):

- `sh scripts/check.sh` passed **325 pytest cases** (with 2 expected skips in the sandbox: loopback TCP HTTP parity and opt-in `RAW_PANEL_DUMPS`), 3 compatibility unittests, Ruff check/format, `examples/offline_mcp.py`, and `examples/caption_smoke.py --fixture`. (In PR #16's host verification, pytest passed 327 cases including real `RAW_PANEL_DUMPS`, and CI verified `cargo test --offline --locked` on Rust stable and MSRV `1.89.0`, Python `3.11`–`3.15`, and both container images.)
- Verified byte-for-byte Rust/Python parity across all 7 export formats, `audit_citations` key ordering, `list_sources(view="summary")`, `MCP_TEXT_CONTENT` (`compact`/`pretty`/`omit`), `start_investigation` `{"request": {...}}` envelope, Romanian default accent sensitivity, field-path/range validation errors (`EVIDENCE_ID_ERROR`), and `tests/fixtures/raw_panel/` synthetic fixtures.
- **Explicitly unverified in this run**: live YouTube Data API / `@handle` calls, live OAuth caption downloads, and fresh local Whisper inference on speech audio.

### v1.2 verification on 2026-12-17

On macOS arm64 (release binaries `yt-investigator` / `yt-investigator-mcp` `1.2.0`, Rust `1.100.1`, Python `3.12.16`, SQLite `3.55.0` bundled in Rust and `3.54.1` in Python):

- `cargo test --offline --locked` passed **29 tests** (7 unit, 10 in `tests/rust_integration.rs`, 12 in the new `tests/security.rs`) and `cargo build --release --offline --locked --bins` succeeded.
- `sh scripts/check.sh` passed **346 pytest cases** (1 expected skip: opt-in `RAW_PANEL_DUMPS`), including 20 new cases in `tests/test_security.py` and the Rust/Python parity cases against the release binaries, plus 3 compatibility unittests, Ruff check/format, `examples/offline_mcp.py`, and `examples/caption_smoke.py --fixture`.
- `sh scripts/images.sh` built both images and passed their checks with container networking disabled (UID 10001, discovery, ingestion, pooled `languages` read, `maintenance` backup verification, search).
- `python scripts/audit.py` checked 260 locked crates and wheels against OSV: no open advisory, two accepted maintenance notices (`chrono`, `chrono-tz`).
- Probes of the release binaries over loopback confirmed the statuses in the [security review](#security-review-v12): the API answered 200 to a plain request, 403 to `Origin` and to `Sec-Fetch-Site: cross-site`, 400 to a foreign `Host` and 422 to `video=http:a`; the remote endpoint answered 401 without a key, 403 to a cross-site request and recorded a forbidden tool as `refused`; the new database file had mode `0600`.
- The Windows import code was type-checked for `x86_64-pc-windows-msvc`; CI builds and tests it on `windows-latest`.
- **Explicitly unverified in this run**: live YouTube Data API and OAuth caption calls, local Whisper inference on speech audio, a real TLS proxy in front of the remote service, and the Windows link-swap refusal under an actual race.
