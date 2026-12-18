//! Basic authentication and verified publication on a MOVE-capable WebDAV server.
use std::io::{self, Seek};

use base64::Engine;
use sha2::{Digest, Sha256};

use super::*;

pub(super) fn basic(root: &RemoteRoot) -> Result<header::HeaderValue> {
    let pair = format!("{}:{}", root.username.expose(), root.password.expose());
    let encoded = base64::engine::general_purpose::STANDARD.encode(pair);
    let mut value =
        header::HeaderValue::from_str(&format!("Basic {encoded}")).map_err(unreachable)?;
    value.set_sensitive(true);
    Ok(value)
}

impl HttpBackend {
    fn dav(&self, method: &str, key: &str, destination: Option<&str>) -> Result<()> {
        validate_remote_key(key)?;
        let mut builder =
            Request::builder()
                .method(method)
                .uri(format!("{}/{}", self.base, path(key)));
        if let Some(target) = destination {
            validate_remote_key(target)?;
            builder = builder
                .header("destination", format!("{}/{}", self.base, path(target)))
                .header("overwrite", "T");
        }
        let mut req = builder
            .body(HttpRequestBody::empty())
            .map_err(unreachable)?;
        self.authorize(&mut req)?;
        let response =
            self.bounded(async { self.client.execute(req).await.map_err(unreachable) })?;
        let status = response.status();
        if matches!(status.as_u16(), 200 | 201 | 204)
            || (method == "MKCOL" && status == StatusCode::METHOD_NOT_ALLOWED)
        {
            return Ok(());
        }
        Err(failure(status))
    }

    fn upload_temp(
        &self,
        key: &str,
        input: impl Read + Send + Sync + 'static,
        size: u64,
    ) -> Result<()> {
        let Auth::Basic(auth) = &self.auth else {
            return Err(unreachable(()));
        };
        validate_remote_key(key)?;
        let uri = format!("{}/{}", self.base, path(key));
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth.clone());
        self.stream_put(&uri, headers, input, size)?;
        Ok(())
    }

    pub(super) fn publish(
        &self,
        key: &str,
        mut input: impl Read + Seek + Send + Sync + 'static,
        size: u64,
    ) -> Result<()> {
        validate_remote_key(key)?;
        let expected = if let Ok(content) = crate::media::MediaKey::stored(key) {
            content.sha256().to_owned()
        } else {
            // Probes have random names instead of content keys.
            let mut hash = Sha256::new();
            if io::copy(&mut input.by_ref().take(size + 1), &mut hash).map_err(unreachable)? != size
            {
                return Err(Error::archive(CHANGED));
            }
            input.rewind().map_err(unreachable)?;
            hex::encode(hash.finalize())
        };
        // Only create collections below the operator's existing root.
        for (index, _) in key.match_indices('/') {
            self.dav("MKCOL", &key[..index], None)?;
        }
        let temp = temporary(key);
        let result = (|| {
            self.upload_temp(&temp, input, size)?;
            let mut actual = Sha256::new();
            let mut received = 0;
            self.read(&temp, None, None, &mut |_, chunk| {
                received += chunk.len() as u64;
                if received > size {
                    return Err(Error::archive(CHANGED));
                }
                actual.update(chunk);
                Ok(())
            })?;
            if received != size || hex::encode(actual.finalize()) != expected {
                return Err(Error::archive(CHANGED));
            }
            self.dav("MOVE", &temp, Some(key))
        })();
        if result.is_err() {
            let _ = self.remove(&temp);
        }
        result
    }
}

