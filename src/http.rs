//! Shared HTTP client setup, serving and request checks.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// reqwest's rustls-no-provider feature requires a process default before
/// building any client. Concurrent first calls can race to install it.
pub(crate) fn ensure_tls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[expect(
            deprecated,
            reason = "share ring with object_store despite its lack of post-quantum support"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

pub(crate) fn blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    ensure_tls_provider();
    reqwest::blocking::Client::builder()
}

#[test]
fn blocking_and_async_clients_share_a_tls_provider() {
    let _blocking = blocking_client_builder().build().unwrap();
    ensure_tls_provider();
    let _asynchronous = reqwest::Client::builder().build().unwrap();
}

/// Simultaneous connections per server. Further peers wait in the kernel backlog.
pub const MAX_CONNECTIONS: usize = 256;
/// Time to send a complete request head. It also closes idle keep-alive connections.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Time to send a request body once the head is accepted.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Serve `router` with a connection cap and a request-head timeout.
///
/// `axum::serve` sets neither, so a peer that opens connections and never
/// finishes a request would hold a descriptor and a task each, without limit.
pub async fn serve(listener: TcpListener, router: Router) -> std::io::Result<()> {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            return Ok(());
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                // Out of descriptors or a peer reset before accept: back off and keep serving.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT);
            let _ = http.serve_connection(TokioIo::new(stream), service).await;
        });
    }
}

/// True when a browser sent the request on behalf of another site or page.
///
/// Browsers add `Origin` to cross-origin and state-changing requests, and
/// `Sec-Fetch-Site` to every request to a loopback address. Command-line and
/// agent clients send neither. An address typed into the browser is `none`.
pub fn from_another_site(headers: &HeaderMap) -> bool {
    headers.contains_key(header::ORIGIN)
        || headers
            .get_all("sec-fetch-site")
            .iter()
            .any(|value| !matches!(value.as_bytes(), b"same-origin" | b"none"))
}

/// The value of the only `Host` header, or `None` when it is missing or repeated.
pub fn single_host(headers: &HeaderMap) -> Option<&HeaderValue> {
    let mut hosts = headers.get_all(header::HOST).iter();
    match (hosts.next(), hosts.next()) {
        (Some(host), None) => Some(host),
        _ => None,
    }
}

/// Keep responses out of caches and out of other origins' documents.
pub fn protect_response(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
}

/// Rolling one-minute count of requests for one caller.
pub struct Window {
    limit: usize,
    times: VecDeque<Instant>,
}

impl Window {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            times: VecDeque::new(),
        }
    }

    /// Count one request, or return `false` when the minute is full.
    pub fn admit(&mut self) -> bool {
        let now = Instant::now();
        while self
            .times
            .front()
            .is_some_and(|first| now.duration_since(*first) >= Duration::from_secs(60))
        {
            self.times.pop_front();
        }
        if self.times.len() >= self.limit {
            return false;
        }
        self.times.push_back(now);
        true
    }
}
