//! Regression tests for the v1.2 security review: request origin checks, body
//! and time limits, credential redaction, panic isolation and file modes.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use youtube_investigator::api::create_api_router;
use youtube_investigator::config::{
    Actor, ProviderKind, RemoteSettings, Role, Secret, Settings,
};
use youtube_investigator::db::Store;
use youtube_investigator::error::{Error, READ_LIMIT};
use youtube_investigator::evidence::video_id;
use youtube_investigator::http::Window;
use youtube_investigator::ingestion::Investigator;
use youtube_investigator::mcp::call_tool;
use youtube_investigator::monitor::monitor;
use youtube_investigator::providers::{MAX_RETRY_SECONDS, retry_seconds};
use youtube_investigator::remote::{RemoteState, create_router};

const TOKEN: &str = "reader-token-0123456789abcdefghijklmnopqrstuvwxyz";
const REMOTE_PORT: u16 = 18765;

fn fixture_settings(db: PathBuf) -> Settings {
    let mut s = Settings::default();
    s.evidence_db = db;
    s.youtube_provider = ProviderKind::Fixture;
    s
}

/// Serve `router` on a free loopback port for the rest of the test process.
fn serve(router: axum::Router) -> u16 {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            tx.send(listener.local_addr().unwrap().port()).unwrap();
            let _ = youtube_investigator::http::serve(listener, router).await;
        });
    });
    rx.recv().unwrap()
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

/// Send one raw request and read the whole reply.
fn send(port: u16, request: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    stream.write_all(request).unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Reply {
        status,
        head: head.to_string(),
        body: body.to_string(),
    }
}

fn get(port: u16, path: &str, headers: &[&str]) -> Reply {
    let mut request = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    send(port, request.as_bytes())
}

fn post(port: u16, path: &str, headers: &[&str], body: &str) -> Reply {
    let mut request = format!("POST {path} HTTP/1.1\r\nConnection: close\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    send(port, request.as_bytes())
}

fn assert_protected(reply: &Reply) {
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        reply.header("cross-origin-resource-policy"),
        Some("same-origin")
    );
}

#[test]
fn malformed_video_references_are_rejected_without_panicking() {
    for value in [
        "http:a",
        "https:a",
        "http:",
        "https:/",
        "http:/youtu.be/dQw4w9WgXcQ",
        "https:\\\\youtu.be\\dQw4w9WgXcQ",
        "HTTP:x",
        "http:é",
    ] {
        assert!(video_id(value).is_err(), "{value}");
    }
    assert_eq!(
        video_id("https://youtu.be/dQw4w9WgXcQ").unwrap(),
        "dQw4w9WgXcQ"
    );
}

#[test]
fn local_api_refuses_requests_a_web_page_could_cause() {
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(fixture_settings(dir.path().join("api.sqlite3"))).unwrap();
    let _pool = app.store.pooled();
    let port = serve(create_api_router(Arc::new(app)));
    let host = format!("Host: 127.0.0.1:{port}");
    let path = "/search?query=evidence";

    let plain = get(port, path, &[&host]);
    assert_eq!(plain.status, 200, "{}", plain.body);
    assert_protected(&plain);
    assert_eq!(get(port, path, &["Host: LOCALHOST"]).status, 200);
    // Typed into the address bar, or fetched by the page the API itself served.
    assert_eq!(get(port, path, &[&host, "Sec-Fetch-Site: none"]).status, 200);
    assert_eq!(
        get(port, path, &[&host, "Sec-Fetch-Site: same-origin"]).status,
        200
    );

    for hostile in [
        "Origin: https://evil.example",
        "Origin: null",
        "Sec-Fetch-Site: cross-site",
        "Sec-Fetch-Site: same-site",
    ] {
        let reply = get(port, path, &[&host, hostile]);
        assert_eq!(reply.status, 403, "{hostile}");
        assert_protected(&reply);
        assert!(!reply.body.contains("evidence_id"), "{hostile}");
    }

    // A name that resolves to loopback (DNS rebinding) is not this server.
    for name in [
        "Host: evil.example",
        "Host: testserver",
        "Host: 127.0.0.1.evil.example",
        "Host: 127.0.0.1:1@evil.example",
        "Host: 127.0.0.1:80a",
        "Host: [::1]",
    ] {
        let reply = get(port, path, &[name]);
        assert_eq!(reply.status, 400, "{name}");
        assert_protected(&reply);
    }
    assert_eq!(
        get(port, path, &[&host, "Host: evil.example"]).status,
        400
    );

    // A defect in one request is reported in general terms and the server keeps serving.
    let broken = get(port, "/metadata?video=http:a", &[&host]);
    assert!(matches!(broken.status, 400 | 422), "{}", broken.status);
    assert_eq!(get(port, path, &[&host]).status, 200);
}

