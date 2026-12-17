# v1.0 Systems-Language Evaluation & Standalone Rust Implementation

> Historical evaluation. The commands and support decisions below describe the v1.0 migration. Use the [current benchmarks](benchmark.md) and [deployment guide](deployment.md) for this checkout.

This document records the offline v0.13 baseline profiling for [GitHub milestone #8](https://github.com/misarescu/youtube-investigator/milestone/8) and [issue #12](https://github.com/misarescu/youtube-investigator/issues/12), compares Python/SQLite optimizations against native extensions and a compiled runtime, records the operator-approved decision to deliver **v1.0 as a standalone compiled Rust runtime**, and reports full before/after measurements across 100k, 1M, and 10M synthetic passages.

> **Synthetic data notice.** All corpora, transcripts, embeddings, and audio tones in this evaluation are **synthetic**, generated offline with `YOUTUBE_PROVIDER=fixture`, zero network access, and zero live credentials. Never cite synthetic benchmark records.

---

## 1. Environment & Reproducible Commands

- **Baseline revision**: `main` at tag `v0.13` (`7c47f62`)
- **Host**: macOS `27.0.1` (`arm64`, Apple M1 Pro, 10 logical CPUs, 16 GiB RAM)
- **Python baseline runtime**: CPython `3.12.16`, SQLite `3.54.1` (FTS5 enabled), `mcp 1.30.0`, `pydantic 2.14.4`, `ffmpeg 9.0.2`
- **Rust v1.0 toolchain**: `rustc 1.100.1` / `cargo 1.100.1` (edition 2024, bundled SQLite via `rusqlite 0.32.1`, `axum 0.8`, `tokio 1`, `reqwest 0.12` with `rustls`)
- **Containers**: `docker 29.10.2` (digest-pinned `rust:1-slim-trixie` builder, `debian:trixie-slim` core runtime, `python:3.12-slim-trixie` optional media profile)

Exact commands executed against the unmodified v0.13 codebase:

```sh
# 1. Full 9-section profiling suite at 100,000 multilingual passages (in-process ASGI + stdio + core + UDF + parsers + analysis + semantic + media)
.venv/bin/python scripts/profile_v1.py --videos 200 --passages-per-video 500 --clients 32 --rounds 5 --iters 200

# 2. Transport comparison including real loopback TCP Uvicorn (--http) at 100,000 passages
.venv/bin/python scripts/profile_v1.py --videos 200 --passages-per-video 500 --clients 32 --rounds 5 --sections transport --http

# 3. 1,000,000-passage scaling run (layers, Python SQLite UDFs, reader-pool & audit-lock concurrency)
.venv/bin/python scripts/profile_v1.py --videos 1000 --passages-per-video 1000 --clients 32 --iters 50 --sections layers udf concurrency

# 4. Full 10,000,000-passage shared-service baseline (100 clients, 3.45 GB DB, WAL + 8 pooled readers)
.venv/bin/python scripts/benchmark_service.py --clients 100 --videos 10000 \
  --passages-per-video 1000 --rounds 10 --period 1 --wal --pool-size 8 --require-targets
```

---

## 2. Measured v0.13 Baseline Findings

### 2.1 Layer Decomposition: SQLite/FTS5 vs. Python Store vs. Audit Logging

Corpus sizes: 100k passages (35.3 MB, 2.57 s seed) and 1M passages (348.0 MB, 25.84 s seed), WAL enabled, warm 8-connection read pool.

| Layer / Operation | 100k mean / p95 (ms) | 1M mean / p95 (ms) | Notes |
| --- | ---: | ---: | --- |
| Raw `sqlite3` FTS5 targeted (5 hits) | 0.389 / 0.446 | 0.784 / 0.906 | Pure C SQLite FTS5 engine |
| `Store.search` targeted (5 hits) | 0.430 / 0.488 | 0.809 / 0.947 | **Python wrapper adds only 0.025–0.041 ms (3–10%)** |
| Raw `sqlite3` citation lookup | 0.011 / 0.013 | 0.015 / 0.018 | 68k–94k calls/s |
| `Store.lookup` (`get_evidence`) | 0.022 / 0.023 | 0.026 / 0.029 | **38.6k–45.2k calls/s**; 0.011 ms Python overhead |
| `research_results` (`compact`, limit=5) | 1.139 / 1.286 | 1.543 / 1.707 | **2.6× slower than `Store.search`**: fetches 101 full rows (`search_window`) |
| `research_results` (`full`, limit=5) | 1.142 / 1.256 | 1.554 / 1.672 | Same 101-row over-fetch + `size()` JSON dump |
| `Store.search` broad (`budget`, 10% hits) | 11.93 / 13.04 | 125.20 / 129.09 | Pure C SQLite FTS5 BM25 ranking over 10k / 100k hits |
| `operations.measured()` wrapping `Store.lookup` | 0.911 / 1.074 | 0.930 / 1.195 | **41× slower than `Store.lookup` alone** (2 new conns + 2 sync `BEGIN IMMEDIATE` writes) |

**Key takeaway:** On core targeted search and citation lookup, SQLite C FTS5 and B-trees already do 90–97% of the work. Python materialization overhead in v0.13 is 11–41 µs per call.

---

### 2.2 MCP/Pydantic Serialization & `MCP_TEXT_CONTENT` (`pretty` vs. `compact` vs. `omit`)

In-process `ProfileServer.call_tool()` on 100k passages (100 iterations each, warm read pool):

| Tool | Mode | Mean / p95 (ms) | Mean wire bytes | `TextContent` bytes |
| --- | --- | ---: | ---: | ---: |
| `find_evidence` (5 hits) | `pretty` | 0.527 / 0.593 | 10,662 | 5,156.5 |
| `find_evidence` (5 hits) | `compact` | 0.517 / 0.599 | 9,658 | 4,538.5 |
| `find_evidence` (5 hits) | `omit` | 0.501 / 0.598 | 4,601.5 (**−56.8%**) | 0 |
| `find_evidence` (20 hits) | `pretty` | 0.769 / 0.956 | 42,498 | 20,662 |
| `find_evidence` (20 hits) | `compact` | 0.815 / 0.949 | 38,269 | 18,154 |
| `find_evidence` (20 hits) | `omit` | 0.719 / 0.859 | 18,217 (**−57.1%**) | 0 |
| `get_evidence` | `pretty` / `omit` | 0.064 / 0.052 | 2,197.7 → 976.8 (**−55.6%**) | 1,040.8 → 0 |
| `research_results` (compact, 5 hits) | `pretty` / `omit` | 1.175 / 1.318 | 2,044 → 787.5 (**−61.5%**) | 1,077.5 → 0 |
| `research_results` (full, 5 hits) | `pretty` / `omit` | 1.212 / 1.201 | 11,400 → 4,711.5 (**−58.7%**) | 5,980.5 → 0 |

**Root cause found:** `MCP_TEXT_CONTENT=omit` cuts wire bytes (and agent token budgets) by **56–61%**, yet barely saves CPU time (and `compact` is slightly *slower* than `pretty`) because `FastMCP.call_tool()` calls `FuncMetadata.convert_result()` → `_convert_to_content(result)` (building indented JSON text) **before** `ProfileServer.call_tool()` discards or re-dumps it.

---

### 2.3 Client & Transport Costs (Core vs. Stdio vs. In-Process ASGI vs. Loopback TCP `--http`)

100k passages; `core` and `stdio` use 8 clients × 5 rounds (unpaced); ASGI and loopback TCP `--http` use 32 clients × 5 rounds at `period=0.2` (160 req/s target) + 32-client simultaneous bursts, WAL + `READER_POOL_SIZE=8`:

| Transport | Targeted p50 / p95 (ms) | Lookup p50 / p95 (ms) | Compact p50 / p95 (ms) | Full p50 / p95 (ms) | Burst Targeted p95 (ms) | Burst Lookup p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `core` (8 threads, no MCP/audit) | 3.91 / 7.32 (1,671/s) | 0.61 / 3.93 (5,869/s) | — | — | — | — |
| `stdio` (8 subprocesses, no audit) | 12.87 / 13.64 (592/s) | 11.12 / 12.85 (665/s) | 3.49 / 4.36 (2,129/s) | 3.77 / 4.38 (2,001/s) | — | — |
| ASGI WAL `pretty` (32 clients) | 3.48 / 3.96 (160/s) | 2.97 / 3.41 (160/s) | 3.91 / 4.37 (160/s) | 4.09 / 28.81 (160/s) | 115.9 | 87.6 |
| ASGI WAL `omit` (32 clients) | 4.30 / 5.89 (160/s) | 3.49 / 6.06 (160/s) | 4.32 / 22.26 (160/s) | 4.30 / 5.67 (160/s) | 140.8 | 174.6 |
| **Loopback TCP `--http` WAL `pretty`** | **4.36 / 4.96** (160/s) | **4.08 / 5.02** (160/s) | **752.5 / 1,175.9** (73.8/s) | **755.2 / 1,292.3** (70.2/s) | **126.0** | **177.5** |
| **Loopback TCP `--http` WAL `omit`** | **5.01 / 6.41** (160/s) | **3.97 / 5.36** (160/s) | **906.0 / 1,538.0** (63.2/s) | **771.1 / 1,343.2** (68.5/s) | **153.8** | **186.7** |

Note on `broad` (`budget`, 10k hits) across 8 clients:
- `core` (8 Python threads in 1 process): **53.8 calls/s**, p50 148.4 ms
- `stdio` (8 separate processes): **194.9 calls/s**, p50 39.5 ms (**3.6× faster** than single-process threads due to true multi-core execution without GIL/shared-process contention)

**Root cause of the loopback TCP `--http` `compact`/`full` cliff (>1,175 ms p95):**
1. Every remote MCP call executes `operations.measured()`, opening **two fresh SQLite connections** and committing **two `BEGIN IMMEDIATE` write transactions** (each performing a full WAL `fsync` under default `synchronous=FULL`).
2. `research_results` fetches 101 full rows (`search_window`), runs `size()` for page budgeting, runs two more `render()` + `size()` passes when `audit_calls=True` to compute `savings`, and `measured()` runs `size()` a fourth time.
3. Under 160 req/s loopback HTTP (where Uvicorn + 32 HTTPX clients + thread-pool workers share the process GIL and contend on the single SQLite write lock), `research_results` crosses the service-time saturation point (`~14 ms > 6.25 ms` inter-arrival) and builds a >1-second queue, whereas `find_evidence` and `get_evidence` stay at ~5 ms p95.

---

### 2.4 Concurrency, `READER_POOL_SIZE`, Audit-Lock Contention & 10M-Passage Baseline

#### Direct burst isolation (32 simultaneous threads, `get_evidence` lookup, WAL + pool=8)

| Workload | 100k p50 / p95 (ms) | 100k calls/s | 1M p50 / p95 (ms) | 1M calls/s |
| --- | ---: | ---: | ---: | ---: |
| `audit_calls=False` (pure pooled WAL reads) | **8.03 / 9.66** | **2,600.8** | **9.12 / 9.93** | **2,501.1** |
| `audit_calls=True` (`operations.measured()`) | **65.49 / 478.73** | **55.1** | **44.32 / 371.56** | **66.6** |

Enabling `audit_calls=True` causes a **38–47× throughput collapse** and **37–50× p95 latency jump** during concurrent read bursts.

#### `READER_POOL_SIZE` sweep (32 threads × 10 `Store.search` calls, WAL, no audit writes)

| `READER_POOL_SIZE` | 100k p95 (ms) | 100k calls/s | 1M p95 (ms) | 1M calls/s |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 15.04 | 2,170.4 | 29.98 | 1,173.2 |
| 4 | 19.76 | 1,837.9 | 43.18 | 782.0 |
| 8 | 35.45 | 959.4 | 79.14 | 428.3 |
| 16 | 40.91 | 1,106.6 | 91.00 | 499.3 |

For sub-millisecond warm-cache queries in a single CPython process, larger thread-level reader pools add WAL `-shm` and GIL contention rather than scaling linearly; pooling primarily helps when individual reads take longer (disk I/O, broad queries, cold cache) or wait on slow clients.

#### Full 10,000,000-passage v0.13 baseline (`benchmark_service.py`, 100 clients, 3.45 GB DB, WAL, pool=8, ASGI)

| Phase | Attempts (errors) | v0.10 p50 / p95 (ms) | **v0.13 p50 / p95 (ms)** | v0.13 calls/s | Mean structured bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| `targeted` | 1,000 (0) | 7.72 / 13.41 | **7.32 / 12.17** | 100.0 | 4,134.4 |
| `lookup` | 1,000 (0) | 5.66 / 8.95 | **4.45 / 9.72** | 100.1 | 834.5 |
| `compact` | 1,000 (0) | 7.33 / 11.45 | **6.96 / 9.62** | 100.0 | 725.4 (−82.9%) |
| `full` | 1,000 (0) | 7.20 / 11.89 | **2,071.99 / 3,697.02** | 72.9 | 4,244.4 |
| `burst_targeted` | 100 (0) | 185.79 / 286.32 | **169.97 / 259.09** | 294.6 | 4,134.2 |
| `burst_lookup` | 100 (0) | 216.85 / 285.60 | **227.53 / 303.56** | 313.2 | 829.5 |

All 4,200 calls succeeded and `--require-targets` passed (`targeted` p95 12.17 ms < 100 ms, `lookup` p95 9.72 ms < 25 ms, compact byte reduction 82.9% ≥ 70%). However:
- `burst_lookup` still takes **303.6 ms p95** for a 0.026 ms SQLite lookup solely due to `measured()` write-lock serialization + ASGI overhead.
- `full` spiked to **3,697 ms p95** after ~3,000 prior calls (~6,000 `audit_log` writes) triggered WAL checkpoint + `research_results` 101-row over-fetch + redundant JSON serialization saturation.

---

### 2.5 Python SQLite Connection-Local UDFs (`search.py`)

Measured across 100k and 1M synthetic multilingual passages (20% matching `primărie`/`primarie`/`primarii`, 2% `AI`/`ai`, rare CJK token `人工知能` on final row):

| Query Mode | Candidate rows evaluated | 100k mean / p95 (ms) | 1M mean / p95 (ms) | Extrapolated 10M |
| --- | --- | ---: | ---: | ---: |
| `exact` targeted (`record0`) | 500–1,000 FTS hits | 0.82 / 0.99 | 1.39 / 1.66 | ~2–4 ms |
| `exact` broad (`budget`) | 10% FTS hits (C only) | 11.67 / 13.53 | 118.81 / 124.01 | ~1.2 s |
| `exact` + `case_sensitive` (`AI`) | 2% FTS hits + Python UDF | 21.07 / 21.65 | 203.43 / 209.52 | ~2.0 s |
| `romanian` broad (`accent_insensitive=False`) | 20% FTS hits + Python UDF | 127.05 / 131.37 | 1,242.39 / 1,261.00 | ~12.4 s |
| **`romanian` broad (`accent_insensitive=True`)** | **20% FTS hits + Python UDF** | **168.39 / 170.88** | **1,657.29 / 1,695.47** | **~16.6 s** |
| `romanian` phrase broad (`accent_insensitive=True`) | 10% FTS hits + Python UDF | 121.27 / 126.79 | 1,177.73 / 1,189.57 | ~11.8 s |
| `substring` common (`会議記録`, early exit) | ~125 rows | 0.21 / 0.32 | 0.21 / 0.38 | ~0.2 ms |
| `substring` rare (`人工知能`, `accent_insensitive=False`) | 100% table scan (Python UDF) | 113.70 / 120.96 | 1,093.93 / 1,107.65 | ~10.9 s |
| **`substring` rare (`人工知能`, `accent_insensitive=True`)** | **100% table scan (Python UDF)** | **419.38 / 435.49** | **4,021.10 / 4,239.53** | **~40.2 s** |

**`cProfile` root-cause breakdown (at 1M passages):**
- **Broad Romanian (`accent_insensitive=True`)**: 93% of wall time (5.50 s of 5.90 s under profiler) is inside Python `matcher()`, split between `_words()` character-by-character Python loop (`11.3M` calls to `str.isalnum` + `12.4M` calls to `unicodedata.category`) and `_strip_accents()` character generator (`"".join(c for c in NFD if category(c) != "Mn")`).
- **Critical SQLite finding**: Testing SQLite 3.54.1's `unicode61` tokenizer directly confirms it **already folds all Romanian diacritics (`ă, â, î, ș, ț`), legacy cedillas (`ş, ţ`), and case**. For `word_mode="romanian"` with `accent_insensitive=True` and `case_sensitive=False` (the README-recommended Romanian mode), SQLite FTS5 `unicode61` already enforces exact token matching (and FTS5 `"a" + "b"` enforces phrases), allowing the Python UDF to be bypassed or reduced to pure-C FTS5 (**~14× faster**). When the UDF *is* required (`accent_insensitive=False` or `case_sensitive=True`), replacing `_words()` + unconditional `normalize`/`translate` with a compiled target-word regex and `unicodedata.is_normalized('NFC')` guard measured **5.5× faster** in pure Python (101.0 ms → 18.3 ms on 20k passages).
- **Rare Substring full-table scan**: 97% of wall time is inside `_strip_accents()` (`39.7M` calls to `unicodedata.category`). An `isascii()` fast-path + non-ASCII short-circuit cuts 100k scans from **419.4 ms → 20–64.7 ms** (6.5×–20×) in pure Python. For pure `case_sensitive=True, accent_insensitive=False` NFC substrings, SQLite's built-in C `instr(p.text, ?) > 0` runs in **11.0 ms** per 100k rows (vs. **19.4 ms** for a no-op Python UDF trampoline — only an **8.4 ms / 100k rows** trampoline ceiling).

---

### 2.6 Ingestion/Parsing (`parsers.py`), `analysis.py`, and `semantic.py`

#### `parsers.py` & `Store.save` (10,000 synthetic segments)

| Operation | Bytes | Wall time (ms) | Throughput | Finding |
| --- | ---: | ---: | ---: | --- |
| `parse_document(..., "json")` | 837,784 | 17.61 | 567.9k seg/s | Fast (Pydantic Rust `pydantic-core`) |
| `parse_document(..., "vtt")` | 808,897 | 41.30 | 242.2k seg/s | Fast |
| `parse_document(..., "srt")` | 737,783 | 81.11 | 123.3k seg/s | Fast |
| **`parse_document(..., "yt_transcript")` standalone** | **455,000** | **1,755.36** | **5.7k seg/s** | **O(N²) bug: `starts[idx + 1:]` list slice inside loop** (`parsers.py:222`) |
| **`parse_document(..., "yt_transcript")` glued** | **727,696** | **1,738.53** | **5.8k seg/s** | Same O(N²) bug + per-line `re.compile` in `_spoken_label_regex()` |
| `Store.save` total (10k segments) | 837,784 | 218.44 | 45.8k seg/s | **93% (202.9 ms) is SQLite INSERT + FTS5 trigger**; byte check 8.9 ms, SHA-256 6.1 ms, sort 0.4 ms |

#### `analysis.py` (worst-case bounded call: 100 passages, 80,300 chars, 32 entities + 64 aliases)

| Stage | Mean / p95 (ms) | Finding |
| --- | ---: | --- |
| `store.resolve(100)` | 1.47 | 100 individual `SELECT`s on unpooled connection |
| `analyze(..., format="compact")` | **154.29 / 166.10** | **72% (111 ms)** in `_extract()`: runs 96 separate `pattern.finditer` regex passes per passage (9,600 passes total) + 3 uncompiled `_TYPES` regexes |
| `analyze(..., format="full")` | 158.25 / 170.87 | `_conflicts` (4,940 pairs) is only 26 ms; `size(report)` is 9 ms |

Combining entity dictionary patterns into two compiled alternated regexes (one case-sensitive, one case-insensitive) and pre-compiling `_TYPES` collapses 9,600 regex scans down to 200.

#### `semantic.py` (100k passages, `candidate_limit=500`, `mode="hybrid"`)

| Model vocab | File bytes | `_load()` (ms) | `_candidates()` SQL (ms) | `_embed()` 500 passages (ms) | Total `semantic_search` (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2,000 × 64 | 1.10 MB | 17.23 | **1,036.28** | 5.15 | **1,047.15** |
| 10,000 × 64 | 5.52 MB | **107.07** | **1,057.88** | 5.28 | **1,142.83** |

**Root causes found:**
1. **SQLite FTS5 query-plan bug (`semantic.py:149`)**: `WHERE transcript_fts MATCH ? AND rowid IN (500 values)` produces query plan `SCAN transcript_fts VIRTUAL TABLE INDEX 0:=M1`, executing 500 separate FTS5 MATCH probes (**1,055 ms**). Rewriting with `+rowid IN (...)` drops it to **8.14 ms (130× faster)**, and bounding with `rowid >= ? AND rowid <= ?` filtered to the candidate set drops it to **2.48 ms (425× faster)** with identical ranking!
2. **Uncached `_load()` (`semantic.py:64`)**: Reads, JSON-parses, Pydantic-validates, unit-normalizes, and SHA-256-hashes the entire model file on **every call** (107 ms for 5.5 MB; ~300–500 ms at the 16 MB limit). Caching by `(resolved_path, st_dev, st_ino, st_mtime_ns, st_size)` eliminates ~100% of repeat load latency while remaining invalidation-safe.
3. Actual Python phrase embedding + cosine scoring across 500 passages takes only **5.15–5.28 ms**.

---

### 2.7 Model / FFmpeg Boundaries (Where Native C/C++ Already Dominates)

| Boundary | Measured latency (10s synthetic 16 kHz mono WAV) | Implementation |
| --- | ---: | --- |
| `transcription.decode()` (`ffmpeg -protocol_whitelist fd`) | **41.29 ms** mean (39.07 ms p50, 320 KB PCM) | External native C `ffmpeg` binary (process spawn + decode) |
| NumPy PCM `int16 → float32 / 32768` (`transcription.py:82`) | **0.083 ms** mean (0.065 ms p50, 160k samples) | Native C/SIMD NumPy (**0.2%** of decode time) |
| Faster-Whisper CPU `int8` inference (`WhisperModel`) | Seconds–minutes per recording (not re-run here) | Native C++ `CTranslate2` + Rust `tokenizers` |

Python wrapper glue at the media boundary is **<0.2%** of total execution time. Rewriting `transcription.py` or `worker.py` in a systems language yields effectively zero speedup.

---

## 3. Architecture Options Comparison

Every bottleneck measured in §2 falls into one of two categories:
1. **Algorithmic / SQL / Architecture defects** (audit `fsync` write-lock serialization, `semantic.py` FTS5 `=M1` query plan, `parsers.py` O(N²) list slice, `research_results` 101-row over-fetch + 4× JSON dumps, `ProfileServer` redundant pretty-formatting, `analysis.py` 96-regex scan, uncached semantic model loads). **A language rewrite cannot fix bad SQL plans or O(N²) algorithms, and fixing them in Python + SQLite delivers 5×–425× gains immediately.**
2. **Genuine per-row Python CPU / trampoline work**: Python SQLite UDFs (`matches_query`) on broad Romanian (`accent_insensitive=False`) or unindexed full-table `substring` scans over 1M–10M rows, plus single-process CPython GIL limits under multi-core burst loads.

### Comparison Matrix

| Dimension | Option A: Targeted Python / ASGI / SQLite Optimizations (Stay on Python) | Option B: Targeted Native Extension / FFI (Rust/PyO3, C, or Go) for UDFs | Option C: Full Component Rewrite (Rust or Go MCP/HTTP server + SQLite) |
| --- | --- | --- | --- |
| **Expected gains on measured bottlenecks** | • **Audit / burst**: 10–30× faster bursts (WAL `synchronous=NORMAL` + single pooled/serialized audit writer; eliminates 300–478 ms burst wall & loopback `compact`/`full` 1.2s cliff)<br>• **`semantic_search`**: **130–425× faster** SQL + cached `_load()` (1,143 ms → ~15 ms)<br>• **`parsers.py` (`yt_transcript`)**: **~40–60× faster** (1,755 ms → ~30 ms)<br>• **`romanian` UDF**: **~14× faster** (`accent_insensitive=True` via native FTS5 `unicode61`) and **~5.5× faster** (`accent_insensitive=False` via target regex + NFC guard)<br>• **`substring` UDF**: **6.5–38× faster** (`isascii()` fast-path + C `instr()` where valid)<br>• **`analysis.py`**: **~5–10× faster** (2 combined regexes vs 96)<br>• **`research_results` & `MCP_TEXT_CONTENT=omit`**: ~2× faster steady reads, zero wasted pretty-print | Adds an additional **~2–5×** over optimized Python *only* on full-table non-ASCII `substring` scans (10M CJK rows: ~1.1 s C vs ~2–4 s optimized Python) or massive >200k-hit accent-sensitive Romanian queries. **Zero benefit** on targeted search (0.8 ms), lookup (0.026 ms), ingestion (93% SQLite), semantic, or media. | Eliminates CPython GIL on multi-core HTTP bursts and removes ~0.4–1.5 ms ASGI/FastMCP overhead per call. Still bound by SQLite WAL single-writer lock on audit writes and SQLite FTS5 C speed on broad queries. Would only beat Option A meaningfully at >500–1,000 req/s sustained HTTP concurrency (well above the 100-client target). |
| **Maintenance cost** | **Low.** Single Python 3.11–3.15 codebase; existing contributors, pytest/ruff workflow, Pydantic schemas, and 45 MCP tools stay unified. | **Medium–High.** Requires maintaining dual-language Unicode normalization/cedilla/Romanian inflection logic (or keeping a Python fallback), ABI compatibility across CPython 3.11–3.15, and a C/Rust toolchain (note: `rustc`/`cargo` not currently installed; Go cgo has high FFI overhead and poor Python wheel ergonomics). | **Very High.** Reimplementing 45 MCP tools, strict Pydantic validation contracts (`contracts/v3.json`), schema 0–12 migrations, `investigations`, `jobs`, `coordination`, `findings`, `monitor`, `reports`, and `analysis` risks parity regressions across 304 tests and freezes feature velocity. |
| **Cross-platform wheel & locked Docker packaging** | **Zero impact.** Pure-Python `py3-none-any` wheel; `locks/core.txt` & `locks/media.txt` stay tiny and hash-locked; `scripts/matrix.sh` (Python 3.11–3.15) and `Dockerfile` (`--only-binary=:all: --require-hashes`) need zero compiler toolchains or maturin/cibuildwheel matrix builds. | **High impact.** Pure-Python wheel becomes 10+ platform/ABI wheels (`cp311`–`cp315` × `manylinux_aarch64`/`x86_64` × `macosx_arm64`/`x86_64`) or requires C/Rust compiler inside `Dockerfile` / `scripts/matrix.sh`, breaking simple `pip install --no-deps .` offline builds and complicating `locks/*.txt` hash pinning. | **Major rewrite of packaging.** Replaces Python wheel distribution with per-OS/arch static binaries or sidecar daemons; breaks Python library/CLI/v0.1 wrapper (`core.py`, `cli.py`, `server.py`) compatibility unless wrapped via FFI/subprocess. |
| **Deployment & rollback** | **Drop-in.** Same `yt-investigator` / `yt-investigator-mcp` / `youtube_investigator.remote` entrypoints, zero schema changes (remains schema 12), identical SHA-256 hashes and `contracts/v3.json`. Instant rollback to v0.13 wheel or container digest. | **More complex.** Native shared library loading (`sqlite3.enable_load_extension` is disabled in some system Python builds; CPython C-API extension ties binary to minor Python version). Rollback still clean if schema 12 is unchanged. | **High risk.** Separate runtime lifecycle, observability, and deployment artifacts; rollback requires coordinating binary + Python wrapper versions. |

### Note on Substring Search at 10M+ All-CJK Passages

If future workloads require sub-50 ms unspaced-script (`substring`) search across 10M+ all-CJK passages, the right lever is **not** a Rust/C linear scanner (even C `instr()` scanning 10M rows takes ~1.1 s), but an opt-in SQLite FTS5 `trigram` auxiliary virtual table (pure SQLite C, O(log N) lookup). Because adding a virtual table requires a schema migration (schema 13) and roughly doubles index storage, it should stay a post-v1.0 opt-in decision rather than a v1.0 schema break.

---

## 4. MCP 2.x SDK Decision for v1.0

**Decision: Keep `mcp>=1.28,<2` (currently `1.30.0` in `locks/`) for the Python compatibility wrappers and test client harness; the standalone Rust v1.0 MCP server (`yt-investigator-mcp` and `yt-investigator remote`) implements MCP `2025-11-25` JSON-RPC 2.0 directly over stdio and Streamable HTTP with zero Python SDK dependency.**

Rationale:
1. Per `ARCHITECTURE.md` (SDK decision, 2026-12-16), MCP Python SDK `2.3.0` removes `FastMCP` (`MCPServer` replacement) and changes Python client attribute names (`input_schema`, `output_schema`, `structured_content`, `is_error`). Keeping `1.30.0` for the Python test harness and v0.1 wrappers avoids breaking existing Python callers and `tests/test_contracts.py`.
2. Implementing the MCP `2025-11-25` JSON-RPC protocol directly in Rust (`src/mcp.rs` and `src/remote.rs`) embeds the exact 45-tool schemas exported from Python FastMCP via `scripts/contracts.py --rust-schemas` (`src/mcp_schemas.json`; `contracts/v3.json` holds the golden call replay sequence), skips duplicate `TextContent` formatting when `MCP_TEXT_CONTENT=omit`, and passes the real `mcp.ClientSession` stdio replay unchanged.

---

## 5. Approved Decision: Standalone Rust v1.0 Runtime

At the Phase 1 approval gate, the project owner chose to move off an interpreted runtime and deliver **v1.0 as a standalone compiled Rust runtime** (`yt-investigator` CLI + `yt-investigator-mcp` stdio server + multi-core `axum` Streamable HTTP MCP `remote` + read-only local REST `api`), while preserving the Python v0.1–v0.13 compatibility wrappers (`core.py`, `cli.py`, `server.py`, `youtube_investigator/`) and optional Python/Whisper media extra (`locks/media.txt`) during transition.

### Architectural & Algorithmic Fixes Built Into Rust v1.0

Every bottleneck identified in §2 was addressed directly in the Rust v1.0 implementation while preserving schema 12 (zero schema changes), v0.1–v0.13 SHA-256 digests, citations, unverified evidence semantics, and all 45 MCP tool schemas (`src/mcp_schemas.json`) plus `contracts/v3.json` replay parity:

1. **Persistent serialized WAL audit writer (`src/operations.rs`)**: Uses a mutex-serialized persistent SQLite writer connection with `PRAGMA synchronous=NORMAL` in WAL mode, eliminating per-call connection setup and `F_FULLFSYNC` stalls while preserving atomic `actor_requests_per_minute` enforcement and exact audit counters.
2. **Fast `semantic_search` (`src/semantic.rs`)**: Replaces the FTS5 `rowid IN (500)` `=M1` probe loop with a bounded `rowid >= ? AND rowid <= ?` FTS5 scan filtered against the candidate set, and caches parsed/validated/unit-normalized embedding models keyed by `(path, dev, ino, mtime_ns, size)`.
3. **O(N) `yt_transcript` parser (`src/parsers.rs`)**: Computes `next_start` in a single O(N) reverse pass instead of O(N²) list slicing and pre-compiles the spoken-label regex via `OnceLock` (expanded to a per-shape `OnceLock` cache in v1.1).
4. **Native Rust SQLite UDFs & `unicode61` bypass (`src/search.rs`)**: Registers `matches_query` directly in C/Rust inside bundled `rusqlite` (zero Python trampoline), bypasses the UDF completely when FTS5 `unicode61` already enforces `word_mode="romanian", accent_insensitive=true, case_sensitive=false`, and applies ASCII/NFC fast-paths for `substring` and accent-sensitive scans.
5. **Fast-path `research_results` & `MCP_TEXT_CONTENT` (`src/results.rs`, `src/db/storage.rs`, `src/mcp.rs`)**: Uses `search_window_fast` (avoiding 101-row over-fetch when `sort="rank"`, `group_by=None`, `save=false`) and skips pretty-printing `TextContent` when `MCP_TEXT_CONTENT=omit` or `compact`.
6. **Pre-filtered `analysis` (`src/analysis.rs`)**: Applies fast literal substring pre-filtering before regex extraction and pre-compiles cue type regexes.
7. **Multi-stage digest-pinned Rust Docker packaging (`Dockerfile`, `scripts/images.sh`)**:
   - Core image (`WITH_MEDIA=0`): minimal `debian:trixie-slim` + stripped `yt-investigator` (9.9 MB) & `yt-investigator-mcp` (8.7 MB), UID 10001, **zero Python runtime**.
   - Media image (`WITH_MEDIA=1`): compiled Rust binaries + pinned `ffmpeg` (`fd` protocol) + `libgomp1` + locked `locks/media.txt` (`faster-whisper`, `numpy`) for optional local Whisper inference.
   - Rollback: zero schema changes beyond schema 12; existing v0.13 SQLite databases open in-place and pre-upgrade backups roll back cleanly to the v0.13 wheel or container digest.

---

## 6. Before (Python v0.13) vs. After (Rust v1.0) Benchmarks

All measurements ran offline on the same host (macOS `27.0.1`, Apple M1 Pro, 10 logical CPUs, 16 GiB RAM) against identical synthetic corpora (`YOUTUBE_PROVIDER=fixture`, zero network, zero errors).

### 6.1 Reproducible Rust Benchmark Commands

```sh
# Build stripped release binaries
cargo build --release --locked --bins

# 1. Engine, UDF, parser, semantic, and analysis benchmark (100k and 1M passages; positional: videos passages iters)
# Parser/analysis/semantic sections automatically skip when videos * passages > 100,000.
cargo run --release --example rust_bench -- 200 500 200
cargo run --release --example rust_bench -- 1000 1000 50

# 2. 8-client stdio MCP subprocess benchmark (100k passages)
.venv/bin/python scripts/benchmark_swarm.py --mode stdio --clients 8 --videos 200 \
  --passages-per-video 500 --rounds 5 --research --rust-bin target/release/yt-investigator-mcp

# 3. 32-client loopback TCP Streamable HTTP MCP benchmark (100k passages, 160 req/s)
.venv/bin/python scripts/benchmark_service.py --clients 32 --videos 200 --passages-per-video 500 \
  --rounds 5 --period 0.2 --wal --pool-size 8 --text-content omit \
  --rust-bin target/release/yt-investigator --require-targets

# 4. Full 10,000,000-passage shared-service benchmark (100 clients, 3.45 GB DB, loopback TCP)
.venv/bin/python scripts/benchmark_service.py --clients 100 --videos 10000 \
  --passages-per-video 1000 --rounds 10 --period 1 --wal --pool-size 8 --text-content omit \
  --rust-bin target/release/yt-investigator --require-targets
```

### 6.2 Full 10,000,000-Passage Shared Service (100 Clients, 3.45 GB DB, WAL, Pool=8)

Note: Python v0.13 ran over **in-process ASGI** (zero TCP/HTTP parsing overhead), whereas Rust v1.0 ran over **real loopback TCP sockets** (`axum` + HTTPX TCP clients). Both completed all 4,200 calls with 0 errors, identical `mean_structured_bytes`, and passed `--require-targets`.

| Phase (10M passages) | Python v0.13 (ASGI) p50 / p95 (ms) | Python v0.13 calls/s | **Rust v1.0 (loopback TCP) p50 / p95 (ms)** | **Rust v1.0 calls/s** | Improvement |
| --- | ---: | ---: | ---: | ---: | --- |
| `targeted` (1,000 calls) | 7.32 / 12.17 | 100.0 | **5.15 / 7.77** | **100.0** | **1.6× lower p95** (even over TCP) |
| `lookup` (1,000 calls) | 4.45 / 9.72 | 100.1 | **3.44 / 10.15** | **100.1** | Parity over real TCP (well under 25 ms target) |
| `compact` (1,000 calls) | 6.96 / 9.62 | 100.0 | **4.07 / 5.42** | **100.0** | **1.8× lower p95** (82.91% byte reduction) |
| `full` (1,000 calls) | 2,071.99 / 3,697.02 | 72.9 | **4.15 / 7.58** | **100.0** | **488× lower p95**, eliminates saturation cliff |
| `burst_targeted` (100 simultaneous) | 169.97 / 259.09 | 294.6 | **163.89 / 266.81** | **363.7** | **1.23× burst throughput** (FTS5 I/O bound) |
| `burst_lookup` (100 simultaneous) | 227.53 / 303.56 | 313.2 | **65.31 / 71.92** | **1,381.0** | **4.4× throughput, 4.2× lower p95** |

### 6.3 100k-Passage Loopback TCP `--http` (32 Clients × 5 Rounds @ 160 req/s, WAL, `omit`)

| Phase (100k, loopback TCP) | Python v0.13 (`uvicorn`) p50 / p95 (ms) | Python calls/s | **Rust v1.0 (`axum`) p50 / p95 (ms)** | **Rust calls/s** | Improvement |
| --- | ---: | ---: | ---: | ---: | --- |
| `targeted` | 5.01 / 6.41 | 160.0 | **2.80 / 5.09** | **160.5** | 1.8× lower p50 |
| `lookup` | 3.97 / 5.36 | 160.0 | **2.63 / 4.70** | **160.4** | 1.5× lower p50 |
| `compact` | 906.0 / 1,538.0 | 63.2 | **2.76 / 4.32** | **160.6** | **356× lower p95**, 2.5× throughput |
| `full` | 771.1 / 1,343.2 | 68.5 | **2.77 / 4.62** | **160.5** | **291× lower p95**, 2.3× throughput |
| `burst_targeted` (32 simultaneous) | — / 153.8 | 176.4 | **31.10 / 44.78** | **712.7** | **4.0× throughput, 3.4× lower p95** |
| `burst_lookup` (32 simultaneous) | — / 186.7 | 169.9 | **13.69 / 16.52** | **1,925.8** | **11.3× throughput, 11.3× lower p95** |

### 6.4 100k-Passage 8-Client `stdio` MCP Subprocesses (`benchmark_swarm.py --research`)

| Phase (100k, 8 `stdio` clients) | Python v0.13 (`server.py`) p50 / p95 (ms) | Python calls/s | **Rust v1.0 (`yt-investigator-mcp`) p50 / p95 (ms)** | **Rust calls/s** | Improvement |
| --- | ---: | ---: | ---: | ---: | --- |
| `targeted` | 14.70 / 37.17 | 402.4 | **11.29 / 13.23** | **650.0** | **2.8× lower p95**, 1.6× throughput |
| `lookup` | 12.44 / 15.34 | 588.0 | **9.18 / 10.57** | **791.3** | 1.5× lower p95, 1.35× throughput |
| `broad` (10k FTS hits) | 42.52 / 52.93 | 181.2 | **38.98 / 42.26** | **201.8** | 1.25× lower p95 (FTS5 C bound) |
| `compact` | 3.82 / 4.61 | 1,946.7 | **1.43 / 2.10** | **4,988.9** | **2.6× throughput, 2.2× lower p95** |
| `full` | 3.87 / 4.41 | 1,976.4 | **1.45 / 2.04** | **4,720.2** | **2.4× throughput, 2.2× lower p95** |

### 6.5 Engine, UDFs, Parsers, Semantic Search & Analysis (100k & 1M Passages)

| Operation | Python v0.13 (ms) | **Rust v1.0 (ms)** | Speedup |
| --- | ---: | ---: | ---: |
| `Store.lookup` (100k / 1M mean) | 0.022 / 0.026 | **0.011 / 0.017** | **2.0× / 1.5×** (90.4k / 57.9k calls/s) |
| `Store.search` targeted (100k / 1M mean) | 0.430 / 0.809 | **0.337 / 0.694** | **1.3× / 1.2×** |
| `research_results` compact (100k / 1M mean) | 1.139 / 1.543 | **0.349 / 0.664** | **3.3× / 2.3×** |
| `operations.measured()` lookup (100k / 1M mean) | 0.911 / 0.930 | **0.479 / 0.453** | **1.9× / 2.1×** |
| 32-thread burst lookup `audit_calls=True` (100k p95 / rps) | 478.7 ms / 55.1/s | **28.7 ms / 1,092/s** | **19.8× throughput, 16.7× lower p95** |
| 32-thread burst lookup `audit_calls=True` (1M p95 / rps) | 371.6 ms / 66.6/s | **27.5 ms / 1,132/s** | **17.0× throughput, 13.5× lower p95** |
| `exact` + `case_sensitive` `AI` (1M mean) | 203.43 | **85.71** | **2.4×** |
| `romanian` broad `accent_insensitive=False` (1M mean) | 1,242.39 | **244.59** | **5.1×** |
| `romanian` broad `accent_insensitive=True` (1M mean) | 1,657.29 | **197.01** | **8.4×** |
| `romanian` phrase broad (1M mean) | 1,177.73 | **287.61** | **4.1×** |
| `substring` rare full scan `accent_insensitive=False` (1M mean) | 1,093.93 | **168.55** | **6.5×** |
| `substring` rare full scan `accent_insensitive=True` (1M mean) | 4,021.10 | **215.35** | **18.7×** |
| `parse_document` `yt_transcript` standalone (10k segs) | 1,755.36 | **6.24** | **281×** (1.60M seg/s) |
| `parse_document` `yt_transcript` glued clipboard (10k segs) | 1,738.53 | **7.66** | **227×** (1.31M seg/s) |
| `parse_document` `srt` / `vtt` / `json` (10k segs) | 81.1 / 41.3 / 17.6 | **7.23 / 8.96 / 4.88** | **11.2× / 4.6× / 3.6×** |
| `semantic_search` (100k, 10k×64 vocab, cold / warm) | 1,142.83 / 1,142.83 | **40.46 / 3.20** | **28.2× cold / 357× warm** |
| `analyze` worst-case (100 passages, 32 entities, 4,940 conflicts) | 154.29 | **97.97** | **1.6×** |
| Native binary sizes (arm64 stripped release) | Python + venv (~90 MB+) | **9.9 MB CLI / 8.7 MB MCP** | Self-contained, zero interpreter |
