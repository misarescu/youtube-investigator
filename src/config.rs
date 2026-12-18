use std::collections::HashSet;
use std::env;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{Error, Result};

mod storage;
pub use storage::{RemoteRoot, STORAGE_ENV, validate_remote_key};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Youtube,
    Fixture,
}

/// Where the optional inference binding runs. `Cuda` falls back to CPU `int8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhisperDevice {
    Cpu,
    Cuda,
}

impl WhisperDevice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpProfile {
    Essential,
    Research,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextContentMode {
    Pretty,
    Compact,
    Omit,
}

/// A credential. Its `Debug` output never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for the one request that must carry it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub evidence_db: PathBuf,
    pub youtube_provider: ProviderKind,
    pub youtube_api_key: Option<Secret>,
    pub youtube_oauth_token: Option<Secret>,
    pub local_api_token: Option<Secret>,
    /// Only one of the local path and the remote root is set for each root.
    pub import_root: Option<PathBuf>,
    pub remote_import: Option<RemoteRoot>,
    pub audio_archive_root: Option<PathBuf>,
    pub whisper_model: String,
    pub semantic_model: Option<PathBuf>,
    pub notification_url: Option<String>,
    pub notification_token: Option<Secret>,

    pub max_segments: usize,
    pub max_transcript_bytes: usize,
    pub max_media_bytes: usize,
    pub max_media_seconds: u64,
    pub worker_concurrency: usize,
    pub worker_nice: i32,
    pub whisper_cpu_threads: usize,
    pub ffmpeg_threads: usize,
    pub job_cpu_seconds: u64,
    pub max_queued_jobs: usize,
    pub mcp_profile: McpProfile,
    pub mcp_text_content: TextContentMode,
    pub reader_pool_size: usize,
    pub agent_name: String,
    pub max_active_runs: usize,
    pub max_tasks_per_actor: usize,
    pub max_findings_per_actor: usize,
    pub max_reviews_per_actor: usize,
    pub max_runs_per_actor: usize,
    pub max_result_sets_per_actor: usize,
    pub max_notes_per_actor: usize,
    pub audit_calls: bool,
    pub actor_requests_per_minute: usize,
    pub job_timeout: u64,
    /// Maximum seconds for one storage transfer, independent of the job deadline.
    pub transfer_timeout: u64,
    pub job_memory_mb: u64,
    pub decode_timeout: u64,
    pub youtube_requests_per_minute: usize,
    pub youtube_cache_seconds: u64,
    pub discovery_daily_budget: i64,
    pub youtube_daily_budget: i64,
    /// Seconds one evidence read may run before it is stopped.
    pub read_timeout: u64,
    /// Operator opt-in for `transcribe_url`, which downloads audio with yt-dlp.
    pub allow_url_audio: bool,
    /// Keep downloaded URL audio under `IMPORT_ROOT/url-audio` after its job ends.
    pub keep_audio: bool,
    /// Operator opt-in for `watch_url`, which downloads one video stream with
    /// yt-dlp. Separate from `allow_url_audio`: neither implies the other.
    pub allow_url_video: bool,
    /// Keep a downloaded URL video under `MEDIA_ROOT`, by reference, after its job ends.
    pub keep_video: bool,
    /// The operator's proxy for the downloader process, as `scheme://host:port`.
    /// Nothing else uses it, and it is never stored, logged or returned.
    pub url_media_proxy: Option<Secret>,
    /// Skip non-speech audio with the Faster-Whisper voice activity filter.
    pub whisper_vad: bool,
    pub whisper_device: WhisperDevice,
    /// Length of one transcription window in seconds.
    pub chunk_seconds: u64,
    /// Audio shared by neighbouring windows in seconds.
    pub chunk_overlap_seconds: u64,
    /// Where `models fetch` installs CTranslate2 model directories.
    pub model_dir: PathBuf,
    /// Local and remote alternatives for stored media. Both unset disables visual analysis.
    pub media_root: Option<PathBuf>,
    pub remote_media: Option<RemoteRoot>,
    /// The working cache. Unset places it beside the database.
    pub media_cache_dir: Option<PathBuf>,
    /// The most the working cache may hold, counting space promised to running jobs.
    pub media_cache_max_bytes: u64,
    /// The largest video file a visual job may read. Audio keeps `max_media_bytes`.
    pub max_video_bytes: u64,
    /// URL downloads a Pacific day, audio and video together. Zero turns them off.
    pub url_media_daily_downloads: u64,
    /// Bytes URL downloads may transfer in a Pacific day. Zero turns them off.
    pub url_media_daily_bytes: u64,
    /// The most stored frames and kept media may take under `MEDIA_ROOT`.
    pub media_root_max_bytes: u64,
    /// How often the picture is sampled when no cut is detected, in milliseconds.
    pub ocr_interval_ms: u64,
    /// Recognized lines below this confidence are left out. Zero keeps every line.
    pub ocr_min_confidence: f64,
    /// Leave out lone characters of another script that the engine is unsure of.
    pub ocr_drop_stray_glyphs: bool,
    /// Processor threads the text recognition engine may use.
    pub ocr_threads: usize,
    /// Whether a read may answer with a path on this machine. Only the stdio
    /// server and the CLI turn it on, because only their caller shares this
    /// file system. It is not read from the environment.
    pub local_paths: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            evidence_db: PathBuf::from("evidence.sqlite3"),
            youtube_provider: ProviderKind::Youtube,
            youtube_api_key: None,
            youtube_oauth_token: None,
            local_api_token: None,
            import_root: None,
            remote_import: None,
            audio_archive_root: None,
            whisper_model: "./models/tiny".to_string(),
            semantic_model: None,
            notification_url: None,
            notification_token: None,
            max_segments: 100_000,
            max_transcript_bytes: 8_388_608,
            max_media_bytes: 256 * 1024 * 1024,
            max_media_seconds: 3600,
            worker_concurrency: 1,
            worker_nice: 10,
            whisper_cpu_threads: 2,
            ffmpeg_threads: 1,
            job_cpu_seconds: 0,
            max_queued_jobs: 1000,
            mcp_profile: McpProfile::Complete,
            mcp_text_content: TextContentMode::Compact,
            reader_pool_size: 4,
            agent_name: "local".to_string(),
            max_active_runs: 16,
            max_tasks_per_actor: 1_000,
            max_findings_per_actor: 10_000,
            max_reviews_per_actor: 10_000,
            max_runs_per_actor: 1_000,
            max_result_sets_per_actor: 1_000,
            max_notes_per_actor: 10_000,
            audit_calls: false,
            actor_requests_per_minute: 0,
            job_timeout: 1800,
            transfer_timeout: 3600,
            job_memory_mb: 4096,
            decode_timeout: 120,
            youtube_requests_per_minute: 30,
            youtube_cache_seconds: 300,
            discovery_daily_budget: 100,
            youtube_daily_budget: 10_000,
            read_timeout: 30,
            allow_url_audio: false,
            keep_audio: false,
            allow_url_video: false,
            keep_video: false,
            url_media_proxy: None,
            whisper_vad: true,
            whisper_device: WhisperDevice::Cpu,
            chunk_seconds: 600,
            chunk_overlap_seconds: 15,
            model_dir: PathBuf::from("models"),
            media_root: None,
            remote_media: None,
            media_cache_dir: None,
            media_cache_max_bytes: 20 * GIB,
            max_video_bytes: GIB,
            url_media_daily_downloads: 20,
            url_media_daily_bytes: 5 * GIB,
            media_root_max_bytes: 10 * GIB,
            ocr_interval_ms: 2000,
            ocr_min_confidence: 0.0,
            ocr_drop_stray_glyphs: true,
            ocr_threads: 2,
            local_paths: false,
        }
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn parse_bool(key: &str, default: bool) -> Result<bool> {
    bool_value(key, env_nonempty(key), default)
}