fn remote_port(dir: &TempDir, requests_per_minute: usize) -> u16 {
    let settings = RemoteSettings {
        base: fixture_settings(dir.path().join("remote.sqlite3")),
        remote_wal: false,
        remote_port: REMOTE_PORT,
        remote_actors: vec![Actor {
            name: "reader".into(),
            role: Role::Reader,
            requests_per_minute,
            sha256: hex::encode(Sha256::digest(TOKEN.as_bytes())),
        }],
    };
    let (state, pool) = RemoteState::build(settings).unwrap();
    // Keep the reader pool for the life of the test process.
    std::mem::forget(pool);
    serve(create_router(state))
}

fn rpc(port: u16, extra: &[&str], body: &str) -> Reply {
    let host = format!("Host: 127.0.0.1:{REMOTE_PORT}");
    let auth = format!("Authorization: Bearer {TOKEN}");
    let length = format!("Content-Length: {}", body.len());
    let mut headers = vec![
        host.as_str(),
        auth.as_str(),
        "Content-Type: application/json",
        length.as_str(),
    ];
    headers.extend_from_slice(extra);
    post(port, "/mcp", &headers, body)
}

#[test]
fn remote_endpoint_checks_the_peer_before_reading_its_body() {
    let dir = TempDir::new().unwrap();
    let port = remote_port(&dir, 60);
    let host = format!("Host: 127.0.0.1:{REMOTE_PORT}");
    let auth = format!("Authorization: Bearer {TOKEN}");
    let list = r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#;

    let ok = rpc(port, &[], list);
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_protected(&ok);
    assert!(ok.body.contains("find_evidence"));

    // Wrong or repeated Host.
    assert_eq!(
        post(port, "/mcp", &["Host: evil.example", &auth, "Content-Length: 2"], "{}").status,
        421
    );
    assert_eq!(
        post(port, "/mcp", &[&host, &host, &auth, "Content-Length: 2"], "{}").status,
        421
    );

    // A browser acting for another site, even with a valid token.
    for hostile in [
        "Origin: https://evil.example",
        "Sec-Fetch-Site: cross-site",
        "Sec-Fetch-Site: same-site",
    ] {
        assert_eq!(rpc(port, &[hostile], list).status, 403, "{hostile}");
    }
    assert_eq!(
        post(port, "/mcp?x=1", &[&host, &auth, "Content-Length: 2"], "{}").status,
        403
    );

    // No credential: refused from the request head. The oversized body is never read.
    let unauthenticated = post(
        port,
        "/mcp",
        &[&host, "Content-Length: 999999999"],
        "",
    );
    assert_eq!(unauthenticated.status, 401);
    assert_eq!(unauthenticated.header("www-authenticate"), Some("Bearer"));
    assert_eq!(
        post(
            port,
            "/mcp",
            &[&host, "Authorization: Bearer wrong-token-0123456789abcdefghijklmnopqrstuv", "Content-Length: 2"],
            "{}"
        )
        .status,
        401
    );
    assert_eq!(
        post(port, "/mcp", &[&host, &auth, &auth, "Content-Length: 2"], "{}").status,
        401
    );

    let wrong_method = get(port, "/mcp", &[&host, &auth]);
    assert_eq!(wrong_method.status, 405);
    assert_eq!(wrong_method.header("allow"), Some("POST"));

    // A body must declare its size, within the limit.
    assert_eq!(post(port, "/mcp", &[&host, &auth], "").status, 411);
    assert_eq!(
        post(port, "/mcp", &[&host, &auth, "Content-Length: 2097153"], "").status,
        413
    );
    // A length too large to count is refused by the HTTP layer or by the endpoint.
    let uncountable = post(
        port,
        "/mcp",
        &[&host, &auth, "Content-Length: 99999999999999999999999999"],
        "",
    );
    assert!(matches!(uncountable.status, 400 | 413), "{}", uncountable.status);

    let malformed = rpc(port, &[], "{not json");
    assert_eq!(malformed.status, 400);
    assert!(malformed.body.contains("-32700"));
}

