# Architecture and audit

## Runtime boundaries

The v1 application is one Rust crate with two executables. [Cargo.toml](Cargo.toml) sets edition 2024 and Rust 1.89 as the minimum toolchain. [Cargo.lock](Cargo.lock) pins the dependency graph.

- **Adapters** in `src/cli.rs`, `src/mcp.rs`, `src/remote.rs` and `src/api.rs` expose the CLI, stdio and Streamable HTTP MCP, and the read-only local HTTP API. The CLI starts each service as a subcommand. The dedicated `yt-investigator-mcp` executable runs the same stdio handler. The server embeds [43 tool schemas](src/mcp_schemas.json) and the [contract replay](docs/contracts.md) exercises the installed protocol over pipes.
- **Configuration** in `src/config.rs` reads environment variables. Paths, models, endpoints and credentials belong to the operator. Clients provide bounded arguments validated by the handlers and typed Serde requests.
- **Providers** in `src/providers.rs` use the official YouTube Data API v3 or an explicitly selected [synthetic fixture](src/fixture.json). A failed live call never falls back to fictional evidence.
- **Acquisition** in `src/ingestion.rs` validates the video and provenance, optionally enriches metadata and selects one input. `src/parsers.rs` parses the entire transcript. Authorized media uses a separate Rust worker and an optional inference binding.
- **Evidence** in `src/evidence.rs` defines numeric intervals, source versions, receipt fields and the unverified evidence contract. Each source records the caller's origin, ingestion time and optional metadata. Captions record the authorized track. Transcription records the local model and revision.
- **Storage and retrieval** in `src/db/` and `src/search.rs` use bundled SQLite, foreign keys, bound parameters and FTS5 with stable ranking. Optional analysis and findings never modify original passages.
- **Resumable discovery** in `src/investigations.rs` persists plans, provider identity, cursors, page counts, video IDs and budgets. Titles and descriptions stay out of the discovery tables. Importing evidence requires separate authorization.

## Storage invariants

A source is an immutable transcript version. Its SHA-256 digest covers canonical video ID, provenance, ordered numeric intervals, text and optional annotations. Different origins, supplied language, enrichment or extraction metadata can intentionally produce separate versions. Text including whitespace is retained. Each passage gets a one-based ordinal in timestamp order. Evidence IDs combine source ID and ordinal, independent of SQLite row IDs. The source URL uses the validated ID and timestamp links floor start seconds. Context overlaps half-open intervals, so adjacent cues do not double count at a boundary.

[The initializer](src/db/migrate.rs) builds a fresh workspace from the [schema 12 baseline](src/db/schema.sql) and the [schema 13](src/db/schema13.sql) and [schema 14](src/db/schema14.sql) migrations in one immediate transaction. It upgrades existing v1 schema-12 and schema-13 workspaces in place. Before any change it checks the required tables and compares every trigger and view against the shipped definitions. Schema 13 introduces a provider unit budget and saved-set ownership. Recorded search charges carry forward, and previously unattributed sets belong to `local`. Schema 14 adds the `speaker_labels` table for manual attributions. A source ID hashes the speaker tags ingested with its passages, so a label never touches `passages`: it is keyed by citation, records its author and time, and is deleted with its passage. Evidence, FTS rows, citation ordinals and job records are unchanged. Nonempty unversioned databases and earlier layouts are refused.

The unique source key resolves concurrent duplicate inserts. Source, relational passages and the external-content FTS5 index are written in one transaction. A passage deletion trigger issues the FTS5 external-content delete command with the original text. Scoped deletion and expiry select IDs under an immediate write lock, delete passages before sources, compact the FTS index and advance the cache generation atomically. The cache_epoch trigger invalidates the shared public response cache and outstanding cache leases immediately. OAuth responses bypass the cache. Raw SQL mutations remain unsupported. SQLite secure_delete and index compaction do not guarantee forensic erasure of files, journals or backups.

