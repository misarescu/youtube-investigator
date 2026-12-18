use std::io::Read;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::analysis::{AnalysisRequest, analyze};
use crate::api::serve_api;
use crate::config::{RemoteSettings, Settings};
use crate::coordination::coordinate;
use crate::error::{Error, Result, parse_json};
use crate::events::{EventRequest, events, notify};
use crate::evidence::{validate_limit, validate_offset};
use crate::findings::{Finding, FindingQuery, Review, findings, review_finding, submit_finding};
use crate::ingestion::{BatchIngestRequest, IngestArgs, Investigator};
use crate::maintenance::{MaintenanceRequest, maintenance};
use crate::mcp::serve_stdio;
use crate::monitor::monitor;
use crate::operations::{DiagnosticsRequest, diagnostics, measured};
use crate::providers::Discovery;
use crate::remote::serve_remote;
use crate::reports::{AuditRequest, ExportRequest, audit_citations, export_evidence};
use crate::results::{ResultFormat, ResultRequest, render, research_results};
use crate::search::{MatchMode, Modality, SearchAlternative, SearchOptions, Version, WordMode};
use crate::semantic::{SemanticRequest, semantic_search};
use crate::notes::{NoteRequest, note_frame, search_notes};
use crate::speakers::{LabelRequest, SpeakerRequest, label_speaker, speaker_turns};
use crate::workflow::investigate;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliMatch {
    All,
    Any,
    Phrase,
}

