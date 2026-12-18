//! A visual source: frames sampled from a video's picture, kept by reference.
//!
//! It is a source version of its own beside any caption or speech version of
//! the same video. Nothing here merges with or replaces those.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{Provenance, VISUAL_METHOD, digest_json, video_id};
use crate::jobs::IMAGE_CAP;
use crate::jobs::frames::{Kept, MAX_IMAGE_BYTES, MAX_SIDE};
use crate::media::{Kind, Local, MediaKey, Storage, register};
use crate::sources;

pub const STAGED_CHANGED: &str = "A sampled image changed before it was stored";

/// What one sampling run found, ready to be stored.
pub struct VisualRun<'a> {
    pub video: &'a str,
    /// Origin, the acquisition record of the file, and later the OCR engine.
    pub provenance: Provenance,
    /// The settings and fixed parameters that decided which frames were kept.
    pub sampling: Value,
    /// In time order. A frame's position is its citation number, from one.
    pub frames: &'a [Kept],
    /// Platform metadata came with the recording, so the source expires like other enriched ones.
    pub enriched: bool,
    pub no_expiry: bool,
}

/// What was stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub source_id: String,
    pub duplicate: bool,
    pub frames: usize,
    /// Bytes of the distinct images the source refers to.
    pub bytes: u64,
}

/// The citation of a frame: `SOURCE_ID:f12`.
pub fn frame_citation(source_id: &str, ordinal: i64) -> String {
    format!("{source_id}:f{ordinal}")
}

/// The immutable ID of a visual source. It covers the video, the provenance,
/// the sampling record, the text passages and the ordered frame times and hashes.
pub fn version_id(video: &str, provenance: &Provenance, sampling: &Value, frames: &[Kept]) -> String {
    let frames: Vec<Value> = frames
        .iter()
        .map(|frame| json!([frame.time, frame.sha256]))
        .collect();
    let payload = json!([
        "visual",
        video,
        provenance.origin,
        Value::Object(provenance.extras_for_digest()),
        sampling,
        // Text passages. None until on-screen text is read.
        [],
        frames,
    ]);
    hex::encode(Sha256::digest(digest_json(&payload).as_bytes()))
}

fn validate(run: &VisualRun<'_>) -> Result<()> {
    let bad = || Error::validation("Invalid visual source");
    if run.provenance.extraction_method != VISUAL_METHOD
        || run.provenance.acquisition.is_none()
        || !run.sampling.is_object()
        || run.frames.is_empty()
        || run.frames.len() > IMAGE_CAP as usize
    {
        return Err(bad());
    }
    let mut last = 0.0;
    for frame in run.frames {
        let sized = (1..=MAX_SIDE).contains(&frame.width) && (1..=MAX_SIDE).contains(&frame.height);
        let timed = frame.time.is_finite() && frame.time >= last;
        if !sized || !timed || frame.bytes == 0 || frame.bytes > MAX_IMAGE_BYTES as u64 {
            return Err(bad());
        }
        // Only a content hash can become a file name under MEDIA_ROOT.
        MediaKey::content(Kind::Frame, &frame.sha256).map_err(|_| bad())?;
        last = frame.time;
    }
    Ok(())
}

