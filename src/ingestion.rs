use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::civil::{Date, DateTime};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::{ProviderKind, Settings};
use crate::datetime::parse_rfc3339;
use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{
    Acquisition, Chapter, Provenance, Receipt, Segment, id_re, validate_language,
    validate_languages, video_id,
};
use crate::imports::{file_identity, is_media_ext, open_import, read_import};
use crate::investigations::Investigations;
use crate::jobs::Jobs;
use crate::parsers::{Format, detect_raw_format, is_youtube_transcript, parse_document, parse_document_with_warnings};
use crate::providers::Provider;
use crate::search::VISUAL_SOURCE;
use crate::sources::Sources;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchIngestItem {
    pub video: String,
    pub file: String,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub languages: Option<Vec<String>>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub chapters: Option<Vec<Chapter>>,
    #[serde(default)]
    pub enrich: Option<bool>,
    #[serde(default)]
    pub no_expiry: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchIngestRequest {
    #[serde(default)]
    pub items: Option<Vec<BatchIngestItem>>,
    #[serde(default)]
    pub files: Option<Vec<String>>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub languages: Option<Vec<String>>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub enrich: bool,
    #[serde(default)]
    pub no_expiry: bool,
    #[serde(default)]
    pub stop_on_error: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRecording {
    pub video_id: String,
    pub file: String,
    pub origin: String,
    pub sha256: String,
    pub authorized: bool,
    #[serde(default = "default_alignment")]
    pub alignment: String,
    pub video_duration_ms: i64,
}

fn default_alignment() -> String {
    "unknown".to_string()
}

impl ArchiveRecording {
    pub fn fingerprint(&self) -> String {
        let payload = serde_json::json!({
            "video_id": self.video_id,
            "file": self.file,
            "origin": self.origin,
            "sha256": self.sha256,
            "authorized": self.authorized,
            "alignment": self.alignment,
            "video_duration_ms": self.video_duration_ms,
        });
        hex::encode(Sha256::digest(serde_json::to_vec(&payload).unwrap()))
    }
}

pub fn authorize_archive(
    settings: &Settings,
    video: &str,
    expected: Option<&str>,
) -> Result<ArchiveRecording> {
    let root = settings
        .audio_archive_root
        .as_deref()
        .ok_or_else(|| Error::archive("Audio unavailable. Configure AUDIO_ARCHIVE_ROOT"))?;
    let v = video_id(video)?;
    let data = read_import(Some(root), &format!("catalog/{v}.json"), 16_384).map_err(|_| {
        Error::archive("Audio unavailable. Check catalog entry and permissions")
    })?;
    let entry: ArchiveRecording = serde_json::from_slice(&data)
        .map_err(|_| Error::archive("Audio unavailable. Invalid archive catalog entry"))?;
    if entry.video_id != v {
        return Err(Error::archive("Archive video ID mismatch"));
    }
    if !entry.authorized {
        return Err(Error::archive("Audio access denied by the archive owner"));
    }
    if entry.alignment != "same_timeline" {
        return Err(Error::archive(
            "Audio alignment uncertain. Require the complete zero-offset recording",
        ));
    }
    if entry.video_duration_ms <= 0
        || entry.video_duration_ms as u64 > settings.max_media_seconds * 1000
    {
        return Err(Error::archive("Recording exceeds MAX_MEDIA_SECONDS"));
    }
    let ext = Path::new(&entry.file)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !is_media_ext(ext) {
        return Err(Error::archive("Unsupported archive media type"));
    }
    if let Some(exp) = expected {
        if entry.fingerprint() != exp {
            return Err(Error::archive(
                "Archive entry changed. Submit a new acquisition",
            ));
        }
    }
    Ok(entry)
}

/// Ignore relative PATH entries so a file in the import directory cannot become a tool.
pub(crate) fn executable(name: &str) -> Result<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|root| root.is_absolute())
        .map(|root| root.join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| Error::runtime(format!("Install {name} on PATH for local transcription")))
}

