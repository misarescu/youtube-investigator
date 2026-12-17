# Offline swarm benchmark

Run [benchmark_swarm.py](../scripts/benchmark_swarm.py) from the checkout with the [development environment](../README.md#quick-start) installed. Each invocation builds a disposable SQLite index through `Store.save`, including the production FTS triggers. All passages and video IDs are **synthetic**. Never cite them. The script ignores inherited application settings, selects the fixture provider, uses no keys or network, and removes the temporary directory on normal exit.

## Shared service

Run [benchmark_service.py](../scripts/benchmark_service.py) on local storage
with room for a multi-gigabyte index and SQLite temporary files.

```sh
. .venv/bin/activate
python scripts/benchmark_service.py --clients 100 --videos 10000 \
  --passages-per-video 1000 --rounds 10 --period 1 --wal --require-targets
```

The v0.10 run used macOS arm64, 10 logical CPUs, 16 GB of RAM, Python 3.12.16
and SQLite 3.54.1. The prebuilt synthetic index held 10 million passages.
Each of 100 independent HTTPX clients used its own reader identity and
sent one request per second, staggered by 10 ms. Four phases each made
1,000 calls. Two overload phases each released 100 calls simultaneously.
All 4,200 calls succeeded. The measured run reused the seeded database
after earlier runs. Filesystem caches could be warm.

| Phase | p50 ms | p95 ms | Mean structured bytes |
| --- | ---: | ---: | ---: |
| Targeted search | 7.72 | 13.41 | 3,984.4 |
| Citation lookup | 5.66 | 8.95 | 804.5 |
| Compact results | 7.33 | 11.45 | 501.4 |
| Full results | 7.20 | 11.89 | 4,077.4 |
| Burst search | 185.79 | 286.32 | 3,984.2 |
| Burst lookup | 216.85 | 285.60 | 799.5 |

The steady targets are p95 below 100 ms for targeted search and 25 ms for
lookup, with at least 70% fewer structured bytes for compact results. The
five-hit compact pages saved 87.7% and matched the full pages in order,
citation IDs, times and original text. This estimates token savings using
four bytes per token. Actual tokenization depends on the model and material.
`--require-targets` checks steady performance and rejects errors in any phase.
Burst latency exceeded both steady targets. An earlier run using rollback
journaling also missed steady search latency at 316.82 ms p95. Use
[`REMOTE_WAL=true`](remote.md#concurrent-reads) to reproduce the WAL configuration.

Three additional runs used the installed release wheel against the same
seeded index. Every call succeeded. The first run exceeded the steady search
target. Both subsequent runs passed all steady targets. The cause of the
first spike was not isolated. Treat these numbers as host measurements,
not latency guarantees.

| Wheel run | Search p95 ms | Lookup p95 ms | Burst search p95 ms | Burst lookup p95 ms |
| --- | ---: | ---: | ---: | ---: |
| 1 | 213.84 | 13.49 | 291.25 | 336.33 |
| 2 | 14.84 | 9.50 | 360.77 | 277.23 |
| 3 | 11.31 | 10.07 | 418.74 | 268.85 |

The harness measures from planned dispatch through parsing a JSON response.
It includes scheduling delays, authentication, auditing, Streamable HTTP MCP
over in-process ASGI and SQLite. It excludes seeding, initialization, network,
TLS and SDK client-side schema validation. It does not exercise broad searches,
live providers, model inference or concurrent ingestion. The separate stdio
workload below measures different costs.

### v0.11 pooled HTTP concurrency check

Unlike serial per-client stdio subprocesses (where throughput plateaus around ~40–44 calls/s as client count rises), the shared Streamable HTTP MCP server (`python -m youtube_investigator.remote`) pools warm read-only SQLite connections across requests (`READER_POOL_SIZE`, default 8 in remote mode) and lets reads scale with WAL enabled (`REMOTE_WAL=true`).

```sh
python scripts/benchmark_service.py --clients 8 --videos 50 --passages-per-video 200 --rounds 10 --period 0.1 --wal --pool-size 8 --require-targets
python scripts/benchmark_service.py --clients 32 --videos 50 --passages-per-video 200 --rounds 5 --period 0.2 --wal --pool-size 8 --require-targets
# Add --http outside a network-disabled sandbox to measure loopback TCP via Uvicorn.
```

On 2026-12-16 (macOS arm64, 10 logical CPUs, Python 3.12.16, SQLite 3.54.1, 10,000 synthetic passages, WAL + 8-connection read pool, in-process ASGI):

| Clients | Targeted search (calls/s · p50 / p95 ms) | Lookup (calls/s · p50 / p95 ms) | Burst search (calls/s · p50 / p95 ms) | Compact byte reduction |
| ---: | --- | --- | --- | ---: |
| 8 | 80.6/s · 4.8 / 5.5 ms | 80.6/s · 4.6 / 5.5 ms | 76.5/s · 21.0 / 104.6 ms | 82.8% |
| 32 | 160.5/s · 3.4 / 4.4 ms | 160.5/s · 3.1 / 4.4 ms | 180.0/s · 54.5 / 148.7 ms | 82.8% |

All calls succeeded with zero errors. Compact results now include clickable `https://youtu.be/{video_id}?t={start}` URLs and a parallel `videos` array while preserving >82% structured byte savings over full records.

### v1.0 standalone Rust runtime vs. v0.13 Python baseline

See [v1-evaluation.md](v1-evaluation.md) for the complete 100k, 1M, and 10M before/after profiling tables (layers, UDFs, parsers, semantic search, analysis, and transport costs). Reproducible commands driving the compiled Rust binaries:

```sh
cargo build --release --locked --bins
# Positional arguments: videos passages_per_video iters
cargo run --release --example rust_bench -- 200 500 200
python scripts/benchmark_swarm.py --mode stdio --clients 8 --videos 200 \
  --passages-per-video 500 --rounds 5 --research --rust-bin target/release/yt-investigator-mcp
python scripts/benchmark_service.py --clients 100 --videos 10000 \
  --passages-per-video 1000 --rounds 10 --period 1 --wal --pool-size 8 --text-content omit \
  --rust-bin target/release/yt-investigator --require-targets
```

On macOS arm64 (Apple M1 Pro, 10 logical CPUs, 16 GiB RAM, 10,000,000 synthetic passages, 3.45 GB DB, 100 authenticated clients, WAL + 8-connection read pool, `MCP_TEXT_CONTENT=omit`), the standalone Rust Streamable HTTP MCP server (`axum`, over **real loopback TCP sockets**) passed `--require-targets` with 0 errors across all 4,200 calls:

| Phase (10M passages) | Python v0.13 (ASGI) p50 / p95 ms | Rust v1.0 (loopback TCP) p50 / p95 ms | Rust calls/s | Mean structured bytes |
| --- | ---: | ---: | ---: | ---: |
| Targeted search | 7.32 / 12.17 | **5.15 / 7.77** | 100.0 | 4,134.4 |
| Citation lookup | 4.45 / 9.72 | **3.44 / 10.15** | 100.1 | 834.5 |
| Compact results | 6.96 / 9.62 | **4.07 / 5.42** | 100.0 | 725.4 (−82.9%) |
| Full results | 2,071.99 / 3,697.02 | **4.15 / 7.58** | 100.0 | 4,244.4 |
| Burst search (100) | 169.97 / 259.09 | **163.89 / 266.81** | 363.7 | 4,134.2 |
| Burst lookup (100) | 227.53 / 303.56 | **65.31 / 71.92** | 1,381.0 | 829.5 |

At 100k passages over loopback TCP (`--clients 32 --rounds 5 --period 0.2`, 160 req/s target, WAL, `omit`), Rust eliminated the Python `compact`/`full` saturation cliff (p95 **4.32 / 4.62 ms** vs. 1,538 / 1,343 ms) and increased 32-client lookup burst throughput 11.3× (**1,926/s**, p95 16.5 ms vs. 170/s, p95 186.7 ms). Over 8 concurrent `stdio` MCP subprocesses (`benchmark_swarm.py --research --rust-bin …`, 100k passages), Rust reached a **burst rate** of 4,989/s compact (p95 2.10 ms) and 4,720/s full (p95 2.04 ms) vs. 1,947 / 1,976/s on Python. These are 40-call bursts (8 clients × `--rounds 5`, timed from the barrier release to the last reply), measured with Python MCP SDK clients in separate processes. They are not sustained throughput: see the next section.

### Sustained stdio throughput (reproducible Rust client)

A single Python MCP SDK client process tops out near 50 read calls/s whatever the server, and eight separate Python client processes near 400/s, so they measure the client rather than the server. [`examples/stdio_load.rs`](../examples/stdio_load.rs) is a Rust load client: one thread and one server subprocess per client, newline-delimited JSON-RPC, one request at a time, for a fixed duration on a backup copy of the database. `read` cycles `research_results`, `find_evidence` and `get_transcript` over six queries; `mixed` makes every fifth call a saved `research_results` (a write). Server CPU per call comes from `getrusage(RUSAGE_CHILDREN)`.

```sh
cargo build --release --locked --bins --example stdio_load
target/release/examples/stdio_load --db evidence.sqlite3 --clients 8 --seconds 15 --mix read
target/release/examples/stdio_load --db evidence.sqlite3 --clients 8 --seconds 15 --mix mixed
# Same client against the Python server:
target/release/examples/stdio_load --db evidence.sqlite3 --mix read --server ".venv/bin/python server.py"
```

Without `--db` it seeds a synthetic corpus. On an Apple M1 Pro (10 logical CPUs, 16 GiB, macOS 27) against the 16-source, 1,274-passage v0.13 retest database, with 8 clients, 15 s per round, two rounds each and the default `MCP_TEXT_CONTENT=compact`, there were 0 errors and 0 lock failures:

| Server | Mix | Calls/s (2 rounds) | p50 / p95 ms | Server CPU ms/call |
| --- | --- | ---: | ---: | ---: |
| Rust (v1.1) | read | 15,740 – 19,167 | 0.35–0.41 / 1.07–1.23 | 0.31–0.33 |
| Rust (v1.1) | mixed | 2,064 – 2,211 | 0.36–0.38 / 10.3–10.8 | 0.44–0.47 |
| Python (v1.1) | read | 3,939 – 3,987 | 1.76–1.78 / 3.66–3.70 | 1.80–1.82 |
| Python (v1.1) | mixed | 1,501 – 1,519 | 2.60–2.64 / 14.6 | 1.92–1.96 |

Mixed throughput is bound by SQLite's single writer. The read rounds also cost the client 24–27 s of CPU for 15 s of wall time, so a faster client or host can report more.

## Reproduce a core or stdio run

```sh
. .venv/bin/activate
python scripts/benchmark_swarm.py
python scripts/benchmark_swarm.py --research
python scripts/benchmark_swarm.py --mode core --clients 8 --rounds 20
```

Defaults are two independent stdio sessions, 20 videos, 100 passages per video and five calls per session per phase. JSON goes to stdout and MCP logs to stderr. Any measured error makes the exit status nonzero. Setup and synchronization failures abort the run.

For a **capacity experiment** on a provisioned POSIX host, the following command builds 10 million passages across 10,000 videos, then runs 100 clients. Scale up in steps. Allow space for a multi-gigabyte index and SQLite temporary files, plus memory, processes and descriptors for 100 Python clients and 100 servers. Choose a local filesystem with enough free space via `TMPDIR`. Watch CPU, memory pressure, swap and disk I/O. The full-scale run has not been verified.

```sh
python scripts/benchmark_swarm.py --mode stdio --clients 100 \
  --videos 10000 --passages-per-video 1000 --rounds 10 \
  > swarm.json 2> swarm.log
```

## Workload

The following smaller runs used 50,000 synthetic passages on a 10-logical-CPU
macOS arm64 host with Python 3.12.16 and SQLite 3.54.1. Neither exercises the
10-million-passage target or live services.

```sh
python scripts/benchmark_swarm.py --mode core --clients 100 --videos 100 --passages-per-video 500 --rounds 5
python scripts/benchmark_swarm.py --clients 8 --videos 100 --passages-per-video 500 --rounds 10 --research
```

In the 100-thread core run, all 1,500 calls succeeded. Targeted, lookup and broad
p95 were 34.48, 5.78 and 597.94 ms. All 400 calls in the separate eight-client
stdio run succeeded. Its p95 values were 29.29, 25.71 and 52.54 ms respectively.
That lookup run exceeds the 25 ms target. Five-hit compact and full structured
responses averaged 491.4 and 4,067.4 bytes, an 87.9% reduction on this fixture.
This is not a tokenizer measurement. Longer quotations reduce the savings.

Each video has one fixture source with sequential three-second passages. Workers synchronize before each phase, then issue one request at a time without think time or retries. Targets cycle deterministically through video IDs and ordinals. All searches request the first five hits.

| Phase | Request | Matching passages at full scale |
| --- | --- | ---: |
| targeted | `find_evidence` on a token unique to one video | 1,000 |
| lookup | `get_evidence` by seeded source ID and ordinal | 1 |
| broad | `find_evidence` on “budget”, present every tenth passage in every video | 1,000,000 |
| compact, full | Optional `--research` repeats the targeted queries with each `research_results` format | 1,000 before result windowing |

The limit bounds output. A broad BM25 query can still rank many candidates. The harness checks page lengths, matching words, targeted sources and lookup IDs. A wrong result counts as an error. Repeated broad queries intentionally share a hot working set. Seeding and earlier phases can warm filesystem caches. There is no concurrent ingestion, provider traffic, inference or simulation of realistic query frequencies.

## Interpret the report

- **stdio** spawns a separate Python MCP client, event loop and server subprocess per session. All servers share the same index. Initialization, tool discovery, one warm-up citation lookup per session and teardown are outside timed phases. Latency includes scheduling, pipes, server work and client SDK validation. Client and server compete for the same host resources. These measurements describe end-to-end calls. They cannot isolate server execution time.
- **core** uses threads in one process, each with a separate Store and per-operation SQLite connections. This saves memory and measures direct search and lookup under Python thread contention. It has no MCP transport, SDK validation or research phases. Subtracting these latencies from stdio timings cannot reliably estimate transport cost.
- **p50_ms and p95_ms** use nearest ranks across all successful calls in a phase. They are null when all calls fail. Check attempts, errors and exception counts first. MCP reads and synchronization waits have 300-second timeouts.
- **successes_per_second** divides successful calls by wall time from the first request start to the last completion in the phase. This includes gaps between requests for harness checks and size measurement. Individual latency stops when the call returns.
- **mean_structured_bytes** measures successful results as minified UTF-8 JSON, excluding the JSON-RPC envelope and MCP text blocks. Core uses the same result wrapper. This does not measure transport bytes or model tokens.

On 2026-12-16, the default `--research` smoke run on macOS arm64 with Python 3.12.16, SQLite 3.54.1 and MCP 1.30.0 completed all 50 measured calls without errors. Five-hit responses averaged 488 bytes compact and 4,064 bytes full. Ten samples per phase are useful for checking the harness only. For comparisons, record the revision, environment, CPU and memory limits, storage, command and JSON from several runs. Increase rounds and hold corpus size constant while varying concurrency.