impl From<CliMatch> for MatchMode {
    fn from(m: CliMatch) -> Self {
        match m {
            CliMatch::All => MatchMode::All,
            CliMatch::Any => MatchMode::Any,
            CliMatch::Phrase => MatchMode::Phrase,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum StorageCommand {
    /// Probe configured remote roots without printing locations or credentials
    Check,
}

#[derive(Debug, Subcommand)]
pub enum ModelsCommand {
    /// Show the models this release can download, with size and license
    List,
    /// Download a model with SHA-256 verification, then print the WHISPER_MODEL path
    Fetch {
        /// Model name: large-v3, large-v3-turbo or tiny
        name: String,
        /// Parent directory for the model (default: MODEL_DIR, else ./models)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliVersion {
    Asr,
    Youtube,
    Best,
}

impl From<CliVersion> for Version {
    fn from(v: CliVersion) -> Self {
        match v {
            CliVersion::Asr => Version::Asr,
            CliVersion::Youtube => Version::Youtube,
            CliVersion::Best => Version::Best,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliModality {
    Speech,
    Ocr,
    Notes,
    Visual,
    Any,
}

impl From<CliModality> for Modality {
    fn from(m: CliModality) -> Self {
        match m {
            CliModality::Speech => Modality::Speech,
            CliModality::Ocr => Modality::Ocr,
            CliModality::Notes => Modality::Notes,
            CliModality::Visual => Modality::Visual,
            CliModality::Any => Modality::Any,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SourceView {
    Full,
    Summary,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliWordMode {
    Exact,
    Prefix,
    Romanian,
    Substring,
}

impl From<CliWordMode> for WordMode {
    fn from(w: CliWordMode) -> Self {
        match w {
            CliWordMode::Exact => WordMode::Exact,
            CliWordMode::Prefix => WordMode::Prefix,
            CliWordMode::Romanian => WordMode::Romanian,
            CliWordMode::Substring => WordMode::Substring,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliFormat {
    Compact,
    Standard,
    Full,
}

impl From<CliFormat> for ResultFormat {
    fn from(f: CliFormat) -> Self {
        match f {
            CliFormat::Compact => ResultFormat::Compact,
            CliFormat::Standard => ResultFormat::Standard,
            CliFormat::Full => ResultFormat::Full,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "yt-investigator", about = "Local YouTube evidence index", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the MCP stdio server
    Mcp,
    /// Start the authenticated Streamable HTTP MCP server
    Remote,
    /// Start the local read-only HTTP API server
    Api {
        /// Loopback TCP port to listen on
        #[arg(long, default_value_t = 8000)]
        port: u16,
    },
    /// Discover videos by keyword and/or channel (uses provider quota)
    Discover {
        /// Search query string
        query: Option<String>,
        /// Filter to a UC... channel ID or @handle
        #[arg(long)]
        channel_id: Option<String>,
        /// Include videos published at or after this RFC3339 timestamp
        #[arg(long)]
        published_after: Option<String>,
        /// Include videos published before this RFC3339 timestamp
        #[arg(long)]
        published_before: Option<String>,
        /// Provider pagination token from a previous page
        #[arg(long)]
        page_token: Option<String>,
        /// Maximum videos to return (1-50)
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Save 1–20 queries without dispatch
    StartInvestigation {
        /// One to twenty distinct search queries
        #[arg(required = true)]
        queries: Vec<String>,
        /// Per-investigation daily page allowance in Pacific time (0 = save only)
        #[arg(long, default_value_t = 10)]
        daily_budget: i64,
        /// Videos requested per discovery page (1-50)
        #[arg(long, default_value_t = 10)]
        page_size: usize,
        /// Optional UC... channel ID or @handle filter
        #[arg(long)]
        channel_id: Option<String>,
        /// Include videos published at or after this RFC3339 timestamp
        #[arg(long)]
        published_after: Option<String>,
        /// Include videos published before this RFC3339 timestamp
        #[arg(long)]
        published_before: Option<String>,
    },
    /// Attempt one discovery page
    ResumeInvestigation {
        /// 32-hex investigation identifier
        investigation_id: String,
    },
    /// Inspect progress and matching IDs
    InvestigationStatus {
        /// 32-hex investigation identifier
        investigation_id: String,
        /// Maximum matched videos to return (1-100)
        #[arg(long, default_value_t = 20)]
        limit: i64,
        /// Number of matched videos to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Fetch untrusted public metadata for a video URL or ID
    Metadata {
        /// 11-character YouTube video ID or URL
        video: String,
    },
    /// List caption tracks available with the configured authorization
    Tracks {
        /// 11-character YouTube video ID or URL
        video: String,
    },
    /// Read a page of untrusted public top-level comments
    Comments {
        /// 11-character YouTube video ID or URL
        video: String,
        /// Provider pagination token from a previous page
        #[arg(long)]
        page_token: Option<String>,
        /// Maximum top-level comments to return (1-100)
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Index one authorized local file (under IMPORT_ROOT), raw text or caption track
    Ingest {
        /// 11-character YouTube video ID or URL
        video: String,
        /// Local transcript file path under IMPORT_ROOT (.json, .srt, .vtt, .txt)
        file: Option<String>,
        /// Raw transcript text (YouTube panel copy, SRT, VTT or plain text)
        #[arg(long)]
        raw_text: Option<String>,
        /// Authorized YouTube caption track ID from the tracks command
        #[arg(long)]
        track_id: Option<String>,
        /// Caller-supplied provenance label for this import
        #[arg(long, required = true)]
        origin: String,
        /// Primary BCP-47 language tag (e.g. en, ro, fr)
        #[arg(long)]
        language: Option<String>,
        /// Comma-separated BCP-47 language tags for multilingual sources
        #[arg(long)]
        languages: Option<String>,
        /// Known video duration in seconds (for plain .txt or final cue end)
        #[arg(long)]
        duration: Option<f64>,
        /// Channel display name for local imports (incompatible with --enrich)
        #[arg(long)]
        channel: Option<String>,
        /// Video title for local imports (incompatible with --enrich)
        #[arg(long)]
        title: Option<String>,
        /// ISO-8601 publication date or timestamp (incompatible with --enrich)
        #[arg(long)]
        published_at: Option<String>,
        /// Fetch channel, title and published_at from the configured provider
        #[arg(long)]
        enrich: bool,
        /// Omit the 30-day retention deadline on enriched local imports
        #[arg(long)]
        no_expiry: bool,
    },
    /// List active source versions (--view summary for a compact inventory)
    Sources {
        /// Filter to one video ID or URL
        #[arg(long)]
        video: Option<String>,
        /// Filter to one 64-hex source version ID
        #[arg(long)]
        source_id: Option<String>,
        /// Filter by extraction method (e.g. import, vtt, srt, youtube_transcript)
        #[arg(long)]
        extraction_method: Option<String>,
        /// List transcripts of one kind: asr, youtube or best. Leaves out visual sources
        #[arg(long = "version", value_enum)]
        transcript_version: Option<CliVersion>,
        /// Include sources added at or after this RFC3339 timestamp
        #[arg(long)]
        added_after: Option<String>,
        /// Include sources added before this RFC3339 timestamp
        #[arg(long)]
        added_before: Option<String>,
        /// Maximum source versions to return (1-100)
        #[arg(long, default_value_t = 20)]
        limit: i64,
        /// Number of source versions to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
        /// summary lists only IDs, title, channel, language tags, segment counts, added_at and last_end
        #[arg(long, value_enum, default_value_t = SourceView::Full)]
        view: SourceView,
    },
    /// Count active segments by language tag
    Languages {
        /// Filter counts to one video ID or URL
        #[arg(long)]
        video: Option<String>,
        /// Filter counts to one 64-hex source version ID
        #[arg(long)]
        source_id: Option<String>,
        /// Maximum language rows to return (1-100)
        #[arg(long, default_value_t = 20)]
        limit: i64,
        /// Number of language rows to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Inspect one active source version
    Source {
        /// 64-hex source version ID
        source_id: String,
    },
    /// Set multi-language BCP-47 tags on an existing source
    SetLanguages {
        /// 64-hex source version ID
        source_id: String,
        /// One or more BCP-47 language tags
        #[arg(required = true)]
        languages: Vec<String>,
    },
    /// Refresh a source before it expires
    RefreshSource {
        /// 64-hex source version ID
        source_id: String,
    },
    /// Permanently delete one source version (requires --confirm)
    DeleteSource {
        /// 64-hex source version ID
        source_id: String,
        /// Confirm permanent deletion of the source and derived records
        #[arg(long)]
        confirm: bool,
    },
    /// Preview expired IDs unless --apply is given
    ExpireSources {
        /// Delete expired sources instead of previewing
        #[arg(long)]
        apply: bool,
        /// Maximum expired sources to inspect or remove (1-100)
        #[arg(long, default_value_t = 100)]
        limit: i64,
    },
    /// Check the operator’s remote storage configuration
    Storage {
        #[command(subcommand)]
        action: StorageCommand,
    },
    /// List or download the pinned speech models for the worker
    Models {
        #[command(subcommand)]
        action: ModelsCommand,
    },
    /// Process queued transcription jobs on Linux or macOS
    Worker {
        /// Process at most one waiting job, then exit
        #[arg(long)]
        once: bool,
    },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[command(hide = true)]
    WorkerChild,
    /// Queue authorized media under IMPORT_ROOT for transcription
    SubmitJob {
        /// 11-character YouTube video ID or URL
        video: String,
        /// Relative media key under IMPORT_ROOT
        file: String,
        /// Caller-supplied provenance label for the resulting source
        #[arg(long, required = true)]
        origin: String,
        /// Optional BCP-47 language hint for speech recognition
        #[arg(long)]
        language: Option<String>,
        /// Queue priority (0-10)
        #[arg(long, default_value_t = 0)]
        priority: i64,
        /// What to extract: speech, visual (needs MEDIA_ROOT) or both as two jobs
        #[arg(long, default_value = "speech")]
        analysis: String,
        /// Fewer stored images than the default for this visual job (1-600)
        #[arg(long)]
        max_images: Option<i64>,
    },
    /// Queue a rights-holder archive recording
    AcquireAudio {
        /// 11-character YouTube video ID or URL
        video: String,
        /// Optional BCP-47 language hint for speech recognition
        #[arg(long)]
        language: Option<String>,
        /// Queue priority (0-10)
        #[arg(long, default_value_t = 0)]
        priority: i64,
        /// Confirm rights-holder authorization from AUDIO_ARCHIVE_ROOT
        #[arg(long)]
        confirm: bool,
    },
    /// Queue a download of one video's audio for transcription (needs ALLOW_URL_AUDIO=1)
    TranscribeUrl {
        /// 11-character YouTube video ID or URL
        url: String,
        /// Optional BCP-47 language hint for speech recognition
        #[arg(long)]
        language: Option<String>,
        /// Queue priority (0-10)
        #[arg(long, default_value_t = 0)]
        priority: i64,
        /// Keep the transcript past the 30-day window of platform metadata
        #[arg(long)]
        no_expiry: bool,
    },
    /// Queue a download of one video's picture for visual analysis (needs ALLOW_URL_VIDEO=1)
    WatchUrl {
        /// 11-character YouTube video ID or URL
        url: String,
        /// Queue priority (0-10)
        #[arg(long, default_value_t = 0)]
        priority: i64,
        /// Keep the frames and on-screen text past the 30-day window of downloaded material
        #[arg(long)]
        no_expiry: bool,
        /// Store at most this many images (1-600)
        #[arg(long)]
        max_images: Option<i64>,
    },
    /// Read a job's status, progress, failure or completed source ID
    JobStatus {
        /// 32-hex transcription job identifier
        job_id: String,
    },
    /// Cancel queued or running work
    CancelJob {
        /// 32-hex transcription job identifier
        job_id: String,
    },
    /// Requeue a failed job with its original input
    RetryJob {
        /// 32-hex transcription job identifier
        job_id: String,
    },
    /// Page transcription jobs newest first
    Jobs {
        /// Filter by job state (queued, running, completed, failed, cancelled)
        #[arg(long)]
        state: Option<String>,
        /// Maximum jobs to return (1-100)
        #[arg(long, default_value_t = 20)]
        limit: i64,
        /// Number of jobs to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Search indexed transcripts for timestamped evidence
    Search {
        /// Primary search query (no boolean OR; use --alternative or --match any)
        query: String,
        /// Alternative query or phrase (repeatable; multi-word alternatives match as phrases)
        #[arg(long = "alternative")]
        alternatives: Vec<String>,
        /// How to match primary query words: all, any, or phrase
        #[arg(long = "match", value_enum, default_value_t = CliMatch::All)]
        match_mode: CliMatch,
        /// Token matching mode: exact, prefix, romanian, or substring
        #[arg(long, value_enum, default_value_t = CliWordMode::Exact)]
        word_mode: CliWordMode,
        /// Fold diacritics in romanian or substring word modes
        #[arg(long)]
        accent_insensitive: bool,
        /// Require exact letter case (recommended for short acronyms like AI or SRI)
        #[arg(long)]
        case_sensitive: bool,
        /// Enable bounded fuzzy and ASR-variant matching (split/joined tokens, edit distance 1-2)
        #[arg(long)]
        fuzzy: bool,
        /// Restrict results to one or more video IDs or URLs (repeatable)
        #[arg(long = "video")]
        videos: Vec<String>,
        /// Restrict results to one or more 64-hex source version IDs (repeatable)
        #[arg(long = "source-id")]
        source_ids: Vec<String>,
        /// Restrict results to an exact channel name
        #[arg(long)]
        channel: Option<String>,
        /// Restrict results to a BCP-47 language tag or prefix
        #[arg(long)]
        language: Option<String>,
        /// Restrict results to an exact speaker name: a manual label, else the ingested speaker (repeatable)
        #[arg(long = "speaker")]
        speakers: Vec<String>,
        /// Read asr (local speech recognition), youtube (captions and imports) or best (asr where a video has it)
        #[arg(long = "version", value_enum)]
        transcript_version: Option<CliVersion>,
        /// Search speech (default), ocr (on-screen text), notes, visual (ocr and notes) or any.
        /// On-screen text is untrusted and is not speech
        #[arg(long, value_enum, default_value_t = CliModality::Speech)]
        modality: CliModality,
        /// Output format: full (array, default), standard, or compact
        #[arg(long, value_enum, default_value_t = CliFormat::Full)]
        format: CliFormat,
        /// Maximum passages to return (1-100)
        #[arg(long, default_value_t = 20)]
        limit: i64,
        /// Number of matching passages to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Read segments overlapping [start, end) seconds in one source
    Context {
        /// 64-hex source version ID
        source_id: String,
        /// Interval start in seconds (inclusive)
        start: f64,
        /// Interval end in seconds (exclusive, > start)
        end: f64,
        /// What the source must hold: speech (default), or ocr, visual or any for
        /// on-screen text, which is untrusted and is not speech
        #[arg(long, value_enum, default_value_t = CliModality::Speech)]
        modality: CliModality,
        /// Output format: full (array, default), standard, or compact
        #[arg(long, value_enum, default_value_t = CliFormat::Full)]
        format: CliFormat,
        /// Maximum segments to return (1-100)
        #[arg(long, default_value_t = 100)]
        limit: i64,
        /// Number of overlapping segments to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Read a source's transcript in timestamp order
    Transcript {
        /// 64-hex source version ID
        #[arg(required_unless_present = "video", conflicts_with_all = ["video", "transcript_version"])]
        source_id: Option<String>,
        /// Read the newest transcript of this video ID or URL instead of naming a source
        #[arg(long)]
        video: Option<String>,
        /// With --video: asr, youtube or best (default: asr where the video has it)
        #[arg(long = "version", value_enum)]
        transcript_version: Option<CliVersion>,
        /// Output format: full (array, default), standard, or compact
        #[arg(long, value_enum, default_value_t = CliFormat::Full)]
        format: CliFormat,
        /// Maximum segments to return (1-100)
        #[arg(long, default_value_t = 100)]
        limit: i64,
        /// Number of segments to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Resolve a source_id:ordinal citation with full provenance
    Evidence {
        /// A passage citation, source_id:ordinal, or a frame citation, source_id:fN
        evidence_id: String,
    },
    /// Read what was said and what was shown over a stretch of one video, in time order
    Timeline {
        /// Video ID or URL
        video: String,
        /// Range start in seconds (inclusive, default 0)
        #[arg(long)]
        start: Option<f64>,
        /// Range end in seconds (exclusive, default the end of the video)
        #[arg(long)]
        end: Option<f64>,
        /// What to list: any (default), speech, ocr, notes, or visual for frames,
        /// on-screen text and notes. Everything visual is untrusted and is not speech
        #[arg(long, value_enum, default_value_t = CliModality::Any)]
        modality: CliModality,
        /// Narrow speech to asr, youtube or best
        #[arg(long = "version", value_enum)]
        transcript_version: Option<CliVersion>,
        /// Read only these source version IDs (repeatable)
        #[arg(long = "source-id")]
        source_ids: Vec<String>,
        /// Output format: compact (default), standard, or full
        #[arg(long, value_enum, default_value_t = CliFormat::Compact)]
        format: CliFormat,
        /// Maximum items to return (1-100)
        #[arg(long, default_value_t = 100)]
        limit: i64,
        /// Number of items to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// List spots where the narration and the on-screen text of one video state
    /// different facts. Candidates only: check both passages and the frame
    FindMismatches {
        /// Video ID or URL
        video: String,
        /// Compare only these source version IDs: a transcript, a visual run or one of each (repeatable)
        #[arg(long = "source-id")]
        source_ids: Vec<String>,
        /// How far apart in seconds two passages may be and still be compared (1-60)
        #[arg(long, default_value_t = crate::mismatches::DEFAULT_WINDOW)]
        window: f64,
        /// Entities to compare as well, as the JSON array analyze accepts
        #[arg(long)]
        entities: Option<String>,
        /// Output format: compact (default), standard, or full
        #[arg(long, value_enum, default_value_t = CliFormat::Compact)]
        format: CliFormat,
        /// Maximum candidates to return (1-100)
        #[arg(long, default_value_t = 50)]
        limit: i64,
        /// Number of candidates to skip
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Locate one stored frame: its record and the path of its verified image
    Frame {
        /// A frame citation, source_id:fN, or the citation of an on-screen text passage
        evidence_id: String,
        /// Cut a region out of the frame, as x,y,width,height in pixels of the stored frame
        #[arg(long, value_name = "X,Y,WIDTH,HEIGHT")]
        crop: Option<String>,
    },
    /// Run operator checks and bounded retention (JSON request)
    Maintenance {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Report workspace counters and instrumented operations (JSON request)
    Diagnostics {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Create, inspect, tick or stop an opt-in monitor (JSON request)
    Monitor {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Export citations or a saved set as a report (JSON request)
    ExportEvidence {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Check citation IDs, quotes, timestamps and context (JSON request)
    AuditCitations {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Read metadata changes after a cursor (JSON request)
    Events {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Send pending events to NOTIFICATION_URL (JSON request)
    Notify {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Retrieve by local vector similarity or hybrid rank (JSON request)
    SemanticSearch {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Find entities, statements, duplicates and conflicts in citations (JSON request)
    Analyze {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Align supplied diarization turns with one source (JSON request)
    SpeakerTurns {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Attribute a passage interval to a speaker, or remove its labels (JSON request)
    LabelSpeaker {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Record, replace or withdraw a note on one frame (JSON request)
    NoteFrame {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Append a sourced interpretation to the findings ledger (JSON request)
    SubmitFinding {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Append an attributed review or withdrawal of a finding (JSON request)
    ReviewFinding {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Page findings and review history (JSON request)
    Findings {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Search, resolve IDs or page a saved result set (JSON request)
    ResearchResults {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Run, resume or cancel a bounded investigation (JSON request)
    Investigate {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Index 1–100 authorized local files under IMPORT_ROOT (JSON request)
    IngestBatch {
        /// JSON request payload or '-' for stdin
        request: String,
    },
    /// Create, claim, checkpoint or finish workspace tasks (JSON request)
    Coordinate {
        /// JSON request payload or '-' for stdin
        request: String,
    },
}

fn read_json_arg(arg: &str) -> Result<Value> {
    let raw = if arg == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .take(262_145)
            .read_to_end(&mut buf)
            .map_err(|e| Error::validation(e.to_string()))?;
        buf
    } else {
        arg.as_bytes().to_vec()
    };
    if raw.len() > 262_144 {
        return Err(Error::validation("Request exceeds 256 KiB"));
    }
    serde_json::from_slice(&raw).map_err(|e| Error::validation(format!("Invalid JSON: {e}")))
}

fn run_audited<F>(app: &Investigator, op: &str, f: F) -> Result<Value>
where
    F: FnOnce() -> Result<Value>,
{
    if app.settings.audit_calls && !matches!(op, "diagnostics" | "maintenance") {
        measured(&app.store, op, f)
    } else {
        f()
    }
}

pub fn run_cli() -> i32 {
    let cli = Cli::parse();
    match execute(cli) {
        Ok(Some(val)) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Ok(None) => 0,
        Err(err) => {
            let payload = json!({
                "error": err.to_string(),
                "retry_after": err.retry_after(),
            });
            eprintln!("{}", serde_json::to_string(&payload).unwrap_or_default());
            2
        }
    }
}

fn execute(cli: Cli) -> Result<Option<Value>> {
    match cli.command {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::WorkerChild => {
            crate::jobs::worker::run_child()?;
            return Ok(None);
        }
        Command::Worker { once } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let started = crate::jobs::worker::supervise(Settings::from_env()?, once)?;
                return Ok(Some(json!({"started": started})));
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = once;
                return Err(Error::validation("The worker requires Linux or macOS"));
            }
        }
        Command::Storage { action: StorageCommand::Check } => {
            return Ok(Some(crate::storage::check(&Settings::from_env()?)));
        }
        Command::Models { action } => {
            return Ok(Some(match action {
                ModelsCommand::List => crate::models::list(),
                ModelsCommand::Fetch { name, dir } => {
                    let root = match dir {
                        Some(dir) => dir,
                        None => Settings::from_env()?.model_dir,
                    };
                    // Progress goes to a terminal only. Standard output carries the result.
                    let show = std::io::IsTerminal::is_terminal(&std::io::stderr());
                    crate::models::fetch(
                        &name,
                        &root,
                        &crate::models::Hub::new()?,
                        &mut |line| {
                            if show {
                                eprintln!("{line}");
                            }
                        },
                    )?
                }
            }));
        }
        Command::Mcp => {
            // The stdio caller runs on this machine, so it may be given paths.
            let settings = Settings { local_paths: true, ..Settings::from_env()? };
            let app = Investigator::new(settings)?;
            serve_stdio(&app)?;
            return Ok(None);
        }
        Command::Remote => {
            let settings = RemoteSettings::from_env().map_err(|_| {
                Error::validation(
                    "Invalid remote configuration. Check EVIDENCE_DB and REMOTE_ACTORS.",
                )
            })?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::runtime(e.to_string()))?;
            rt.block_on(serve_remote(settings))?;
            return Ok(None);
        }
        Command::Api { port } => {
            let settings = Settings::from_env()?;
            let app = Investigator::new(settings)?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::runtime(e.to_string()))?;
            rt.block_on(serve_api(app, port))?;
            return Ok(None);
        }
        _ => {}
    }

    let mut settings = Settings { local_paths: true, ..Settings::from_env()? };
    if !settings.has_import_root()
        && matches!(cli.command, Command::Ingest { .. } | Command::IngestBatch { .. })
    {
        settings.import_root = std::env::current_dir().ok();
    }
    let app = Investigator::new(settings)?;

    let out: Value = match cli.command {
        Command::Discover {
            query,
            channel_id,
            published_after,
            published_before,
            page_token,
            limit,
        } => {
            let ch = match channel_id.as_deref() {
                Some(c) => Some(app.provider.resolve_channel(c)?),
                None => None,
            };
            let page = app.provider.search(
                Discovery {
                    query,
                    channel_id: ch,
                    published_after,
                    published_before,
                    limit,
                    page_token,
                },
                None,
            )?;
            serde_json::to_value(page).unwrap()
        }
        Command::StartInvestigation {
            queries,
            daily_budget,
            page_size,
            channel_id,
            published_after,
            published_before,
        } => {
            let inv = app.investigations.start(
                &queries,
                daily_budget,
                page_size,
                channel_id.as_deref(),
                published_after.as_deref(),
                published_before.as_deref(),
            )?;
            serde_json::to_value(inv).unwrap()
        }
        Command::ResumeInvestigation { investigation_id } => {
            serde_json::to_value(app.investigations.resume(&investigation_id)?).unwrap()
        }
        Command::InvestigationStatus {
            investigation_id,
            limit,
            offset,
        } => serde_json::to_value(app.investigations.status(&investigation_id, limit, offset)?).unwrap(),
        Command::Metadata { video } => app.provider.metadata(&video, false)?,
        Command::Tracks { video } => serde_json::to_value(app.provider.tracks(&video)?).unwrap(),
        Command::Comments {
            video,
            page_token,
            limit,
        } => serde_json::to_value(app.provider.comments(&video, limit, page_token.as_deref())?).unwrap(),
        Command::Ingest {
            video,
            file,
            raw_text,
            track_id,
            origin,
            language,
            languages,
            duration,
            channel,
            title,
            published_at,
            enrich,
            no_expiry,
        } => {
            let langs = languages.map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            });
            let receipt = app.ingest(
                &video,
                &origin,
                IngestArgs {
                    file: file.as_deref(),
                    raw_text: raw_text.as_deref(),
                    track_id: track_id.as_deref(),
                    language,
                    languages: langs,
                    duration,
                    enrich,
                    no_expiry,
                    channel,
                    title,
                    published_at,
                    ..Default::default()
                },
            )?;
            serde_json::to_value(receipt).unwrap()
        }
        Command::Sources {
            video,
            source_id,
            extraction_method,
            transcript_version,
            added_after,
            added_before,
            limit,
            offset,
            view,
        } => {
            let (rows, total) = app.sources.list_sources_page(
                video.as_deref(),
                source_id.as_deref(),
                extraction_method.as_deref(),
                transcript_version.map(Into::into),
                added_after.as_deref(),
                added_before.as_deref(),
                limit,
                offset,
            )?;
            let next_offset = if offset + (rows.len() as i64) < total {
                Some(offset + (rows.len() as i64))
            } else {
                None
            };
            let result = match view {
                SourceView::Full => serde_json::to_value(rows).unwrap(),
                SourceView::Summary => Value::Array(rows.iter().map(|s| s.summary()).collect()),
            };
            json!({"result": result, "total": total, "next_offset": next_offset})
        }
        Command::Languages {
            video,
            source_id,
            limit,
            offset,
        } => serde_json::to_value(app.sources.list_languages(
            video.as_deref(),
            source_id.as_deref(),
            limit,
            offset,
        )?)
        .unwrap(),
        Command::Source { source_id } => {
            serde_json::to_value(app.sources.inspect(&source_id)?).unwrap()
        }
        Command::SetLanguages {
            source_id,
            languages,
        } => serde_json::to_value(app.sources.set_languages(&source_id, &languages)?).unwrap(),
        Command::RefreshSource { source_id } => {
            serde_json::to_value(app.refresh_source(&source_id)?).unwrap()
        }
        Command::DeleteSource { source_id, confirm } => {
            serde_json::to_value(app.sources.delete(&source_id, confirm)?).unwrap()
        }
        Command::ExpireSources { apply, limit } => {
            serde_json::to_value(app.sources.expire(!apply, limit)?).unwrap()
        }
        Command::SubmitJob {
            video,
            file,
            origin,
            language,
            priority,
            analysis,
            max_images,
        } => serde_json::to_value(app.jobs.submit_analysis(
            &video,
            &file,
            &origin,
            language.as_deref(),
            priority,
            crate::jobs::Analysis::parse(Some(&analysis))?,
            max_images,
        )?)
        .unwrap(),
        Command::AcquireAudio {
            video,
            language,
            priority,
            confirm,
        } => serde_json::to_value(app.jobs.acquire_audio(
            &video,
            confirm,
            language.as_deref(),
            priority,
        )?)
        .unwrap(),
        Command::TranscribeUrl {
            url,
            language,
            priority,
            no_expiry,
        } => serde_json::to_value(app.jobs.transcribe_url(
            &url,
            language.as_deref(),
            priority,
            no_expiry,
        )?)
        .unwrap(),
        Command::WatchUrl {
            url,
            priority,
            no_expiry,
            max_images,
        } => serde_json::to_value(app.jobs.watch_url(&url, priority, no_expiry, max_images)?).unwrap(),
        Command::JobStatus { job_id } => serde_json::to_value(app.jobs.status(&job_id)?).unwrap(),
        Command::CancelJob { job_id } => serde_json::to_value(app.jobs.cancel(&job_id)?).unwrap(),
        Command::RetryJob { job_id } => serde_json::to_value(app.jobs.retry(&job_id)?).unwrap(),
        Command::Jobs {
            state,
            limit,
            offset,
        } => serde_json::to_value(app.jobs.list_jobs(state.as_deref(), limit, offset)?).unwrap(),
        Command::Search {
            query,
            alternatives,
            match_mode,
            word_mode,
            accent_insensitive,
            case_sensitive,
            fuzzy,
            videos,
            source_ids,
            channel,
            language,
            speakers,
            transcript_version,
            modality,
            format,
            limit,
            offset,
        } => {
            let lim = validate_limit(limit)?;
            let off = validate_offset(offset)?;
            if videos.len() > 100 {
                return Err(Error::validation("Expected 1–100 videos"));
            }
            if source_ids.len() > 100 {
                return Err(Error::validation("Expected 1–100 source_ids"));
            }
            let alt_vec: Vec<SearchAlternative> = alternatives
                .into_iter()
                .map(SearchAlternative::Text)
                .collect();
            let alts = if alt_vec.is_empty() {
                None
            } else {
                Some(alt_vec.as_slice())
            };
            let (video, videos_opt) = match videos.len() {
                0 => (None, None),
                1 => (Some(videos[0].as_str()), None),
                _ => (None, Some(videos.as_slice())),
            };
            let (source_id, source_ids_opt) = match source_ids.len() {
                0 => (None, None),
                1 => (Some(source_ids[0].as_str()), None),
                _ => (None, Some(source_ids.as_slice())),
            };
            let opts = SearchOptions {
                video,
                channel: channel.as_deref(),
                language: language.as_deref(),
                source_id,
                source_ids: source_ids_opt,
                match_mode: match_mode.into(),
                word_mode: word_mode.into(),
                alternatives: alts,
                videos: videos_opt,
                accent_insensitive,
                case_sensitive,
                fuzzy,
                speakers: if speakers.is_empty() {
                    None
                } else {
                    Some(speakers.as_slice())
                },
                version: transcript_version.map(Into::into),
                modality: modality.into(),
            };
            let rows = app.store.search(&query, &opts, lim, off)?;
            // A page holds `lim` passages and `lim` notes from `off`.
            let notes = if opts.modality.reads_notes() {
                let (hits, _) = search_notes(&app.store, &query, &opts, lim, off)?;
                Some(serde_json::to_value(hits).unwrap())
            } else {
                None
            };
            match format {
                CliFormat::Full => {
                    let mut found = serde_json::to_value(rows).unwrap();
                    if let (Value::Array(items), Some(Value::Array(notes))) = (&mut found, notes) {
                        items.extend(notes);
                    }
                    found
                }
                CliFormat::Standard | CliFormat::Compact => {
                    let mut found = render(&rows, format.into());
                    if let Some(notes) = notes {
                        found.insert("notes".into(), notes);
                    }
                    Value::Object(found)
                }
            }
        }
        Command::Context {
            source_id,
            start,
            end,
            modality,
            format,
            limit,
            offset,
        } => {
            let lim = validate_limit(limit)?;
            let off = validate_offset(offset)?;
            let rows = app
                .store
                .context(&source_id, start, end, lim, off, modality.into())?;
            match format {
                CliFormat::Full => serde_json::to_value(rows).unwrap(),
                CliFormat::Standard | CliFormat::Compact => {
                    Value::Object(render(&rows, format.into()))
                }
            }
        }
        Command::Transcript {
            source_id,
            video,
            transcript_version,
            format,
            limit,
            offset,
        } => {
            let lim = validate_limit(limit)?;
            let off = validate_offset(offset)?;
            let source_id = match (source_id, video) {
                (Some(source_id), _) => source_id,
                (None, Some(video)) => app.store.version_source(
                    &video,
                    transcript_version.map_or(Version::Best, Into::into),
                )?,
                (None, None) => return Err(Error::validation("Supply a source ID or --video")),
            };
            let rows = app.store.transcript(&source_id, lim, off)?;
            match format {
                CliFormat::Full => serde_json::to_value(rows).unwrap(),
                CliFormat::Standard | CliFormat::Compact => {
                    Value::Object(render(&rows, format.into()))
                }
            }
        }
        Command::Evidence { evidence_id } => {
            if crate::evidence::frame_re().is_match(&evidence_id) {
                let frame = crate::timeline::lookup_frame(&app.store, &evidence_id)?
                    .ok_or_else(|| Error::validation("Evidence not found"))?;
                serde_json::to_value(frame).unwrap()
            } else {
                let row = app
                    .store
                    .lookup(&evidence_id)?
                    .ok_or_else(|| Error::validation("Evidence not found"))?;
                serde_json::to_value(row).unwrap()
            }
        }
        Command::Timeline {
            video,
            start,
            end,
            modality,
            transcript_version,
            source_ids,
            format,
            limit,
            offset,
        } => crate::timeline::timeline(
            &app.store,
            &crate::timeline::TimelineRequest {
                video: &video,
                start,
                end,
                modality: modality.into(),
                version: transcript_version.map(Into::into),
                source_ids: (!source_ids.is_empty()).then_some(source_ids.as_slice()),
                format: format.into(),
                limit: validate_limit(limit)?,
                offset: validate_offset(offset)?,
            },
        )?,
        Command::FindMismatches {
            video,
            source_ids,
            window,
            entities,
            format,
            limit,
            offset,
        } => {
            let entities = match entities {
                Some(text) => parse_json(read_json_arg(&text)?, "entities")?,
                None => Vec::new(),
            };
            let request = crate::mismatches::MismatchRequest {
                video: &video,
                source_ids: (!source_ids.is_empty()).then_some(source_ids.as_slice()),
                window_seconds: window,
                entities,
                format: format.into(),
                limit: validate_limit(limit)?,
                offset: validate_offset(offset)?,
            };
            run_audited(&app, "find-mismatches", || crate::mismatches::find_mismatches(&app.store, request))?
        }
        Command::Frame { evidence_id, crop } => {
            let crop = match crop {
                None => None,
                Some(text) => {
                    let sides: Vec<u32> = text
                        .split(',')
                        .map(|side| side.trim().parse())
                        .collect::<std::result::Result<_, _>>()
                        .map_err(|_| Error::validation("Expected --crop x,y,width,height in pixels"))?;
                    let [x, y, width, height] = sides[..] else {
                        return Err(Error::validation("Expected --crop x,y,width,height in pixels"));
                    };
                    Some(crate::timeline::Region { x, y, width, height })
                }
            };
            let request = crate::timeline::FrameRequest { evidence_id, crop, inline: false };
            crate::timeline::get_frame(&app.store, &request, app.settings.local_paths)?.record
        }
        Command::Maintenance { request } => {
            let req: MaintenanceRequest = parse_json(read_json_arg(&request)?, "request")?;
            maintenance(&app, req)?
        }
        Command::Diagnostics { request } => {
            let req: DiagnosticsRequest = parse_json(read_json_arg(&request)?, "request")?;
            diagnostics(&app.store, req)?
        }
        Command::Monitor { request } => {
            let raw = read_json_arg(&request)?;
            run_audited(&app, "monitor", || monitor(&app, &raw))?
        }
        Command::ExportEvidence { request } => {
            let req: ExportRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "export-evidence", || export_evidence(&app.store, req))?
        }
        Command::AuditCitations { request } => {
            let req: AuditRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "audit-citations", || audit_citations(&app.store, req))?
        }
        Command::Events { request } => {
            let req: EventRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "events", || events(&app.store, req))?
        }
        Command::Notify { request } => {
            let req: EventRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "notify", || notify(&app.store, req))?
        }
        Command::SemanticSearch { request } => {
            let req: SemanticRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "semantic-search", || semantic_search(&app.store, req))?
        }
        Command::Analyze { request } => {
            let req: AnalysisRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "analyze", || analyze(&app.store, req))?
        }
        Command::SpeakerTurns { request } => {
            let req: SpeakerRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "speaker-turns", || speaker_turns(&app.store, req))?
        }
        Command::LabelSpeaker { request } => {
            let req: LabelRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "label-speaker", || {
                label_speaker(&app.store, req, &app.settings.agent_name)
            })?
        }
        Command::NoteFrame { request } => {
            let req: NoteRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "note-frame", || {
                note_frame(&app.store, req, &app.settings.agent_name)
            })?
        }
        Command::SubmitFinding { request } => {
            let req: Finding = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "submit-finding", || {
                submit_finding(&app.store, req, &app.settings.agent_name)
            })?
        }
        Command::ReviewFinding { request } => {
            let req: Review = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "review-finding", || {
                review_finding(&app.store, req, &app.settings.agent_name)
            })?
        }
        Command::Findings { request } => {
            let req: FindingQuery = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "findings", || findings(&app.store, req))?
        }
        Command::ResearchResults { request } => {
            let req: ResultRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "research-results", || {
                research_results(&app.store, req, None, None)
            })?
        }
        Command::Investigate { request } => {
            let raw = read_json_arg(&request)?;
            run_audited(&app, "investigate", || investigate(&app, &raw))?
        }
        Command::IngestBatch { request } => {
            let req: BatchIngestRequest = parse_json(read_json_arg(&request)?, "request")?;
            run_audited(&app, "ingest-batch", || app.ingest_batch(req))?
        }
        Command::Coordinate { request } => {
            let raw = read_json_arg(&request)?;
            run_audited(&app, "coordinate", || {
                coordinate(&app.store, &raw, &app.settings.agent_name)
            })?
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::WorkerChild => unreachable!(),
        Command::Mcp
        | Command::Remote
        | Command::Api { .. }
        | Command::Worker { .. }
        | Command::Storage { .. }
        | Command::Models { .. } => unreachable!(),
    };
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn every_cli_option_has_help_description() {
        let cmd = Cli::command();
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() {
                continue;
            }
            for arg in sub.get_arguments() {
                let id = arg.get_id().as_str();
                if matches!(id, "help" | "version") {
                    continue;
                }
                assert!(
                    arg.get_help().is_some(),
                    "CLI subcommand '{}' argument '{}' is missing a help description",
                    sub.get_name(),
                    id
                );
            }
        }
    }
}