pub fn decode_ffmpeg_fd(media: File, settings: &Settings) -> Result<Vec<u8>> {
    #[cfg(unix)]
    let (proto, input) = ("fd", "fd:");
    #[cfg(not(unix))]
    let (proto, input) = ("pipe", "pipe:0");
    let bad =
        || Error::validation("Cannot decode authorized media. Check format and audio track");
    let limit = (settings.max_media_seconds as usize) * 32_000;
    let mut command = Command::new(executable("ffmpeg")?);
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            proto,
            "-format_whitelist",
            "wav,mp3,flac,ogg,aac,mov,mp4,m4a,3gp,3g2,mj2,matroska,webm",
            // Restrict decoders during probing as well as when opening the audio stream.
            "-codec_whitelist",
            concat!(
                "pcm_u8,pcm_s8,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,",
                "pcm_f32le,pcm_f32be,pcm_f64le,pcm_f64be,pcm_alaw,pcm_mulaw,",
                "mp3,mp3float,flac,vorbis,libvorbis,opus,libopus,aac,aac_fixed,alac,ac3,ac3_fixed,eac3",
            ),
            "-threads",
            &settings.ffmpeg_threads.to_string(),
            "-i",
            input,
            "-map",
            "0:a:0",
            "-vn",
            "-t",
            &(settings.max_media_seconds + 1).to_string(),
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::from(media))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // The decoder parses untrusted media. It gets no credential, lease or setting.
        .env_clear();
    for name in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::validation("Install FFmpeg to import local media")
        } else {
            bad()
        }
    })?;
    let stop = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let Some(stdout) = child.stdout.take() else {
        stop(&mut child);
        return Err(bad());
    };
    // `-t` follows packet timestamps, which a crafted file can freeze. Count the
    // bytes here and stop one past the cap.
    let reader = std::thread::spawn(move || {
        let mut pcm = Vec::new();
        let _ = stdout.take(limit as u64 + 1).read_to_end(&mut pcm);
        pcm
    });
    let deadline = Instant::now() + Duration::from_secs(settings.decode_timeout);
    let tick = Duration::from_millis(5);
    while !reader.is_finished() && Instant::now() < deadline {
        std::thread::sleep(tick);
    }
    if !reader.is_finished() {
        stop(&mut child);
        let _ = reader.join();
        return Err(Error::validation("Media decode timeout"));
    }
    let pcm = reader.join().unwrap_or_default();
    if pcm.len() > limit {
        stop(&mut child);
        return Err(Error::validation(
            "Audio empty or longer than MAX_MEDIA_SECONDS",
        ));
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(tick),
            Ok(None) => {
                stop(&mut child);
                return Err(Error::validation("Media decode timeout"));
            }
            Err(_) => {
                stop(&mut child);
                return Err(bad());
            }
        }
    };
    if !status.success() {
        return Err(bad());
    }
    if pcm.is_empty() {
        return Err(Error::validation(
            "Audio empty or longer than MAX_MEDIA_SECONDS",
        ));
    }
    Ok(pcm)
}

pub fn verify_archive_pcm(
    settings: &Settings,
    entry: &ArchiveRecording,
) -> Result<(Vec<u8>, Acquisition)> {
    use std::io::{Seek, SeekFrom};
    let mut media = open_import(
        settings.audio_archive_root.as_deref(),
        &entry.file,
        settings.max_media_bytes,
    )
    .map_err(|_| {
        Error::archive("Audio unavailable. Check archive file, permissions and MAX_MEDIA_BYTES")
    })?;
    let original = file_identity(&media)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0usize;
    loop {
        let n = media
            .read(&mut buf)
            .map_err(|_| Error::archive("Audio unavailable. Check archive file, permissions and MAX_MEDIA_BYTES"))?;
        if n == 0 {
            break;
        }
        total += n;
        if total > settings.max_media_bytes {
            return Err(Error::archive("Recording exceeds MAX_MEDIA_BYTES"));
        }
        hasher.update(&buf[..n]);
    }
    if hex::encode(hasher.finalize()) != entry.sha256 {
        return Err(Error::archive("Recording SHA-256 mismatch"));
    }
    media
        .seek(SeekFrom::Start(0))
        .map_err(|_| Error::archive("Archive decode failed. Check FFmpeg, audio track, duration and timeout"))?;
    let decoder_input = media.try_clone().map_err(|_| Error::archive("Archive file unavailable"))?;
    let pcm = decode_ffmpeg_fd(decoder_input, settings).map_err(|_| {
        Error::archive("Archive decode failed. Check FFmpeg, audio track, duration and timeout")
    })?;
    if file_identity(&media)? != original {
        return Err(Error::archive("Recording changed during decoding"));
    }
    let samples = (pcm.len() / 2) as i64;
    if (samples - entry.video_duration_ms * 16).abs() > 800 {
        return Err(Error::archive(
            "Decoded audio duration does not match the video timeline",
        ));
    }
    Ok((
        pcm,
        Acquisition {
            method: "owner_archive".into(),
            sha256: entry.sha256.clone(),
            alignment: "owner_attested_zero_offset".into(),
            video_duration_ms: entry.video_duration_ms,
            decoded_samples_16khz: samples,
            stream_offset_ms: None,
        },
    ))
}

