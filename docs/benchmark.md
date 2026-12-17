# Offline Rust benchmarks

These examples use disposable databases and synthetic content. Never cite their output. Build the release binaries first and run the commands from the repository root.

```sh
cargo build --release --locked --offline --bins
cargo run --release --locked --offline --example rust_bench -- 200 500 100
cargo run --release --locked --offline --example stdio_load -- --clients 8 --seconds 15 --mix read
cargo run --release --locked --offline --example stdio_load -- --clients 8 --seconds 15 --mix mixed --text-content omit
```

The [in-process benchmark](../examples/rust_bench.rs) takes video count, passages per video and iterations. It measures indexing, pooled reads, search modes, result formatting and analysis. The [stdio client](../examples/stdio_load.rs) runs one server per client against a shared index. The mixed workload saves a result set on every fifth request. Use `--seed-videos` and `--seed-passages` to change the synthetic corpus size. Keep private databases and benchmark results outside the repository.

Record the revision, hardware, corpus size, workload, concurrency and text mode with each result. Warm caches and write contention can change latency. Compare repeated runs on the same host.

## Shared service

The [v1.0 evaluation](v1-evaluation.md) records the historical HTTP, stdio and storage measurements and their original environment. The current examples measure local Rust and stdio performance. Test HTTP latency, TLS termination and concurrency separately in the deployment environment.