#[test]
fn remote_endpoint_limits_requests_per_actor() {
    let dir = TempDir::new().unwrap();
    // One request a minute allows 4 * 1 + 60 requests of any kind.
    let port = remote_port(&dir, 1);
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    for attempt in 0..64 {
        assert_eq!(rpc(port, &[], ping).status, 200, "request {attempt}");
    }
    let limited = rpc(port, &[], ping);
    assert_eq!(limited.status, 429);
    assert_eq!(limited.header("retry-after"), Some("60"));
    assert_protected(&limited);
}

#[test]
fn request_window_counts_one_minute() {
    let mut window = Window::new(2);
    assert!(window.admit());
    assert!(window.admit());
    assert!(!window.admit());
    assert!(!Window::new(0).admit());
}

#[test]
fn refused_tool_calls_are_audited_without_storing_the_requested_name() {
    let dir = TempDir::new().unwrap();
    let mut settings = fixture_settings(dir.path().join("audit.sqlite3"));
    settings.audit_calls = true;
    settings.agent_name = "reader".into();
    let app = Investigator::new(settings).unwrap();
    let allowed = youtube_investigator::mcp::role_tools(Role::Reader);

    let injected = "x'; DROP TABLE audit_log; --\n# HELP forged";
    for name in [injected, "maintenance", "no_such_tool"] {
        let reply = call_tool(&app, Some(&allowed), name, &Map::new());
        assert_eq!(reply["isError"], json!(true), "{name}");
    }
    let db = Connection::open(dir.path().join("audit.sqlite3")).unwrap();
    let rows: Vec<(String, String)> = db
        .prepare("SELECT operation,outcome FROM audit_log ORDER BY seq")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![("refused".to_string(), "error".to_string()); 3]);
}

#[test]
fn a_read_past_its_deadline_is_stopped_and_the_connection_is_reused() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(None, fixture_settings(dir.path().join("slow.sqlite3"))).unwrap();
    let _pool = store.pooled();
    let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) \
                   SELECT count(*) FROM c";
    {
        let conn = store.reader_pool().read(Duration::ZERO).unwrap();
        let stopped: Result<i64, Error> = conn
            .query_row(endless, [], |r| r.get(0))
            .map_err(Error::from);
        match stopped {
            Err(Error::Validation(message)) => assert_eq!(message, READ_LIMIT),
            other => panic!("expected the read limit, got {other:?}"),
        }
    }
    // The same connection serves the next caller under a fresh deadline.
    let conn = store.read().unwrap();
    let one: i64 = conn.query_row("SELECT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(one, 1);
    // Readers cannot write, and cannot be made to create a database.
    assert!(conn.execute("CREATE TABLE t(x)", []).is_err());
    let missing = youtube_investigator::db::readers(&dir.path().join("absent.sqlite3"), Some(1));
    assert!(missing.read(Duration::from_secs(1)).is_err());
    assert!(!dir.path().join("absent.sqlite3").exists());
}

