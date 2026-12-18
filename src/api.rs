use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::{Error, Result};
use crate::evidence::{validate_limit, validate_offset};
use crate::http::{from_another_site, protect_response, single_host};
use crate::ingestion::Investigator;
use crate::providers::Discovery;
use crate::results::ResultFormat;
use crate::search::{MatchMode, Modality, SearchOptions, Version, WordMode};
use crate::timeline::{FrameAnswer, FrameRequest, Region, TimelineRequest, get_frame, lookup_frame, timeline};

/// Accept only a loopback name. A rebound DNS name arrives with its own `Host`.
fn check_trusted_host(headers: &HeaderMap) -> bool {
    let Some(host) = single_host(headers).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        Some(_) => return false,
        None => host,
    };
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

fn valid_bearer(headers: &HeaderMap, expected: &[u8; 32]) -> bool {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    let Some((scheme, token)) = value.to_str().ok().and_then(|v| v.split_once(' ')) else {
        return false;
    };
    scheme.eq_ignore_ascii_case("Bearer")
        && !token.is_empty()
        && bool::from(expected.ct_eq(&Sha256::digest(token.as_bytes())))
}

/// Check the host and browser origin even when a valid credential is present.
async fn guard(
    State(expected): State<Option<[u8; 32]>>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = if !check_trusted_host(request.headers()) {
        StatusCode::BAD_REQUEST.into_response()
    } else if from_another_site(request.headers()) {
        StatusCode::FORBIDDEN.into_response()
    } else if expected.is_some_and(|digest| !valid_bearer(request.headers(), &digest)) {
        (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")]).into_response()
    } else {
        next.run(request).await
    };
    protect_response(response.headers_mut());
    response
}

/// A worker thread ended early. Report it without its message.
fn worker_failed() -> Error {
    Error::runtime("Internal server error")
}

fn error_response(err: Error) -> Response {
    let status = StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&json!({"detail": err.to_string()})).unwrap_or_default();
    let mut resp = (status, [(header::CONTENT_TYPE, "application/json")], body).into_response();
    if let Some(ra) = err.retry_after() {
        if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
    }
    resp
}

fn ok_json(val: Value) -> Response {
    let body = serde_json::to_vec(&val).unwrap_or_default();
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[derive(Deserialize)]
struct VideosQuery {
    query: Option<String>,
    channel_id: Option<String>,
    #[serde(default = "default_page")]
    limit: usize,
    page_token: Option<String>,
    published_after: Option<String>,
    published_before: Option<String>,
}
fn default_page() -> usize {
    10
}

async fn videos_handler(
    State(app): State<Arc<Investigator>>,
    Query(q): Query<VideosQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value> {
        let ch = match q.channel_id.as_deref() {
            Some(c) => Some(app.provider.resolve_channel(c)?),
            None => None,
        };
        let page = app.provider.search(
            Discovery {
                query: q.query,
                channel_id: ch,
                published_after: q.published_after,
                published_before: q.published_before,
                limit: q.limit,
                page_token: q.page_token,
            },
            None,
        )?;
        Ok(serde_json::to_value(page).unwrap())
    })
    .await
    .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(v) => ok_json(v),
        Err(e) => error_response(e),
    }
}

#[derive(Deserialize)]
struct MetaQuery {
    video: String,
}

async fn metadata_handler(
    State(app): State<Arc<Investigator>>,
    Query(q): Query<MetaQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || app.provider.metadata(&q.video, false))
        .await
        .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(v) => ok_json(v),
        Err(e) => error_response(e),
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    query: String,
    video: Option<String>,
    #[serde(default = "default_search_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    channel: Option<String>,
    language: Option<String>,
    source_id: Option<String>,
    #[serde(default, rename = "match")]
    match_mode: MatchMode,
    #[serde(default)]
    word_mode: WordMode,
    #[serde(default)]
    accent_insensitive: bool,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    version: Option<Version>,
    #[serde(default)]
    modality: Modality,
}
fn default_search_limit() -> i64 {
    20
}

async fn search_handler(
    State(app): State<Arc<Investigator>>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value> {
        let limit = validate_limit(q.limit)?;
        let offset = validate_offset(q.offset)?;
        let opts = SearchOptions {
            video: q.video.as_deref(),
            channel: q.channel.as_deref(),
            language: q.language.as_deref(),
            source_id: q.source_id.as_deref(),
            source_ids: None,
            match_mode: q.match_mode,
            word_mode: q.word_mode,
            alternatives: None,
            videos: None,
            accent_insensitive: q.accent_insensitive,
            case_sensitive: q.case_sensitive,
            fuzzy: false,
            speakers: None,
            version: q.version,
            modality: q.modality,
        };
        let rows = app.store.search(&q.query, &opts, limit, offset)?;
        let mut found = serde_json::to_value(rows).unwrap();
        // A page holds `limit` passages and `limit` notes from `offset`. A
        // note names `modality: "notes"` and follows the passages.
        if opts.modality.reads_notes() {
            let (hits, _) = crate::notes::search_notes(&app.store, &q.query, &opts, limit, offset)?;
            if let Value::Array(items) = &mut found {
                items.extend(hits.iter().map(|hit| serde_json::to_value(hit).unwrap()));
            }
        }
        Ok(found)
    })
    .await
    .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(v) => ok_json(v),
        Err(e) => error_response(e),
    }
}

#[derive(Deserialize)]
struct ContextQuery {
    source_id: String,
    start: f64,
    end: f64,
    #[serde(default = "default_ctx_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    modality: Modality,
}
fn default_ctx_limit() -> i64 {
    100
}

