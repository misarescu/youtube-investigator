use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

use crate::config::{RemoteSettings, Role};
use crate::db::Store;
use crate::error::{Error, Result};
use crate::db::readers::lock;
use crate::http::{BODY_READ_TIMEOUT, Window, from_another_site, protect_response, single_host};
use crate::ingestion::Investigator;
use crate::mcp::{handle_jsonrpc, role_tools};

pub const HOST: &str = "127.0.0.1";

struct ActorContext {
    sha256_bytes: [u8; 32],
    app: Arc<Investigator>,
    allowed: HashSet<&'static str>,
    /// Every authenticated request counts here, including ones rejected before
    /// a tool runs. Tool calls keep their own audited limit.
    window: Mutex<Window>,
    /// Calls this actor may have in flight.
    running: Arc<Semaphore>,
}

pub struct RemoteState {
    expected_host: String,
    actors: Vec<ActorContext>,
}

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^Bearer ([a-zA-Z0-9_-]{43,128})$").unwrap())
}

impl RemoteState {
    pub fn build(settings: RemoteSettings) -> Result<(Arc<Self>, crate::db::readers::PoolGuard)> {
        settings.validate()?;
        // Open and migrate the workspace database ONCE (not N times per actor!).
        let root_store = Store::open(None, settings.base.clone())?;
        if settings.remote_wal {
            root_store.enable_wal()?;
        }
        let pool_guard = root_store.pooled();
        // One actor may hold at most half of the read connections at a time.
        let concurrency = (settings.base.reader_pool_size / 2).max(2);
        let mut actors = Vec::with_capacity(settings.remote_actors.len());
        for actor in &settings.remote_actors {
            let mut cfg = settings.base.clone();
            cfg.agent_name = actor.name.clone();
            cfg.media_cache_dir = Some(settings.base.cache_dir());
            cfg.import_root = None;
            cfg.remote_import = None;
            cfg.audio_archive_root = None;
            cfg.audit_calls = true;
            // A remote caller does not share this file system.
            cfg.local_paths = false;
            cfg.actor_requests_per_minute = actor.requests_per_minute;
            let store = Store::attach(root_store.path.clone(), cfg);
            let inv = Investigator::from_store(store)?;
            let decoded = hex::decode(&actor.sha256)
                .map_err(|_| Error::validation("Invalid actor sha256"))?;
            let mut sha_bytes = [0u8; 32];
            sha_bytes.copy_from_slice(&decoded);
            let allowed = role_tools(actor.role);
            actors.push(ActorContext {
                sha256_bytes: sha_bytes,
                app: Arc::new(inv),
                allowed,
                window: Mutex::new(Window::new(4 * actor.requests_per_minute + 60)),
                running: Arc::new(Semaphore::new(concurrency)),
            });
        }
        let state = Arc::new(Self {
            expected_host: format!("{HOST}:{}", settings.remote_port),
            actors,
        });
        Ok((state, pool_guard))
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<&ActorContext> {
        let mut auths = headers.get_all(header::AUTHORIZATION).iter();
        let first = auths.next()?;
        if auths.next().is_some() {
            return None;
        }
        let raw = first.to_str().ok()?;
        let caps = bearer_re().captures(raw)?;
        let token = &caps[1];
        let digest = Sha256::digest(token.as_bytes());
        let mut matched: Option<&ActorContext> = None;
        for ctx in &self.actors {
            if bool::from(ctx.sha256_bytes.ct_eq(&digest)) {
                matched = Some(ctx);
            }
        }
        matched
    }
}

/// Largest JSON-RPC request body. No tool exposed to a remote role takes file content.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

fn plain(status: StatusCode) -> Response {
    status.into_response()
}

fn busy(retry_after: &'static str) -> Response {
    let mut resp = plain(StatusCode::TOO_MANY_REQUESTS);
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static(retry_after));
    resp
}

fn jsonrpc(status: StatusCode, payload: Vec<u8>) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], payload).into_response()
}

async fn mcp_handler(State(state): State<Arc<RemoteState>>, request: Request) -> Response {
    let mut response = respond(&state, request).await;
    protect_response(response.headers_mut());
    response
}

/// Check the peer before reading anything it sent beyond the request head.
async fn respond(state: &RemoteState, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    let host_matches = single_host(headers)
        .is_some_and(|host| host.as_bytes() == state.expected_host.as_bytes());
    if !host_matches {
        return plain(StatusCode::MISDIRECTED_REQUEST);
    }
    if from_another_site(headers) || parts.uri.query().is_some() {
        return plain(StatusCode::FORBIDDEN);
    }
    let Some(actor_ctx) = state.authenticate(headers) else {
        let mut resp = plain(StatusCode::UNAUTHORIZED);
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer"),
        );
        return resp;
    };
    if parts.method != Method::POST {
        let mut resp = plain(StatusCode::METHOD_NOT_ALLOWED);
        resp.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        return resp;
    }

    let declared = headers
        .get(header::CONTENT_LENGTH)
        .map(HeaderValue::as_bytes)
        .filter(|v| !v.is_empty() && v.iter().all(u8::is_ascii_digit));
    let Some(declared) = declared else {
        return plain(StatusCode::LENGTH_REQUIRED);
    };
    let fits = std::str::from_utf8(declared)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|len| len <= MAX_BODY_BYTES as u64);
    if !fits {
        return plain(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if !lock(&actor_ctx.window).admit() {
        return busy("60");
    }
    // Held until the call returns, even if the client disconnects first.
    let Ok(permit) = Arc::clone(&actor_ctx.running).try_acquire_owned() else {
        return busy("1");
    };
    let body = match tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, MAX_BODY_BYTES)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return plain(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_) => return plain(StatusCode::REQUEST_TIMEOUT),
    };

    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return jsonrpc(
                StatusCode::BAD_REQUEST,
                br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#
                    .to_vec(),
            );
        }
    };

    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let app = Arc::clone(&actor_ctx.app);
    let allowed = actor_ctx.allowed.clone();
    let reply = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        handle_jsonrpc(&app, Some(&allowed), &msg)
    })
    .await;

    match reply {
        Ok(Some(val)) => jsonrpc(StatusCode::OK, serde_json::to_vec(&val).unwrap_or_default()),
        Ok(None) => plain(StatusCode::ACCEPTED),
        // The call ended early. Say so instead of acknowledging it as a notification.
        Err(_) => jsonrpc(
            StatusCode::OK,
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32603, "message": "Internal error"},
            }))
            .unwrap_or_default(),
        ),
    }
}

pub fn create_router(state: Arc<RemoteState>) -> Router {
    Router::new()
        .route("/mcp", any(mcp_handler))
        .with_state(state)
}

pub async fn serve_remote(settings: RemoteSettings) -> Result<()> {
    let port = settings.remote_port;
    let (state, _pool_guard) = RemoteState::build(settings)?;
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind((HOST, port))
        .await
        .map_err(|e| Error::runtime(format!("Failed to bind {HOST}:{port}: {e}")))?;
    crate::http::serve(listener, app)
        .await
        .map_err(|e| Error::runtime(e.to_string()))
}

#[allow(dead_code)]
pub fn _role_ref(_: Role) {}