/// Store a run: the image files first, then the source, its frames, the media
/// references and whatever `on_save` adds, in one transaction. `staged` opens
/// the sampled image with a given hash. If anything fails, the transaction is
/// rolled back and the files this call wrote are removed again.
pub fn save<S, F>(store: &Store, mut run: VisualRun<'_>, staged: S, on_save: F) -> Result<Stored>
where
    S: Fn(&str) -> io::Result<File>,
    F: FnOnce(&Connection, &Stored) -> Result<()>,
{
    let video = video_id(run.video)?;
    run.provenance.validate_and_normalize()?;
    validate(&run)?;
    let sampling = digest_json(&run.sampling);
    let source_id = version_id(&video, &run.provenance, &run.sampling, run.frames);
    let acquisition = serde_json::to_string(&run.provenance.acquisition)
        .map_err(|_| Error::runtime("Invalid visual source"))?;

    // One file per distinct image, however many frames show it.
    let mut images: BTreeMap<&str, (MediaKey, u64)> = BTreeMap::new();
    for frame in run.frames {
        let key = MediaKey::content(Kind::Frame, &frame.sha256)?;
        let known = images.insert(&frame.sha256, (key, frame.bytes));
        if known.is_some_and(|(_, bytes)| bytes != frame.bytes) {
            return Err(Error::validation("Invalid visual source"));
        }
    }
    let storage = Local::new(&store.settings);
    let mut written: Vec<MediaKey> = Vec::new();
    let copy = |sha256: &str, key: &MediaKey, bytes: u64| -> Result<()> {
        let changed = |_| Error::archive(STAGED_CHANGED);
        let mut file = staged(sha256).map_err(changed)?;
        // The name under MEDIA_ROOT is a promise about the content.
        let mut digest = Sha256::new();
        let read = io::copy(&mut (&file).take(bytes + 1), &mut digest).map_err(changed)?;
        if read != bytes || hex::encode(digest.finalize()) != sha256 {
            return Err(Error::archive(STAGED_CHANGED));
        }
        file.seek(SeekFrom::Start(0)).map_err(changed)?;
        storage.write(key, &mut file, bytes)
    };
    let result = (|| -> Result<Stored> {
        for (sha256, (key, bytes)) in &images {
            if storage.check(key)? != Some(*bytes) {
                written.push(key.clone());
                copy(sha256, key, *bytes)?;
            }
        }
        let stored = Stored {
            source_id: source_id.clone(),
            duplicate: false,
            frames: run.frames.len(),
            bytes: images.values().map(|(_, bytes)| bytes).sum(),
        };
        let db = store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let saved = insert(&db, &video, &run, &stored, &sampling, &acquisition, |sha256| {
            // The lock is held now, so no sweep can remove a file under this
            // check. One that went missing since it was written is put back.
            let (key, bytes) = &images[sha256];
            if storage.check(key)? != Some(*bytes) {
                copy(sha256, key, *bytes)?;
            }
            Ok((key.clone(), *bytes))
        })
        .and_then(|stored| {
            on_save(&db, &stored)?;
            Ok(stored)
        });
        match saved {
            Ok(stored) => {
                db.execute_batch("COMMIT")?;
                Ok(stored)
            }
            Err(error) => {
                let _ = db.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })();
    if result.is_err() {
        let _ = discard(store, &storage, &written);
    }
    result
}

fn insert<M>(
    db: &Connection,
    video: &str,
    run: &VisualRun<'_>,
    stored: &Stored,
    sampling: &str,
    acquisition: &str,
    media: M,
) -> Result<Stored>
where
    M: Fn(&str) -> Result<(MediaKey, u64)>,
{
    let meta = &run.provenance;
    let stamp = sources::now_utc();
    let added = sources::iso_micros(stamp);
    let (refreshed_at, refresh_after, expires_at) =
        sources::deadlines(meta, stamp, run.enriched, run.no_expiry);
    let inserted = db.execute(
        "INSERT INTO sources(id,video,origin,added,channel,published_at,extraction_method,model,\
         model_revision,refreshed_at,refresh_after,expires_at,acquisition,chapters,title,enriched,\
         modality,sampling) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,'[]',?,?,'visual',?) ON CONFLICT(id) DO NOTHING",
        params![
            stored.source_id,
            video,
            meta.origin,
            added,
            meta.channel,
            meta.published_at,
            meta.extraction_method,
            meta.model,
            meta.model_revision,
            refreshed_at,
            refresh_after,
            expires_at,
            acquisition,
            meta.title,
            i64::from(run.enriched),
            sampling,
        ],
    )?;
    if inserted == 0 {
        // The same file sampled the same way is the same source. An expired
        // one is not brought back by a local run, as with transcripts.
        let expiry: Option<String> = db.query_row(
            "SELECT expires_at FROM sources WHERE id=?",
            [&stored.source_id],
            |row| row.get(0),
        )?;
        if expires_at.is_some() {
            db.execute(
                "UPDATE sources SET refreshed_at=?,refresh_after=?,expires_at=? WHERE id=?",
                params![refreshed_at, refresh_after, expires_at, stored.source_id],
            )?;
        } else if expiry.is_some_and(|end| end <= added) {
            return Err(Error::source_unavailable("Duplicate source has expired"));
        }
        return Ok(Stored {
            duplicate: true,
            ..stored.clone()
        });
    }
    let mut frame = db.prepare(
        "INSERT INTO frames(source_id,ordinal,time,media_id,width,height,reason) VALUES(?,?,?,?,?,?,?)",
    )?;
    let mut ids: BTreeMap<&str, i64> = BTreeMap::new();
    for (index, kept) in run.frames.iter().enumerate() {
        let media_id = match ids.get(kept.sha256.as_str()) {
            Some(id) => *id,
            None => {
                let (key, bytes) = media(&kept.sha256)?;
                let id = register(db, &key, Kind::Frame, bytes, &added)?;
                ids.insert(&kept.sha256, id);
                id
            }
        };
        frame.execute(params![
            stored.source_id,
            index as i64 + 1,
            kept.time,
            media_id,
            kept.width,
            kept.height,
            kept.reason.as_str(),
        ])?;
    }
    drop(frame);
    db.execute("UPDATE cache_epoch SET generation=generation+1", [])?;
    Ok(stored.clone())
}

/// Remove files a failed save wrote, unless something refers to them after all.
fn discard(store: &Store, storage: &Local, written: &[MediaKey]) -> Result<()> {
    if written.is_empty() {
        return Ok(());
    }
    let db = store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    for key in written {
        let referenced = db
            .query_row(
                "SELECT 1 FROM media_objects WHERE root='media' AND key=?",
                [key.as_str()],
                |_| Ok(()),
            )
            .is_ok();
        if !referenced {
            let _ = storage.delete(key);
        }
    }
    db.execute_batch("COMMIT")?;
    Ok(())
}

/// One stored frame, as read tools and tests see it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FrameRow {
    pub evidence_id: String,
    pub ordinal: i64,
    pub time: f64,
    pub sha256: String,
    pub bytes: i64,
    pub width: i64,
    pub height: i64,
    pub reason: String,
    #[serde(skip)]
    pub key: String,
}

/// The frames of one source in citation order.
pub fn frames(db: &Connection, source_id: &str) -> Result<Vec<FrameRow>> {
    let mut query = db.prepare(
        "SELECT f.ordinal,f.time,m.sha256,m.bytes,f.width,f.height,f.reason,m.key
         FROM frames f JOIN media_objects m ON m.id=f.media_id WHERE f.source_id=? ORDER BY f.ordinal",
    )?;
    let rows = query
        .query_map([source_id], |row| {
            let ordinal: i64 = row.get(0)?;
            Ok(FrameRow {
                evidence_id: frame_citation(source_id, ordinal),
                ordinal,
                time: row.get(1)?,
                sha256: row.get(2)?,
                bytes: row.get(3)?,
                width: row.get(4)?,
                height: row.get(5)?,
                reason: row.get(6)?,
                key: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