fn bool_value(key: &str, raw: Option<String>, default: bool) -> Result<bool> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(Error::validation(format!("Invalid boolean for {key}"))),
    }
}

fn parse_range_usize(key: &str, default: usize, min: usize, max: usize) -> Result<usize> {
    let Some(raw) = env_nonempty(key) else {
        return Ok(default);
    };
    let val: usize = raw
        .parse()
        .map_err(|_| Error::validation(format!("Invalid integer for {key}")))?;
    if !(min..=max).contains(&val) {
        return Err(Error::validation(format!("{key} out of range [{min}, {max}]")));
    }
    Ok(val)
}

fn parse_range_u64(key: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    u64_value(key, env_nonempty(key), default, min, max)
}

fn u64_value(key: &str, raw: Option<String>, default: u64, min: u64, max: u64) -> Result<u64> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let val: u64 = raw
        .parse()
        .map_err(|_| Error::validation(format!("Invalid integer for {key}")))?;
    if !(min..=max).contains(&val) {
        return Err(Error::validation(format!("{key} out of range [{min}, {max}]")));
    }
    Ok(val)
}

fn parse_range_i32(key: &str, default: i32, min: i32, max: i32) -> Result<i32> {
    let Some(raw) = env_nonempty(key) else {
        return Ok(default);
    };
    let val: i32 = raw
        .parse()
        .map_err(|_| Error::validation(format!("Invalid integer for {key}")))?;
    if !(min..=max).contains(&val) {
        return Err(Error::validation(format!("{key} out of range [{min}, {max}]")));
    }
    Ok(val)
}

