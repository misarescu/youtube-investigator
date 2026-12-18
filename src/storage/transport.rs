//! object_store signs and transports requests. Keep control of response
//! lengths, entity tags and status codes, including a server ignoring Range.
use std::fs::File;
use std::io::Read;
use std::time::{Duration, Instant};

use axum::http::{Method, Request, StatusCode, header};
use futures_util::StreamExt;
use object_store::aws::{AwsAuthorizer, AwsCredential};
use object_store::client::{HttpClient, HttpRequestBody, HttpResponse};
use tokio::runtime::Runtime;

use super::{Backend, CHANGED, MISSING, UNREACHABLE};
use crate::config::{RemoteRoot, validate_remote_key};
use crate::error::{Error, Result};

const STALL: Duration = Duration::from_secs(60);
const CONTROL_LIMIT: usize = 64 * 1024;

fn unreachable<E>(_: E) -> Error {
    Error::archive(UNREACHABLE)
}

fn failure(status: StatusCode) -> Error {
    Error::archive(match status.as_u16() {
        404 => MISSING,
        401 | 403 => "Storage access denied",
        409 | 412 | 416 => CHANGED,
        507 => "Storage full",
        _ => UNREACHABLE,
    })
}

// SigV4 uses RFC 3986 unreserved bytes only. In particular a literal %
// in a key is encoded before URL parsing, just like ? and #.
fn encode(raw: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            write!(&mut out, "%{b:02X}").unwrap();
        }
    }
    out
}

fn base(root: &RemoteRoot) -> Result<String> {
    let origin = if let Some(bucket) = &root.bucket {
        if root.path_style {
            format!("{}/{}", root.endpoint, bucket)
        } else {
            let mut url = url::Url::parse(&root.endpoint).map_err(unreachable)?;
            let host = url.host_str().ok_or_else(|| unreachable(()))?;
            url.set_host(Some(&format!("{bucket}.{host}")))
                .map_err(unreachable)?;
            url.origin().ascii_serialization()
        }
    } else {
        root.endpoint.clone()
    };
    if root.prefix.is_empty() {
        Ok(origin)
    } else {
        validate_remote_key(&root.prefix)?;
        Ok(format!("{origin}/{}", path(&root.prefix)))
    }
}

fn path(key: &str) -> String {
    key.split('/').map(encode).collect::<Vec<_>>().join("/")
}

mod s3;
mod webdav;

enum Auth {
    S3(AwsCredential, String),
    Basic(header::HeaderValue),
}

pub(super) struct HttpBackend {
    base: String,
    auth: Auth,
    client: HttpClient,
    uploads: reqwest::Client,
    runtime: Runtime,
    deadline: Instant,
}

impl HttpBackend {
    pub(super) fn new(root: &RemoteRoot, deadline: Instant) -> Result<Self> {
        crate::http::ensure_tls_provider();
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(unreachable)?;
        Ok(Self {
            base: base(root)?,
            auth: if root.bucket.is_some() {
                Auth::S3(
                    AwsCredential {
                        key_id: root.username.expose().to_owned(),
                        secret_key: root.password.expose().to_owned(),
                        token: None,
                    },
                    root.region.clone(),
                )
            } else {
                Auth::Basic(webdav::basic(root)?)
            },
            client: HttpClient::new(http.clone()),
            uploads: http,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(unreachable)?,
            deadline,
        })
    }

    fn authorize(&self, req: &mut Request<HttpRequestBody>) -> Result<()> {
        match &self.auth {
            Auth::S3(credential, region) => AwsAuthorizer::new(credential, "s3", region)
                .try_authorize(req, None)
                .map_err(unreachable)?,
            Auth::Basic(header) => {
                req.headers_mut()
                    .insert(header::AUTHORIZATION, header.clone());
            }
        }
        Ok(())
    }

    fn remove(&self, key: &str) -> Result<()> {
        match self.request(Method::DELETE, key, "", vec![], None, None) {
            Err(Error::Archive(msg)) if msg == MISSING => Ok(()),
            result => result.map(drop),
        }
    }