#[derive(Default)]
pub struct IngestArgs<'a> {
    pub file: Option<&'a str>,
    pub track_id: Option<&'a str>,
    pub segments: Option<Vec<Segment>>,
    pub raw_text: Option<&'a str>,
    pub language: Option<String>,
    pub languages: Option<Vec<String>>,
    pub duration: Option<f64>,
    pub enrich: bool,
    pub no_expiry: bool,
    pub chapters: Option<Vec<Chapter>>,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub refreshing: Option<String>,
}

pub struct Investigator {
    pub settings: Settings,
    pub store: Store,
    pub provider: Provider,
    pub sources: Sources,
    pub jobs: Jobs,
    pub investigations: Investigations,
}

impl Investigator {
    pub fn new(settings: Settings) -> Result<Self> {
        let store = Store::open(None, settings.clone())?;
        Self::from_store(store)
    }

    pub fn from_store(store: Store) -> Result<Self> {
        let settings = store.settings.clone();
        let provider = Provider::new(&store)?;
        let sources = Sources::new(store.clone());
        let jobs = Jobs::new(store.clone());
        let investigations = Investigations::new(store.clone(), Provider::new(&store)?);
        Ok(Self {
            settings,
            store,
            provider,
            sources,
            jobs,
            investigations,
        })
    }

