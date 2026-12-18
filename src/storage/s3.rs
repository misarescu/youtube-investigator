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
    let bucket = root.bucket.as_ref().ok_or_else(|| unreachable(()))?;
    let origin = if root.path_style {
        format!("{}/{}", root.endpoint, bucket)
    } else {
        let mut url = url::Url::parse(&root.endpoint).map_err(unreachable)?;
        let host = url.host_str().ok_or_else(|| unreachable(()))?;
        url.set_host(Some(&format!("{bucket}.{host}")))
            .map_err(unreachable)?;
        url.origin().ascii_serialization()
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

pub(super) struct S3 {
    base: String,
    credential: AwsCredential,
    region: String,
    client: HttpClient,
    uploads: reqwest::Client,
    runtime: Runtime,
    deadline: Instant,
}

impl S3 {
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
            region: root.region.clone(),
            credential: AwsCredential {
                key_id: root.username.expose().to_owned(),
                secret_key: root.password.expose().to_owned(),
                token: None,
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

    fn upload(&self, key: &str, query: &str, bytes: Vec<u8>) -> Result<header::HeaderMap> {
        validate_remote_key(key)?;
        let uri = format!("{}/{}{query}", self.base, path(key));
        let mut req = Request::put(&uri)
            .body(HttpRequestBody::from(bytes))
            .map_err(unreachable)?;
        AwsAuthorizer::new(&self.credential, "s3", &self.region)
            .try_authorize(&mut req, None)
            .map_err(unreachable)?;
        let (parts, body) = req.into_parts();
        let data = body.as_bytes().ok_or_else(|| unreachable(()))?;
        self.stream_put(
            &uri,
            parts.headers,
            std::io::Cursor::new(data.clone()),
            data.len() as u64,
        )
    }

    fn request(
        &self,
        method: Method,
        key: &str,
        query: &str,
        bytes: Vec<u8>,
        range: Option<(u64, u64)>,
        etag: Option<&str>,
    ) -> Result<HttpResponse> {
        validate_remote_key(key)?;
        let mut builder =
            Request::builder()
                .method(method)
                .uri(format!("{}/{}{query}", self.base, path(key)));
        if let Some((start, end)) = range {
            builder = builder.header(header::RANGE, format!("bytes={start}-{end}"));
        }
        if let Some(tag) = etag {
            builder = builder.header(header::IF_MATCH, tag);
        }
        let mut req = builder
            .body(HttpRequestBody::from(bytes))
            .map_err(unreachable)?;
        AwsAuthorizer::new(&self.credential, "s3", &self.region)
            .try_authorize(&mut req, None)
            .map_err(unreachable)?;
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

    fn xml(&self, key: &str, query: &str, body: Vec<u8>) -> Result<Vec<u8>> {
        let response = self.request(Method::POST, key, query, body, None, None)?;
        let mut result = Vec::new();
        self.body(response, |chunk| {
            if result.len() + chunk.len() > CONTROL_LIMIT {
                return Err(unreachable(()));
            }
            result.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(result)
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

impl Backend for S3 {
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
        range: Option<(u64, u64)>,
        etag: Option<&str>,
        sink: &mut dyn FnMut(bool, &[u8]) -> Result<()>,
    ) -> Result<bool> {
        let response = self.request(Method::GET, key, "", vec![], range, etag)?;
        if etag.is_some() && field(&response, header::ETAG) != etag {
            return Err(Error::archive(CHANGED));
        }
        let ranged = response.status() == StatusCode::PARTIAL_CONTENT;
        if ranged {
            let (start, end) = range.ok_or_else(|| Error::archive(CHANGED))?;
            let value = field(&response, header::CONTENT_RANGE).unwrap_or("");
            let total = value
                .strip_prefix(&format!("bytes {start}-{end}/"))
                .and_then(|n| n.parse::<u64>().ok());
            if !total.is_some_and(|size| size > end && (start == end || size == end + 1)) {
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
        self.upload(key, "", data)?;
        Ok(())
    }

    fn put_file(&self, key: &str, file: File, size: u64) -> Result<()> {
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
        match self.request(Method::DELETE, key, "", vec![], None, None) {
            Err(Error::Archive(msg)) if msg == MISSING => Ok(()),
            result => result.map(drop),
        }
    }

    fn multipart(&self) -> bool {
        true
    }

    fn start(&self, key: &str) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Session {
            #[serde(rename = "UploadId")]
            id: String,
        }
        let xml = self.xml(key, "?uploads", vec![])?;
        let session: Session = quick_xml::de::from_reader(xml.as_slice()).map_err(unreachable)?;
        if session.id.is_empty()
            || session.id.len() > 2048
            || session.id.chars().any(char::is_control)
        {
            return Err(unreachable(()));
        }
        Ok(session.id)
    }

    fn part(&self, key: &str, id: &str, index: usize, data: Vec<u8>) -> Result<String> {
        let query = format!("?partNumber={}&uploadId={}", index + 1, encode(id));
        tag(&self.upload(key, &query, data)?)
    }

    fn finish(&self, key: &str, id: &str, parts: &[String]) -> Result<()> {
        use std::fmt::Write;
        let mut body = String::from("<CompleteMultipartUpload>");
        for (index, tag) in parts.iter().enumerate() {
            write!(
                body,
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                index + 1,
                quick_xml::escape::escape(tag)
            )
            .unwrap();
        }
        body.push_str("</CompleteMultipartUpload>");
        let xml = self.xml(key, &format!("?uploadId={}", encode(id)), body.into_bytes())?;
        // S3 can report Error in a 200 response after writing whitespace.
        #[derive(serde::Deserialize)]
        enum Reply {
            CompleteMultipartUploadResult {},
        }
        quick_xml::de::from_reader::<_, Reply>(xml.as_slice()).map_err(unreachable)?;
        Ok(())
    }

    fn abort(&self, key: &str, id: &str) -> Result<()> {
        self.request(
            Method::DELETE,
            key,
            &format!("?uploadId={}", encode(id)),
            vec![],
            None,
            None,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secret;

    #[test]
    fn bucket_style_and_literal_keys() {
        let mut root = RemoteRoot {
            endpoint: "https://s3.fr-par.scw.cloud".into(),
            prefix: "folder one".into(),
            bucket: Some("example".into()),
            region: "fr-par".into(),
            path_style: false,
            username: Secret::new("fixture"),
            password: Secret::new("fixture"),
        };
        assert_eq!(
            base(&root).unwrap(),
            "https://example.s3.fr-par.scw.cloud/folder%20one"
        );
        root.path_style = true;
        assert_eq!(
            base(&root).unwrap(),
            "https://s3.fr-par.scw.cloud/example/folder%20one"
        );
        assert_eq!(
            path("%2e%2e/a?b#c/î.wav"),
            "%252e%252e/a%3Fb%23c/%C3%AE.wav"
        );
    }

    /// Manual only. Writes exactly one random probe object and removes it.
    #[test]
    #[ignore = "requires an operator-provided disposable S3 media prefix and 1 GiB of free space"]
    fn live_s3_resume() -> Result<()> {
        use sha2::{Digest, Sha256};
        let settings = crate::config::Settings::from_env()?;
        let root = settings
            .remote_media
            .as_ref()
            .ok_or_else(|| Error::validation("Missing MEDIA_ROOT"))?;
        let client = || {
            S3::new(
                root,
                Instant::now() + Duration::from_secs(settings.transfer_timeout),
            )
        };
        let key = format!(".yi-probe/{}", uuid::Uuid::new_v4().simple());
        let mut backend = client()?;
        let id = backend.start(&key)?;
        const PART: usize = 16 * 1024 * 1024;
        let result = (|| {
            let mut tags = vec![];
            let mut expected = Sha256::new();
            let count = 64;
            for index in 0..count {
                if index == 32 {
                    drop(backend);
                    backend = client()?;
                    eprintln!("Reopened multipart session after 32 parts");
                }
                let data = vec![index as u8; PART];
                expected.update(&data);
                for attempt in 0..=5 {
                    match backend.part(&key, &id, index, data.clone()) {
                        Err(Error::Archive(msg)) if msg == UNREACHABLE && attempt < 5 => {
                            eprintln!("Retrying part {}", index + 1);
                            std::thread::sleep(Duration::from_secs(2 << attempt));
                        }
                        result => {
                            tags.push(result?);
                            break;
                        }
                    }
                }
                if (index + 1) % 8 == 0 {
                    eprintln!("Acknowledged {} parts", index + 1);
                }
            }
            eprintln!("Completing upload");
            backend.finish(&key, &id, &tags)?;
            eprintln!("Checking length");
            let (size, tag) = backend.head(&key)?;
            if size != (count * PART) as u64 {
                return Err(Error::archive(CHANGED));
            }
            eprintln!("Confirmed upload length");
            let mut actual = Sha256::new();
            let mut offset = 0;
            let interrupted = backend.read(&key, None, Some(&tag), &mut |_, bytes| {
                actual.update(bytes);
                offset += bytes.len() as u64;
                if offset >= PART as u64 {
                    return Err(Error::runtime("manual interruption"));
                }
                Ok(())
            });
            if !matches!(interrupted, Err(Error::Runtime(ref msg)) if msg=="manual interruption") {
                return Err(Error::runtime("Could not interrupt download"));
            }
            let resumed = client()?.read(
                &key,
                Some((offset, size - 1)),
                Some(&tag),
                &mut |restart, bytes| {
                    if restart {
                        return Err(Error::runtime("Range ignored"));
                    }
                    actual.update(bytes);
                    Ok(())
                },
            )?;
            if !resumed || actual.finalize() != expected.finalize() {
                return Err(Error::archive(CHANGED));
            }
            eprintln!("Verified resumed download by SHA-256");
            Ok(())
        })();
        let cleanup = client()?;
        if result.is_err() {
            let _ = cleanup.abort(&key, &id);
        }
        cleanup.delete(&key)?;
        if !matches!(cleanup.head(&key),Err(Error::Archive(msg)) if msg==MISSING) {
            return Err(Error::runtime("Deletion not confirmed"));
        }
        eprintln!("Confirmed deletion");
        result
    }
}