#[cfg(unix)]
#[test]
fn a_new_database_is_readable_by_its_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("private.sqlite3");
    let store = Store::open(None, fixture_settings(path.clone())).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

    // An existing file keeps the mode its operator chose.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    drop(store.connect().unwrap());
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
}

#[test]
fn credentials_never_appear_in_debug_output() {
    let mut settings = Settings::default();
    settings.youtube_api_key = Some(Secret::new("AIza-secret-api-key"));
    settings.youtube_oauth_token = Some(Secret::new("ya29.secret-oauth-token"));
    settings.notification_token = Some(Secret::new("secret-notification-token"));
    let shown = format!("{settings:?} {:?}", Error::validation("x"));
    assert!(!shown.contains("secret"), "{shown}");
    assert!(shown.contains("Secret(***)"));
    assert_eq!(
        settings.youtube_api_key.as_ref().map(Secret::expose),
        Some("AIza-secret-api-key")
    );
}

#[test]
fn a_provider_cannot_impose_a_wait_longer_than_a_day() {
    assert_eq!(retry_seconds("30"), 30);
    assert_eq!(retry_seconds("0"), 1);
    assert_eq!(retry_seconds("999999999"), MAX_RETRY_SECONDS);
    assert_eq!(
        retry_seconds("Fri, 31 Dec 9999 23:59:59 GMT"),
        MAX_RETRY_SECONDS
    );
    assert_eq!(retry_seconds("Thu, 01 Jan 1970 00:00:00 GMT"), 1);
    assert_eq!(retry_seconds("soon"), 60);
}

#[test]
fn monitor_labels_respect_the_advertised_length() {
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(fixture_settings(dir.path().join("monitor.sqlite3"))).unwrap();
    for field in ["topic", "entity"] {
        let long = json!({"action": "create", field: "x".repeat(257)});
        let err = monitor(&app, &long).unwrap_err().to_string();
        assert!(err.contains("1–256"), "{err}");
        let blank = json!({"action": "create", field: "   "});
        assert!(monitor(&app, &blank).is_err());
    }
}

#[test]
fn stdio_server_survives_oversized_and_undecodable_messages() {
    let dir = TempDir::new().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_yt-investigator-mcp"))
        .env_clear()
        .env("EVIDENCE_DB", dir.path().join("stdio.sqlite3"))
        .env("YOUTUBE_PROVIDER", "fixture")
        // The message limit is six times this plus 1 MiB.
        .env("MAX_TRANSCRIPT_BYTES", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        stdin.write_all(b"\xff\xfe not utf-8\n").unwrap();
        let mut huge = vec![b'a'; 3 * 1024 * 1024];
        huge.push(b'\n');
        stdin.write_all(&huge).unwrap();
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n")
            .unwrap();
        // A tool whose arguments make it fail must not end the server either.
        stdin
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\
                  \"params\":{\"name\":\"get_video_metadata\",\"arguments\":{\"video\":\"http:a\"}}}\n",
            )
            .unwrap();
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}\n")
            .unwrap();
    });
    let replies: Vec<Value> = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    writer.join().unwrap();
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    assert!(child.wait().unwrap().success(), "{stderr}");

    assert_eq!(replies.len(), 5, "{replies:?}");
    assert_eq!(replies[0]["error"]["code"], json!(-32700));
    assert_eq!(replies[1]["error"]["code"], json!(-32700));
    assert_eq!(replies[2]["id"], json!(3));
    assert!(replies[2].get("result").is_some());
    assert_eq!(replies[3]["id"], json!(4));
    assert_eq!(replies[3]["result"]["isError"], json!(true));
    assert_eq!(replies[4]["id"], json!(5));
    assert!(!stderr.contains("panicked"), "{stderr}");
}
