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
use crate::evidence::{
    Chapter, Provenance, Segment, VISUAL_METHOD, digest_json, validate_chapters, video_id,
};
use crate::jobs::IMAGE_CAP;
use crate::jobs::frames::{Kept, MAX_IMAGE_BYTES, MAX_SIDE};
use crate::jobs::ocr::{Corners, MAX_LINES, TextPassage};
use crate::media::{Kind, Local, MediaKey, Storage, register};
use crate::sources;

pub const STAGED_CHANGED: &str = "A sampled image changed before it was stored";

/// What one sampling run found, ready to be stored.
pub struct VisualRun<'a> {
    pub video: &'a str,
    /// Origin, the acquisition record of the file, and the text recognition model.
    pub provenance: Provenance,
    /// The settings and fixed parameters that decided which frames were kept.
    pub sampling: Value,
    /// In time order. A frame's position is its citation number, from one.
    pub frames: &'a [Kept],
    /// On-screen text in time order. Untrusted, and stored exactly as read.
    pub passages: &'a [TextPassage],
    /// Chapter headings that came with a download. Untrusted, and empty for a local file.
    pub chapters: &'a [Chapter],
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
    /// On-screen text passages.
    pub passages: usize,
    /// Bytes of the distinct images the source refers to.
    pub bytes: u64,
}

/// The citation of a frame: `SOURCE_ID:f12`.
pub fn frame_citation(source_id: &str, ordinal: i64) -> String {
    format!("{source_id}:f{ordinal}")
}

/// The immutable ID of a visual source. It covers the video, the provenance,
/// the sampling record, the text passages and the ordered frame times and hashes.
pub fn version_id(
    video: &str,
    provenance: &Provenance,
    sampling: &Value,
    passages: &[TextPassage],
    frames: &[Kept],
    chapters: &[Chapter],
) -> String {
    let frames: Vec<Value> = frames
        .iter()
        .map(|frame| json!([frame.time, frame.sha256]))
        .collect();
    let passages: Vec<Value> = passages
        .iter()
        .map(|passage| json!([passage.start, passage.end, passage.text, passage.confidence]))
        .collect();
    let mut payload = json!([
        "visual",
        video,
        provenance.origin,
        Value::Object(provenance.extras_for_digest()),
        sampling,
        passages,
        frames,
    ]);
    // A source without chapters keeps the ID it had before chapters were recorded.
    if let (false, Some(parts)) = (chapters.is_empty(), payload.as_array_mut()) {
        parts.push(json!(chapters));
    }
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
    let mut last = 0.0;
    for passage in run.passages {
        Segment {
            start: passage.start,
            end: passage.end,
            text: passage.text.clone(),
            speaker: None,
            confidence: Some(passage.confidence),
            language: None,
        }
        .validate()
        .map_err(|_| bad())?;
        let boxed = passage.boxes.len() <= MAX_LINES
            && passage.boxes.iter().flatten().flatten().all(|at| (0..=i64::from(MAX_SIDE)).contains(at));
        if passage.start < last || !boxed {
            return Err(bad());
        }
        MediaKey::content(Kind::Frame, &passage.frame).map_err(|_| bad())?;
        last = passage.start;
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
    validate_chapters(run.chapters)?;
    let chapters =
        serde_json::to_string(run.chapters).map_err(|_| Error::runtime("Invalid visual source"))?;
    let source_id =
        version_id(&video, &run.provenance, &run.sampling, run.passages, run.frames, run.chapters);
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
            passages: run.passages.len(),
            bytes: images.values().map(|(_, bytes)| bytes).sum(),
        };
        let db = store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let record = Record { sampling: &sampling, acquisition: &acquisition, chapters: &chapters };
        let saved = insert(&db, &video, &run, &stored, &record, |sha256| {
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
            if store.settings.remote_media.is_some() {
                crate::media::Cache::new(&store.settings).queue_outputs(&db, &stored.source_id)?;
            }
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

/// The parts of a source row that are stored as JSON text.
struct Record<'a> {
    sampling: &'a str,
    acquisition: &'a str,
    chapters: &'a str,
}

fn insert<M>(
    db: &Connection,
    video: &str,
    run: &VisualRun<'_>,
    stored: &Stored,
    record: &Record<'_>,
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
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,'visual',?) ON CONFLICT(id) DO NOTHING",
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
            record.acquisition,
            record.chapters,
            meta.title,
            i64::from(run.enriched),
            record.sampling,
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
    let mut text = db.prepare(
        "INSERT INTO passages(source_id,ordinal,start,end,text,speaker,confidence,language) \
         VALUES (?,?,?,?,?,NULL,?,NULL)",
    )?;
    let mut link =
        db.prepare("INSERT INTO passage_frames(source_id,ordinal,frame,boxes) VALUES(?,?,?,?)")?;
    for (index, passage) in run.passages.iter().enumerate() {
        let ordinal = index as i64 + 1;
        text.execute(params![
            stored.source_id,
            ordinal,
            passage.start,
            passage.end,
            passage.text,
            passage.confidence,
        ])?;
        // The image where the text first appeared, unless the cap left it out.
        let frame = run
            .frames
            .iter()
            .position(|kept| kept.time == passage.start && kept.sha256 == passage.frame);
        if let Some(frame) = frame {
            let boxes = serde_json::to_string(&passage.boxes)
                .map_err(|_| Error::runtime("Invalid visual source"))?;
            link.execute(params![stored.source_id, ordinal, frame as i64 + 1, boxes])?;
        }
    }
    drop((text, link));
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

/// One on-screen text passage with the frame where it first appeared.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TextRow {
    pub evidence_id: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub confidence: Option<f64>,
    /// The citation of the frame, when that image was stored.
    pub frame: Option<String>,
    pub boxes: Vec<Corners>,
}

/// The on-screen text of one visual source in time order.
pub fn texts(db: &Connection, source_id: &str) -> Result<Vec<TextRow>> {
    let mut query = db.prepare(
        "SELECT p.ordinal,p.start,p.end,p.text,p.confidence,l.frame,l.boxes
         FROM passages p LEFT JOIN passage_frames l ON l.source_id=p.source_id AND l.ordinal=p.ordinal
         WHERE p.source_id=? ORDER BY p.ordinal",
    )?;
    let rows = query
        .query_map([source_id], |row| {
            let ordinal: i64 = row.get(0)?;
            let frame: Option<i64> = row.get(5)?;
            let boxes: Option<String> = row.get(6)?;
            Ok(TextRow {
                evidence_id: format!("{source_id}:{ordinal}"),
                start: row.get(1)?,
                end: row.get(2)?,
                text: row.get(3)?,
                confidence: row.get(4)?,
                frame: frame.map(|frame| frame_citation(source_id, frame)),
                boxes: boxes
                    .and_then(|boxes| serde_json::from_str(&boxes).ok())
                    .unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