pub fn validate_notification_url(raw: &str) -> Result<String> {
    let parsed = Url::parse(raw).map_err(|_| {
        Error::validation(
            "Notification destination must use HTTPS without credentials, query or fragment",
        )
    })?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.host_str().is_none()
    {
        return Err(Error::validation(
            "Notification destination must use HTTPS without credentials, query or fragment",
        ));
    }
    Ok(parsed.to_string())
}

/// What a refused `URL_MEDIA_PROXY` reports. It names the variable and never its value.
pub const URL_MEDIA_PROXY_INVALID: &str = "URL_MEDIA_PROXY must be socks5://, socks5h://, http:// or \
     https:// followed by a host and a port, with no username, password, path, query or fragment";

/// Accept the operator's proxy only as `scheme://host:port`. The value goes on
/// the downloader's command line, so nothing looser is let through.
pub fn validate_media_proxy(raw: &str) -> Result<Secret> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^(socks5h?|https?)://([A-Za-z0-9](?:[A-Za-z0-9.-]{0,251}[A-Za-z0-9])?|\[[0-9A-Fa-f:.]{2,45}\]):([0-9]{1,5})$",
        )
        .unwrap()
    });
    let invalid = || Error::validation(URL_MEDIA_PROXY_INVALID);
    let found = re.captures(raw).ok_or_else(invalid)?;
    let port: u32 = found[3].parse().map_err(|_| invalid())?;
    if !(1..=65_535).contains(&port) {
        return Err(invalid());
    }
    Ok(Secret::new(format!("{}://{}:{port}", &found[1], &found[2])))
}

/// The host and port of a validated proxy, for a reachability check.
pub fn media_proxy_address(proxy: &Secret) -> Option<(String, u16)> {
    let (_, rest) = proxy.expose().split_once("://")?;
    let (host, port) = rest.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Some((host.to_owned(), port.parse().ok()?))
}

fn agent_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_.@-]{1,128}$").unwrap())
}

