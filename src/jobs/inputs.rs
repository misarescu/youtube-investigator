//! Remote imports become verified, seekable files before any decoder starts.
//! Only the worker's work key and content digests name files in this directory.
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use super::{JobInput, Jobs, RESUME_SECONDS, RemoteIdentity, now_unix};
use crate::error::{Error, Result};
use crate::imports::file_identity;
use crate::media::Cache;

const CHANGED: &str = "input changed";
const UNREACHABLE: &str = "Storage unreachable";
const CACHE_ERROR: &str = "Cannot read or write the media cache";
const INACTIVE: &str = "Job no longer active";

fn cache_error(_: io::Error) -> Error {
    Error::archive(CACHE_ERROR)
}

fn digest_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// All file operations use the same pinned inputs directory, including
/// promotion of a partial file and cleanup after a failed transfer.
struct Inputs(File);

impl Inputs {
    fn open(root: &Path, create: bool) -> io::Result<Self> {
        let flags = libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(root)?;
        // SAFETY: the parent descriptor stays open and the name has one component.
        unsafe {
            if create && libc::mkdirat(root.as_raw_fd(), c"inputs".as_ptr(), 0o700) != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
            let fd = libc::openat(root.as_raw_fd(), c"inputs".as_ptr(), flags | libc::O_RDONLY);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(File::from_raw_fd(fd)))
        }
    }

    fn file(&self, name: &str, write: bool) -> io::Result<File> {
        let name = CString::new(name)?;
        let mode = if write {
            libc::O_RDWR | libc::O_CREAT
        } else {
            libc::O_RDONLY
        };
        // SAFETY: names are generated digests with an optional .part suffix.
        // Never block on a FIFO or follow a link, even when resuming.
        let file = unsafe {
            let fd = libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                mode | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // A cancelled or expired attempt may still be exiting.
        if write && unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }

    fn publish(&self, part: &str, hash: &str) -> Result<()> {
        let dir = self.0.as_raw_fd();
        let from = CString::new(part).unwrap();
        let to = CString::new(hash).unwrap();
        // SAFETY: both names are generated single components in the pinned directory.
        if unsafe { libc::renameat(dir, from.as_ptr(), dir, to.as_ptr()) } != 0 {
            return Err(Error::archive(CACHE_ERROR));
        }
        Ok(())
    }

    fn remove(&self, db: &Connection, name: &str) -> Result<()> {
        let raw = CString::new(name).unwrap();
        // SAFETY: unlink a generated single component only, never its target.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), raw.as_ptr(), 0) } != 0
            && io::Error::last_os_error().kind() != io::ErrorKind::NotFound
        {
            return Err(Error::archive(CACHE_ERROR));
        }
        db.execute(
            "DELETE FROM cache_entries WHERE name=?",
            [format!("inputs/{name}")],
        )?;
        Ok(())
    }
}

/// Read exactly the promised bytes from the descriptor we will give the
/// decoder. A cached input is verified on every use, including a retry.
fn verify(file: &mut File, bytes: u64) -> Result<String> {
    let identity = file_identity(file)?;
    let mut digest = Sha256::new();
    let copied = io::copy(&mut file.take(bytes + 1), &mut digest).map_err(cache_error)?;
    if copied != bytes || file_identity(file)? != identity {
        return Err(Error::archive(CHANGED));
    }
    file.rewind().map_err(cache_error)?;
    Ok(hex::encode(digest.finalize()))
}

/// Only transient failures are retried. The same deadline covers all six
/// requests and their backoff. The supervisor stops a cancelled child even
/// while it is sleeping or blocked in a read.
fn retry(deadline: Instant, mut request: impl FnMut() -> Result<()>) -> Result<()> {
    for attempt in 0..=5 {
        match request() {
            Err(Error::Archive(message)) if message == UNREACHABLE && attempt < 5 => {
                let delay = Duration::from_secs((2 << attempt).min(60));
                if deadline.saturating_duration_since(Instant::now()) <= delay {
                    return Err(Error::archive(UNREACHABLE));
                }
                thread::sleep(delay);
            }
            result => return result,
        }
    }
    unreachable!()
}

fn active(db: &Connection, lease: &str) -> Result<()> {
    if !db
        .prepare("SELECT 1 FROM media_jobs WHERE lease=? AND state='running'")?
        .exists([lease])?
    {
        return Err(Error::runtime(INACTIVE));
    }
    Ok(())
}

