use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{Error, Result};

pub fn id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{11}$").unwrap())
}

pub fn language_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z]{2,3}(?:-[a-zA-Z0-9]{1,8}){0,4}$").unwrap())
}

pub fn source_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").unwrap())
}

pub fn citation_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}:[1-9][0-9]{0,8}$").unwrap())
}

/// A frame of a visual source: `SOURCE_ID:f12`.
pub fn frame_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}:f[1-9][0-9]{0,8}$").unwrap())
}

/// What a citation names. The text is the only thing that addresses a passage
/// or a frame: no tool takes a path or a storage key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Citation<'a> {
    /// `SOURCE_ID:12`, a passage of speech or of on-screen text.
    Passage(&'a str, i64),
    /// `SOURCE_ID:f12`, a stored frame.
    Frame(&'a str, i64),
}

impl<'a> Citation<'a> {
    /// A canonical citation of either kind, or nothing.
    pub fn parse(text: &'a str) -> Option<Self> {
        let (source, number) = text.split_once(':')?;
        if citation_re().is_match(text) {
            Some(Self::Passage(source, number.parse().ok()?))
        } else if frame_re().is_match(text) {
            Some(Self::Frame(source, number[1..].parse().ok()?))
        } else {
            None
        }
    }
}

pub fn set_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9]{32}$").unwrap())
}

fn yt_subpath_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/(?:shorts|embed|live)/([^/]+)/?$").unwrap())
}

pub fn validate_language(lang: &str) -> Result<String> {
    if !language_re().is_match(lang) {
        return Err(Error::validation("Invalid BCP-47 language tag"));
    }
    Ok(lang.to_string())
}

pub fn validate_languages(langs: &[String]) -> Result<Vec<String>> {
    if langs.is_empty() || langs.len() > 16 {
        return Err(Error::validation("Expected 1–16 language tags"));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(langs.len());
    for tag in langs {
        validate_language(tag)?;
        let key = tag.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(tag.clone());
        }
    }
    Ok(out)
}

pub fn validate_origin(origin: &str) -> Result<String> {
    if origin.is_empty() || origin.chars().count() > 1024 || !origin.chars().any(|c| !c.is_whitespace())
    {
        return Err(Error::validation("Origin must be 1–1024 non-whitespace characters"));
    }
    Ok(origin.to_string())
}

pub fn validate_source_id(sid: &str) -> Result<String> {
    if !source_id_re().is_match(sid) {
        return Err(Error::validation("Expected a 64-character lowercase hex source_id"));
    }
    Ok(sid.to_string())
}

pub fn validate_limit(limit: i64) -> Result<usize> {
    if !(1..=100).contains(&limit) {
        return Err(Error::validation("Limit must be between 1 and 100"));
    }
    Ok(limit as usize)
}

pub fn validate_offset(offset: i64) -> Result<usize> {
    if !(0..=10_000_000).contains(&offset) {
        return Err(Error::validation("Offset must be between 0 and 10000000"));
    }
    Ok(offset as usize)
}

pub fn video_id(value: &str) -> Result<String> {
    if id_re().is_match(value) {
        return Ok(value.to_string());
    }
    let err = || Error::validation("Expected an 11-character YouTube ID or a supported YouTube URL");
    if value.len() > 2048 || value.bytes().any(|b| b <= 32) || value.contains('\\') {
        return Err(err());
    }
    let u = Url::parse(value).map_err(|_| err())?;
    if !matches!(u.scheme(), "https" | "http") {
        return Err(err());
    }
    if !u.username().is_empty() || u.password().is_some() || u.port().is_some() {
        return Err(err());
    }
    // Reject explicit default port like :443 or :80.
    // `Url::parse` also accepts `http:a`, which has no authority to compare.
    let after_scheme = value
        .get(u.scheme().len()..)
        .and_then(|rest| rest.strip_prefix("://"))
        .ok_or_else(err)?;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host = u.host_str().ok_or_else(err)?;
    if authority.to_ascii_lowercase() != host {
        return Err(err());
    }
    let candidate = if host == "youtu.be" {
        let p = u.path();
        let p = p.strip_prefix('/').unwrap_or(p);
        p.strip_suffix('/').unwrap_or(p).to_string()
    } else if matches!(
        host,
        "www.youtube.com" | "youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        if u.path() == "/watch" {
            let query = u.query().unwrap_or("");
            let fields: Vec<_> = if query.is_empty() {
                Vec::new()
            } else {
                query.split('&').collect()
            };
            if fields.len() > 50 {
                return Err(err());
            }
            let mut v_vals = Vec::new();
            for (k, v) in u.query_pairs() {
                if k == "v" {
                    v_vals.push(v.into_owned());
                }
            }
            if v_vals.len() == 1 {
                v_vals.into_iter().next().unwrap()
            } else {
                String::new()
            }
        } else if let Some(caps) = yt_subpath_re().captures(u.path()) {
            caps.get(1).map(|m| m.as_str().to_string()).unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        return Err(err());
    };
    if !id_re().is_match(&candidate) {
        return Err(err());
    }
    Ok(candidate)
}

