//! Sustained stdio MCP load client with negligible client overhead.
//!
//! Each client is one OS thread driving its own `yt-investigator-mcp` (or any stdio MCP
//! server) subprocess over newline-delimited JSON-RPC, one request at a time, for a fixed
//! duration. All servers share one backup copy of the database. The workload matches the
//! retest harness: `read` cycles research_results / find_evidence / get_transcript over six
//! queries, and `mixed` turns every fifth call into a saved research_results (a write).
//!
//! ```sh
//! cargo build --release --locked --bins
//! cargo run --release --example stdio_load -- --db evidence.sqlite3 --clients 8 --seconds 15 --mix read
//! cargo run --release --example stdio_load -- --db evidence.sqlite3 --mix mixed \
//!   --server "python server.py"   # compare against the Python server with the same client
//! ```
//!
//! Without `--db`, a synthetic corpus is seeded first. Server CPU time per call comes from
//! `getrusage(RUSAGE_CHILDREN)` after every server exits (Unix only).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use serde_json::{Value, json};
use tempfile::TempDir;

use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::db::Store;
use youtube_investigator::evidence::{Provenance, Segment};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mix {
    Read,
    Mixed,
}

#[derive(Debug, Parser)]
#[command(about = "Sustained stdio MCP load client")]
struct Args {
    /// Server command line, split on whitespace (default: the release yt-investigator-mcp)
    #[arg(long, default_value = "target/release/yt-investigator-mcp")]
    server: String,
    /// Database to load-test. A backup copy is used, never the original.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Concurrent clients, each with its own server subprocess
    #[arg(long, default_value_t = 8)]
    clients: usize,
    /// Measured duration in seconds (after initialize)
    #[arg(long, default_value_t = 15.0)]
    seconds: f64,
    #[arg(long, value_enum, default_value_t = Mix::Read)]
    mix: Mix,
    /// MCP_TEXT_CONTENT for the servers (pretty, compact or omit; default: server default)
    #[arg(long)]
    text_content: Option<String>,
    /// Source for get_transcript calls (default: first source from list_sources)
    #[arg(long)]
    source_id: Option<String>,
    /// Synthetic corpus size when --db is not given
    #[arg(long, default_value_t = 200)]
    seed_videos: usize,
    #[arg(long, default_value_t = 100)]
    seed_passages: usize,
}