async fn context_handler(
    State(app): State<Arc<Investigator>>,
    Query(q): Query<ContextQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value> {
        let limit = validate_limit(q.limit)?;
        let offset = validate_offset(q.offset)?;
        let rows = app
            .store
            .context(&q.source_id, q.start, q.end, limit, offset, q.modality)?;
        Ok(serde_json::to_value(rows).unwrap())
    })
    .await
    .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(v) => ok_json(v),
        Err(e) => error_response(e),
    }
}

async fn evidence_handler(
    State(app): State<Arc<Investigator>>,
    Path(evidence_id): Path<String>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value> {
        if crate::evidence::frame_re().is_match(&evidence_id) {
            let frame = lookup_frame(&app.store, &evidence_id)?
                .ok_or_else(|| Error::provider("Evidence not found", 404, None))?;
            return Ok(serde_json::to_value(frame).unwrap());
        }
        let row = app
            .store
            .lookup(&evidence_id)?
            .ok_or_else(|| Error::provider("Evidence not found", 404, None))?;
        Ok(serde_json::to_value(row).unwrap())
    })
    .await
    .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(v) => ok_json(v),
        Err(e) => error_response(e),
    }
}

#[derive(Deserialize)]
struct TimelineQuery {
    video: String,
    start: Option<f64>,
    end: Option<f64>,
    #[serde(default = "any_modality")]
    modality: Modality,
    #[serde(default)]
    version: Option<Version>,
    /// Source version IDs separated by commas.
    source_ids: Option<String>,
    #[serde(default)]
    format: ResultFormat,
    #[serde(default = "default_ctx_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}
fn any_modality() -> Modality {
    Modality::Any
}

async fn timeline_handler(
    State(app): State<Arc<Investigator>>,
    Query(q): Query<TimelineQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value> {
        let source_ids: Option<Vec<String>> = q
            .source_ids
            .map(|ids| ids.split(',').map(str::to_owned).collect());
        timeline(
            &app.store,
            &TimelineRequest {
                video: &q.video,
                start: q.start,
                end: q.end,
                modality: q.modality,
                version: q.version,
                source_ids: source_ids.as_deref(),
                format: q.format,
                limit: validate_limit(q.limit)?,
                offset: validate_offset(q.offset)?,
            },
        )
    })
    .await
    .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(v) => ok_json(v),
        Err(e) => error_response(e),
    }
}

/// An optional crop. All four sides, or none.
#[derive(Deserialize)]
struct FrameQuery {
    x: Option<u32>,
    y: Option<u32>,
    width: Option<u32>,
    height: Option<u32>,
}

impl FrameQuery {
    fn crop(&self) -> Result<Option<Region>> {
        match (self.x, self.y, self.width, self.height) {
            (None, None, None, None) => Ok(None),
            (Some(x), Some(y), Some(width), Some(height)) => Ok(Some(Region { x, y, width, height })),
            _ => Err(Error::validation("A crop needs x, y, width and height")),
        }
    }
}

/// A frame over HTTP: its record, and the image itself when `image` is set.
/// The caller may be on another machine, so no path is ever returned.
fn frame_over_http(app: &Investigator, evidence_id: String, q: &FrameQuery, image: bool) -> Result<FrameAnswer> {
    let request = FrameRequest { evidence_id, crop: q.crop()?, inline: image };
    get_frame(&app.store, &request, false).map_err(|error| match error {
        Error::Validation(text) if text == "Evidence not found" => Error::provider(text, 404, None),
        other => other,
    })
}

async fn frame_handler(
    State(app): State<Arc<Investigator>>,
    Path(evidence_id): Path<String>,
    Query(q): Query<FrameQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || frame_over_http(&app, evidence_id, &q, false))
        .await
        .unwrap_or_else(|_| Err(worker_failed()));
    match res {
        Ok(answer) => ok_json(answer.record),
        Err(e) => error_response(e),
    }
}

async fn frame_image_handler(
    State(app): State<Arc<Investigator>>,
    Path(evidence_id): Path<String>,
    Query(q): Query<FrameQuery>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || frame_over_http(&app, evidence_id, &q, true))
        .await
        .unwrap_or_else(|_| Err(worker_failed()));
    match res.map(|answer| answer.image) {
        Ok(Some(bytes)) => (StatusCode::OK, [(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Ok(None) => error_response(worker_failed()),
        Err(e) => error_response(e),
    }
}

pub fn create_api_router(app: Arc<Investigator>) -> Router {
    let expected: Option<[u8; 32]> = app
        .settings
        .local_api_token
        .as_ref()
        .map(|token| Sha256::digest(token.expose().as_bytes()).into());
    Router::new()
        .route("/videos", get(videos_handler))
        .route("/metadata", get(metadata_handler))
        .route("/search", get(search_handler))
        .route("/context", get(context_handler))
        .route("/evidence/{evidence_id}", get(evidence_handler))
        .route("/timeline", get(timeline_handler))
        .route("/frame/{evidence_id}", get(frame_handler))
        .route("/frame/{evidence_id}/image", get(frame_image_handler))
        .layer(middleware::from_fn_with_state(expected, guard))
        .with_state(app)
}

pub async fn serve_api(app: Investigator, port: u16) -> Result<()> {
    let _pool_guard = app.store.pooled();
    let router = create_api_router(Arc::new(app));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| Error::runtime(format!("Failed to bind 127.0.0.1:{port}: {e}")))?;
    crate::http::serve(listener, router)
        .await
        .map_err(|e| Error::runtime(e.to_string()))
}
