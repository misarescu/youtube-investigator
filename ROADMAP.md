# Roadmap

## Completed · v0.1 baseline

Initial keyword discovery and metadata, JSON imports, version hashing, SQLite FTS5, time windows, CLI and five MCP tools. Three original unittest cases retained.

## Completed · v0.2 offline evidence workflow · 2026-12-16

- [x] Audit the baseline and preserve entry points and source IDs through a transactional SQLite migration.
- [x] Add an official API provider and a credential-free fictional provider with discovery, metadata, comments and authorized caption tracks.
- [x] Support validated JSON, SRT, WebVTT, duration-bounded TXT and local Faster-Whisper media ingestion.
- [x] Persist versioned passages, optional speaker and language, provenance, unverified status, confidence when supplied and stable timestamp citations.
- [x] Expose structured MCP tools, a CLI and a read-only local FastAPI adapter.
- [x] Exercise real MCP stdio, synthetic WAV and MP4 media, offline provider failure handling, duplicate writes and rollback.

Run the fixture demo and pytest suite before resuming. No live YouTube credentials were used for this milestone. Live quota behavior, OAuth scopes and account-specific permissions require a separate authorized smoke test.

## Next · [v0.3 live investigation readiness](https://github.com/misarescu/youtube-investigator/milestone/1)

1. [Validate live YouTube access](https://github.com/misarescu/youtube-investigator/issues/1) using a restricted project and an operator-controlled channel. Reproduce the workflow offline with redacted fixtures.
2. [Manage the source lifecycle](https://github.com/misarescu/youtube-investigator/issues/2) with inventory, retention deadlines, refresh, deletion and backup/restore checks across SQLite and FTS5.
3. [Run cancellable transcription jobs](https://github.com/misarescu/youtube-investigator/issues/3) with resource limits, model revision tracking and recovery after interruption.
4. [Resume multi-query investigations](https://github.com/misarescu/youtube-investigator/issues/4) with persistent page tokens, deduplicated results, query attribution and quota budgets.
5. [Automate CI and release checks](https://github.com/misarescu/youtube-investigator/issues/5) with a Python 3.11+ matrix, locked dependencies, container checks, an MCP 2.x assessment and an owner-approved distribution license.

The release is ready when an agent can resume an authorized investigation within budget and reproduce a timestamped citation. Deleted text must disappear from retrieval, failed or cancelled jobs must leave no partial index, and the offline checks must pass from a clean checkout.

## Later milestones

- Expand channel metadata and evaluate multilingual tokenization, local embeddings and hybrid retrieval against a labeled dataset.
- Add claims, entities, relationships, timelines and contradictions. Require evidence IDs, explicit uncertainty and separate independent verification records. Evaluate cross-source corroboration before automated reports.
- Explore diarization, frame extraction and OCR with equivalent provenance controls.
- Add authenticated investigation scopes, permissions, audit logs, distributed rate controls and PostgreSQL/pgvector for concurrent agents. Keep SQLite and offline fixtures supported.
