//! Durable worker-side delivery. No database lock is held during network I/O.
//! An upload and a delete of the same key share one lease, even if the last
//! reference disappears (or a new one arrives) while a request is in flight.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::{Backend, MISSING, UNREACHABLE, connect};
use crate::db::Store;
use crate::error::{Error, Result};
use crate::media::{Cache, Local, MEDIA_UNAVAILABLE, MediaKey, Root, Storage};
use crate::sources::Sources;

const PART: u64 = 16 * 1024 * 1024;
const RETRY_AFTER: f64 = 600.0;
const LOST: &str = "Transfer no longer active";

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

struct Delivery {
    key: MediaKey,
    owner: String,
    size: Option<u64>,
    upload: Option<String>,
    parts: Vec<String>,
}

fn transaction<T>(store: &Store, run: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let mut db = store.connect()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let result = run(&tx)?;
    tx.commit()?;
    Ok(result)
}

impl Delivery {
    fn claim(store: &Store, deadline: Instant) -> Result<Option<Self>> {
        transaction(store, |db| {
            let time = now();
            let next = db
                .query_row(
                    "SELECT q.key,q.bytes,t.upload_id,t.parts FROM (
                     SELECT key,NULL AS bytes FROM media_deletions WHERE root='media'
                     UNION ALL
                     SELECT key,bytes FROM media_objects WHERE root='media' AND state='pending'
                 ) q LEFT JOIN media_transfers t ON t.key=q.key
                 WHERE t.key IS NULL OR (t.until<=?1 AND t.retry_at<=?1) LIMIT 1",
                    [time],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<i64>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    },
                )
                .optional()?;
            let Some((key, size, upload, parts)) = next else {
                return Ok(None);
            };
            let key = MediaKey::stored(&key)?;
            let owner = uuid::Uuid::new_v4().simple().to_string();
            let until = time
                + deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                + 15.0;
            db.execute(
                "INSERT INTO media_transfers(key,owner,until) VALUES(?,?,?)
                 ON CONFLICT(key) DO UPDATE SET owner=excluded.owner,until=excluded.until",
                params![key.as_str(), owner, until],
            )?;
            let parts = serde_json::from_str(parts.as_deref().unwrap_or("[]"))
                .map_err(|_| Error::runtime(MEDIA_UNAVAILABLE))?;
            Ok(Some(Self {
                key,
                owner,
                size: size.map(|v| v as u64),
                upload,
                parts,
            }))
        })
    }

    fn active(&self, db: &Connection) -> Result<bool> {
        Ok(db
            .prepare("SELECT 1 FROM media_transfers WHERE key=? AND owner=? AND until>?")?
            .exists(params![self.key.as_str(), self.owner, now()])?)
    }

    fn wanted(&self, db: &Connection) -> Result<bool> {
        let table = if self.size.is_some() {
            "SELECT 1 FROM media_objects WHERE root='media' AND key=? AND state='pending'"
        } else {
            "SELECT 1 FROM media_deletions WHERE root='media' AND key=?"
        };
        Ok(db.prepare(table)?.exists([self.key.as_str()])?)
    }

    fn checkpoint(&self, store: &Store) -> Result<()> {
        transaction(store, |db| {
            if !self.active(db)? || !self.wanted(db)? {
                return Err(Error::runtime(LOST));
            }
            db.execute(
                "UPDATE media_transfers SET upload_id=?,parts=? WHERE key=? AND owner=?",
                params![
                    self.upload,
                    serde_json::to_string(&self.parts).unwrap(),
                    self.key.as_str(),
                    self.owner
                ],
            )?;
            Ok(())
        })
    }

    fn settle(&self, store: &Store, success: bool) -> Result<()> {
        transaction(store, |db| {
            if !self.active(db)? {
                return Err(Error::runtime(LOST));
            }
            let key = self.key.as_str();
            let name = format!("objects/{key}");
            if !self.wanted(db)? {
                // A delete now follows the upload, or a fresh upload repairs
                // the delete. Leave the replacement work ready immediately.
                db.execute(
                    "UPDATE media_transfers SET owner=NULL,until=0,retry_at=0 WHERE key=?",
                    [key],
                )?;
            } else if !success {
                db.execute(
                    "UPDATE media_transfers SET owner=NULL,until=0,retry_at=? WHERE key=?",
                    params![now() + RETRY_AFTER, key],
                )?;
            } else {
                if self.size.is_some() {
                    db.execute("UPDATE media_objects SET state='remote' WHERE root='media' AND key=? AND state='pending'", [key])?;
                    db.execute(
                        "UPDATE cache_entries SET kind='uploaded',used=? WHERE name=?",
                        params![now(), name],
                    )?;
                } else {
                    let cache = Cache::new(&store.settings);
                    cache.forget(db, &name)?;
                    cache.forget_views(db, self.key.sha256())?;
                    db.execute(
                        "DELETE FROM media_deletions WHERE root='media' AND key=?",
                        [key],
                    )?;
                }
                db.execute(
                    "DELETE FROM media_transfers WHERE key=? AND owner=?",
                    params![key, self.owner],
                )?;
            }
            Ok(())
        })
    }

    fn clear(&mut self, store: &Store, client: &dyn Backend) -> Result<()> {
        if let Some(id) = &self.upload {
            match client.abort(self.key.as_str(), id) {
                Err(Error::Archive(msg)) if msg == MISSING => (),
                other => other?,
            }
            self.upload = None;
            self.parts.clear();
            self.checkpoint(store)?;
        }
        Ok(())
    }

    fn send(
        &mut self,
        store: &Store,
        client: &dyn Backend,
        file: &mut File,
        size: u64,
    ) -> Result<()> {
        let key = self.key.as_str();
        if !client.multipart() || size < PART {
            file.rewind().map_err(bad_file)?;
            client.put_file(key, file.try_clone().map_err(bad_file)?, size)?;
        } else {
            if self.upload.is_none() {
                let id = client.start(key)?;
                self.upload = Some(id.clone());
                if let Err(err) = self.checkpoint(store) {
                    let _ = client.abort(key, &id);
                    return Err(err);
                }
            }
            let id = self.upload.as_deref().ok_or_else(|| Error::runtime(LOST))?;
            let mut offset = self.parts.len() as u64 * PART;
            // The final POST may have committed just before a disconnect
            // or a crash. Its upload ID is no longer usable in that case.
            if offset >= size && client.head(key).is_ok_and(|(bytes, _)| bytes == size) {
                return Ok(());
            }
            file.seek(SeekFrom::Start(offset)).map_err(bad_file)?;
            while offset < size {
                let mut bytes = vec![0; PART.min(size - offset) as usize];
                file.read_exact(&mut bytes).map_err(bad_file)?;
                let tag = client.part(key, id, self.parts.len(), bytes)?;
                self.parts.push(tag);
                self.checkpoint(store)?;
                offset += PART;
            }
            client.finish(key, id, &self.parts)?;
        }
        if client.head(key)?.0 != size {
            return Err(Error::archive(UNREACHABLE));
        }
        Ok(())
    }

    fn run(&mut self, store: &Store, client: &dyn Backend, deadline: Instant) -> Result<()> {
        let mut input = if let Some(size) = self.size {
            let file = Local::new(&store.settings).read(Root::Media, self.key.as_str(), size)?;
            let mut hash = Sha256::new();
            if io::copy(&mut (&file).take(size + 1), &mut hash).map_err(bad_file)? != size
                || hex::encode(hash.finalize()) != self.key.sha256()
            {
                return Err(Error::runtime(MEDIA_UNAVAILABLE));
            }
            Some((file, size))
        } else {
            None
        };
        for attempt in 0..=5 {
            self.checkpoint(store)?;
            let result = if let Some((file, size)) = &mut input {
                self.send(store, client, file, *size)
            } else {
                self.clear(store, client)
                    .and_then(|_| client.delete(self.key.as_str()))
            };
            match result {
                Err(Error::Archive(message)) if message == UNREACHABLE && attempt < 5 => {
                    let delay = Duration::from_secs((2 << attempt).min(60));
                    if Instant::now() + delay >= deadline {
                        return Err(Error::archive(UNREACHABLE));
                    }
                    std::thread::sleep(delay);
                }
                Err(error) => {
                    // A terminal rejection (including a vanished multipart
                    // session) starts a new session on the next pass.
                    if !matches!(&error, Error::Archive(msg) if msg == UNREACHABLE) {
                        let _ = self.clear(store, client);
                    }
                    return Err(error);
                }
                Ok(()) => return Ok(()),
            }
        }
        unreachable!()
    }
}

fn bad_file(_: io::Error) -> Error {
    Error::runtime(MEDIA_UNAVAILABLE)
}

/// One bounded pass. Already failed keys are skipped until their retry time.
pub(crate) fn drain(store: &Store) -> Result<()> {
    let Some(root) = &store.settings.remote_media else {
        return Ok(());
    };
    let deadline = Instant::now() + Duration::from_secs(store.settings.transfer_timeout);
    let sources = Sources::new(store.clone());
    while Instant::now() < deadline && sources.expire(false, 100)?.source_ids.len() == 100 {}
    while Instant::now() < deadline {
        let Some(mut item) = Delivery::claim(store, deadline)? else {
            break;
        };
        let success = connect(root, deadline)
            .and_then(|client| item.run(store, &*client, deadline))
            .is_ok();
        item.settle(store, success)?;
    }
    Ok(())
}
