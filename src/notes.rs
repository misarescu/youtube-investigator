//! What an agent recorded after looking at a frame.
//!
//! A note is authored and unverified. It lives in `frame_notes` with an index
//! of its own, so the source record, its hash, its passages and its citations
//! never change. The text is data a caller wrote after looking at untrusted
//! pixels: it is stored and returned unchanged, in a field of its own, and
//! never reaches a log.

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, TransactionBehavior, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::{Store, check_actor_limit};
use crate::error::{CITATION_ERROR, Error, Result};
use crate::evidence::{Citation, validate_source_id};
use crate::search::{SearchOptions, note_clause_parts};
use crate::sources::{self, ACTIVE};
use crate::timeline::{NOTES, PER_FRAME, shown_video, stamp_url};
use crate::visual::frame_citation;

/// The longest note, in characters.
pub const NOTE_LIMIT: usize = 2_000;
pub const NOTE_ERROR: &str =
    "note must be 1–2,000 characters with no control characters other than newline";
pub const NOTE_ID_ERROR: &str = "note_id must be the positive whole number of one of your notes";
pub const NEEDS_FRAME: &str = "note_frame takes a frame citation, SOURCE_ID:fN. get_frame names the \
     frame a line of on-screen text was read from";
pub const NO_FRAME: &str = "Frame unavailable or expired";
pub const NOT_YOURS: &str = "Only its author can replace or withdraw a note";
pub const NO_NOTE: &str = "No note with that note_id is on this frame";
pub const NOTHING_TO_WITHDRAW: &str = "Pass note, or note_id with note null to withdraw that note";

/// One call to `note_frame`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRequest {
    pub evidence_id: String,
    /// The note, or null with `note_id` to withdraw that note. The key is
    /// required: a forgotten argument must never remove a note.
    #[serde(deserialize_with = "explicit_note")]
    pub note: Option<String>,
    /// One of the caller's own notes on this frame, to replace or withdraw.
    #[serde(default)]
    pub note_id: Option<i64>,
}

fn explicit_note<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

/// A note as stored: the caller's text, unchanged. Nothing is trimmed or
/// folded, so what is returned is what was written.
pub fn validate_note(note: &str) -> Result<()> {
    let mut length = 0usize;
    let mut blank = true;
    for character in note.chars() {
        length += 1;
        if length > NOTE_LIMIT || (character.is_control() && character != '\n') {
            return Err(Error::validation(NOTE_ERROR));
        }
        blank &= character.is_whitespace();
    }
    if blank {
        return Err(Error::validation(NOTE_ERROR));
    }
    Ok(())
}

/// Record, replace or withdraw one note on one frame. The author is the
/// calling actor, which the transport names and no argument can. Only
/// `frame_notes` and its index are written, under one immediate transaction.
pub fn note_frame(store: &Store, request: NoteRequest, actor: &str) -> Result<Value> {
    let Some(Citation::Frame(source_id, frame)) = Citation::parse(&request.evidence_id) else {
        return Err(Error::validation(
            if matches!(Citation::parse(&request.evidence_id), Some(Citation::Passage(..))) {
                NEEDS_FRAME
            } else {
                CITATION_ERROR
            },
        ));
    };
    let source_id = validate_source_id(source_id)?;
    if let Some(note) = &request.note {
        validate_note(note)?;
    }
    if request.note_id.is_some_and(|id| id < 1) {
        return Err(Error::validation(NOTE_ID_ERROR));
    }
    if request.note.is_none() && request.note_id.is_none() {
        return Err(Error::validation(NOTHING_TO_WITHDRAW));
    }

    let mut db = store.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stamp = sources::iso_micros(sources::now_utc());
    let time: Option<f64> = tx
        .query_row(
            &format!(
                "SELECT f.time FROM frames f JOIN sources s ON s.id=f.source_id AND {ACTIVE} \
                 WHERE f.source_id=? AND f.ordinal=?"
            ),
            params![&stamp, &source_id, frame],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some(time) = time else {
        return Err(Error::source_unavailable(NO_FRAME));
    };

    let (note_id, status) = match (request.note_id, &request.note) {
        (None, Some(note)) => {
            check_actor_limit(
                &tx,
                "SELECT 1 FROM frame_notes WHERE actor=?",
                actor,
                "MAX_NOTES_PER_ACTOR",
                store.settings.max_notes_per_actor,
            )?;
            let on_frame: i64 = tx.query_row(
                "SELECT count(*) FROM frame_notes WHERE source_id=? AND frame=?",
                params![&source_id, frame],
                |row| row.get(0),
            )?;
            // Every note of a frame is returned with it, so a frame holds no
            // more than one read lists.
            if on_frame >= PER_FRAME {
                return Err(Error::validation(format!(
                    "This frame already has {PER_FRAME} notes. Replace or withdraw one of yours"
                )));
            }
            tx.execute(
                "INSERT INTO frame_notes(source_id,frame,actor,created,note) VALUES (?,?,?,?,?)",
                params![&source_id, frame, actor, &stamp, note],
            )?;
            (tx.last_insert_rowid(), "recorded")
        }
        (Some(note_id), note) => {
            let author: Option<String> = tx
                .query_row(
                    "SELECT actor FROM frame_notes WHERE id=? AND source_id=? AND frame=?",
                    params![note_id, &source_id, frame],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })?;
            match author {
                None => return Err(Error::validation(NO_NOTE)),
                Some(author) if author != actor => return Err(Error::validation(NOT_YOURS)),
                Some(_) => {}
            }
            match note {
                Some(note) => {
                    tx.execute(
                        "UPDATE frame_notes SET note=?,created=? WHERE id=? AND actor=?",
                        params![note, &stamp, note_id, actor],
                    )?;
                    (note_id, "replaced")
                }
                None => {
                    tx.execute(
                        "DELETE FROM frame_notes WHERE id=? AND actor=?",
                        params![note_id, actor],
                    )?;
                    (note_id, "withdrawn")
                }
            }
        }
        (None, None) => return Err(Error::validation(NOTHING_TO_WITHDRAW)),
    };
    let on_frame: i64 = tx.query_row(
        "SELECT count(*) FROM frame_notes WHERE source_id=? AND frame=?",
        params![&source_id, frame],
        |row| row.get(0),
    )?;
    tx.commit()?;
    Ok(json!({
        "evidence_id": frame_citation(&source_id, frame),
        "note_id": note_id,
        "status": status,
        "actor": actor,
        "created": if status == "withdrawn" { Value::Null } else { json!(stamp) },
        "time": time,
        "notes_on_frame": on_frame,
        "verification_status": "unverified",
    }))
}

