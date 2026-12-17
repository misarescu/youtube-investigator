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
use crate::results::{ResultRequest, research_results};
use crate::search::{MatchMode, SearchOptions, WordMode};
use crate::semantic::{SemanticRequest, semantic_search};
use crate::speakers::{SpeakerRequest, speaker_turns};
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
        #[arg(long, default_value_t = 8000)]
        port: u16,
    },
    /// Discover videos by keyword and/or channel (uses provider quota)
    Discover {
        query: Option<String>,
        #[arg(long)]
        channel_id: Option<String>,
        #[arg(long)]
        published_after: Option<String>,
        #[arg(long)]
        published_before: Option<String>,
        #[arg(long)]
        page_token: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Save 1–20 queries without dispatch
    StartInvestigation {
        #[arg(required = true)]
        queries: Vec<String>,
        #[arg(long, default_value_t = 10)]
        daily_budget: i64,
        #[arg(long, default_value_t = 10)]
        page_size: usize,
        #[arg(long)]
        channel_id: Option<String>,
        #[arg(long)]
        published_after: Option<String>,
        #[arg(long)]
        published_before: Option<String>,
    },
    /// Attempt one discovery page
    ResumeInvestigation {
        investigation_id: String,
    },
    /// Inspect progress and matching IDs
    InvestigationStatus {
        investigation_id: String,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Fetch untrusted public metadata for a video URL or ID
    Metadata {
        video: String,
    },
    /// List caption tracks available with the configured authorization
    Tracks {
        video: String,
    },
    /// Read a page of untrusted public top-level comments
    Comments {
        video: String,
        #[arg(long)]
        page_token: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Index one authorized local file (under IMPORT_ROOT) or caption track
    Ingest {
        video: String,
        file: Option<String>,
        #[arg(long)]
        track_id: Option<String>,
        #[arg(long, required = true)]
        origin: String,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        languages: Option<String>,
        #[arg(long)]
        duration: Option<f64>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        published_at: Option<String>,
        #[arg(long)]
        enrich: bool,
        #[arg(long)]
        no_expiry: bool,
    },
    /// List active source versions (--view summary for a compact inventory)
    Sources {
        #[arg(long)]
        video: Option<String>,
        #[arg(long)]
        source_id: Option<String>,
        #[arg(long)]
        extraction_method: Option<String>,
        #[arg(long)]
        added_after: Option<String>,
        #[arg(long)]
        added_before: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        /// summary lists only IDs, title, channel, language tags and segment counts
        #[arg(long, value_enum, default_value_t = SourceView::Full)]
        view: SourceView,
    },
    /// Count active segments by language tag
    Languages {
        #[arg(long)]
        video: Option<String>,
        #[arg(long)]
        source_id: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Inspect one active source version
    Source {
        source_id: String,
    },
    /// Set multi-language BCP-47 tags on an existing source
    SetLanguages {
        source_id: String,
        #[arg(required = true)]
        languages: Vec<String>,
    },
    /// Refresh a source before it expires
    RefreshSource {
        source_id: String,
    },
    /// Permanently delete one source version (requires --confirm)
    DeleteSource {
        source_id: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Preview expired IDs unless --apply is given
    ExpireSources {
        #[arg(long)]
        apply: bool,
        #[arg(long, default_value_t = 100)]
        limit: i64,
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
    /// Queue authorized local media for transcription
    SubmitJob {
        video: String,
        file: String,
        #[arg(long, required = true)]
        origin: String,
        #[arg(long)]
        language: Option<String>,
        #[arg(long, default_value_t = 0)]
        priority: i64,
    },
    /// Queue a rights-holder archive recording
    AcquireAudio {
        video: String,
        #[arg(long)]
        language: Option<String>,
        #[arg(long, default_value_t = 0)]
        priority: i64,
        #[arg(long)]
        confirm: bool,
    },
    /// Read a job's status, failure or completed source ID
    JobStatus {
        job_id: String,
    },
    /// Cancel queued or running work
    CancelJob {
        job_id: String,
    },
    /// Requeue a failed job with its original input
    RetryJob {
        job_id: String,
    },
    /// Page transcription jobs newest first
    Jobs {
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Search indexed transcripts for timestamped evidence
    Search {
        query: String,
        #[arg(long = "alternative")]
        alternatives: Vec<String>,
        #[arg(long = "match", value_enum, default_value_t = CliMatch::All)]
        match_mode: CliMatch,
        #[arg(long, value_enum, default_value_t = CliWordMode::Exact)]
        word_mode: CliWordMode,
        /// Fold diacritics in romanian or substring word modes
        #[arg(long)]
        accent_insensitive: bool,
        #[arg(long)]
        case_sensitive: bool,
        #[arg(long)]
        video: Option<String>,
        #[arg(long)]
        source_id: Option<String>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Read segments overlapping [start, end) seconds in one source
    Context {
        source_id: String,
        start: f64,
        end: f64,
        #[arg(long, default_value_t = 100)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Read a source's transcript in timestamp order
    Transcript {
        source_id: String,
        #[arg(long, default_value_t = 100)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Resolve a source_id:ordinal citation with full provenance
    Evidence {
        evidence_id: String,
    },
    /// Run operator checks and bounded retention (JSON request)
    Maintenance {
        request: String,
    },
    /// Report workspace counters and instrumented operations (JSON request)
    Diagnostics {
        request: String,
    },
    /// Create, inspect, tick or stop an opt-in monitor (JSON request)
    Monitor {
        request: String,
    },
    /// Export citations or a saved set as a report (JSON request)
    ExportEvidence {
        request: String,
    },
    /// Check citation IDs, quotes, timestamps and context (JSON request)
    AuditCitations {
        request: String,
    },
    /// Read metadata changes after a cursor (JSON request)
    Events {
        request: String,
    },
    /// Send pending events to NOTIFICATION_URL (JSON request)
    Notify {
        request: String,
    },
    /// Retrieve by local vector similarity or hybrid rank (JSON request)
    SemanticSearch {
        request: String,
    },
    /// Find entities, statements, duplicates and conflicts in citations (JSON request)
    Analyze {
        request: String,
    },
    /// Align supplied diarization turns with one source (JSON request)
    SpeakerTurns {
        request: String,
    },
    /// Append a sourced interpretation to the findings ledger (JSON request)
    SubmitFinding {
        request: String,
    },
    /// Append an attributed review or withdrawal of a finding (JSON request)
    ReviewFinding {
        request: String,
    },
    /// Page findings and review history (JSON request)
    Findings {
        request: String,
    },
    /// Search, resolve IDs or page a saved result set (JSON request)
    ResearchResults {
        request: String,
    },
    /// Run, resume or cancel a bounded investigation (JSON request)
    Investigate {
        request: String,
    },
    /// Index 1–100 authorized local files under IMPORT_ROOT (JSON request)
    IngestBatch {
        request: String,
    },
    /// Create, claim, checkpoint or finish workspace tasks (JSON request)
    Coordinate {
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
        Command::Mcp => {
            let settings = Settings::from_env()?;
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

    let mut settings = Settings::from_env()?;
    if settings.import_root.is_none()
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
                None::<fn() -> Result<()>>,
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
            added_after,
            added_before,
            limit,
            offset,
            view,
        } => {
            let rows = app.sources.list_sources(
                video.as_deref(),
                source_id.as_deref(),
                extraction_method.as_deref(),
                added_after.as_deref(),
                added_before.as_deref(),
                limit,
                offset,
            )?;
            match view {
                SourceView::Full => serde_json::to_value(rows).unwrap(),
                SourceView::Summary => Value::Array(rows.iter().map(|s| s.summary()).collect()),
            }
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
        } => serde_json::to_value(app.jobs.submit(
            &video,
            &file,
            &origin,
            language.as_deref(),
            priority,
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
            video,
            source_id,
            channel,
            language,
            limit,
            offset,
        } => {
            let lim = validate_limit(limit)?;
            let off = validate_offset(offset)?;
            let alts = if alternatives.is_empty() {
                None
            } else {
                Some(alternatives.as_slice())
            };
            let opts = SearchOptions {
                video: video.as_deref(),
                channel: channel.as_deref(),
                language: language.as_deref(),
                source_id: source_id.as_deref(),
                match_mode: match_mode.into(),
                word_mode: word_mode.into(),
                alternatives: alts,
                videos: None,
                accent_insensitive,
                case_sensitive,
            };
            serde_json::to_value(app.store.search(&query, &opts, lim, off)?).unwrap()
        }
        Command::Context {
            source_id,
            start,
            end,
            limit,
            offset,
        } => {
            let lim = validate_limit(limit)?;
            let off = validate_offset(offset)?;
            serde_json::to_value(app.store.context(&source_id, start, end, lim, off)?).unwrap()
        }
        Command::Transcript {
            source_id,
            limit,
            offset,
        } => {
            let lim = validate_limit(limit)?;
            let off = validate_offset(offset)?;
            serde_json::to_value(app.store.transcript(&source_id, lim, off)?).unwrap()
        }
        Command::Evidence { evidence_id } => {
            let row = app
                .store
                .lookup(&evidence_id)?
                .ok_or_else(|| Error::validation("Evidence not found"))?;
            serde_json::to_value(row).unwrap()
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
        Command::Mcp | Command::Remote | Command::Api { .. } | Command::Worker { .. } => unreachable!(),
    };
    Ok(Some(out))
}