// One leased writer per key. A retry replaces a previous worker's interrupted
// PUT, and the last-reference delete can find it even after a crash.
pub(super) fn temporary(key: &str) -> String {
    let parent = key.rfind('/').map_or("", |n| &key[..=n]);
    format!(
        "{parent}.yi-{}.part",
        hex::encode(Sha256::digest(key.as_bytes()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::Secret;
    use axum::response::IntoResponse;
    use std::sync::{Arc, Mutex};

    #[test]
    fn only_a_verified_temporary_file_can_be_moved_to_its_target() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let root = RemoteRoot {
            endpoint: endpoint.clone(),
            prefix: "safe space".into(),
            bucket: None,
            region: String::new(),
            path_style: false,
            username: Secret::new("user"),
            password: Secret::new("pass"),
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let requests = calls.clone();
        let router = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let requests = requests.clone();
            async move {
                let method = req.method().as_str().to_owned();
                let path = req.uri().path().to_owned();
                let dest = req
                    .headers()
                    .get("destination")
                    .map(|v| v.to_str().unwrap().to_owned());
                assert_eq!(req.headers()["authorization"], "Basic dXNlcjpwYXNz");
                requests
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), dest));
                match method.as_str() {
                    "MKCOL" if path.ends_with("one") => {
                        StatusCode::METHOD_NOT_ALLOWED.into_response()
                    }
                    "MKCOL" | "MOVE" => StatusCode::CREATED.into_response(),
                    "PUT" => match axum::body::to_bytes(req.into_body(), 4 << 20).await {
                        Ok(data) => {
                            assert_eq!(data.as_ref(), b"probe");
                            StatusCode::CREATED.into_response()
                        }
                        Err(_) => StatusCode::BAD_REQUEST.into_response(),
                    },
                    "GET" if path.contains("corrupt") => "wrong".into_response(),
                    "GET" => "probe".into_response(),
                    "DELETE" => StatusCode::NO_CONTENT.into_response(),
                    _ => StatusCode::BAD_REQUEST.into_response(),
                }
            }
        });
        runtime.spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = HttpBackend::new(&root, Instant::now() + Duration::from_secs(10)).unwrap();
        assert!(!client.multipart());
        client.put("one/new/a%?#", b"probe".to_vec()).unwrap();
        let log = std::mem::take(&mut *calls.lock().unwrap());
        assert_eq!(
            log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            ["MKCOL", "MKCOL", "PUT", "GET", "MOVE"]
        );
        assert_eq!(log[0].1, "/safe%20space/one");
        assert_eq!(log[1].1, "/safe%20space/one/new");
        assert!(log[2].1.ends_with(".part"));
        assert_eq!(log[2].1, log[3].1);
        assert_eq!(log[2].1, log[4].1);
        assert_eq!(
            log[4].2.as_ref().unwrap(),
            &format!("{endpoint}/safe%20space/one/new/a%25%3F%23")
        );
        assert!(
            matches!(client.put("corrupt/a",b"probe".to_vec()), Err(Error::Archive(msg)) if msg==CHANGED)
        );
        let log = std::mem::take(&mut *calls.lock().unwrap());
        assert_eq!(log.last().unwrap().0, "DELETE");
        assert!(log.iter().all(|r| r.0 != "MOVE"));
        // A short file cuts off an actual streamed PUT before Content-Length.
        let key = format!("video/ab/{}.bin", "ab".repeat(32));
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(1 << 20).unwrap();
        file.rewind().unwrap();
        assert!(client.put_file(&key, file, 2 << 20).is_err());
        let log = calls.lock().unwrap();
        assert!(log.iter().any(|r| r.0 == "PUT" && r.1.ends_with(".part")));
        assert!(
            log.iter()
                .any(|r| r.0 == "DELETE" && r.1.ends_with(".part"))
        );
        assert!(log.iter().all(|r| r.0 != "MOVE"));
    }

    /// Requires a dedicated writable collection. The calling operator can
    /// remove the empty test directories once both probes finish.
    #[test]
    #[ignore = "requires a disposable WebDAV media root"]
    fn live_webdav_range() -> Result<()> {
        let client = live_client()?;
        let key = format!(".yi-probe/{}/sample", uuid::Uuid::new_v4().simple());
        let result = (|| {
            let sample: Vec<u8> = (0..4)
                .flat_map(|n| std::iter::repeat_n(n, 1 << 20))
                .collect();
            client.put(&key, sample)?;
            let (size, tag) = client.head(&key)?;
            if size != 4 << 20 || tag.starts_with("W/") || client.head(&key)? != (size, tag.clone())
            {
                return Err(Error::archive(CHANGED));
            }
            eprintln!("Verified publication and stable HEAD");
            let mut got = 0;
            let ranged = client.read(
                &key,
                Some((1 << 20, (2 << 20) - 1, size)),
                Some(&tag),
                &mut |_, chunk| {
                    if chunk.iter().any(|b| *b != 1) {
                        return Err(Error::archive(CHANGED));
                    }
                    got += chunk.len();
                    Ok(())
                },
            )?;
            if !ranged || got != 1 << 20 {
                return Err(Error::archive(CHANGED));
            }
            eprintln!("Verified exact 1 MiB range");
            Ok(())
        })();
        cleanup(&key)?;
        result
    }

    fn live_client() -> Result<HttpBackend> {
        let settings = crate::config::Settings::from_env()?;
        let root = settings
            .remote_media
            .as_ref()
            .filter(|r| r.bucket.is_none())
            .ok_or_else(|| Error::validation("Expected a WebDAV media root"))?;
        HttpBackend::new(
            root,
            Instant::now() + Duration::from_secs(settings.transfer_timeout),
        )
    }

    fn cleanup(key: &str) -> Result<()> {
        let backend = live_client()?;
        backend.delete(key)?;
        if !matches!(backend.head(key), Err(Error::Archive(msg)) if msg == MISSING) {
            return Err(Error::runtime("Deletion not confirmed"));
        }
        eprintln!("Verified deletion");
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable WebDAV media root and 1 GiB of free space"]
    fn live_webdav_large() -> Result<()> {
        let client = live_client()?;
        let key = format!(".yi-probe/{}", uuid::Uuid::new_v4().simple());
        const SIZE: u64 = 1 << 30;
        client.dav("MKCOL", ".yi-probe", None)?;
        let result = (|| {
            let temp = temporary(&key);
            let mut half = tempfile::tempfile().map_err(unreachable)?;
            half.set_len(SIZE / 2).map_err(unreachable)?;
            if client
                .upload_temp(&temp, half.try_clone().map_err(unreachable)?, SIZE)
                .is_ok()
            {
                return Err(Error::runtime("Short upload accepted"));
            }
            if !matches!(client.head(&key), Err(Error::Archive(msg)) if msg == MISSING) {
                return Err(Error::runtime("Interrupted PUT exposed target"));
            }
            let sent = half.stream_position().map_err(unreachable)?;
            eprintln!("Interrupted PUT left final name absent, {sent} bytes consumed");
            client.remove(&temp)?;
            half.rewind().map_err(unreachable)?;
            half.set_len(SIZE).map_err(unreachable)?;
            let upload = live_client()?;
            upload.put_file(&key, half, SIZE)?;
            if upload.head(&key)?.0 != SIZE {
                return Err(Error::archive(CHANGED));
            }
            eprintln!("Verified 1 GiB PUT, readback SHA-256, MOVE and final length");
            if sent != SIZE / 2 {
                return Err(Error::runtime("Transfer stopped before planned interruption"));
            }
            Ok(())
        })();
        cleanup(&key)?;
        result
    }
}