    fn enrich_meta(&self, video: &str, meta: &mut Provenance) -> Result<()> {
        let data = self.provider.metadata(video, true)?;
        let snippet = data
            .get("snippet")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::provider("Invalid publication metadata", 502, None))?;
        let published = snippet
            .get("publishedAt")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::provider("Invalid publication metadata", 502, None))?;
        if parse_rfc3339(published).is_none() && Date::strptime("%F", published).is_err() {
            return Err(Error::provider("Invalid publication metadata", 502, None));
        }
        let channel = snippet
            .get("channelTitle")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::provider("Invalid publication metadata", 502, None))?;
        meta.channel = Some(channel.to_string());
        meta.published_at = Some(published.to_string());
        if let Some(title) = snippet.get("title").and_then(Value::as_str) {
            if !title.trim().is_empty() {
                meta.title = Some(title.chars().take(256).collect());
            }
        }
        Ok(())
    }

    pub fn ingest(&self, video: &str, origin: &str, mut args: IngestArgs<'_>) -> Result<Receipt> {
        let v = video_id(video)?;
        let inputs = usize::from(args.file.is_some())
            + usize::from(args.track_id.is_some())
            + usize::from(args.segments.is_some())
            + usize::from(args.raw_text.is_some());
        if inputs != 1 {
            return Err(Error::validation(
                "Supply exactly one of file, track_id, segments or raw_text",
            ));
        }
        if args.duration.is_some()
            && !args
                .file
                .is_some_and(|f| f.to_ascii_lowercase().ends_with(".txt"))
            && args.raw_text.is_none()
        {
            return Err(Error::validation(
                "Duration applies only to .txt or raw_text imports",
            ));
        }
        if args.no_expiry && args.track_id.is_some() {
            return Err(Error::validation(
                "no_expiry applies only to local imports, not live YouTube captions",
            ));
        }
        if args.enrich
            && (args.channel.is_some() || args.title.is_some() || args.published_at.is_some())
        {
            return Err(Error::validation(
                "Supply channel/title/published_at or enrich=true, not both",
            ));
        }
        if let Some(ref pub_at) = args.published_at {
            let valid = parse_rfc3339(pub_at).is_some()
                || DateTime::strptime("%FT%T", pub_at).is_ok()
                || Date::strptime("%F", pub_at).is_ok();
            if !valid {
                return Err(Error::validation(
                    "published_at must be an ISO-8601 date or timestamp",
                ));
            }
        }
        if let Some(ref lang) = args.language {
            validate_language(lang)?;
        }
        if let Some(ref langs) = args.languages {
            let validated = validate_languages(langs)?;
            let mut merged = Vec::new();
            let mut seen = HashSet::new();
            if let Some(ref l) = args.language {
                seen.insert(l.to_ascii_lowercase());
                merged.push(l.clone());
            }
            for tag in validated {
                if seen.insert(tag.to_ascii_lowercase()) {
                    merged.push(tag);
                }
            }
            if args.language.is_none() {
                args.language = merged.first().cloned();
            }
            args.languages = Some(merged);
        }

        let mut meta = Provenance::new(origin);
        meta.language = args.language.clone();
        meta.languages = args.languages.clone();
        meta.channel = args.channel.clone();
        meta.title = args.title.clone();
        meta.published_at = args.published_at.clone();
        meta.validate_and_normalize()?;

        let chapters = args.chapters.unwrap_or_default();

        if let Some(tid) = args.track_id {
            if args.language.is_some() || args.languages.is_some() {
                return Err(Error::validation(
                    "Caption language comes from the selected track",
                ));
            }
            let identity = serde_json::to_vec(&(
                "caption-import",
                self.settings.provider_name(),
                &v,
                tid,
                origin,
                args.enrich,
            ))
            .unwrap();
            let digest = Sha256::digest(&identity).to_vec();
            let owner = Uuid::new_v4().simple().to_string();
            {
                let db = self.store.connect()?;
                db.execute_batch("BEGIN IMMEDIATE")?;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64();
                db.execute("DELETE FROM provider_flights WHERE expires<=?", [now])?;
                let inserted = db.execute(
                    "INSERT OR IGNORE INTO provider_flights VALUES(?,?,?)",
                    rusqlite::params![digest.as_slice(), &owner, now + 300.0],
                )?;
                db.execute_batch("COMMIT")?;
                if inserted == 0 {
                    return Err(Error::provider(
                        "Caption import in progress. Check indexed sources before retrying",
                        503,
                        Some(5),
                    ));
                }
            }
            let res = (|| -> Result<Receipt> {
                if args.enrich {
                    self.enrich_meta(&v, &mut meta)?;
                }
                let (data, lang) = self.provider.captions(&v, tid)?;
                meta.language = Some(lang);
                if data.len() > self.settings.max_transcript_bytes {
                    return Err(Error::validation(
                        "Caption track exceeds configured size limit",
                    ));
                }
                let (segs, _) =
                    parse_document(&data, Format::Vtt, self.settings.max_segments, None)?;
                meta.extraction_method = match self.settings.youtube_provider {
                    ProviderKind::Fixture => "fixture".into(),
                    ProviderKind::Youtube => "youtube_captions".into(),
                };
                meta.track_id = Some(tid.to_string());
                let owner_check = owner.clone();
                self.store.save_with_hook(
                    &v,
                    segs,
                    meta,
                    &chapters,
                    args.enrich,
                    false,
                    args.refreshing.as_deref(),
                    Some(move |conn: &rusqlite::Connection, _sid: &str| {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs_f64();
                        let ok: Option<i64> = conn
                            .query_row(
                                "SELECT 1 FROM provider_flights WHERE owner=? AND expires>?",
                                rusqlite::params![&owner_check, now],
                                |r| r.get(0),
                            )
                            .ok();
                        if ok.is_none() {
                            return Err(Error::provider(
                                "Caption import expired or invalidated",
                                503,
                                None,
                            ));
                        }
                        Ok(())
                    }),
                )
            })();
            if let Ok(db) = self.store.connect() {
                let _ = db.execute("DELETE FROM provider_flights WHERE owner=?", [&owner]);
            }
            return res;
        }

        if args.enrich {
            self.enrich_meta(&v, &mut meta)?;
        }

        let mut warnings: Vec<String> = Vec::new();
        let (segments, final_chapters) = if let Some(file) = args.file {
            let ext = Path::new(file)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if is_media_ext(&ext) {
                return Err(Error::validation(
                    "Queue local media with submit_job and run yt-investigator worker",
                ));
            }
            let fmt = match ext.as_str() {
                "json" => Format::Json,
                "vtt" => Format::Vtt,
                "srt" => Format::Srt,
                "txt" => Format::Txt,
                _ => {
                    return Err(Error::validation(
                        "Unsupported transcript or media extension",
                    ));
                }
            };
            let data = read_import(
                self.settings.import_root.as_deref(),
                file,
                self.settings.max_transcript_bytes,
            )?;
            let parsed =
                parse_document_with_warnings(&data, fmt, self.settings.max_segments, args.duration)?;
            warnings = parsed.warnings;
            let merged_chapters = if !parsed.chapters.is_empty() {
                if !chapters.is_empty() {
                    return Err(Error::validation(
                        "Supply chapters in the file or as an argument, not both",
                    ));
                }
                parsed.chapters
            } else {
                chapters
            };
            if fmt == Format::Txt {
                let text = std::str::from_utf8(&data).unwrap_or("");
                let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
                if is_youtube_transcript(clean) {
                    meta.extraction_method = "youtube_transcript".into();
                } else {
                    meta.extraction_method = "txt".into();
                }
            } else if fmt == Format::Json {
                meta.extraction_method = "import".into();
            } else {
                meta.extraction_method = ext;
            }
            (parsed.segments, merged_chapters)
        } else if let Some(raw) = args.raw_text {
            if raw.len() > self.settings.max_transcript_bytes {
                return Err(Error::validation(
                    "Transcript exceeds configured byte limit",
                ));
            }
            let fmt = detect_raw_format(raw);
            let parsed = parse_document_with_warnings(
                raw.as_bytes(),
                fmt,
                self.settings.max_segments,
                args.duration,
            )?;
            warnings = parsed.warnings;
            let merged_chapters = if !parsed.chapters.is_empty() {
                if !chapters.is_empty() {
                    return Err(Error::validation(
                        "Supply chapters in the transcript or as an argument, not both",
                    ));
                }
                parsed.chapters
            } else {
                chapters
            };
            meta.extraction_method = match fmt {
                Format::Vtt => "vtt".into(),
                Format::Srt => "srt".into(),
                Format::Txt => {
                    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
                    if is_youtube_transcript(clean) {
                        "youtube_transcript".into()
                    } else {
                        "txt".into()
                    }
                }
                Format::YtTranscript => "youtube_transcript".into(),
                Format::Json => "import".into(),
            };
            (parsed.segments, merged_chapters)
        } else {
            (args.segments.unwrap_or_default(), chapters)
        };

        let mut receipt = self.store.save_with_hook(
            &v,
            segments,
            meta,
            &final_chapters,
            args.enrich,
            args.no_expiry,
            args.refreshing.as_deref(),
            None::<fn(&rusqlite::Connection, &str) -> Result<()>>,
        )?;
        receipt.warnings = warnings;
        Ok(receipt)
    }

    pub fn ingest_batch(&self, request: BatchIngestRequest) -> Result<Value> {
        if request.items.is_some() == request.files.is_some() {
            return Err(Error::validation("Supply exactly one of items or files"));
        }
        let entries: Vec<BatchIngestItem> = if let Some(files) = request.files {
            if files.is_empty() || files.len() > 100 {
                return Err(Error::validation("Expected 1–100 files"));
            }
            if request.origin.is_none() {
                return Err(Error::validation("Supply origin when importing files"));
            }
            let mut out = Vec::with_capacity(files.len());
            for name in files {
                let stem = Path::new(&name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if !id_re().is_match(stem) {
                    return Err(Error::validation(
                        "Each filename stem in files must be an 11-character YouTube video ID",
                    ));
                }
                out.push(BatchIngestItem {
                    video: stem.to_string(),
                    file: name,
                    origin: None,
                    language: None,
                    languages: None,
                    channel: None,
                    title: None,
                    published_at: None,
                    duration: None,
                    chapters: None,
                    enrich: None,
                    no_expiry: None,
                });
            }
            out
        } else {
            let items = request.items.unwrap_or_default();
            if items.is_empty() || items.len() > 100 {
                return Err(Error::validation("Expected 1–100 items"));
            }
            for item in &items {
                if item.origin.is_none() && request.origin.is_none() {
                    return Err(Error::validation(
                        "Supply origin on each item or at the batch level",
                    ));
                }
            }
            items
        };

        let total = entries.len();
        let mut results = Vec::with_capacity(total);
        let mut imported = 0usize;
        let mut duplicates = 0usize;
        let mut failed = 0usize;

        for item in entries {
            let item_enrich = item.enrich.unwrap_or(request.enrich);
            let item_no_expiry = item.no_expiry.unwrap_or(request.no_expiry);
            let item_channel = if item_enrich {
                None
            } else {
                item.channel.or_else(|| request.channel.clone())
            };
            let item_published = if item_enrich {
                None
            } else {
                item.published_at.or_else(|| request.published_at.clone())
            };
            let item_title = if item_enrich { None } else { item.title };
            let origin = item
                .origin
                .as_deref()
                .or(request.origin.as_deref())
                .unwrap_or("");
            let res = video_id(&item.video).and_then(|vid| {
                let receipt = self.ingest(
                    &vid,
                    origin,
                    IngestArgs {
                        file: Some(&item.file),
                        language: item.language.or_else(|| request.language.clone()),
                        languages: item.languages.or_else(|| request.languages.clone()),
                        duration: item.duration,
                        chapters: item.chapters,
                        enrich: item_enrich,
                        no_expiry: item_no_expiry,
                        channel: item_channel,
                        title: item_title,
                        published_at: item_published,
                        ..Default::default()
                    },
                )?;
                Ok((vid, receipt))
            });
            match res {
                Ok((vid, receipt)) => {
                    let status = if receipt.duplicate {
                        duplicates += 1;
                        "duplicate"
                    } else {
                        imported += 1;
                        "imported"
                    };
                    results.push(json!({
                        "file": item.file,
                        "video_id": vid,
                        "status": status,
                        "receipt": receipt,
                    }));
                }
                Err(e) => {
                    failed += 1;
                    results.push(json!({
                        "file": item.file,
                        "video": item.video,
                        "status": "error",
                        "error": e.to_string(),
                    }));
                    if request.stop_on_error {
                        break;
                    }
                }
            }
        }

        Ok(json!({
            "total": total,
            "imported": imported,
            "duplicates": duplicates,
            "failed": failed,
            "results": results,
        }))
    }

    pub fn refresh_source(&self, source_id: &str) -> Result<Receipt> {
        let source = self.sources.inspect(source_id)?;
        // A refresh re-reads captions or metadata into a new transcript. What a
        // video shows is read again by a new visual job, never copied into one.
        if source.modality.as_deref() == Some(VISUAL_SOURCE) {
            return Err(Error::validation(
                "Submit a new visual job to read this video's picture again",
            ));
        }
        let enriched = self.sources.is_enriched(source_id)?;
        if let Some(ref tid) = source.track_id {
            let is_fixture = source.extraction_method == "fixture";
            if is_fixture != (self.settings.youtube_provider == ProviderKind::Fixture) {
                return Err(Error::validation("Use the original caption provider"));
            }
            return self.ingest(
                &source.video_id,
                &source.origin,
                IngestArgs {
                    track_id: Some(tid),
                    enrich: enriched || (is_fixture && source.channel.is_some()),
                    chapters: Some(source.chapters),
                    refreshing: Some(source_id.to_string()),
                    ..Default::default()
                },
            );
        }
        if !enriched {
            return Err(Error::validation(
                "Re-import the original local input to refresh this source",
            ));
        }
        if self.settings.youtube_provider != ProviderKind::Youtube {
            return Err(Error::validation(
                "Metadata refresh requires the YouTube provider",
            ));
        }
        let mut meta = Provenance {
            origin: source.origin,
            channel: source.channel,
            title: source.title,
            published_at: source.published_at,
            language: source.language,
            languages: source.languages,
            extraction_method: source.extraction_method,
            track_id: source.track_id,
            model: source.model,
            model_revision: source.model_revision,
            acquisition: source.acquisition,
        };
        self.enrich_meta(&source.video_id, &mut meta)?;
        let db = self.store.connect()?;
        let mut stmt = db.prepare(
            "SELECT start,end,text,speaker,confidence,language FROM passages WHERE source_id=? ORDER BY ordinal",
        )?;
        let rows: Vec<Segment> = stmt
            .query_map([source_id], |r| {
                Ok(Segment {
                    start: r.get(0)?,
                    end: r.get(1)?,
                    text: r.get(2)?,
                    speaker: r.get(3)?,
                    confidence: r.get(4)?,
                    language: r.get(5)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        if rows.len() as i64 != source.segments {
            return Err(Error::validation("Source unavailable during refresh"));
        }
        self.store.save_with_hook(
            &source.video_id,
            rows,
            meta,
            &source.chapters,
            true,
            source.expires_at.is_none(),
            Some(source_id),
            // The passages are the same, so their quality flags follow them.
            Some(|db: &rusqlite::Connection, refreshed: &str| {
                db.execute(
                    "INSERT OR IGNORE INTO passage_flags(source_id,ordinal,flag) \
                     SELECT ?1,ordinal,flag FROM passage_flags WHERE source_id=?2",
                    rusqlite::params![refreshed, source_id],
                )?;
                Ok(())
            }),
        )
    }
}