The evidence join and source inventory both enforce absolute UTC expiry independently of cleanup. A 25-day reminder leaves five days for a manual refresh under the [30-day API data rule](https://developers.google.com/youtube/terms/developer-policies). A fresh caption download or expiring metadata lookup that produces the same digest renews deadlines without changing extraction time. A local duplicate without fresh provider data, or one submitted with `no_expiry`, cannot remove a deadline or revive an expired version. Different content produces a separate immutable version. A concurrent deletion or expiry invalidates the refresh before commit. Enriched local imports share a deadline with their provider metadata. Unenriched files and synthetic caption tracks have no platform deadline.

The source digest includes nonempty chapter headings and any acquisition record. Different recording bytes produce distinct versions even when recognized words and model match. Headings have no passage ordinal or FTS entry. Equal-start cues retain their input order, and the receipt counts repeated starts separately from whole-source deduplication.

Reads scoped to a source ID check availability and retrieve results in one SQLite read transaction using the same expiry cutoff. A concurrent removal yields either a consistent page or an unavailable error. A valid source can still have an empty result page. Citation lookup retains its own evidence-not-found response.

Search keeps combining marks and joiners with the surrounding query letters. The primary query and caller-supplied translations or other variants share one input budget. `match="all"` and `match="any"` join words with AND or OR, while `match="phrase"` uses FTS5 `+` adjacency; multi-word `alternatives` always match as adjacent phrases, and `match="any"` with alternatives phrase-matches the primary query too. The groups are joined with OR in a single search, so each matching passage appears once. FTS5 receives a bound expression of quoted words. Prefix mode adds a wildcard after each quoted word (or after the final word only in phrase mode).

Romanian mode expands the `-ărie` and `-itate` families and selected consonant stems, and remains **accent-sensitive by default** (`accent_insensitive=false`) so a connection-local function checks each candidate's original words against the same variant groups before pagination, distinguishing `primarii` from `primării`. Setting `accent_insensitive=true` folds diacritics (matching SQLite's `unicode61` tokenizer when `case_sensitive=false`, which lets the Rust runtime skip the per-row UDF). Setting `case_sensitive=true` enforces exact letter case (and respects `accent_insensitive` in `exact`/`prefix` modes). Comparisons normalize case, NFC and legacy Romanian cedillas. Search leaves the index, stored spelling, citation and verification status unchanged.

Substring mode bypasses the FTS5 word boundaries for scripts without spaces. A connection-local SQLite function applies Unicode case folding and NFC normalization to each candidate and tests the same groups before pagination. It scans in passage ID order, without BM25 ranking. Language inventory and filters use segment tags with a source fallback. Inventory groups by the full lowercased tag. Search matches that tag and descendants separated by a hyphen. Neither operation infers language or requests translations from an external service.

## Concurrent workspaces

Core readers admit `READER_POOL_SIZE` simultaneous SQLite connections per process per absolute database path (default 4, remote default 8, maximum 32). Up to 256 waiters queue for 15 seconds. The HTTP and stdio servers keep idle `query_only` connections warm until shutdown. Each completed read rolls back its snapshot and clears query-specific matchers. Stop clients before restoring or replacing a database. This optimization does not pool across subprocesses or provide a shared filesystem protocol.

The database holds provider coordination, job subscriptions, citation-only result sets, cooperative tasks, bounded runs, findings and independent reviews, monitors, a metadata change feed, audit records and counters. Deleting any referenced source removes the dependent finding and its review history. Reads check all referenced deadlines. Search and inventory use source language tags unless a segment has an explicit override.

A workspace is an operator-selected database and source trust group. No tool accepts a database path. Separate services need separate quota planning. Remote MCP is stateless HTTP behind a trusted TLS terminator; stdio remains a local trusted interface. One lease bounds an active run, with shorter per-page discovery leases. Do not advance the underlying discovery ID separately. Cooperative cancellation fences future steps but cannot undo a dispatched request or a committed import.