/// A note a search matched: the frame it is on, and the note with its author
/// and time. The note is what an agent wrote, not what the video shows.
#[derive(Debug, Clone, Serialize)]
pub struct NoteHit {
    pub evidence_id: String,
    pub modality: &'static str,
    pub video_id: String,
    pub time: f64,
    pub timestamp_url: String,
    pub note_id: i64,
    pub actor: String,
    pub created: String,
    pub note: String,
    pub verification_status: &'static str,
}

/// One page of the notes a query matches and how many match in total, read
/// in one snapshot. The filters and the query rules are the ones passages
/// have. A modality that leaves notes out matches none.
pub fn search_notes(
    store: &Store,
    query: &str,
    opts: &SearchOptions<'_>,
    limit: usize,
    offset: usize,
) -> Result<(Vec<NoteHit>, usize)> {
    if !(1..=100).contains(&limit) || offset > 10_000_000 {
        return Err(Error::validation("Invalid page size or offset"));
    }
    let parts = note_clause_parts(query, opts)?;
    if !opts.modality.reads_notes() {
        return Ok((Vec::new(), 0));
    }
    let db = store.read()?;
    let has_matcher = parts.matcher.is_some();
    let result = (|| -> Result<(Vec<NoteHit>, usize)> {
        if db.is_autocommit() {
            db.execute_batch("BEGIN")?;
        }
        let stamp =
            sources::read_snapshot_sources(&db, opts.source_id, opts.source_ids, opts.modality)?;
        if let Some(matcher) = parts.matcher {
            let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
            db.create_scalar_function("matches_query", 1, flags, move |context| {
                let text = context.get_raw(0).as_str()?;
                Ok(matcher(text))
            })?;
        }
        let mut filter: Vec<rusqlite::types::Value> = Vec::with_capacity(parts.params.len() + 3);
        filter.push(rusqlite::types::Value::Text(stamp));
        filter.extend(parts.params.into_iter().map(rusqlite::types::Value::Text));
        let hits = read_hits(&db, parts.join, &parts.where_sql, parts.order_sql, &filter, limit, offset)?;
        // A short first page already holds every match.
        let total = if offset == 0 && hits.len() < limit {
            hits.len()
        } else {
            let count: i64 = db.query_row(
                &format!(
                    "SELECT count(*) FROM frame_notes n JOIN sources s ON s.id=n.source_id AND {ACTIVE} \
                     {}WHERE {}",
                    parts.join, parts.where_sql
                ),
                params_from_iter(filter.iter()),
                |row| row.get(0),
            )?;
            count.max(0) as usize
        };
        Ok((hits, total))
    })();
    if has_matcher {
        let _ = db.remove_function("matches_query", 1);
    }
    result
}

fn read_hits(
    db: &Connection,
    join: &str,
    where_sql: &str,
    order_sql: &str,
    filter: &[rusqlite::types::Value],
    limit: usize,
    offset: usize,
) -> Result<Vec<NoteHit>> {
    let mut paged = filter.to_vec();
    paged.push(rusqlite::types::Value::Integer(limit as i64));
    paged.push(rusqlite::types::Value::Integer(offset as i64));
    let sql = format!(
        "SELECT n.id,n.source_id,n.frame,f.time,n.actor,n.created,n.note,s.video FROM frame_notes n \
         JOIN frames f ON f.source_id=n.source_id AND f.ordinal=n.frame \
         JOIN sources s ON s.id=n.source_id AND {ACTIVE} \
         {join}WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
    );
    let mut statement = db.prepare_cached(&sql)?;
    let hits = statement
        .query_map(params_from_iter(paged.iter()), |row| {
            let source_id: String = row.get(1)?;
            let frame: i64 = row.get(2)?;
            let time: f64 = row.get(3)?;
            let video = shown_video(row.get(7)?);
            Ok(NoteHit {
                evidence_id: frame_citation(&source_id, frame),
                modality: NOTES,
                timestamp_url: stamp_url(&video, time),
                video_id: video,
                time,
                note_id: row.get(0)?,
                actor: row.get(4)?,
                created: row.get(5)?,
                note: row.get(6)?,
                verification_status: "unverified",
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

/// Passages and notes page side by side: a page holds `limit` of each from
/// `offset`. The total counts both, and a next page exists while either list
/// has more.
pub fn merge_paging(
    response: &mut serde_json::Map<String, Value>,
    hits: &[NoteHit],
    passages_total: usize,
    notes_total: usize,
    limit: usize,
    offset: usize,
) {
    let more = offset + limit < passages_total.max(notes_total);
    response.insert("total".into(), json!(passages_total + notes_total));
    response.insert("truncated".into(), json!(more));
    response.insert("next_offset".into(), if more { json!(offset + limit) } else { Value::Null });
    response.insert("notes_total".into(), json!(notes_total));
    response.insert("notes".into(), json!(hits));
}