impl Settings {
    pub fn from_env() -> Result<Self> {
        let mut s = Self::default();
        if let Some(p) = env_nonempty("EVIDENCE_DB") {
            s.evidence_db = PathBuf::from(p);
        }
        if let Some(p) = env_nonempty("YOUTUBE_PROVIDER") {
            s.youtube_provider = match p.as_str() {
                "youtube" => ProviderKind::Youtube,
                "fixture" => ProviderKind::Fixture,
                _ => return Err(Error::validation("YOUTUBE_PROVIDER must be youtube or fixture")),
            };
        }
        s.youtube_api_key = env_nonempty("YOUTUBE_API_KEY").map(Secret::new);
        s.youtube_oauth_token = env_nonempty("YOUTUBE_OAUTH_TOKEN").map(Secret::new);
        // An unreadable credential must never silently turn off authentication.
        s.local_api_token = match env::var("LOCAL_API_TOKEN") {
            Err(env::VarError::NotPresent) => None,
            Ok(token) if token.is_empty() => None,
            Ok(token) if token.bytes().all(|b| b.is_ascii_graphic()) => Some(Secret::new(token)),
            _ => {
                return Err(Error::validation(
                    "LOCAL_API_TOKEN must use visible ASCII without spaces",
                ));
            }
        };
        s.read_storage(storage::from_env)?;
        if let Some(m) = env_nonempty("WHISPER_MODEL") {
            s.whisper_model = m;
        }
        s.semantic_model = env_nonempty("SEMANTIC_MODEL").map(PathBuf::from);
        if let Some(u) = env_nonempty("NOTIFICATION_URL") {
            s.notification_url = Some(validate_notification_url(&u)?);
        }
        s.notification_token = env_nonempty("NOTIFICATION_TOKEN").map(Secret::new);

        s.max_segments = parse_range_usize("MAX_SEGMENTS", s.max_segments, 1, 500_000)?;
        s.max_transcript_bytes =
            parse_range_usize("MAX_TRANSCRIPT_BYTES", s.max_transcript_bytes, 1, 64 * 1024 * 1024)?;
        s.max_media_bytes =
            parse_range_usize("MAX_MEDIA_BYTES", s.max_media_bytes, 1, 2 * 1024 * 1024 * 1024)?;
        s.max_media_seconds =
            parse_range_u64("MAX_MEDIA_SECONDS", s.max_media_seconds, 1, 14_400)?;
        s.worker_concurrency =
            parse_range_usize("WORKER_CONCURRENCY", s.worker_concurrency, 1, 8)?;
        s.worker_nice = parse_range_i32("WORKER_NICE", s.worker_nice, 0, 19)?;
        s.whisper_cpu_threads =
            parse_range_usize("WHISPER_CPU_THREADS", s.whisper_cpu_threads, 1, 32)?;
        s.ffmpeg_threads = parse_range_usize("FFMPEG_THREADS", s.ffmpeg_threads, 1, 16)?;
        s.job_cpu_seconds = parse_range_u64("JOB_CPU_SECONDS", s.job_cpu_seconds, 0, 86_400)?;
        s.max_queued_jobs = parse_range_usize("MAX_QUEUED_JOBS", s.max_queued_jobs, 1, 100_000)?;

        if let Some(p) = env_nonempty("MCP_PROFILE") {
            s.mcp_profile = match p.as_str() {
                "essential" => McpProfile::Essential,
                "research" => McpProfile::Research,
                "complete" => McpProfile::Complete,
                _ => {
                    return Err(Error::validation(
                        "MCP_PROFILE must be essential, research or complete",
                    ));
                }
            };
        }
        if let Some(m) = env_nonempty("MCP_TEXT_CONTENT") {
            s.mcp_text_content = match m.as_str() {
                "pretty" => TextContentMode::Pretty,
                "compact" => TextContentMode::Compact,
                "omit" => TextContentMode::Omit,
                _ => {
                    return Err(Error::validation(
                        "MCP_TEXT_CONTENT must be pretty, compact or omit",
                    ));
                }
            };
        }
        s.reader_pool_size = parse_range_usize("READER_POOL_SIZE", s.reader_pool_size, 1, 32)?;
        if let Some(name) = env_nonempty("AGENT_NAME") {
            if !agent_re().is_match(&name) {
                return Err(Error::validation("Invalid AGENT_NAME"));
            }
            s.agent_name = name;
        }
        s.max_active_runs = parse_range_usize("MAX_ACTIVE_RUNS", s.max_active_runs, 1, 256)?;
        s.max_tasks_per_actor =
            parse_range_usize("MAX_TASKS_PER_ACTOR", s.max_tasks_per_actor, 1, 10_000)?;
        s.max_findings_per_actor =
            parse_range_usize("MAX_FINDINGS_PER_ACTOR", s.max_findings_per_actor, 1, 1_000_000)?;
        s.max_reviews_per_actor =
            parse_range_usize("MAX_REVIEWS_PER_ACTOR", s.max_reviews_per_actor, 1, 1_000_000)?;
        s.max_runs_per_actor =
            parse_range_usize("MAX_RUNS_PER_ACTOR", s.max_runs_per_actor, 1, 1_000_000)?;
        s.max_result_sets_per_actor =
            parse_range_usize("MAX_RESULT_SETS_PER_ACTOR", s.max_result_sets_per_actor, 1, 10_000)?;
        s.max_notes_per_actor =
            parse_range_usize("MAX_NOTES_PER_ACTOR", s.max_notes_per_actor, 1, 1_000_000)?;
        s.audit_calls = parse_bool("AUDIT_CALLS", s.audit_calls)?;
        s.actor_requests_per_minute =
            parse_range_usize("ACTOR_REQUESTS_PER_MINUTE", s.actor_requests_per_minute, 0, 100_000)?;
        s.job_timeout = parse_range_u64("JOB_TIMEOUT", s.job_timeout, 1, 86_400)?;
        s.job_memory_mb = parse_range_u64("JOB_MEMORY_MB", s.job_memory_mb, 128, 131_072)?;
        s.decode_timeout = parse_range_u64("DECODE_TIMEOUT", s.decode_timeout, 1, 600)?;
        s.youtube_requests_per_minute = parse_range_usize(
            "YOUTUBE_REQUESTS_PER_MINUTE",
            s.youtube_requests_per_minute,
            1,
            600,
        )?;
        s.youtube_cache_seconds =
            parse_range_u64("YOUTUBE_CACHE_SECONDS", s.youtube_cache_seconds, 0, 3600)?;
        s.discovery_daily_budget = parse_range_u64(
            "DISCOVERY_DAILY_BUDGET",
            s.discovery_daily_budget as u64,
            1,
            1_000_000,
        )? as i64;
        s.youtube_daily_budget = parse_range_u64(
            "YOUTUBE_DAILY_BUDGET",
            s.youtube_daily_budget as u64,
            1,
            1_000_000_000,
        )? as i64;
        s.read_timeout = parse_range_u64("READ_TIMEOUT", s.read_timeout, 1, 3600)?;
        s.allow_url_audio = parse_bool("ALLOW_URL_AUDIO", s.allow_url_audio)?;
        s.keep_audio = parse_bool("KEEP_AUDIO", s.keep_audio)?;
        s.allow_url_video = parse_bool("ALLOW_URL_VIDEO", s.allow_url_video)?;
        s.keep_video = parse_bool("KEEP_VIDEO", s.keep_video)?;
        s.url_media_proxy = env_nonempty("URL_MEDIA_PROXY")
            .map(|raw| validate_media_proxy(&raw))
            .transpose()?;
        s.whisper_vad = parse_bool("WHISPER_VAD", s.whisper_vad)?;
        if let Some(device) = env_nonempty("WHISPER_DEVICE") {
            s.whisper_device = match device.as_str() {
                "cpu" => WhisperDevice::Cpu,
                "cuda" => WhisperDevice::Cuda,
                _ => return Err(Error::validation("WHISPER_DEVICE must be cpu or cuda")),
            };
        }
        s.chunk_seconds = parse_range_u64("CHUNK_SECONDS", s.chunk_seconds, 30, 1800)?;
        s.chunk_overlap_seconds =
            parse_range_u64("CHUNK_OVERLAP_SECONDS", s.chunk_overlap_seconds, 0, 60)?;
        if s.chunk_overlap_seconds * 2 > s.chunk_seconds {
            return Err(Error::validation(
                "CHUNK_OVERLAP_SECONDS must be at most half of CHUNK_SECONDS",
            ));
        }
        if let Some(dir) = env_nonempty("MODEL_DIR") {
            s.model_dir = PathBuf::from(dir);
        }
        s.media_cache_dir = env_nonempty("MEDIA_CACHE_DIR").map(PathBuf::from);
        s.media_cache_max_bytes =
            parse_range_u64("MEDIA_CACHE_MAX_BYTES", s.media_cache_max_bytes, GIB, 1024 * GIB)?;
        s.max_video_bytes = parse_range_u64("MAX_VIDEO_BYTES", s.max_video_bytes, 1, 8 * GIB)?;
        s.url_media_daily_downloads =
            parse_range_u64("URL_MEDIA_DAILY_DOWNLOADS", s.url_media_daily_downloads, 0, 1000)?;
        s.url_media_daily_bytes =
            parse_range_u64("URL_MEDIA_DAILY_BYTES", s.url_media_daily_bytes, 0, 1024 * GIB)?;
        s.media_root_max_bytes =
            parse_range_u64("MEDIA_ROOT_MAX_BYTES", s.media_root_max_bytes, GIB, 1024 * GIB)?;
        if let Some(raw) = env_nonempty("OCR_INTERVAL_SECONDS") {
            let seconds: f64 = raw
                .parse()
                .map_err(|_| Error::validation("Invalid number for OCR_INTERVAL_SECONDS"))?;
            if !(0.5..=30.0).contains(&seconds) {
                return Err(Error::validation("OCR_INTERVAL_SECONDS out of range [0.5, 30]"));
            }
            s.ocr_interval_ms = (seconds * 1000.0).round() as u64;
        }
        if let Some(raw) = env_nonempty("OCR_MIN_CONFIDENCE") {
            let floor: f64 = raw
                .parse()
                .map_err(|_| Error::validation("Invalid number for OCR_MIN_CONFIDENCE"))?;
            if !(0.0..=1.0).contains(&floor) {
                return Err(Error::validation("OCR_MIN_CONFIDENCE out of range [0, 1]"));
            }
            s.ocr_min_confidence = floor;
        }
        s.ocr_drop_stray_glyphs = parse_bool("OCR_DROP_STRAY_GLYPHS", s.ocr_drop_stray_glyphs)?;
        s.ocr_threads = parse_range_usize("OCR_THREADS", s.ocr_threads, 1, 32)?;
        Ok(s)
    }

