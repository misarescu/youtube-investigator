use super::*;

impl HttpBackend {
    pub(super) fn upload(
        &self,
        key: &str,
        query: &str,
        bytes: Vec<u8>,
    ) -> Result<header::HeaderMap> {
        validate_remote_key(key)?;
        let uri = format!("{}/{}{query}", self.base, path(key));
        let mut req = Request::put(&uri)
            .body(HttpRequestBody::from(bytes))
            .map_err(unreachable)?;
        self.authorize(&mut req)?;
        let (parts, body) = req.into_parts();
        let data = body.as_bytes().ok_or_else(|| unreachable(()))?;
        self.stream_put(
            &uri,
            parts.headers,
            std::io::Cursor::new(data.clone()),
            data.len() as u64,
        )
    }

    fn xml(&self, key: &str, query: &str, body: Vec<u8>) -> Result<Vec<u8>> {
        if !self.multipart() {
            return Err(unreachable(()));
        }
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
    pub(super) fn s3_start(&self, key: &str) -> Result<String> {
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

    pub(super) fn s3_part(
        &self,
        key: &str,
        id: &str,
        index: usize,
        data: Vec<u8>,
    ) -> Result<String> {
        let query = format!("?partNumber={}&uploadId={}", index + 1, encode(id));
        tag(&self.upload(key, &query, data)?)
    }

    pub(super) fn s3_finish(&self, key: &str, id: &str, parts: &[String]) -> Result<()> {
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

    pub(super) fn s3_abort(&self, key: &str, id: &str) -> Result<()> {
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
        if root.bucket.is_none() {
            return Err(Error::validation("Expected an S3 root"));
        }
        let client = || {
            HttpBackend::new(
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
                Some((offset, size - 1, size)),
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