const QUERIES: &[&str] = &[
    r#"{"query":"DeepMind","alternatives":["Deep Mind"],"match":"all","limit":50}"#,
    r#"{"query":"Nvidia","limit":50}"#,
    r#"{"query":"open","word_mode":"prefix","limit":50}"#,
    r#"{"query":"what a time to be alive","limit":20}"#,
    r#"{"query":"primărie","word_mode":"romanian","limit":50}"#,
    r#"{"query":"Claude","alternatives":["Anthropic"],"match":"any","limit":50}"#,
];

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Server {
    fn spawn(cmd: &[String], db: &Path, text_content: Option<&str>) -> Server {
        let mut command = Command::new(&cmd[0]);
        command
            .args(&cmd[1..])
            .env("EVIDENCE_DB", db)
            .env("YOUTUBE_PROVIDER", "fixture")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(mode) = text_content {
            command.env("MCP_TEXT_CONTENT", mode);
        }
        let mut child = command.spawn().expect("spawn MCP server");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut server = Server {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        server.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "stdio_load", "version": "1"}}),
        );
        server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn send(&mut self, msg: &Value) {
        let mut line = serde_json::to_vec(msg).unwrap();
        line.push(b'\n');
        self.stdin.write_all(&line).expect("write request");
        self.stdin.flush().expect("flush request");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        loop {
            line.clear();
            if self.stdout.read_line(&mut line).expect("read response") == 0 {
                panic!("server closed stdout");
            }
            let msg: Value = serde_json::from_str(&line).expect("JSON-RPC response");
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let reply = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(err) = reply.get("error") {
            return Err(err.to_string());
        }
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(result["content"].to_string());
        }
        Ok(result)
    }

    fn close(mut self) {
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

fn seed(path: &Path, videos: usize, passages: usize) {
    let settings = Settings {
        evidence_db: path.to_path_buf(),
        youtube_provider: ProviderKind::Fixture,
        ..Settings::default()
    };
    let store = Store::open(None, settings).expect("open store");
    let words = [
        "DeepMind",
        "Nvidia",
        "open weights",
        "Claude",
        "primărie",
        "budget",
    ];
    for v in 0..videos {
        let rows: Vec<Segment> = (0..passages)
            .map(|p| Segment {
                start: (p * 3) as f64,
                end: (p * 3 + 3) as f64,
                text: format!(
                    "Synthetic record{v} item{p} {}",
                    words[(v + p) % words.len()]
                ),
                speaker: None,
                confidence: None,
                language: Some("en".into()),
            })
            .collect();
        let mut prov = Provenance::new("Synthetic stdio load corpus");
        prov.extraction_method = "fixture".into();
        store
            .save(&format!("syn{v:08}"), rows, prov, &[], false, false)
            .expect("seed source");
    }
}

fn copy_db(src: &Path, dst: &Path) {
    let from =
        rusqlite::Connection::open_with_flags(src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open source database");
    from.backup(rusqlite::MAIN_DB, dst, None::<fn(rusqlite::backup::Progress)>)
        .expect("backup database");
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1;
    (sorted[idx] * 100.0).round() / 100.0
}

#[cfg(unix)]
fn cpu_seconds(who: i32) -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(who, &mut usage) };
    let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

#[cfg(not(unix))]
fn cpu_seconds(_who: i32) -> f64 {
    f64::NAN
}

#[cfg(unix)]
const CHILDREN: i32 = libc::RUSAGE_CHILDREN;
#[cfg(unix)]
const SELF: i32 = libc::RUSAGE_SELF;
#[cfg(not(unix))]
const CHILDREN: i32 = 0;
#[cfg(not(unix))]
const SELF: i32 = 0;

fn main() {
    let args = Args::parse();
    let cmd: Vec<String> = args.server.split_whitespace().map(str::to_string).collect();
    let work = TempDir::new().unwrap();
    let db = work.path().join("load.sqlite3");
    match &args.db {
        Some(src) => copy_db(src, &db),
        None => seed(&db, args.seed_videos, args.seed_passages),
    }
    let source_id = args.source_id.clone().unwrap_or_else(|| {
        let mut probe = Server::spawn(&cmd, &db, Some("omit"));
        let rows = probe
            .call("list_sources", json!({"limit": 1, "view": "summary"}))
            .expect("list_sources");
        probe.close();
        rows["structuredContent"]["result"][0]["source_id"]
            .as_str()
            .expect("at least one source")
            .to_string()
    });

    let children_cpu_before = cpu_seconds(CHILDREN);
    let self_cpu_before = cpu_seconds(SELF);
    let start_gate = Arc::new(Barrier::new(args.clients + 1));
    let duration = Duration::from_secs_f64(args.seconds);
    let handles: Vec<_> = (0..args.clients)
        .map(|idx| {
            let (cmd, db, gate, source_id) = (cmd.clone(), db.clone(), start_gate.clone(), source_id.clone());
            let text_content = args.text_content.clone();
            let mix = args.mix;
            std::thread::spawn(move || {
                let t0 = Instant::now();
                let mut server = Server::spawn(&cmd, &db, text_content.as_deref());
                let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
                gate.wait();
                let deadline = Instant::now() + duration;
                let (mut latencies, mut errors) = (Vec::new(), Vec::new());
                let mut i = 0usize;
                while Instant::now() < deadline {
                    let query: Value = serde_json::from_str(QUERIES[(idx + i) % QUERIES.len()]).unwrap();
                    i += 1;
                    let (name, arguments) = if mix == Mix::Mixed && i.is_multiple_of(5) {
                        let mut request = query;
                        request["save"] = json!(true);
                        ("research_results", json!({"request": request}))
                    } else {
                        match i % 3 {
                            0 => ("research_results", json!({"request": query})),
                            1 => ("find_evidence", query),
                            _ => (
                                "get_transcript",
                                json!({"source_id": source_id, "limit": 100, "offset": (i * 10) % 300}),
                            ),
                        }
                    };
                    let t = Instant::now();
                    let outcome = server.call(name, arguments);
                    latencies.push(t.elapsed().as_secs_f64() * 1000.0);
                    if let Err(e) = outcome {
                        errors.push(e);
                    }
                }
                server.close();
                (latencies, errors, startup_ms)
            })
        })
        .collect();
    start_gate.wait();
    let wall = Instant::now();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let elapsed = wall.elapsed().as_secs_f64();
    let server_cpu = cpu_seconds(CHILDREN) - children_cpu_before;
    let client_cpu = cpu_seconds(SELF) - self_cpu_before;

    let mut latencies: Vec<f64> = results.iter().flat_map(|r| r.0.iter().copied()).collect();
    latencies.sort_by(f64::total_cmp);
    let errors: Vec<&String> = results.iter().flat_map(|r| r.1.iter()).collect();
    let mut startups: Vec<f64> = results.iter().map(|r| r.2).collect();
    startups.sort_by(f64::total_cmp);
    let calls = latencies.len();
    let report = json!({
        "server": args.server,
        "mix": format!("{:?}", args.mix).to_lowercase(),
        "clients": args.clients,
        "seconds": (elapsed * 100.0).round() / 100.0,
        "calls": calls,
        "calls_per_s": ((calls as f64 / elapsed) * 10.0).round() / 10.0,
        "median_ms": percentile(&latencies, 0.50),
        "p95_ms": percentile(&latencies, 0.95),
        "p99_ms": percentile(&latencies, 0.99),
        "max_ms": percentile(&latencies, 1.0),
        "errors": errors.len(),
        "locked_errors": errors.iter().filter(|e| e.to_lowercase().contains("locked")).count(),
        "error_samples": errors.iter().take(3).map(|e| e.chars().take(200).collect::<String>()).collect::<Vec<_>>(),
        "server_cpu_s": (server_cpu * 100.0).round() / 100.0,
        "server_cpu_ms_per_call": if calls > 0 { (server_cpu * 1000.0 / calls as f64 * 1000.0).round() / 1000.0 } else { 0.0 },
        "client_cpu_s": (client_cpu * 100.0).round() / 100.0,
        "startup_median_ms": percentile(&startups, 0.50),
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if !errors.is_empty() {
        std::process::exit(1);
    }
}