    /// Keep the v1.6 local default. Remote workspaces get a private cache per database.
    pub fn cache_dir(&self) -> PathBuf {
        self.media_cache_dir.clone().unwrap_or_else(|| {
            if self.remote_media.is_some() || self.remote_import.is_some() {
                let mut path = self.evidence_db.as_os_str().to_owned();
                path.push(".media-cache");
                return path.into();
            }
            self.evidence_db
                .parent()
                .unwrap_or_else(|| std::path::Path::new(""))
                .join("media-cache")
        })
    }

    pub fn provider_name(&self) -> &'static str {
        match self.youtube_provider {
            ProviderKind::Youtube => "youtube",
            ProviderKind::Fixture => "fixture",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Reader,
    Investigator,
    Worker,
    Reviewer,
    Administrator,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Actor {
    pub name: String,
    pub role: Role,
    #[serde(default = "default_rpm")]
    pub requests_per_minute: usize,
    pub sha256: String,
}

fn default_rpm() -> usize {
    120
}

#[derive(Debug, Clone)]
pub struct RemoteSettings {
    pub base: Settings,
    pub remote_wal: bool,
    pub remote_port: u16,
    pub remote_actors: Vec<Actor>,
}

fn sha256_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9]{64}$").unwrap())
}

impl RemoteSettings {
    pub fn from_env() -> Result<Self> {
        let mut base = Settings::from_env()?;
        let db = env_nonempty("EVIDENCE_DB")
            .ok_or_else(|| Error::validation("EVIDENCE_DB is required for remote mode"))?;
        base.evidence_db = PathBuf::from(db);
        if env_nonempty("READER_POOL_SIZE").is_none() {
            base.reader_pool_size = 8;
        }
        if env_nonempty("READ_TIMEOUT").is_none() {
            // Below the 15-second write wait, so one read cannot time out another caller's write.
            base.read_timeout = 10;
        }
        let remote_wal = parse_bool("REMOTE_WAL", false)?;
        let remote_port = parse_range_u64("REMOTE_PORT", 8765, 1024, 65535)? as u16;
        let actors_raw = env_nonempty("REMOTE_ACTORS")
            .ok_or_else(|| Error::validation("REMOTE_ACTORS is required for remote mode"))?;
        let remote_actors: Vec<Actor> = serde_json::from_str(&actors_raw)
            .map_err(|_| Error::validation("Invalid REMOTE_ACTORS JSON"))?;
        let settings = Self {
            base,
            remote_wal,
            remote_port,
            remote_actors,
        };
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.base.evidence_db.is_absolute() {
            return Err(Error::validation("Require an absolute workspace database path"));
        }
        if self.remote_actors.is_empty() || self.remote_actors.len() > 128 {
            return Err(Error::validation("REMOTE_ACTORS requires 1–128 entries"));
        }
        let mut names = HashSet::new();
        let mut keys = HashSet::new();
        for actor in &self.remote_actors {
            if !agent_re().is_match(&actor.name)
                || actor.name == "local"
                || !(1..=10_000).contains(&actor.requests_per_minute)
                || !sha256_re().is_match(&actor.sha256)
            {
                return Err(Error::validation("Invalid remote actor definition"));
            }
            names.insert(actor.name.as_str());
            keys.insert(actor.sha256.as_str());
        }
        if names.len() != self.remote_actors.len() || keys.len() != self.remote_actors.len() {
            return Err(Error::validation(
                "Require unique remote identities and keys, excluding local",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_media_proxy_is_a_scheme_a_host_and_a_port_and_nothing_else() {
        for (raw, host, port) in [
            ("socks5://proxy.example:1080", "proxy.example", 1080),
            ("socks5h://100.64.0.7:1080", "100.64.0.7", 1080),
            ("http://localhost:3128", "localhost", 3128),
            ("https://proxy-1.tail.example:443", "proxy-1.tail.example", 443),
            ("socks5h://[fd7a:115c:a1e0::1]:65535", "fd7a:115c:a1e0::1", 65535),
            ("http://a:1", "a", 1),
        ] {
            let proxy = validate_media_proxy(raw).unwrap();
            assert_eq!(proxy.expose(), raw);
            assert_eq!(media_proxy_address(&proxy), Some((host.to_owned(), port)));
            assert_eq!(format!("{proxy:?}"), "Secret(***)");
        }
        for raw in [
            "",
            "proxy.example:1080",
            "socks5h://proxy.example",
            "socks5h://proxy.example:",
            "socks5h://proxy.example:0",
            "socks5h://proxy.example:65536",
            "socks5h://proxy.example:1080/",
            "socks5h://proxy.example:1080/path",
            "socks5h://proxy.example:1080?x=1",
            "socks5h://proxy.example:1080#frag",
            "socks5h://user@proxy.example:1080",
            "socks5h://user:secret@proxy.example:1080",
            "socks5h://:1080",
            "socks4://proxy.example:1080",
            "socks5a://proxy.example:1080",
            "ftp://proxy.example:21",
            "SOCKS5H://proxy.example:1080",
            " socks5h://proxy.example:1080",
            "socks5h://proxy.example:1080 --exec id",
            "socks5h://proxy.example:1080\n--cookies x",
            "socks5h://-proxy.example:1080",
            "socks5h://proxy_example:1080",
            "--proxy=socks5h://proxy.example:1080",
            "http://proxy.example:3128,http://other.example:3128",
        ] {
            let error = validate_media_proxy(raw).unwrap_err().to_string();
            assert_eq!(error, URL_MEDIA_PROXY_INVALID, "{raw}");
            assert!(raw.is_empty() || !error.contains(raw));
        }
    }
}