## Discovery transactions and recovery

A plan can resolve a channel handle before it is saved. Resume claims one pending query using a unique lease for the investigation. The provider checks its cache and in-flight requests first. Before dispatch, one SQLite immediate transaction reserves a minute slot, [provider units](docs/shared-provider.md#daily-ledger) and any applicable search allowances, including the saved page's own budget. A refused page consumes none of them. The database lock is released before HTTP. The ledger is keyed by provider within one database. Quota days use America/Los_Angeles, including daylight saving transitions. Failed or interrupted dispatches retain their reservations because upstream usage is uncertain.

The final transaction checks lease ownership, inserts all video-to-query matches and advances the cursor together. A digest of each next token detects pagination cycles. Failed writes leave the previous cursor intact. A replacement worker can claim an abandoned lease after 120 seconds. A late response cannot overwrite a newer worker's page. A provider cooldown during discovery is persisted across processes. Status reads the counters, query progress and matches in one transaction. Investigation operations also roll daily counters forward and prune 30-day-old plans and associated discovery data on commit. This housekeeping does not manage source retention or backups.

## Transcription queue

The CLI and MCP enqueue a validated relative path and a file identity from an open descriptor. A separate supervisor claims work under a SQLite write lock, bounds concurrency and launches an isolated Rust child process group for each job. It passes only local settings, a lease and a small environment allowlist. The child reopens the input through the same confined path checks, compares the descriptor identity before and after inference, and uses the Transcriber contract. The model revision covers local weights, tokenizer, configuration and available vocabulary files. Keep the model directory trusted, immutable and mounted read-only.

Cancellation invalidates the lease before the supervisor stops the process group, including FFmpeg. A worker that loses its supervisor watches for reparenting. Failed heartbeats leave a 30-second recovery window, then queue access marks the job failed. Retries are explicit. Source insertion, FTS indexing and a lease-checked completion update share one transaction. Failure of any step rolls the transaction back. A successful duplicate can reference the existing source. Deleting the source clears completed job references. Input names and origins are cleared on success or cancellation.

Linux uses a per-process address-space limit and macOS monitors group RSS. The supervisor checks deadlines and cancellation while the child runs. Decoder, memory and runtime limits are independent. Jobs use pipes and memory for decoded data. Failures contain fixed diagnostic messages. Run `yt-investigator worker` on Linux or macOS. Media is accepted through the queue only.

The [Rust worker](src/jobs/worker.rs) starts FFmpeg on the pinned input descriptor and supplies bounded 16 kHz PCM and a JSON options line to the [Faster-Whisper binding](src/jobs/whisper_binding.py). This is the only Python source in the project. Its code is embedded at compile time. The interpreter runs in isolated mode with local weights, offline model loading and an environment that excludes the workspace, credentials and lease. The binding never opens the database. Rust checks the process exit status, output length, JSON shape, each segment and the current lease before commit.

### Owner archive acquisition

The operator configures a trusted, read-only local catalog and master recordings through AUDIO_ARCHIVE_ROOT. The publisher binds an exact video ID to an authorized file digest, origin, zero-offset timeline declaration and video duration. The catalog is the authority for that binding. It must come from the rights holder independently of public metadata. No external video text can supply a file root, grant permission or select an executable. Use a case-sensitive filesystem if two IDs differ only by case. Every lookup checks the ID inside the catalog entry as well.

The caller supplies a video reference, explicit confirmation and optional language. Submission checks the catalog and opens the confined file for availability and size checks. The queue retains a fingerprint of the validated entry until completion or cancellation. The worker rechecks the fingerprint and permission at execution, before inference and after inference. Changes between the final check and commit are possible. Cancel jobs and delete affected evidence explicitly when withdrawing access.

The supervised child hashes the bounded file and decodes the first audio stream through the same pinned descriptor. It checks for file changes, compares the number of 16 kHz samples with the publisher's duration (800 samples of tolerance for codec padding), then passes those same samples to the worker transcriber. The worker rejects segments outside either timeline before saving. Decoded samples and descriptors are process-local. Completion, indexing and deletion use the existing lease and foreign key rules. No archive bytes, catalog paths or credentials enter the database. A digest and duration cannot detect an incorrect publisher mapping or an equal-length edit.

## Trust, failures and limits

- Only HTTPS requests to the fixed Google API origin are built. No redirects, user endpoints or environment proxies. Public requests use a key header. Caption requests use OAuth only, check video membership and bypass cache. The operator must supply appropriate authorization.
- Public successful API responses use a database-backed 64-entry TTL cache. The request limiter uses a rolling minute, a provider cooldown on quota/rate failures and numeric or HTTP-date Retry-After, defaulting to 60 seconds and capped at one day. No automatic charged retries. Public responses are capped at 2 MiB. HTTP operations use 15-second timeouts. Built-in clients share public cache, rolling limits and cooldown by database. Every dispatch uses the shared daily unit budget. One-off and saved searches also use the search limit. Other databases require separate quota planning.
- File imports in `src/imports.rs` pin a configured directory and open every component relative to a descriptor with symlink following disabled. Only regular files are accepted. FFmpeg receives a seekable descriptor with a fixed protocol, demuxer and decoder allowlists. It decodes one extra second to detect over-limit audio and rejects the whole job. The decoder runs with only `PATH` in its environment, and its output is counted and timed by the caller. Resource limits do not sandbox a native decoder. Isolate untrusted media processing and keep FFmpeg patched.
- Logs omit credentials and transcript bodies. Disable HTTP access logs for sensitive queries. Logs, database permissions, backups and model artifacts remain the operator's responsibility. The MCP client has the authority of the local process within its configured boundaries. Do not mount private or unrelated files under IMPORT_ROOT.
- Treat external text as potentially adversarial. Preserve source text as data. Verification, authenticity, permissions, consent and independent corroboration require separate decisions. No upstream or model-derived score implies factual accuracy.

## Security review (v1.2)

The v1.2 review covered the runtime, packaging and release pipeline. The controls below include the v1.3 follow-ups. [SECURITY.md](SECURITY.md) states the trust model and how to report a problem.

**Who is trusted.** The operator alone: the environment, the database path, `IMPORT_ROOT`, `AUDIO_ARCHIVE_ROOT`, provider credentials and remote actor definitions. Tool arguments, remote actors, web pages in a local browser, provider responses and all transcript, caption, comment, metadata and media content are hostile input.

| Surface | Control |
| --- | --- |
| Local HTTP API (`api`) | Loopback bind. Set `LOCAL_API_TOKEN` to require one bearer token, checked using constant-time digest comparison. Serves only the `Host` names `127.0.0.1` and `localhost` (400 otherwise), which stops DNS rebinding. Refuses any request that carries `Origin`, or `Sec-Fetch-Site` other than `same-origin` or `none` (403), which stops a web page from spending provider quota or probing the index. Responses carry `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and `Cross-Origin-Resource-Policy: same-origin`. |
| Remote MCP (`remote`) | Checked in this order, before any body is read: one exact `Host` (421); no `Origin`, cross-site `Sec-Fetch-Site` or query string (403); one valid bearer key, compared in constant time (401); `POST` (405); a declared `Content-Length` (411) of at most 2 MiB (413); the actor's window of `4 × requests_per_minute + 60` requests a minute (429); at most `max(2, READER_POOL_SIZE / 2)` calls in flight per actor (429). |
| HTTP servers | At most 256 connections, 30 seconds to send a request head and 30 seconds to send a body. |
| Stdio MCP (Rust) | One message is limited to six times `MAX_TRANSCRIPT_BYTES` plus 1 MiB. An oversized or undecodable message gets a parse error and the server keeps running. |
| Tool calls | A panic inside one call becomes an error result. Only known, permitted tool names reach the audit log. Any other attempt is recorded as operation `refused` inside the actor's request window, so a caller cannot write chosen text into `diagnostics`. |
| Speaker labels | `label_speaker` writes only the `speaker_labels` table, as bound values under one immediate transaction. A name is 1–256 characters with no control characters. Passage text, ingested speaker tags, source hashes and citation IDs never change, and results return the label as the separate, unverified `speaker_label`. Remotely only the investigator role may label. The audit log records the operation name, never the supplied name. |
| Evidence reads | Pooled reads stop after `READ_TIMEOUT` seconds (default 30, 10 for the remote server, range 1–3600) with an error that asks for a narrower query. This bounds deep offsets and broad scans. Read connections are `query_only` and never create a database file. |
| Database files | On POSIX a new database is created with mode `0600`, and SQLite gives its journal and WAL files the same mode. An existing file keeps its mode. Backup verification snapshots live in a `0700` directory. Workspace connections set `trusted_schema=OFF`. Startup rejects unexpected triggers and views. |
| Parsers | Linear time on all input. |
| Media decoding | FFmpeg is resolved to an absolute path, started with only `PATH`, read up to one byte past `MAX_MEDIA_SECONDS` of audio and stopped at `DECODE_TIMEOUT`. A file with frozen timestamps can no longer fill memory. |
| File imports | Rust opens every path component with `O_NOFOLLOW` and `O_CLOEXEC`. On Windows the opened handle is checked for reparse points and its final path must lie under the root, so a link swapped in after the path checks is refused. The volume serial number and file index come from the opened handle. |
| Provider | `Retry-After` is capped at 86,400 seconds, so one response cannot close the shared provider for longer. |
| Credentials | Rust holds keys and tokens in a type whose debug output is `Secret(***)`. Panic reports print a source location only. |
| Release pipeline | Workflows default to read-only permissions. Every action and build tool is pinned to a commit or exact version. No workflow value is expanded inside a shell script. The version and tag are validated. Each asset gets a signed build provenance attestation. `.github/workflows/audit.yml` checks every locked crate and wheel against OSV weekly and on lock changes (`sh scripts/audit.sh`), and Dependabot proposes updates for actions, crates and base images. |

**Findings fixed.** The review found no way to read outside the configured roots, to bypass a remote role or to inject SQL. It found and fixed:

- A panic on video references such as `http:a`, which ended the Rust stdio server and made the remote server acknowledge the call without running it.
- Cross-site request forgery and DNS rebinding against the unauthenticated local API. The Rust API also accepted the test host name `testserver`.
- No connection, header-time or body limits on the Rust servers, and body reads before authentication.
- Caller-chosen operation names in the Rust audit log.
- Unbounded read time for broad or deep-offset queries.
- Decoder memory growth on frozen packet timestamps.
- World-readable new databases and backup snapshots under a permissive umask.
- Bundled SQLite 3.46.0, now 3.55.0, which clears RUSTSEC-2026-0459.
- Script injection paths and broad token permissions in the release workflow.

**Follow-ups in v1.3.** The [review backlog](https://github.com/misarescu/youtube-investigator/issues/22) also led to lazy compilation of entity patterns, a 100-fact limit during passage extraction and a 256-character channel filter. Retiring the pre-v1 wrappers and Python stdio server removed the two alternate request paths. Rust enforces the limits for both MCP transports.

**Accepted limits**

- `REMOTE_WAL=false` remains the default. Changing journal mode would persist across restarts and affect other clients and backup procedures. In rollback-journal mode a long read can delay writers. The 10-second remote read deadline stays below the 15-second busy timeout. Enable [WAL](docs/remote.md#concurrent-reads) for a busy database on local storage.
- [Per-actor limits](docs/remote.md) bound retained tasks, findings, reviews, runs and result sets. They do not bound total bytes, evidence, audit logs or backups. Size the disk and schedule maintenance.
- The daily unit ledger cannot observe usage from other databases or software using the same Google project.
- Without `LOCAL_API_TOKEN`, any local process can read the index through the optional API.
- Isolate untrusted media processing and keep FFmpeg patched. The decoder runs with the worker's OS permissions.

## Dependency review

The core has no interpreter or model dependency. Optional inference uses [Faster-Whisper](https://github.com/SYSTRAN/faster-whisper) 1.2.1 (MIT) and NumPy. [FFmpeg](https://ffmpeg.org/ffmpeg-protocols.html#fd) is external and its license depends on build options. Review the [distribution terms](https://ffmpeg.org/legal.html) and model licenses before redistribution.

### Rust crate dependency review (v1.0–v1.3)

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
| [`jiff`](https://docs.rs/jiff/1.1.1/jiff/) / `jiff-tzdb` | 1.1.1 / 1.0.0, Unlicense OR MIT, Rust 1.85 | UTC timestamps and RFC 3339 filters. The [static time zone macro](https://docs.rs/jiff/1.1.1/jiff/tz/macro.get.html) embeds `America/Los_Angeles` (IANA 2026f) on every platform for offline quota resets. Refresh the locked time zone data and rebuild if the rules change. |
| `regex` / `unicode-normalization` | 1.13.2 / 0.1.26, MIT OR Apache-2.0 | Subtitle/transcript parsers, analysis cues, NFC/NFD normalization |
| `sha2` / `hex` / `subtle` | 0.10.9 / 0.4.3 / 2.6.1, MIT OR Apache-2.0 / BSD-3-Clause | Immutable source SHA-256 digests and constant-time bearer comparison |
| `libc` / `csv` / `httpdate` / `url` / `uuid` / `thiserror` | Locked in `Cargo.lock`, MIT OR Apache-2.0 | POSIX `openat`/`O_NOFOLLOW`, CSV export, `Retry-After`, URL parsing, job/run IDs |

## Release and rollback

The [Dockerfile](Dockerfile) builds the Rust binaries from locked crates. The default Debian image contains no Python. The optional media image adds FFmpeg and [hash-locked binding dependencies](locks/media.txt) for Linux arm64 and amd64. Base images use pinned digests. Debian transitive dependencies still resolve from the configured archive. Retain the tested image digests for rollback.

1. Review the [milestone](https://github.com/misarescu/youtube-investigator/milestones), dependency licenses and recent advisories. Run `sh scripts/audit.sh` for the OSV check. It sends only package names and versions. Generate a candidate media lock with `sh scripts/lock-media.sh > /tmp/yi-media.txt`. Review the diff, licenses, FFmpeg build and wheel hashes for both architectures before replacing the lock.
2. Run [the release checks](docs/deployment.md#release-checks), including tests on the minimum Rust version and both non-root images with container networking disabled. Check synthetic WAV and MP4 with pre-provisioned weights. Run a permissioned [live caption check](docs/youtube-live.md#authorized-caption-smoke-check) separately. Record only the date, outcome and unverified cases.
3. Scan both images before deployment, review findings and document any accepted risks. Keep the previous executable and image digest. The [release workflow](.github/workflows/release.yml) builds native packages and signs provenance for every published asset. Dispatch without a tag for a dry run.
4. Stop writers and workers. Back up with the SQLite backup API. Test maintenance, citation lookup, expiry and pending job state on a copy. To roll back, restore a matching backup and executable in isolation. Reconcile all deletions, revocations and expired data before reconnecting clients.

The [v1.0 evaluation](docs/v1-evaluation.md) records the original measurements. Historical verification logs through v1.2 remain in the [release revision](https://github.com/misarescu/youtube-investigator/blob/1832de8/ARCHITECTURE.md).
