//! Boundary between the evidence pipeline and remote storage. Only the
//! worker transfers recordings. Interactive reads have a much smaller budget.
use std::fs::File;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{RemoteRoot, Settings, validate_remote_key};
use crate::error::{Error, Result};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod outputs;
mod transport;

pub(crate) const FRAME_UNAVAILABLE: &str = "Remote frame unavailable. Retry the request";
const INTERACTIVE: Duration = Duration::from_secs(10);
const UNREACHABLE: &str = "Storage unreachable";
const MISSING: &str = "Storage object not found";
const CHANGED: &str = "input changed";

/// A client is confined to one root and one absolute deadline. An operation
/// is one attempt. Retry policy and durable checkpoints belong to the worker.
trait Backend {
    fn head(&self, key: &str) -> Result<(u64, String)>;
    fn read(
        &self,
        key: &str,
        range: Option<(u64, u64, u64)>,
        etag: Option<&str>,
        sink: &mut dyn FnMut(bool, &[u8]) -> Result<()>,
    ) -> Result<bool>;
    fn put(&self, key: &str, data: Vec<u8>) -> Result<()>;
    fn put_file(&self, key: &str, file: File, size: u64) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
    fn multipart(&self) -> bool;
    fn start(&self, key: &str) -> Result<String>;
    fn part(&self, key: &str, id: &str, index: usize, data: Vec<u8>) -> Result<String>;
    fn finish(&self, key: &str, id: &str, parts: &[String]) -> Result<()>;
    fn abort(&self, key: &str, id: &str) -> Result<()>;
}

fn connect(root: &RemoteRoot, deadline: Instant) -> Result<Box<dyn Backend>> {
    Ok(Box::new(transport::HttpBackend::new(root, deadline)?))
}

pub(crate) fn head(root: &RemoteRoot, key: &str) -> Result<(u64, String)> {
    validate_remote_key(key)?;
    let (size, tag) = connect(root, Instant::now() + INTERACTIVE)?.head(key)?;
    if tag.is_empty()
        || tag.len() > 1024
        || tag.chars().any(char::is_control)
        || tag.starts_with("W/")
    {
        return Err(Error::archive("Storage requires a stable entity tag"));
    }
    Ok((size, tag))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn download(
    root: &RemoteRoot,
    key: &str,
    etag: &str,
    size: u64,
    file: &mut File,
    deadline: Instant,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    validate_remote_key(key)?;
    let io = |_| Error::archive("Cannot write media cache");
    let mut done = file.seek(SeekFrom::End(0)).map_err(io)?;
    if done > size {
        return Err(Error::archive(CHANGED));
    }
    if done == size {
        return Ok(());
    }
    let backend = connect(root, deadline)?;
    let range = (done != 0).then_some((done, size - 1, size));
    backend.read(key, range, Some(etag), &mut |restart, bytes| {
        if restart {
            file.set_len(0).map_err(io)?;
            file.rewind().map_err(io)?;
            done = 0;
        }
        if bytes.len() as u64 > size - done {
            return Err(Error::archive(CHANGED));
        }
        file.write_all(bytes).map_err(io)?;
        done += bytes.len() as u64;
        progress(done)
    })?;
    if done != size {
        return Err(Error::archive(CHANGED));
    }
    Ok(())
}

pub(crate) fn frame(root: &RemoteRoot, key: &str, size: u64) -> Result<Vec<u8>> {
    let bad = || Error::archive(FRAME_UNAVAILABLE);
    if size == 0 || size > crate::jobs::frames::MAX_IMAGE_BYTES as u64 {
        return Err(bad());
    }
    crate::media::MediaKey::stored(key)?;
    if !key.starts_with("frames/") {
        return Err(bad());
    }
    let mut image = Vec::with_capacity(size as usize);
    connect(root, Instant::now() + INTERACTIVE)
        .map_err(|_| bad())?
        .read(key, None, None, &mut |_, bytes| {
            if image.len() + bytes.len() > size as usize {
                return Err(bad());
            }
            image.extend_from_slice(bytes);
            Ok(())
        })
        .map_err(|_| bad())?;
    if image.len() != size as usize {
        return Err(bad());
    }
    Ok(image)
}

fn probe(client: &dyn Backend, write: bool) -> Result<(bool, bool)> {
    let key = if write {
        format!(".yi-probe/{}", uuid::Uuid::new_v4().simple())
    } else {
        ".yi-probe/read".to_owned()
    };
    let sample = b"yi storage probe";
    if write {
        client.put(&key, sample.to_vec())?;
    }
    let result = (|| {
        let (size, tag) = client.head(&key)?;
        if !(2..=1024).contains(&size) || tag.is_empty() || (write && size != sample.len() as u64) {
            return Err(Error::archive(CHANGED));
        }
        let mut bytes = vec![];
        let ranged = client.read(&key, Some((1, 1, size)), Some(&tag), &mut |_, data| {
            if bytes.len() + data.len() > 1024 {
                return Err(Error::archive(CHANGED));
            }
            bytes.extend_from_slice(data);
            Ok(())
        })?;
        if write && bytes != if ranged { &sample[1..2] } else { &sample[..] } {
            return Err(Error::archive(CHANGED));
        }
        if bytes.len() as u64 != if ranged { 1 } else { size } {
            return Err(Error::archive(CHANGED));
        }
        Ok(ranged)
    })();
    if write {
        client.delete(&key)?;
    }
    let ranged = result?;
    // Never attempt an upload on the read-only root. On a writable S3
    // prefix, exercise both permissions needed to manage a session.
    let mut multipart = client.multipart();
    if write && multipart {
        match client.start(&key) {
            Ok(id) => client.abort(&key, &id)?,
            Err(_) => multipart = false,
        }
    }
    Ok((ranged, multipart))
}

pub(crate) fn check(settings: &Settings) -> Value {
    let mut report = json!({});
    for (name, root, write) in [
        ("import", &settings.remote_import, false),
        ("media", &settings.remote_media, true),
    ] {
        let Some(root) = root else { continue };
        let start = Instant::now();
        let result = connect(root, start + INTERACTIVE).and_then(|client| probe(&*client, write));
        report[name] = json!({
            "reachable": result.is_ok(),
            "ranged_reads": result.as_ref().ok().map(|r| r.0),
            "multipart": result.as_ref().ok().map(|r| r.1),
            "round_trip_ms": start.elapsed().as_millis(),
            "error": result.err().map(|error| error.to_string())
        });
    }
    report
}
