//! Reads that put what a video shows beside what was said in it: a stretch of
//! one video in time order, and one frame to look at.
//!
//! A frame is addressed by its citation and by nothing else. A path leaves
//! this module only as output, and only when the transport says its caller
//! shares this machine's file system.
use std::io::Cursor;
use std::path::PathBuf;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{ImageFormat, ImageReader, Limits, RgbImage};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::db::Store;
use crate::db::storage::SELECT_SQL;
use crate::error::{CITATION_ERROR, Error, Result};
use crate::evidence::{Acquisition, Citation, Evidence, id_re, video_id};
use crate::imports::{read_import, read_open_import};
use crate::jobs::frames::{MAX_IMAGE_BYTES, MAX_SIDE};
use crate::jobs::ocr::Corners;
use crate::media::{Cache, Kind, Local, MEDIA_UNAVAILABLE, MediaKey, Root, Storage, VIEW, VIEWS, confined, private_dir};
use crate::results::ResultFormat;
use crate::search::{Modality, OCR, SPEECH, Version, source_condition};
use crate::sources::{self, ACTIVE};
use crate::visual::frame_citation;

/// The modality a frame item carries.
pub const FRAME: &str = "frame";
/// The modality a note item carries.
pub const NOTES: &str = "notes";
pub const NO_SOURCE: &str = "No source is stored for this video";
pub const NOT_OF_VIDEO: &str = "source_ids must name sources of this video";
pub const SPEECH_HAS_NO_FRAME: &str = "This citation is speech and has no frame. List the frames around \
     its time with get_timeline and modality='visual'";
pub const TEXT_HAS_NO_FRAME: &str = "The frame this text first appeared on was not stored. List the frames \
     around its time with get_timeline and modality='visual'";
pub const CROP_OUTSIDE: &str = "The crop region must lie inside the frame, in pixels of the stored frame";
pub const CACHE_FULL: &str = "The media cache has no room for this crop now. Try again later";
const FRAME_CACHE_FULL: &str = "The media cache has no room for this frame now. Try again later";
/// The longest side of an inline image.
pub const INLINE_SIDE: u32 = 1024;
/// A time after every stored time, for a range left open at the end.
const HORIZON: f64 = 1e12;
/// The most passages and notes listed on one frame.
pub(crate) const PER_FRAME: i64 = 100;
/// The most line boxes listed on one passage.
const BOXES: usize = 200;
const CROP_QUALITY: u8 = 90;

pub(crate) fn stamp_url(video: &str, time: f64) -> String {
    format!("https://www.youtube.com/watch?v={video}&t={}s", time.floor() as i64)
}

pub(crate) fn shown_video(raw: String) -> String {
    if id_re().is_match(&raw) {
        raw
    } else {
        video_id(&raw).unwrap_or(raw)
    }
}

/// Text read off one frame. Untrusted, and returned exactly as stored.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FrameText {
    pub evidence_id: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub confidence: Option<f64>,
    /// How many lines the passage has. `boxes` holds at most the first 200.
    pub lines: usize,
    /// The corners of each line in pixels of the frame, clockwise from the top left.
    pub boxes: Vec<Corners>,
}

/// What an agent recorded after looking at a frame. Authored and unverified.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FrameNote {
    pub note_id: i64,
    pub actor: String,
    pub created: String,
    pub note: String,
}

/// One stored frame with its source. It never holds a path or the image.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FrameRecord {
    pub evidence_id: String,
    pub modality: String,
    pub source_id: String,
    pub video: String,
    pub video_id: String,
    pub source_url: String,
    pub timestamp_url: String,
    pub time: f64,
    pub sha256: String,
    pub bytes: i64,
    pub width: i64,
    pub height: i64,
    pub reason: String,
    pub origin: String,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub extraction_method: String,
    pub model: Option<String>,
    pub model_revision: Option<String>,
    pub acquisition: Option<Acquisition>,
    pub added: String,
    pub extracted_at: String,
    pub verification_status: String,
    pub on_screen_text: Vec<FrameText>,
    pub notes: Vec<FrameNote>,
    #[serde(skip)]
    key: String,
}