impl Jobs {
    pub(super) fn fetch_input(
        &self,
        lease: &str,
        job: &JobInput,
        work_key: &str,
        input: &RemoteIdentity,
    ) -> Result<(File, String)> {
        let s = &self.store.settings;
        let root = s
            .remote_import
            .as_ref()
            .ok_or_else(|| Error::archive(UNREACHABLE))?;
        let key = job.file.as_deref().ok_or_else(|| Error::archive(CHANGED))?;
        crate::config::validate_remote_key(key)?;
        let limit = if job.visual {
            s.max_video_bytes
        } else {
            s.max_media_bytes as u64
        };
        let size = input.bytes;
        if !digest_name(work_key) || size == 0 || size > limit {
            return Err(Error::archive(
                "Input exceeds the configured media size limit",
            ));
        }
        let cache = Cache::new(s);
        let dir = Inputs::open(&cache.dir(), true).map_err(cache_error)?;
        let part = format!("{work_key}.part");
        let entry = format!("inputs/{part}");
        let cached = self.with_tx(|db| {
            let (expected, total, cached): (Option<String>, i64, bool) = db.query_row(
                "SELECT input_hash,transfer_total,transfer_done=transfer_total FROM media_jobs WHERE lease=? AND state='running'",
                [lease], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if total != size as i64 {
                return Err(Error::archive(CHANGED));
            }
            if let Some(hash) = expected.filter(|hash| digest_name(hash))
                && Cache::recorded(db, &format!("inputs/{hash}"))? == Some(size)
            {
                dir.remove(db, &part)?;
                return Ok(Some(hash));
            }
            if cached {
                // A concurrent reader found a corrupt copy. This claim did
                // not reserve space to replace it, so require a fresh claim.
                return Err(Error::archive(CHANGED));
            }
            // An untracked file is not a trusted prefix of this recording.
            if Cache::recorded(db, &entry)?.is_none() {
                dir.remove(db, &part)?;
            }
            cache.record(db, &entry, "partial", size, Some(work_key), now_unix())?;
            Ok(None)
        })?;
        let cached_file = |hash: &str| {
            let open = || {
                let mut file = dir.file(hash, false).map_err(cache_error)?;
                if verify(&mut file, size)? != hash {
                    return Err(Error::archive(CHANGED));
                }
                Ok(file)
            };
            open().inspect_err(|_| {
                let _ = self.with_tx(|db| {
                    active(db, lease)?;
                    dir.remove(db, hash)
                });
            })
        };
        if let Some(hash) = cached {
            let file = cached_file(&hash)?;
            self.with_tx(|db| self.finish_input(db, job, work_key, lease, &hash))?;
            return Ok((file, hash));
        }

        let mut partial = dir.file(&part, true).map_err(cache_error)?;
        let downloaded = self
            .download_input(lease, root, key, input, &mut partial)
            .and_then(|_| {
                partial.sync_all().map_err(cache_error)?;
                let mut file = dir.file(&part, false).map_err(cache_error)?;
                let hash = verify(&mut file, size)?;
                if file_identity(&partial)? != file_identity(&file)? {
                    return Err(Error::archive(CHANGED));
                }
                Ok((file, hash))
            });
        let (file, hash) = downloaded.inspect_err(|e| {
            if matches!(e, Error::Archive(message) if message == CHANGED) {
                let _ = self.with_tx(|db| {
                    active(db, lease)?;
                    dir.remove(db, &part)
                });
            }
        })?;
        enum Published {
            New(File),
            Shared,
            Changed,
        }
        // Another worker may have finished the same input while this one
        // was downloading. Compare under the write lock before publishing.
        let published = self.with_tx(|db| {
            active(db, lease)?;
            db.execute(
                "INSERT OR IGNORE INTO import_hashes(key,etag,bytes,sha256) VALUES(?,?,?,?)",
                params![key, input.etag, size as i64, hash],
            )?;
            let known: String = db.query_row(
                "SELECT sha256 FROM import_hashes WHERE key=? AND etag=? AND bytes=?",
                params![key, input.etag, size as i64], |r| r.get(0),
            )?;
            if known != hash {
                dir.remove(db, &part)?;
                return Ok(Published::Changed);
            }
            db.execute(
                "UPDATE media_jobs SET input_hash=? WHERE file=? AND identity=? AND state IN ('queued','running')",
                params![hash, key, job.identity],
            )?;
            let name = format!("inputs/{hash}");
            if Cache::recorded(db, &name)? == Some(size) {
                // Keep the first inode stable for its readers. Close both
                // handles on our duplicate before releasing the reservation.
                dir.remove(db, &part)?;
                drop(file);
                drop(partial);
                return Ok(Published::Shared);
            }
            dir.publish(&part, &hash)?;
            db.execute("DELETE FROM cache_entries WHERE name=?", [&entry])?;
            cache.record(db, &name, "input", size, None, now_unix())?;
            self.finish_input(db, job, work_key, lease, &hash)?;
            Ok(Published::New(file))
        })?;
        match published {
            Published::Changed => Err(Error::archive(CHANGED)),
            Published::New(file) => Ok((file, hash)),
            Published::Shared => {
                let file = cached_file(&hash)?;
                self.with_tx(|db| self.finish_input(db, job, work_key, lease, &hash))?;
                Ok((file, hash))
            }
        }
    }

    fn download_input(
        &self,
        lease: &str,
        root: &crate::config::RemoteRoot,
        key: &str,
        input: &RemoteIdentity,
        partial: &mut File,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(self.store.settings.transfer_timeout);
        let report = |done: u64| {
            self.with_tx(|db| {
                let changed = db.execute(
                    "UPDATE media_jobs SET transfer_done=?,updated=? WHERE lease=? AND state='running'",
                    params![done as i64, now_unix(), lease],
                )?;
                if changed != 1 {
                    return Err(Error::runtime(INACTIVE));
                }
                Ok(())
            })
        };
        retry(deadline, || {
            let offset = partial.metadata().map_err(cache_error)?.len();
            if offset > input.bytes {
                return Err(Error::archive(CHANGED));
            }
            report(offset)?;
            let mut last = None;
            crate::storage::download(
                root,
                key,
                &input.etag,
                input.bytes,
                partial,
                deadline,
                |done| {
                    if done == input.bytes
                        || last.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(250))
                    {
                        report(done)?;
                        last = Some(Instant::now());
                    }
                    Ok(())
                },
            )
        })
    }