    fn bounded<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| unreachable(()))?;
        self.runtime.block_on(async {
            tokio::time::timeout(STALL.min(remaining), future)
                .await
                .map_err(unreachable)?
        })
    }

    // The total duration of a part can exceed STALL on a slow link.
    // Re-arm the idle timer as the HTTP client consumes each bounded chunk.
    fn stream_put(
        &self,
        uri: &str,
        headers: header::HeaderMap,
        input: impl Read + Send + Sync + 'static,
        size: u64,
    ) -> Result<header::HeaderMap> {
        let (progress, mut observed) = tokio::sync::watch::channel(Instant::now());
        let stream = futures_util::stream::try_unfold(input.take(size), move |mut input| {
            let progress = progress.clone();
            async move {
                let mut chunk = vec![0; 128 * 1024];
                let n = input.read(&mut chunk)?;
                if n == 0 {
                    if input.limit() != 0 {
                        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
                    }
                    return Ok(None);
                }
                chunk.truncate(n);
                progress.send_replace(Instant::now());
                Ok(Some((chunk, input)))
            }
        });
        let send = self
            .uploads
            .put(uri)
            .headers(headers)
            .header(header::CONTENT_LENGTH, size)
            .body(reqwest::Body::wrap_stream(stream))
            .send();
        let response = self.runtime.block_on(async {
            tokio::pin!(send);
            loop {
                let last = *observed.borrow_and_update();
                let end = (last + STALL).min(self.deadline);
                match tokio::time::timeout_at(end.into(), &mut send).await {
                    Ok(response) => break response.map_err(unreachable),
                    Err(_) if end == self.deadline || *observed.borrow() == last => {
                        break Err(unreachable(()));
                    }
                    Err(_) => continue,
                }
            }
        })?;
        if !response.status().is_success() {
            return Err(failure(response.status()));
        }
        Ok(response.headers().clone())
    }

    fn request(
        &self,
        method: Method,
        key: &str,
        query: &str,
        bytes: Vec<u8>,
        range: Option<(u64, u64, u64)>,
        etag: Option<&str>,
    ) -> Result<HttpResponse> {
        validate_remote_key(key)?;
        let mut builder =
            Request::builder()
                .method(method)
                .uri(format!("{}/{}{query}", self.base, path(key)));
        if let Some((start, end, _)) = range {
            builder = builder.header(header::RANGE, format!("bytes={start}-{end}"));
        }
        if let Some(tag) = etag {
            builder = builder.header(header::IF_MATCH, tag);
        }
        let mut req = builder
            .body(HttpRequestBody::from(bytes))
            .map_err(unreachable)?;
        self.authorize(&mut req)?;
        let response =
            self.bounded(async { self.client.execute(req).await.map_err(unreachable) })?;
        if !response.status().is_success() {
            return Err(failure(response.status()));
        }
        Ok(response)
    }

    fn body(
        &self,
        response: HttpResponse,
        mut consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut stream = response.into_body().bytes_stream();
        while let Some(bytes) =
            self.bounded(async { stream.next().await.transpose().map_err(unreachable) })?
        {
            consume(&bytes)?;
        }
        Ok(())
    }
}

fn field<'a>(response: &'a HttpResponse, name: header::HeaderName) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

fn tag(headers: &header::HeaderMap) -> Result<String> {
    headers
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 1024)
        .map(str::to_owned)
        .ok_or_else(|| unreachable(()))
}

impl Backend for HttpBackend {
    fn head(&self, key: &str) -> Result<(u64, String)> {
        let response = self.request(Method::HEAD, key, "", vec![], None, None)?;
        let size = field(&response, header::CONTENT_LENGTH)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| unreachable(()))?;
        Ok((size, tag(response.headers())?))
    }

    fn read(
        &self,
        key: &str,
        range: Option<(u64, u64, u64)>,
        etag: Option<&str>,
        sink: &mut dyn FnMut(bool, &[u8]) -> Result<()>,
    ) -> Result<bool> {
        let response = self.request(Method::GET, key, "", vec![], range, etag)?;
        if etag.is_some() && field(&response, header::ETAG) != etag {
            return Err(Error::archive(CHANGED));
        }
        let ranged = response.status() == StatusCode::PARTIAL_CONTENT;
        if ranged {
            let (start, end, size) = range.ok_or_else(|| Error::archive(CHANGED))?;
            let value = field(&response, header::CONTENT_RANGE).unwrap_or("");
            let total = value
                .strip_prefix(&format!("bytes {start}-{end}/"))
                .and_then(|n| n.parse::<u64>().ok());
            if total != Some(size) || size <= end {
                return Err(Error::archive(CHANGED));
            }
        } else if response.status() != StatusCode::OK {
            return Err(unreachable(()));
        }
        let mut restart = !ranged && range.is_some();
        self.body(response, |chunk| sink(std::mem::take(&mut restart), chunk))?;
        Ok(ranged)
    }

    fn put(&self, key: &str, data: Vec<u8>) -> Result<()> {
        if let Auth::Basic(_) = self.auth {
            let size = data.len() as u64;
            return self.publish(key, std::io::Cursor::new(data), size);
        }
        self.upload(key, "", data)?;
        Ok(())
    }

    fn put_file(&self, key: &str, file: File, size: u64) -> Result<()> {
        if let Auth::Basic(_) = self.auth {
            return self.publish(key, file, size);
        }
        if size > 16 * 1024 * 1024 {
            return Err(unreachable(()));
        }
        let mut data = Vec::with_capacity(size as usize);
        file.take(size + 1)
            .read_to_end(&mut data)
            .map_err(unreachable)?;
        if data.len() as u64 != size {
            return Err(Error::archive(CHANGED));
        }
        self.put(key, data)
    }

    fn delete(&self, key: &str) -> Result<()> {
        validate_remote_key(key)?;
        if let Auth::Basic(_) = self.auth {
            self.remove(&webdav::temporary(key))?;
        }
        self.remove(key)
    }

    fn multipart(&self) -> bool {
        matches!(self.auth, Auth::S3(..))
    }

    fn start(&self, key: &str) -> Result<String> {
        if !self.multipart() {
            return Err(unreachable(()));
        }
        self.s3_start(key)
    }
    fn part(&self, key: &str, id: &str, index: usize, data: Vec<u8>) -> Result<String> {
        if !self.multipart() {
            return Err(unreachable(()));
        }
        self.s3_part(key, id, index, data)
    }
    fn finish(&self, key: &str, id: &str, parts: &[String]) -> Result<()> {
        if !self.multipart() {
            return Err(unreachable(()));
        }
        self.s3_finish(key, id, parts)
    }
    fn abort(&self, key: &str, id: &str) -> Result<()> {
        if !self.multipart() {
            return Err(unreachable(()));
        }
        self.s3_abort(key, id)
    }
}