fn frame_texts(db: &Connection, source_id: &str, frame: i64) -> Result<Vec<FrameText>> {
    let mut query = db.prepare_cached(
        "SELECT p.ordinal,p.start,p.end,p.text,p.confidence,l.boxes FROM passage_frames l \
         JOIN passages p ON p.source_id=l.source_id AND p.ordinal=l.ordinal \
         WHERE l.source_id=? AND l.frame=? ORDER BY p.ordinal LIMIT ?",
    )?;
    let rows = query
        .query_map(params![source_id, frame, PER_FRAME], |row| {
            let ordinal: i64 = row.get(0)?;
            let mut boxes: Vec<Corners> = row
                .get::<_, Option<String>>(5)?
                .and_then(|boxes| serde_json::from_str(&boxes).ok())
                .unwrap_or_default();
            let lines = boxes.len();
            boxes.truncate(BOXES);
            Ok(FrameText {
                evidence_id: format!("{source_id}:{ordinal}"),
                start: row.get(1)?,
                end: row.get(2)?,
                text: row.get(3)?,
                confidence: row.get(4)?,
                lines,
                boxes,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn frame_notes(db: &Connection, source_id: &str, frame: i64) -> Result<Vec<FrameNote>> {
    let mut query = db.prepare_cached(
        "SELECT id,actor,created,note FROM frame_notes WHERE source_id=? AND frame=? ORDER BY id LIMIT ?",
    )?;
    let rows = query
        .query_map(params![source_id, frame, PER_FRAME], |row| {
            Ok(FrameNote {
                note_id: row.get(0)?,
                actor: row.get(1)?,
                created: row.get(2)?,
                note: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// A frame of an active source, or nothing. `stamp` is the read time.
pub fn frame_record(
    db: &Connection,
    stamp: &str,
    source_id: &str,
    ordinal: i64,
) -> Result<Option<FrameRecord>> {
    let sql = format!(
        "SELECT f.time,m.sha256,m.bytes,f.width,f.height,f.reason,m.key,s.video,s.origin,s.channel,\
         s.title,s.published_at,s.extraction_method,s.model,s.model_revision,s.acquisition,s.added \
         FROM frames f JOIN sources s ON s.id=f.source_id AND {ACTIVE} \
         JOIN media_objects m ON m.id=f.media_id AND m.root='media' AND m.kind='frame' \
         WHERE f.source_id=? AND f.ordinal=?"
    );
    let found = db
        .prepare_cached(&sql)?
        .query_row(params![stamp, source_id, ordinal], |row| {
            let time: f64 = row.get(0)?;
            let video = shown_video(row.get(7)?);
            let source_url = format!("https://www.youtube.com/watch?v={video}");
            let added: String = row.get(16)?;
            Ok(FrameRecord {
                evidence_id: frame_citation(source_id, ordinal),
                modality: FRAME.to_string(),
                source_id: source_id.to_string(),
                video: video.clone(),
                timestamp_url: stamp_url(&video, time),
                video_id: video,
                source_url,
                time,
                sha256: row.get(1)?,
                bytes: row.get(2)?,
                width: row.get(3)?,
                height: row.get(4)?,
                reason: row.get(5)?,
                key: row.get(6)?,
                origin: row.get(8)?,
                channel: row.get(9)?,
                title: row.get(10)?,
                published_at: row.get(11)?,
                extraction_method: row.get(12)?,
                model: row.get(13)?,
                model_revision: row.get(14)?,
                acquisition: row
                    .get::<_, Option<String>>(15)?
                    .and_then(|raw| serde_json::from_str(&raw).ok()),
                extracted_at: added.clone(),
                added,
                verification_status: "unverified".to_string(),
                on_screen_text: Vec::new(),
                notes: Vec::new(),
            })
        })
        .optional()?;
    let Some(mut record) = found else {
        return Ok(None);
    };
    record.on_screen_text = frame_texts(db, source_id, ordinal)?;
    record.notes = frame_notes(db, source_id, ordinal)?;
    Ok(Some(record))
}

/// The frame a citation names: the frame itself, or the one an on-screen text
/// passage first appeared on.
fn cited_frame(db: &Connection, stamp: &str, citation: &str) -> Result<Option<FrameRecord>> {
    let (source_id, frame) = match Citation::parse(citation) {
        Some(Citation::Frame(source_id, frame)) => (source_id, frame),
        Some(Citation::Passage(source_id, ordinal)) => {
            let sql = format!(
                "SELECT s.modality,l.frame FROM passages p JOIN sources s ON s.id=p.source_id AND {ACTIVE} \
                 LEFT JOIN passage_frames l ON l.source_id=p.source_id AND l.ordinal=p.ordinal \
                 WHERE p.source_id=? AND p.ordinal=?"
            );
            let found: Option<(String, Option<i64>)> = db
                .prepare_cached(&sql)?
                .query_row(params![stamp, source_id, ordinal], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            match found {
                None => return Ok(None),
                Some((modality, _)) if modality == SPEECH => {
                    return Err(Error::validation(SPEECH_HAS_NO_FRAME));
                }
                Some((_, None)) => return Err(Error::validation(TEXT_HAS_NO_FRAME)),
                Some((_, Some(frame))) => (source_id, frame),
            }
        }
        None => return Err(Error::validation(CITATION_ERROR)),
    };
    frame_record(db, stamp, source_id, frame)
}

/// One frame by its citation, for `get_evidence`. Metadata only.
pub fn lookup_frame(store: &Store, citation: &str) -> Result<Option<FrameRecord>> {
    let Some(Citation::Frame(source_id, frame)) = Citation::parse(citation) else {
        return Err(Error::validation(CITATION_ERROR));
    };
    let db = store.read()?;
    db.execute_batch("BEGIN")?;
    let stamp = sources::read_snapshot(&db, None)?;
    frame_record(&db, &stamp, source_id, frame)
}

/// A region of a stored frame, in its pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    /// Whether the region is not empty and lies inside a frame of this size.
    pub fn inside(&self, width: u32, height: u32) -> bool {
        self.width >= 1
            && self.height >= 1
            && self.x.checked_add(self.width).is_some_and(|right| right <= width)
            && self.y.checked_add(self.height).is_some_and(|bottom| bottom <= height)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrameRequest {
    /// A frame citation, or the citation of an on-screen text passage.
    pub evidence_id: String,
    pub crop: Option<Region>,
    /// Return the image itself, scaled to at most 1024 pixels on its longest side.
    pub inline: bool,
}

/// What `get_frame` answers with.
#[derive(Debug, Clone)]
pub struct FrameAnswer {
    pub record: Value,
    /// A JPEG image, when the caller asked for one.
    pub image: Option<Vec<u8>>,
}

fn unavailable<E>(_: E) -> Error {
    Error::runtime(MEDIA_UNAVAILABLE)
}

fn full_view(record: &FrameRecord) -> String {
    format!("{VIEWS}/{}-full.jpg", record.sha256)
}

/// A pending upload (or a retained local copy) comes first. Otherwise try a
/// previous view before fetching exactly the cited image, outside any snapshot.
fn verified(store: &Store, storage: &Local, record: &FrameRecord) -> Result<Vec<u8>> {
    let size = u64::try_from(record.bytes).map_err(unavailable)?;
    let key = MediaKey::content(Kind::Frame, &record.sha256)?;
    if size == 0 || size > MAX_IMAGE_BYTES as u64 || key.as_str() != record.key {
        return Err(Error::runtime(MEDIA_UNAVAILABLE));
    }
    let matches = |bytes: &[u8]| {
        bytes.len() as u64 == size && hex::encode(Sha256::digest(bytes)) == record.sha256
    };
    if let Some(root) = &store.settings.remote_media
        && storage.check(&key)?.is_none()
    {
        let cache = Cache::new(&store.settings);
        if let Ok(bytes) = read_import(Some(&cache.dir()), &full_view(record), size as usize)
            && matches(&bytes)
        {
            return Ok(bytes);
        }
        let bytes = crate::storage::frame(root, key.as_str(), size)?;
        if !matches(&bytes) {
            return Err(Error::archive(crate::storage::FRAME_UNAVAILABLE));
        }
        return Ok(bytes);
    }
    let file = storage.read(Root::Media, &record.key, size).map_err(unavailable)?;
    let bytes = read_open_import(file, size as usize).map_err(unavailable)?;
    if !matches(&bytes) {
        return Err(Error::runtime(MEDIA_UNAVAILABLE));
    }
    Ok(bytes)
}

fn still_active(db: &Connection, record: &FrameRecord) -> Result<()> {
    match sources::read_snapshot(db, Some(&record.source_id)) {
        Err(Error::SourceUnavailable(_)) => Err(Error::validation("Evidence not found")),
        other => other.map(|_| ()),
    }
}

/// Decode a stored frame. Its size must be the one recorded when it was stored.
fn decode(bytes: &[u8], width: u32, height: u32) -> Result<RgbImage> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg);
    reader.limits(limits);
    let image = reader.decode().map_err(unavailable)?.into_rgb8();
    if image.width() != width || image.height() != height {
        return Err(Error::runtime(MEDIA_UNAVAILABLE));
    }
    Ok(image)
}

fn encode(image: &RgbImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, CROP_QUALITY)
        .encode_image(image)
        .map_err(|_| Error::runtime("Cannot encode the image"))?;
    Ok(out)
}

/// The image no larger than `INLINE_SIDE` on its longest side.
fn scaled(image: &RgbImage) -> Option<RgbImage> {
    let longest = image.width().max(image.height());
    if longest <= INLINE_SIDE {
        return None;
    }
    let side = |value: u32| ((u64::from(value) * u64::from(INLINE_SIDE)) / u64::from(longest)).max(1) as u32;
    Some(imageops::resize(image, side(image.width()), side(image.height()), FilterType::Triangle))
}

fn now_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Keep the full image and/or its crop under one write lock. Expiry and
/// deletion cannot race a late download into recreating a forgotten view.
fn keep_views(store: &Store, record: &FrameRecord, views: &[(String, &[u8])]) -> Result<PathBuf> {
    let cache = Cache::new(&store.settings);
    let dir = cache.dir();
    let db = store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    still_active(&db, record)?;
    let no_room = if store.settings.remote_media.is_some() { FRAME_CACHE_FULL } else { CACHE_FULL };
    if views.iter().map(|(_, bytes)| bytes.len() as u64).sum::<u64>() > store.settings.media_cache_max_bytes {
        return Err(Error::validation(no_room));
    }
    private_dir(&dir).map_err(|_| Error::runtime(no_room))?;
    let now = now_unix();
    let matches = |name: &str, bytes: &[u8]| {
        read_import(Some(&dir), name, bytes.len()).is_ok_and(|stored| stored == bytes)
    };
    let mut pending = Vec::new();
    for (name, bytes) in views {
        if Cache::recorded(&db, name)? == Some(bytes.len() as u64) && matches(name, bytes) {
            Cache::touch(&db, name, now)?;
            continue;
        }
        if !cache.admit(&db, name, VIEW, bytes.len() as u64, now)? {
            return Err(Error::validation(no_room));
        }
        pending.push((name, *bytes));
    }
    // A worker reservation can leave too little room to keep both paths.
    if views.len() > 1 && Cache::recorded(&db, &views[0].0)?.is_none() {
        return Err(Error::validation(no_room));
    }
    let mut written = Vec::new();
    let result = (|| -> Result<()> {
        for (name, bytes) in pending {
            let (_, file) = name.split_once('/').ok_or_else(|| Error::runtime(MEDIA_UNAVAILABLE))?;
            let mut reader = bytes;
            confined::write(&dir, &[VIEWS], file, &mut reader, bytes.len() as u64)
                .map_err(|_| Error::runtime("Cannot write the image to the media cache. Try again later"))?;
            written.push(file);
            if !matches(name, bytes) {
                return Err(Error::runtime(MEDIA_UNAVAILABLE));
            }
        }
        db.execute_batch("COMMIT")?;
        Ok(())
    })();
    if let Err(error) = result {
        for file in written {
            let _ = confined::remove(&dir, &[VIEWS], file);
        }
        return Err(error);
    }
    std::fs::canonicalize(dir).map_err(unavailable)
}

/// A path as text. One that is not valid Unicode cannot be handed over.
fn shown_path(path: PathBuf) -> Result<String> {
    path.into_os_string().into_string().map_err(unavailable)
}

/// One frame to look at. `paths` is true only when the caller shares this
/// machine's file system. For remote storage, only verified views can be
/// named. A caller without paths gets the record and, on request, image bytes.
pub fn get_frame(store: &Store, request: &FrameRequest, paths: bool) -> Result<FrameAnswer> {
    let paths = paths && store.settings.local_paths;
    let record = {
        let db = store.read()?;
        db.execute_batch("BEGIN")?;
        let stamp = sources::read_snapshot(&db, None)?;
        cited_frame(&db, &stamp, &request.evidence_id)?
            .ok_or_else(|| Error::validation("Evidence not found"))?
    };
    let width = u32::try_from(record.width).map_err(unavailable)?;
    let height = u32::try_from(record.height).map_err(unavailable)?;
    if request.crop.is_some_and(|region| !region.inside(width, height)) {
        return Err(Error::validation(CROP_OUTSIDE));
    }
    let mut answer = serde_json::to_value(&record).map_err(|_| Error::runtime("Internal error"))?;
    if let Some(region) = request.crop {
        answer["crop"] = serde_json::to_value(region).map_err(|_| Error::runtime("Internal error"))?;
    }
    let mut image = None;
    if paths || request.inline {
        let storage = Local::new(&store.settings);
        let bytes = verified(store, &storage, &record)?;
        let decoded = match (request.crop, request.inline) {
            (None, false) => None,
            _ => Some(decode(&bytes, width, height)?),
        };
        let cropped = match (request.crop, &decoded) {
            (Some(region), Some(whole)) => {
                // The region was checked against the decoded size above.
                let part = imageops::crop_imm(whole, region.x, region.y, region.width, region.height).to_image();
                let encoded = encode(&part)?;
                Some((region, part, encoded))
            }
            _ => None,
        };
        if paths {
            let mut views = Vec::new();
            if store.settings.remote_media.is_some() {
                views.push((full_view(&record), bytes.as_slice()));
            } else {
                let key = MediaKey::stored(&record.key)?;
                answer["path"] = json!(shown_path(storage.local_path(&key)?)?);
            }
            if let Some((region, _, encoded)) = &cropped {
                let Region { x, y, width, height } = region;
                views.push((format!("{VIEWS}/{}-{x}-{y}-{width}-{height}.jpg", record.sha256), encoded.as_slice()));
            }
            if !views.is_empty() {
                let dir = keep_views(store, &record, &views)?;
                if store.settings.remote_media.is_some() {
                    answer["path"] = json!(shown_path(dir.join(full_view(&record)))?);
                }
                if let Some((name, _)) = views.last().filter(|_| cropped.is_some()) {
                    answer["crop"]["path"] = json!(shown_path(dir.join(name))?);
                }
            }
        } else if store.settings.remote_media.is_some() {
            let db = store.read()?;
            still_active(&db, &record)?;
        }
        if request.inline {
            let shown = match (&cropped, &decoded) {
                (Some((_, part, _)), _) => part,
                (None, Some(whole)) => whole,
                (None, None) => return Err(Error::runtime("Internal error")),
            };
            let (sent, size) = match (scaled(shown), cropped) {
                (Some(small), _) => (encode(&small)?, (small.width(), small.height())),
                (None, Some((_, part, encoded))) => (encoded, (part.width(), part.height())),
                // The stored bytes are sent as they are when they need no scaling.
                (None, None) => (bytes, (width, height)),
            };
            answer["image"] = json!({
                "mime_type": "image/jpeg",
                "width": size.0,
                "height": size.1,
                "bytes": sent.len(),
            });
            image = Some(sent);
        }
    }
    Ok(FrameAnswer { record: answer, image })
}

/// What `get_timeline` reads.
#[derive(Debug, Clone)]
pub struct TimelineRequest<'a> {
    pub video: &'a str,
    /// Seconds. Left out, the range starts at zero.
    pub start: Option<f64>,
    /// Seconds, exclusive. Left out, the range runs to the end.
    pub end: Option<f64>,
    pub modality: Modality,
    pub version: Option<Version>,
    pub source_ids: Option<&'a [String]>,
    pub format: ResultFormat,
    pub limit: usize,
    pub offset: usize,
}

enum Item {
    Passage(Box<Evidence>),
    Frame(Box<FrameRecord>),
    Note { source_id: String, frame: i64, time: f64, note: FrameNote },
}

impl Item {
    fn source_id(&self) -> &str {
        match self {
            Self::Passage(row) => &row.source_id,
            Self::Frame(frame) => &frame.source_id,
            Self::Note { source_id, .. } => source_id,
        }
    }
}

const SPEECH_KIND: i64 = 0;
const FRAME_KIND: i64 = 1;
const TEXT_KIND: i64 = 2;
const NOTE_KIND: i64 = 3;

/// What was said and what was shown over a stretch of one video, in time
/// order. An interval is half open, so an item that ends where the range
/// starts is not in it, and a frame at the end of the range is not either.
pub fn timeline(store: &Store, request: &TimelineRequest<'_>) -> Result<Value> {
    let video = video_id(request.video)?;
    let from = request.start.unwrap_or(0.0);
    let to = request.end.unwrap_or(HORIZON);
    if !from.is_finite() || !to.is_finite() || from < 0.0 || from >= to || to > HORIZON {
        return Err(Error::validation("Invalid time interval"));
    }
    if !(1..=100).contains(&request.limit) || request.offset > 10_000_000 {
        return Err(Error::validation("Invalid page size or offset"));
    }
    if request.source_ids.is_some_and(|ids| ids.is_empty() || ids.len() > 100) {
        return Err(Error::validation("Expected 1–100 source_ids"));
    }
    let db = store.read()?;
    db.execute_batch("BEGIN")?;
    let stamp = sources::read_snapshot_sources(&db, None, request.source_ids, request.modality)?;

    let mut counts = [0_i64; 2];
    {
        let sql = format!(
            "SELECT s.modality,count(*) FROM sources s WHERE s.video=? AND {ACTIVE} GROUP BY s.modality"
        );
        let mut query = db.prepare_cached(&sql)?;
        let mut rows = query.query(params![video, stamp])?;
        while let Some(row) = rows.next()? {
            let modality: String = row.get(0)?;
            counts[usize::from(modality != SPEECH)] = row.get(1)?;
        }
    }
    if counts == [0, 0] {
        return Err(Error::source_unavailable(NO_SOURCE));
    }
    let named: Vec<Sql> = request
        .source_ids
        .unwrap_or_default()
        .iter()
        .map(|id| Sql::Text(id.clone()))
        .collect();
    for id in &named {
        let of_video: Option<i64> = db
            .prepare_cached("SELECT 1 FROM sources s WHERE s.id=? AND s.video=?")?
            .query_row(params![id, video], |row| row.get(0))
            .optional()?;
        if of_video.is_none() {
            return Err(Error::validation(NOT_OF_VIDEO));
        }
    }
    let only = if named.is_empty() {
        String::new()
    } else {
        format!(" AND s.id IN ({})", vec!["?"; named.len()].join(","))
    };

    // One row per item: its kind, its source, its number and its times.
    let mut parts: Vec<String> = Vec::new();
    let mut filter: Vec<Sql> = Vec::new();
    let bind = |filter: &mut Vec<Sql>, stamps: usize| {
        filter.push(Sql::Text(video.clone()));
        filter.extend(std::iter::repeat_n(Sql::Text(stamp.clone()), stamps));
        filter.push(Sql::Real(from));
        filter.push(Sql::Real(to));
        filter.extend(named.iter().cloned());
    };
    let visual = Modality::Visual.sources();
    if request.modality != Modality::Notes {
        let (condition, stamped) = source_condition(request.modality, request.version);
        parts.push(format!(
            "SELECT CASE WHEN {speech} THEN {SPEECH_KIND} ELSE {TEXT_KIND} END kind,p.source_id sid,\
             p.ordinal n,p.start t0,p.end t1 FROM passages p JOIN sources s ON s.id=p.source_id \
             WHERE s.video=? AND {ACTIVE} AND {condition} AND p.end>? AND p.start<?{only}",
            speech = Modality::Speech.sources(),
        ));
        bind(&mut filter, 1 + usize::from(stamped));
    }
    if matches!(request.modality, Modality::Visual | Modality::Any) {
        parts.push(format!(
            "SELECT {FRAME_KIND} kind,f.source_id sid,f.ordinal n,f.time t0,f.time t1 FROM frames f \
             JOIN sources s ON s.id=f.source_id \
             WHERE s.video=? AND {ACTIVE} AND {visual} AND f.time>=? AND f.time<?{only}"
        ));
        bind(&mut filter, 1);
    }
    if matches!(request.modality, Modality::Notes | Modality::Visual | Modality::Any) {
        parts.push(format!(
            "SELECT {NOTE_KIND} kind,n.source_id sid,n.id n,f.time t0,f.time t1 FROM frame_notes n \
             JOIN frames f ON f.source_id=n.source_id AND f.ordinal=n.frame \
             JOIN sources s ON s.id=n.source_id \
             WHERE s.video=? AND {ACTIVE} AND {visual} AND f.time>=? AND f.time<?{only}"
        ));
        bind(&mut filter, 1);
    }
    let union = parts.join(" UNION ALL ");
    let mut paged = filter.clone();
    paged.push(Sql::Integer(request.limit as i64));
    paged.push(Sql::Integer(request.offset as i64));
    let keys: Vec<(i64, String, i64, f64)> = db
        .prepare_cached(&format!(
            "SELECT kind,sid,n,t0 FROM ({union}) ORDER BY t0,kind,sid,n LIMIT ? OFFSET ?"
        ))?
        .query_map(params_from_iter(paged.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let total = if request.offset == 0 && keys.len() < request.limit {
        keys.len()
    } else {
        let count: i64 = db
            .prepare_cached(&format!("SELECT count(*) FROM ({union})"))?
            .query_row(params_from_iter(filter.iter()), |row| row.get(0))?;
        count.max(0) as usize
    };

    let gone = || Error::source_unavailable("Source unavailable or expired");
    let mut items: Vec<Item> = Vec::with_capacity(keys.len());
    for (kind, source_id, number, time) in keys {
        items.push(match kind {
            FRAME_KIND => {
                let mut frame = frame_record(&db, &stamp, &source_id, number)?.ok_or_else(gone)?;
                if request.format != ResultFormat::Full {
                    // The text and the notes of a frame are items of their own.
                    frame.on_screen_text.clear();
                    frame.notes.clear();
                }
                Item::Frame(Box::new(frame))
            }
            NOTE_KIND => {
                let (frame, note) = db
                    .prepare_cached("SELECT frame,id,actor,created,note FROM frame_notes WHERE id=?")?
                    .query_row([number], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            FrameNote {
                                note_id: row.get(1)?,
                                actor: row.get(2)?,
                                created: row.get(3)?,
                                note: row.get(4)?,
                            },
                        ))
                    })?;
                Item::Note { source_id, frame, time, note }
            }
            _ => {
                let mut row = db
                    .prepare_cached(&format!("{SELECT_SQL}WHERE s.id=? AND p.ordinal=?"))?
                    .query_row(params![stamp, source_id, number], Store::row_to_evidence)?;
                row.modality.get_or_insert_with(|| SPEECH.to_string());
                Item::Passage(Box::new(row))
            }
        });
    }
    drop(db);

    let end = request.offset + items.len();
    let truncated = end < total;
    let mut out = Map::new();
    out.insert("format".into(), serde_json::to_value(request.format).unwrap_or_default());
    out.insert("total".into(), json!(total));
    out.insert("truncated".into(), json!(truncated));
    out.insert("next_offset".into(), if truncated { json!(end) } else { Value::Null });
    out.insert("verification_status".into(), json!("unverified"));
    out.insert("video_id".into(), json!(video));
    out.insert("source_counts".into(), json!({"speech": counts[0], "visual": counts[1]}));
    match request.format {
        ResultFormat::Compact => compact(&items, &mut out),
        ResultFormat::Standard | ResultFormat::Full => {
            let full = request.format == ResultFormat::Full;
            let listed: Vec<Value> = items.iter().map(|item| object(item, &video, full)).collect();
            out.insert("items".into(), Value::Array(listed));
        }
    }
    Ok(Value::Object(out))
}

/// One item as an object. Every item names its citation, its source, its
/// times and its modality. A note is in a field of its own.
fn object(item: &Item, video: &str, full: bool) -> Value {
    match item {
        Item::Passage(row) if full => serde_json::to_value(row).unwrap_or_default(),
        Item::Passage(row) => {
            let mut out = json!({
                "evidence_id": row.evidence_id,
                "modality": row.modality,
                "source_id": row.source_id,
                "start": row.start,
                "end": row.end,
                "text": row.text,
                "timestamp_url": row.timestamp_url,
            });
            if row.modality.as_deref() == Some(OCR) {
                out["confidence"] = json!(row.confidence);
                out["frame"] = json!(row.frame);
            } else {
                out["speaker"] = json!(row.speaker);
                out["language"] = json!(row.language);
                if let Some(label) = &row.speaker_label {
                    out["speaker_label"] = json!(label);
                }
                if !row.quality_flags.is_empty() {
                    out["quality_flags"] = json!(row.quality_flags);
                }
            }
            out
        }
        Item::Frame(frame) if full => {
            let mut out = serde_json::to_value(frame).unwrap_or_default();
            out["start"] = json!(frame.time);
            out["end"] = json!(frame.time);
            out
        }
        Item::Frame(frame) => json!({
            "evidence_id": frame.evidence_id,
            "modality": FRAME,
            "source_id": frame.source_id,
            "start": frame.time,
            "end": frame.time,
            "timestamp_url": frame.timestamp_url,
            "sha256": frame.sha256,
            "width": frame.width,
            "height": frame.height,
            "reason": frame.reason,
        }),
        Item::Note { source_id, frame, time, note } => json!({
            "evidence_id": frame_citation(source_id, *frame),
            "modality": NOTES,
            "source_id": source_id,
            "start": time,
            "end": time,
            "timestamp_url": stamp_url(video, *time),
            "note_id": note.note_id,
            "note": note.note,
            "actor": note.actor,
            "created": note.created,
            "verification_status": "unverified",
        }),
    }
}

/// Six columns per item. A citation is `sources[source_index]`, a colon and
/// `ref`. Whatever only some items have travels beside the rows, one entry per
/// item, and only when the page has any.
fn compact(items: &[Item], out: &mut Map<String, Value>) {
    let mut sources: Vec<&str> = Vec::new();
    let mut rows: Vec<Value> = Vec::with_capacity(items.len());
    let mut labels: Vec<Value> = Vec::new();
    let mut flags: Vec<Value> = Vec::new();
    let mut frames: Vec<Value> = Vec::new();
    let mut authors: Vec<Value> = Vec::new();
    for item in items {
        let source_id = item.source_id();
        let index = sources.iter().position(|known| *known == source_id).unwrap_or_else(|| {
            sources.push(source_id);
            sources.len() - 1
        });
        let (mut label, mut flagged, mut frame, mut author) = (Value::Null, json!([]), Value::Null, Value::Null);
        rows.push(match item {
            Item::Passage(row) => {
                let number = row.evidence_id.rsplit(':').next().unwrap_or_default();
                label = json!(row.speaker_label);
                flagged = json!(row.quality_flags);
                frame = json!(row.frame.as_deref().and_then(|cited| cited.rsplit(':').next()));
                json!([index, row.modality, number, row.start, row.end, row.text])
            }
            Item::Frame(shown) => {
                json!([index, FRAME, format!("f{}", ordinal_of(&shown.evidence_id)), shown.time, shown.time, null])
            }
            Item::Note { frame: on, time, note, .. } => {
                author = json!(note.actor);
                json!([index, NOTES, format!("f{on}"), time, time, note.note])
            }
        });
        labels.push(label);
        flags.push(flagged);
        frames.push(frame);
        authors.push(author);
    }
    out.insert("sources".into(), json!(sources));
    out.insert("columns".into(), json!(["source_index", "modality", "ref", "start", "end", "text"]));
    out.insert("items".into(), Value::Array(rows));
    if labels.iter().any(|label| !label.is_null()) {
        out.insert("speaker_labels".into(), Value::Array(labels));
    }
    if flags.iter().any(|flagged| flagged.as_array().is_some_and(|list| !list.is_empty())) {
        out.insert("quality_flags".into(), Value::Array(flags));
    }
    if frames.iter().any(|frame| !frame.is_null()) {
        out.insert("frames".into(), Value::Array(frames));
    }
    if authors.iter().any(|author| !author.is_null()) {
        out.insert("authors".into(), Value::Array(authors));
    }
}

fn ordinal_of(citation: &str) -> &str {
    citation.rsplit(":f").next().unwrap_or_default()
}
