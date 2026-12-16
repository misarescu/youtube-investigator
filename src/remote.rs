use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::{RemoteSettings, Role};
use crate::db::Store;
use crate::error::{Error, Result};
use crate::ingestion::Investigator;
use crate::mcp::{handle_jsonrpc, role_tools};

pub const HOST: &str = "127.0.0.1";

struct ActorContext {
    sha256_bytes: [u8; 32],
    app: Arc<Investigator>,
    allowed: HashSet<&'static str>,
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
        let mut actors = Vec::with_capacity(settings.remote_actors.len());
        for actor in &settings.remote_actors {
            let mut cfg = settings.base.clone();
            cfg.agent_name = actor.name.clone();
            cfg.import_root = None;
            cfg.audio_archive_root = None;
            cfg.audit_calls = true;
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

async fn mcp_handler(
    State(state): State<Arc<RemoteState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let hosts: Vec<&str> = headers
        .get_all(header::HOST)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if hosts.len() != 1 || hosts[0] != state.expected_host {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    if headers.contains_key(header::ORIGIN) || uri.query().is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(actor_ctx) = state.authenticate(&headers) else {
        let mut resp = StatusCode::UNAUTHORIZED.into_response();
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer"),
        );
        return resp;
    };
    if method != Method::POST {
        let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
        resp.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        return resp;
    }

    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#,
            )
                .into_response();
        }
    };

    let app = Arc::clone(&actor_ctx.app);
    let allowed = actor_ctx.allowed.clone();
    let reply = tokio::task::spawn_blocking(move || handle_jsonrpc(&app, Some(&allowed), &msg))
        .await
        .unwrap_or(None);

    match reply {
        Some(val) => {
            let payload = serde_json::to_vec(&val).unwrap_or_default();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                payload,
            )
                .into_response()
        }
        None => StatusCode::ACCEPTED.into_response(),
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
    axum::serve(listener, app)
        .await
        .map_err(|e| Error::runtime(e.to_string()))
}

#[allow(dead_code)]
pub fn _role_ref(_: Role) {}