    /// The shared input is now charged outside the reservation. Leave only
    /// staging space reserved, and start the separate processing clock.
    fn finish_input(
        &self,
        db: &Connection,
        job: &JobInput,
        work_key: &str,
        lease: &str,
        hash: &str,
    ) -> Result<()> {
        let now = now_unix();
        if db.execute(
            "UPDATE media_jobs SET transfer_done=transfer_total,deadline=?,updated=?
             WHERE lease=? AND state='running' AND deadline>? AND lease_until>?",
            params![
                now + self.store.settings.job_timeout as f64,
                now,
                lease,
                now,
                now
            ],
        )? != 1
        {
            return Err(Error::runtime(INACTIVE));
        }
        Cache::touch(db, &format!("inputs/{hash}"), now)?;
        if job.visual {
            Cache::shrink(db, work_key, self.cache_need(job.image_cap))?;
        } else {
            db.execute(
                "DELETE FROM cache_reservations WHERE work_key=?",
                [work_key],
            )?;
        }
        Ok(())
    }
}

/// Include unindexed remnants of an interrupted write. Directory enumeration,
/// age checks and unlinks all use the pinned directory.
pub(super) fn sweep(jobs: &Jobs) -> Result<()> {
    let root = jobs.store.settings.cache_dir();
    let dir = match Inputs::open(&root, false) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(cache_error(e)),
    };
    let cutoff = now_unix() - RESUME_SECONDS;
    struct Entries(*mut libc::DIR);
    impl Drop for Entries {
        fn drop(&mut self) {
            // SAFETY: this stream owns exactly one duplicate descriptor.
            unsafe { libc::closedir(self.0) };
        }
    }
    let copy = dir.0.try_clone().map_err(cache_error)?;
    // SAFETY: on success fdopendir takes ownership of the duplicate.
    let stream = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if stream.is_null() {
        return Err(Error::archive(CACHE_ERROR));
    }
    let _ = copy.into_raw_fd();
    let entries = Entries(stream);
    loop {
        // SAFETY: this is the only reader, and the name is used before
        // the next call to readdir or closedir.
        let entry = unsafe { libc::readdir(entries.0) };
        if entry.is_null() {
            break;
        }
        let Ok(name) = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_str() else {
            continue;
        };
        let Some(key) = name.strip_suffix(".part").filter(|key| digest_name(key)) else {
            continue;
        };
        let stale = || {
            dir.file(name, false)
                .and_then(|f| f.metadata())
                .is_ok_and(|meta| (meta.mtime() as f64) < cutoff)
        };
        if stale() {
            jobs.with_tx(|db| {
                let wanted = db.prepare(
                    "SELECT 1 FROM media_jobs WHERE work_key=? AND
                     (state IN ('queued','running') OR (state='failed' AND coalesce(updated,created)>?))",
                )?.exists(params![key, cutoff])?;
                if !wanted && stale() {
                    dir.remove(db, name)?;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}