pub fn source_url(video: &str) -> Result<String> {
    Ok(format!("https://www.youtube.com/watch?v={}", video_id(video)?))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub language: Option<String>,
}

impl Segment {
    pub fn validate(&self) -> Result<()> {
        if !self.start.is_finite() || self.start < 0.0 || self.start > 1e9 {
            return Err(Error::validation("Segment start must be in [0, 1e9]"));
        }
        if !self.end.is_finite() || self.end > 1e9 {
            return Err(Error::validation("Segment end must be <= 1e9"));
        }
        if self.end <= self.start {
            return Err(Error::validation(
                "Segment end must be greater than start in seconds",
            ));
        }
        let tlen = self.text.chars().count();
        if tlen == 0 || tlen > 20_000 || self.text.trim().is_empty() || self.text.contains('\0') {
            return Err(Error::validation(
                "Segment text must contain non-whitespace and no NUL characters",
            ));
        }
        if let Some(sp) = &self.speaker {
            if sp.chars().count() > 256 {
                return Err(Error::validation("Speaker exceeds 256 characters"));
            }
        }
        if let Some(conf) = self.confidence {
            if !conf.is_finite() || !(0.0..=1.0).contains(&conf) {
                return Err(Error::validation("Confidence must be in [0, 1]"));
            }
        }
        if let Some(lang) = &self.language {
            validate_language(lang)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Chapter {
    pub start: f64,
    pub title: String,
}

impl Chapter {
    pub fn validate(&self) -> Result<()> {
        if !self.start.is_finite() || self.start < 0.0 || self.start > 1e9 {
            return Err(Error::validation("Chapter start must be in [0, 1e9]"));
        }
        let len = self.title.chars().count();
        if len == 0 || len > 256 || self.title.trim().is_empty() {
            return Err(Error::validation("Chapter title must contain non-whitespace"));
        }
        if self.title.contains('\0') {
            return Err(Error::validation("Chapter title cannot contain NUL characters"));
        }
        Ok(())
    }
}

pub fn validate_chapters(chapters: &[Chapter]) -> Result<()> {
    if chapters.len() > 100 {
        return Err(Error::validation("At most 100 chapters allowed"));
    }
    for ch in chapters {
        ch.validate()?;
    }
    for w in chapters.windows(2) {
        if w[0].start >= w[1].start {
            return Err(Error::validation(
                "Chapter starts must be strictly increasing in seconds",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Acquisition {
    #[serde(default = "default_acq_method")]
    pub method: String,
    pub sha256: String,
    #[serde(default = "default_acq_alignment")]
    pub alignment: String,
    pub video_duration_ms: i64,
    /// Decoded audio samples. Left out of a record of the picture, which decodes none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub decoded_samples_16khz: i64,
    /// On a record of the picture: how many milliseconds later than the sound
    /// the picture starts in the file, when that is more than 100. Frame times
    /// already include it, so they share the zero of the speech in the same file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_offset_ms: Option<i64>,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn default_acq_method() -> String {
    "owner_archive".to_string()
}

fn default_acq_alignment() -> String {
    "owner_attested_zero_offset".to_string()
}

/// Audio downloaded with yt-dlp for an operator who enabled `ALLOW_URL_AUDIO`.
pub const URL_AUDIO_METHOD: &str = "url_audio";
pub const URL_AUDIO_ALIGNMENT: &str = "platform_audio_stream";
/// Speech recognition output, the `version="asr"` of a video.
pub const ASR_METHOD: &str = "faster-whisper";
/// The extraction method of a source made by sampling a video's picture.
pub const VISUAL_METHOD: &str = "video-frames";
/// The picture of a local video file, timed by the presentation timestamps of its video stream.
pub const LOCAL_VIDEO_METHOD: &str = "local_video";
pub const VIDEO_ALIGNMENT: &str = "video_stream";
/// One video stream downloaded with yt-dlp for an operator who enabled `ALLOW_URL_VIDEO`.
pub const URL_VIDEO_METHOD: &str = "url_video";
/// Sound and picture that start further apart than this are not treated as starting together.
pub const STREAM_OFFSET_MS: i64 = 100;

impl Acquisition {
    pub fn validate(&self) -> Result<()> {
        let picture = matches!(
            (self.method.as_str(), self.alignment.as_str()),
            (LOCAL_VIDEO_METHOD | URL_VIDEO_METHOD, VIDEO_ALIGNMENT)
        );
        let sound = matches!(
            (self.method.as_str(), self.alignment.as_str()),
            ("owner_archive", "owner_attested_zero_offset")
                | (URL_AUDIO_METHOD, URL_AUDIO_ALIGNMENT)
        );
        let fits = if picture {
            self.decoded_samples_16khz == 0
                && self.stream_offset_ms.is_none_or(|offset| {
                    offset.abs() > STREAM_OFFSET_MS && offset.abs() <= 86_400_000
                })
        } else {
            sound && self.decoded_samples_16khz > 0 && self.stream_offset_ms.is_none()
        };
        if !fits || !source_id_re().is_match(&self.sha256) || self.video_duration_ms <= 0 {
            return Err(Error::validation("Invalid acquisition record"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    pub origin: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub languages: Option<Vec<String>>,
    #[serde(default = "default_extraction_method")]
    pub extraction_method: String,
    #[serde(default)]
    pub track_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_revision: Option<String>,
    #[serde(default)]
    pub acquisition: Option<Acquisition>,
}

fn default_extraction_method() -> String {
    "import".to_string()
}

impl Provenance {
    pub fn new(origin: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            channel: None,
            title: None,
            published_at: None,
            language: None,
            languages: None,
            extraction_method: "import".to_string(),
            track_id: None,
            model: None,
            model_revision: None,
            acquisition: None,
        }
    }

    pub fn validate_and_normalize(&mut self) -> Result<()> {
        validate_origin(&self.origin)?;
        if let Some(ch) = &self.channel {
            let n = ch.chars().count();
            if n == 0 || n > 256 {
                return Err(Error::validation("channel must be 1–256 characters"));
            }
        }
        if let Some(t) = &self.title {
            let n = t.chars().count();
            if n == 0 || n > 256 {
                return Err(Error::validation("title must be 1–256 characters"));
            }
        }
        if let Some(p) = &self.published_at {
            if p.chars().count() > 64 {
                return Err(Error::validation("published_at exceeds 64 characters"));
            }
        }
        if let Some(lang) = &self.language {
            validate_language(lang)?;
        }
        if let Some(langs) = &self.languages {
            self.languages = Some(validate_languages(langs)?);
        }
        if let Some(acq) = &self.acquisition {
            acq.validate()?;
        }
        Ok(())
    }

    /// Optional provenance fields in digest order. The origin is encoded separately.
    pub fn extras_for_digest(&self) -> Map<String, Value> {
        let mut map = Map::new();
        if let Some(v) = &self.channel {
            map.insert("channel".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.title {
            map.insert("title".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.published_at {
            map.insert("published_at".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.language {
            map.insert("language".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.languages {
            map.insert(
                "languages".into(),
                Value::Array(v.iter().cloned().map(Value::String).collect()),
            );
        }
        if self.extraction_method != "import" {
            map.insert(
                "extraction_method".into(),
                Value::String(self.extraction_method.clone()),
            );
        }
        if let Some(v) = &self.track_id {
            map.insert("track_id".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.model {
            map.insert("model".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.model_revision {
            map.insert("model_revision".into(), Value::String(v.clone()));
        }
        if let Some(acq) = &self.acquisition {
            let mut a = Map::new();
            a.insert("method".into(), Value::String(acq.method.clone()));
            a.insert("sha256".into(), Value::String(acq.sha256.clone()));
            a.insert("alignment".into(), Value::String(acq.alignment.clone()));
            a.insert(
                "video_duration_ms".into(),
                Value::Number(acq.video_duration_ms.into()),
            );
            // A record of the sound keeps exactly the fields it always had.
            if acq.decoded_samples_16khz != 0 {
                a.insert(
                    "decoded_samples_16khz".into(),
                    Value::Number(acq.decoded_samples_16khz.into()),
                );
            }
            if let Some(offset) = acq.stream_offset_ms {
                a.insert("stream_offset_ms".into(), Value::Number(offset.into()));
            }
            map.insert("acquisition".into(), Value::Object(a));
        }
        map
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Receipt {
    pub source_id: String,
    pub segments: usize,
    pub duplicate: bool,
    pub duplicate_starts: usize,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub refresh_after: Option<String>,
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    pub origin: String,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub language: Option<String>,
    pub languages: Option<Vec<String>>,
    pub extraction_method: String,
    pub track_id: Option<String>,
    pub model: Option<String>,
    pub model_revision: Option<String>,
    pub acquisition: Option<Acquisition>,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub speaker: Option<String>,
    /// A caller's manual attribution. Absent from the output when none is set,
    /// so unlabeled evidence serializes exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_label: Option<String>,
    /// Automatic quality flags on a transcribed passage, such as `repetition`.
    /// Absent from the output when none is set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quality_flags: Vec<String>,
    pub confidence: Option<f64>,
    pub evidence_id: String,
    pub source_id: String,
    pub video: String,
    pub video_id: String,
    pub source_url: String,
    pub timestamp_url: String,
    pub added: String,
    pub extracted_at: String,
    pub verification_status: String,
    pub related_entities: Vec<String>,
    pub related_claims: Vec<String>,
    /// `speech`, or `ocr` for text read off the picture. Named on every item
    /// once anything other than speech is on the page or was asked for, and
    /// left out otherwise, so a page of speech serializes exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    /// The frame an on-screen text passage first appeared on, as `SOURCE_ID:fN`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
}

/// Name the modality on every item once the caller asked for more than
/// speech, or anything other than speech is among the items.
pub fn name_modalities(rows: &mut [Evidence], asked: bool) {
    if asked || rows.iter().any(|row| row.modality.is_some()) {
        for row in rows {
            row.modality.get_or_insert_with(|| "speech".to_string());
        }
    }
}

/// Use the shortest round-trip digits, `.0` on integral values, and
/// scientific notation with a signed two-digit exponent outside `1e-4 <= |x| < 1e16`.
pub fn format_decimal(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let sci = format!("{value:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..16).contains(&exp) {
        let plain = value.to_string();
        if plain.contains('.') { plain } else { plain + ".0" }
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exp.abs())
    }
}

/// Separators and escaping for stable hashes and exports.
#[derive(Clone, Copy)]
pub struct JsonStyle {
    pub compact: bool,
    pub ensure_ascii: bool,
}

/// Source hashes cover UTF-8 JSON with a space after commas and colons.
pub fn digest_json(value: &Value) -> String {
    format_json(value, JsonStyle { compact: false, ensure_ascii: false })
}

/// Encode JSON in insertion order using the supplied separators and escaping.
pub fn format_json(value: &Value, style: JsonStyle) -> String {
    let mut out = String::new();
    write_json_value(value, style, &mut out);
    out
}

fn write_json_string(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (ensure_ascii && (c as u32) > 0x7e) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_value(value: &Value, style: JsonStyle, out: &mut String) {
    let (item_sep, key_sep) = if style.compact { (",", ":") } else { (", ", ": ") };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_decimal(f));
            }
        }
        Value::String(s) => write_json_string(s, style.ensure_ascii, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_json_value(item, style, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_json_string(k, style.ensure_ascii, out);
                out.push_str(key_sep);
                write_json_value(v, style, out);
            }
            out.push('}');
        }
    }
}

/// Compute the immutable SHA-256 source version ID.
pub fn version_id(
    video: &str,
    provenance: &Provenance,
    rows: &[Segment],
    chapters: &[Chapter],
) -> String {
    let seg_tuples: Vec<Value> = rows
        .iter()
        .map(|s| {
            Value::Array(vec![
                serde_json::json!(s.start),
                serde_json::json!(s.end),
                Value::String(s.text.clone()),
            ])
        })
        .collect();
    let mut payload = vec![
        Value::String(video.to_string()),
        Value::String(provenance.origin.clone()),
        Value::Array(seg_tuples),
    ];
    let extras = provenance.extras_for_digest();
    let has_seg_meta = rows
        .iter()
        .any(|s| s.speaker.is_some() || s.language.is_some() || s.confidence.is_some());
    if !extras.is_empty() || has_seg_meta {
        payload.push(Value::Object(extras));
        let meta_tuples: Vec<Value> = rows
            .iter()
            .map(|s| {
                Value::Array(vec![
                    s.speaker
                        .as_ref()
                        .map(|x| Value::String(x.clone()))
                        .unwrap_or(Value::Null),
                    s.language
                        .as_ref()
                        .map(|x| Value::String(x.clone()))
                        .unwrap_or(Value::Null),
                    s.confidence
                        .map(|x| serde_json::json!(x))
                        .unwrap_or(Value::Null),
                ])
            })
            .collect();
        payload.push(Value::Array(meta_tuples));
    }
    if !chapters.is_empty() {
        let mut ch_obj = Map::new();
        ch_obj.insert(
            "chapters".into(),
            Value::Array(
                chapters
                    .iter()
                    .map(|c| {
                        Value::Array(vec![
                            serde_json::json!(c.start),
                            Value::String(c.title.clone()),
                        ])
                    })
                    .collect(),
            ),
        );
        payload.push(Value::Object(ch_obj));
    }
    let serialized = digest_json(&Value::Array(payload));
    let digest = Sha256::digest(serialized.as_bytes());
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_id_validation() {
        assert_eq!(video_id("abcdefghijk").unwrap(), "abcdefghijk");
        assert_eq!(
            video_id("https://www.youtube.com/watch?v=abcdefghijk&t=12s").unwrap(),
            "abcdefghijk"
        );
        assert_eq!(video_id("https://youtu.be/abcdefghijk").unwrap(), "abcdefghijk");
        assert_eq!(
            video_id("https://youtube.com/shorts/abcdefghijk/").unwrap(),
            "abcdefghijk"
        );
        assert!(video_id("https://user@www.youtube.com/watch?v=abcdefghijk").is_err());
        assert!(video_id("https://www.youtube.com:443/watch?v=abcdefghijk").is_err());
        assert!(video_id("ftp://youtu.be/abcdefghijk").is_err());
        assert!(video_id("bad").is_err());
    }

    #[test]
    fn plain_source_digest_is_stable() {
        let rows = vec![Segment {
            start: 0.0,
            end: 5.0,
            text: "Hello world".into(),
            speaker: None,
            confidence: None,
            language: None,
        }];
        let prov = Provenance::new("manual");
        let payload = digest_json(&serde_json::json!([
            "abcdefghijk",
            "manual",
            [[0.0, 5.0, "Hello world"]]
        ]));
        assert_eq!(payload, r#"["abcdefghijk", "manual", [[0.0, 5.0, "Hello world"]]]"#);
        let h = version_id("abcdefghijk", &prov, &rows, &[]);
        assert_eq!(h, "b827c7b76076bb468342ed2c90b973f071c257da3c6aa4a116383420b2eeb1f6");
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn stable_decimal_formatting() {
        let cases = [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (142.0, "142.0"),
            (0.1, "0.1"),
            (12.5, "12.5"),
            (1e-4, "0.0001"),
            (9e-05, "9e-05"),
            (5e-05, "5e-05"),
            (1.5e-07, "1.5e-07"),
            (123456.789, "123456.789"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.2345e16, "1.2345e+16"),
            (1e100, "1e+100"),
            (1e9, "1000000000.0"),
            (3600.04, "3600.04"),
            (0.30000000000000004, "0.30000000000000004"),
            (2.5e-10, "2.5e-10"),
            (-7.25, "-7.25"),
            (1e-320, "1e-320"),
        ];
        for (value, want) in cases {
            assert_eq!(format_decimal(value), want, "{value:e}");
        }
    }

    #[test]
    fn stable_json_encoding() {
        let value = serde_json::json!({"b": [1, 2.0, "é\u{7f}😀\"\n"], "a": null});
        assert_eq!(
            format_json(&value, JsonStyle { compact: false, ensure_ascii: true }),
            r#"{"b": [1, 2.0, "\u00e9\u007f\ud83d\ude00\"\n"], "a": null}"#
        );
        assert_eq!(
            format_json(&value, JsonStyle { compact: true, ensure_ascii: false }),
            "{\"b\":[1,2.0,\"é\u{7f}😀\\\"\\n\"],\"a\":null}"
        );
    }
}
