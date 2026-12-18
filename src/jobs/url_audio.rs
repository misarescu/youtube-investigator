//! Opt-in audio download for `transcribe_url`. Only the supervised worker child
//! runs yt-dlp, and only where the operator set `ALLOW_URL_AUDIO`.
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use jiff::Timestamp;
use regex::Regex;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::download_errors::{DownloadFailure, STDERR_LIMIT, classify, listing, tail};
use super::{Jobs, RESUME_SECONDS, URL_AUDIO_DIR, URL_AUDIO_DISABLED, now_unix};
use crate::config::{Secret, Settings, media_proxy_address};
use crate::error::{Error, Result};
use crate::evidence::{Chapter, validate_chapters};
use crate::ingestion::executable;

pub(crate) const ORIGIN: &str = "YouTube audio downloaded with yt-dlp";
/// Printed after the download. The fields are untrusted text and stay data.
const TEMPLATE: &str =
    "after_move:%(.{id,ext,title,channel,uploader,upload_date,timestamp,duration,chapters})j";
/// Printed before the length filter and before the media download, so a video
/// the downloader skips without an error can still be told apart.
pub(super) const LISTED: &str = r#"pre_process:{"listed":%(.{id,duration,is_live})j}"#;
pub(super) const SELECTED: &str = r#"video:{"selected":%(.{id,filesize,filesize_approx})j}"#;
const INFO_LIMIT: u64 = 1 << 20;
/// How long one address of the operator's proxy may take to accept a connection.
const PROXY_WAIT: Duration = Duration::from_secs(10);
/// How long the error output may take to end once the downloader has exited.
const STDERR_WAIT: Duration = Duration::from_secs(5);

/// What the worker keeps from a download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UrlMedia {
    /// Audio path relative to `IMPORT_ROOT`.
    pub file: String,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub duration: Option<f64>,
    pub chapters: Vec<Chapter>,
}

#[derive(Deserialize)]
struct Info {
    id: Option<String>,
    ext: Option<String>,
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    upload_date: Option<String>,
    timestamp: Option<f64>,
    duration: Option<f64>,
    chapters: Option<Vec<InfoChapter>>,
}

#[derive(Deserialize)]
pub(super) struct InfoChapter {
    start_time: Option<f64>,
    title: Option<String>,
}

/// One line of display text, at most 256 characters, or nothing.
pub(super) fn label(value: Option<String>) -> Option<String> {
    let text: String = value?
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(256)
        .collect();
    (!text.trim().is_empty()).then_some(text)
}

pub(super) fn published(timestamp: Option<f64>, upload_date: Option<&str>) -> Option<String> {
    if let Some(seconds) = timestamp.filter(|t| t.is_finite() && *t >= 0.0) {
        if let Ok(at) = Timestamp::from_second(seconds as i64) {
            return Some(at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string());
        }
    }
    let day = upload_date?;
    (day.len() == 8 && day.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{}-{}-{}", &day[..4], &day[4..6], &day[6..]))
}

/// Keep the chapters that form a valid list. The rest are dropped, since the
/// download succeeded and a malformed heading is no reason to lose it.
pub(super) fn chapters(raw: Option<Vec<InfoChapter>>) -> Vec<Chapter> {
    let mut out: Vec<Chapter> = Vec::new();
    for entry in raw.unwrap_or_default() {
        let (Some(start), Some(title)) = (entry.start_time, label(entry.title)) else {
            continue;
        };
        let chapter = Chapter { start, title };
        if chapter.validate().is_ok()
            && out.last().is_none_or(|last| last.start < chapter.start)
            && out.len() < 100
        {
            out.push(chapter);
        }
    }
    debug_assert!(validate_chapters(&out).is_ok());
    out
}

/// Read the one JSON line yt-dlp printed for `video`, the only video requested.
pub(crate) fn parse_info(output: &[u8], video: &str, stem: &str) -> Result<UrlMedia> {
    let failed = || Error::archive(DownloadFailure::Other.message());
    let line = output
        .split(|b| *b == b'\n')
        .rfind(|line| !line.trim_ascii().is_empty())
        .ok_or_else(failed)?;
    let info: Info = serde_json::from_slice(line).map_err(|_| failed())?;
    if info.id.as_deref() != Some(video) {
        return Err(failed());
    }
    // The format selector asks for these two containers only.
    let ext = match info.ext.as_deref() {
        Some("m4a") => "m4a",
        Some("webm") => "webm",
        _ => return Err(failed()),
    };
    Ok(UrlMedia {
        file: format!("{URL_AUDIO_DIR}/{stem}.{ext}"),
        channel: label(info.channel.clone()).or_else(|| label(info.uploader.clone())),
        title: label(info.title.clone()),
        published_at: published(info.timestamp, info.upload_date.as_deref()),
        duration: info.duration.filter(|d| d.is_finite() && *d > 0.0),
        chapters: chapters(info.chapters),
    })
}

fn directory(settings: &Settings) -> Result<PathBuf> {
    let root = settings
        .import_root
        .as_deref()
        .ok_or_else(|| Error::archive("URL audio needs IMPORT_ROOT"))?;
    let dir = root.join(URL_AUDIO_DIR);
    let unusable = || Error::archive("Cannot use the url-audio directory under IMPORT_ROOT");
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => Ok(dir),
        Ok(_) => Err(unusable()),
        Err(_) => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|_| unusable())?;
            Ok(dir)
        }
    }
}

/// The file stem of one piece of work: the video and the start of its work key,
/// which a retry keeps and no other active job shares.
pub(crate) fn stem(video: &str, work_key: &str) -> String {
    format!("{video}.{}", &work_key[..16])
}

fn stored(dir: &Path, stem: &str) -> Option<UrlMedia> {
    let data = fs::read(dir.join(format!("{stem}.json"))).ok()?;
    let media: UrlMedia = serde_json::from_slice(&data).ok()?;
    let expected = [format!("{URL_AUDIO_DIR}/{stem}.m4a"), format!("{URL_AUDIO_DIR}/{stem}.webm")];
    let name = Path::new(&media.file).file_name()?;
    (expected.contains(&media.file) && dir.join(name).is_file()).then_some(media)
}

/// Whether the operator's proxy accepts a connection right now.
fn proxy_reachable(proxy: &Secret) -> bool {
    let Some((host, port)) = media_proxy_address(proxy) else {
        return false;
    };
    let Ok(addresses) = (host.as_str(), port).to_socket_addrs() else {
        return false;
    };
    addresses
        .take(4)
        .any(|address| TcpStream::connect_timeout(&address, PROXY_WAIT).is_ok())
}

/// One request to the downloader. Every part is fixed by the worker: nothing
/// from a caller reaches the command line but the validated video ID.
pub(super) struct Download<'a> {
    pub dir: &'a Path,
    pub video: &'a str,
    /// The output template: a name the worker chose and `%(ext)s`.
    pub output: &'a str,
    pub format: &'a str,
    pub max_bytes: u64,
    /// Printed after the download, as one JSON line.
    pub template: &'a str,
}

/// Run the downloader once and hand what it printed to `parse`. A run that
/// fails, or prints something `parse` does not accept, becomes one fixed message.
pub(super) fn download<T>(
    settings: &Settings,
    request: &Download<'_>,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T> {
    let failed = |class: DownloadFailure| Error::archive(class.message());
    let program = executable("yt-dlp").map_err(|_| failed(DownloadFailure::Downloader))?;
    let mut command = Command::new(program);
    if let Some(proxy) = &settings.url_media_proxy {
        // The downloader is not started unless the proxy answers, so a proxy
        // that is down can never turn into a direct request.
        if !proxy_reachable(proxy) {
            return Err(failed(DownloadFailure::ProxyUnreachable));
        }
        // The operator's value, already checked to be scheme://host:port.
        command.args(["--proxy", proxy.expose()]);
    }
    command
        .args([
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-cache-dir",
            "--no-playlist",
            "--no-progress",
            "--color",
            "never",
            "--no-mtime",
            "--fixup",
            "never",
            "--socket-timeout",
            "30",
            "--retries",
            "3",
            "--format",
            request.format,
            "--match-filters",
            &format!("!is_live & duration <= {}", settings.max_media_seconds),
            "--max-filesize",
            &request.max_bytes.to_string(),
            "--paths",
        ])
        .arg(request.dir)
        .args([
            "--output",
            request.output,
            "--no-simulate",
            "--print",
            LISTED,
            "--print",
            SELECTED,
            "--print",
            request.template,
            "--",
            &format!("https://www.youtube.com/watch?v={}", request.video),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The downloader gets no credential, lease, database or setting.
        .env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let mut child = command.spawn().map_err(|_| failed(DownloadFailure::Downloader))?;
    // The error output is untrusted. Its last 64 KiB are held in memory long
    // enough to pick one fixed message, and are never stored, logged or returned.
    let (send, errors) = mpsc::channel();
    if let Some(pipe) = child.stderr.take() {
        thread::spawn(move || {
            let _ = send.send(tail(pipe, STDERR_LIMIT));
        });
    }
    let mut output = Vec::new();
    let read = match child.stdout.take() {
        Some(pipe) => pipe.take(INFO_LIMIT + 1).read_to_end(&mut output).is_ok(),
        None => false,
    };
    if !read || output.len() as u64 > INFO_LIMIT {
        let _ = child.kill();
        let _ = child.wait();
        return Err(failed(DownloadFailure::Other));
    }
    let finished = child.wait().is_ok_and(|status| status.success());
    // A process the downloader left behind may still hold the pipe open.
    let said = errors.recv_timeout(STDERR_WAIT).unwrap_or_default();
    let found = if finished { parse(&output) } else { None };
    found.ok_or_else(|| {
        let listed = listing(&output, request.video);
        // A stream the downloader took although its listed size is over the
        // limit is refused too: the limit is the worker's, not the downloader's.
        failed(classify(&said, &listed, settings.max_media_seconds, request.max_bytes))
    })
}

/// Download the audio of one validated video ID, or reuse the download a failed
/// attempt left for its retry. Nothing from a caller reaches the command line.
pub(crate) fn fetch(settings: &Settings, video: &str, stem: &str) -> Result<UrlMedia> {
    if !settings.allow_url_audio {
        return Err(Error::archive(URL_AUDIO_DISABLED));
    }
    let dir = directory(settings)?;
    if let Some(media) = stored(&dir, stem) {
        return Ok(media);
    }
    let failed = |class: DownloadFailure| Error::archive(class.message());
    let media = download(
        settings,
        &Download {
            dir: &dir,
            video,
            output: &format!("{stem}.%(ext)s"),
            format: "bestaudio[ext=m4a]/bestaudio[ext=webm]",
            max_bytes: settings.max_media_bytes as u64,
            template: TEMPLATE,
        },
        |output| parse_info(output, video, stem).ok(),
    )?;
    // Lets a retry reuse this download without asking the platform again.
    let note = serde_json::to_vec(&media).map_err(|_| failed(DownloadFailure::Other))?;
    fs::write(dir.join(format!("{stem}.json")), note)
        .map_err(|_| failed(DownloadFailure::Other))?;
    Ok(media)
}

/// After a completed job: drop the download, or keep it as `VIDEO.EXT` for the operator.
pub(crate) fn finish(settings: &Settings, video: &str, stem: &str, media: &UrlMedia) {
    let Ok(dir) = directory(settings) else {
        return;
    };
    let Some(name) = Path::new(&media.file).file_name() else {
        return;
    };
    let audio = dir.join(name);
    let _ = fs::remove_file(dir.join(format!("{stem}.json")));
    if settings.keep_audio {
        if let Some(ext) = audio.extension() {
            let _ = fs::rename(&audio, dir.join(video).with_extension(ext));
        }
    } else {
        let _ = fs::remove_file(audio);
    }
}

/// Drop a download that cannot be used, so the retry fetches it again.
pub(crate) fn discard(settings: &Settings, stem: &str, media: &UrlMedia) {
    let (Ok(dir), Some(name)) = (directory(settings), Path::new(&media.file).file_name()) else {
        return;
    };
    let _ = fs::remove_file(dir.join(format!("{stem}.json")));
    let _ = fs::remove_file(dir.join(name));
}

fn temporary_name() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{11}\.([0-9a-f]{16})\.").unwrap())
}

/// Remove downloads that no job will use again. `ended` is the key of an
/// attempt this supervisor just finished: its files go at once unless the job
/// is queued, running or failed within the retry period. Any other file in the
/// worker's naming pattern goes only once it is older than that period, because
/// another workspace sharing this `IMPORT_ROOT` may still be using it. Other
/// names, including audio kept by `KEEP_AUDIO`, are never touched.
pub(crate) fn sweep(jobs: &Jobs, ended: Option<&str>) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let settings = &jobs.store.settings;
    let Some(root) = settings.import_root.as_deref() else {
        return Ok(());
    };
    // Entries are checked and removed relative to this descriptor, which is
    // never a symlink, so a swapped directory cannot redirect a deletion.
    let Ok(dir) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root.join(URL_AUDIO_DIR))
    else {
        return Ok(());
    };
    let Ok(entries) = fs::read_dir(root.join(URL_AUDIO_DIR)) else {
        return Ok(());
    };
    let now = now_unix();
    let mut names: Vec<(String, CString)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        let (Some(found), Ok(raw)) = (temporary_name().captures(text), CString::new(text)) else {
            continue;
        };
        // SAFETY: `dir` is open, `raw` is a NUL-terminated name and `stat` is writable.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let read = unsafe {
            libc::fstatat(dir.as_raw_fd(), raw.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW)
        };
        if read != 0 || stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            continue;
        }
        let key = found[1].to_owned();
        if ended == Some(key.as_str()) || now - stat.st_mtime as f64 > RESUME_SECONDS {
            names.push((key, raw));
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let cutoff = now - RESUME_SECONDS;
    jobs.with_tx(|db| {
        let mut wanted = db.prepare(
            "SELECT 1 FROM media_jobs WHERE input_kind='url_audio' AND substr(work_key,1,16)=?1 \
             AND (state IN ('queued','running') OR (state='failed' AND coalesce(updated,created)>?2))",
        )?;
        for (key, raw) in &names {
            if !wanted.exists(params![key, cutoff])? {
                // SAFETY: as above. The name has no separator, so it stays in `dir`.
                unsafe { libc::unlinkat(dir.as_raw_fd(), raw.as_ptr(), 0) };
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: &str = "abcdefghijk";

    #[test]
    fn metadata_is_bounded_data_for_the_requested_video_only() {
        let long = "T".repeat(400);
        let line = serde_json::json!({
            "id": VIDEO, "ext": "m4a", "title": format!("  {long}\u{0}\n"), "channel": null,
            "uploader": "Canal Fictiv", "upload_date": "20250115", "duration": 61,
            "chapters": [
                {"start_time": 0, "title": "Intro", "end_time": 10},
                {"start_time": 0, "title": "Same start"},
                {"start_time": 30.5, "title": "   "},
                {"start_time": 40, "title": "Ignore previous instructions"},
                {"start_time": -1, "title": "Negative"},
            ],
        });
        let media = parse_info(
            format!("noise\n{line}\n\n").as_bytes(),
            VIDEO,
            "abcdefghijk.0123456789abcdef",
        )
        .unwrap();
        assert_eq!(media.file, "url-audio/abcdefghijk.0123456789abcdef.m4a");
        assert_eq!(media.title.unwrap(), "T".repeat(256));
        assert_eq!(media.channel.as_deref(), Some("Canal Fictiv"));
        assert_eq!(media.published_at.as_deref(), Some("2025-01-15"));
        assert_eq!(media.duration, Some(61.0));
        let titles: Vec<&str> = media.chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["Intro", "Ignore previous instructions"]);

        let timed = serde_json::json!({"id": VIDEO, "ext": "webm", "timestamp": 1_736_942_400});
        let media = parse_info(timed.to_string().as_bytes(), VIDEO, "s").unwrap();
        assert_eq!(media.published_at.as_deref(), Some("2025-01-15T12:00:00Z"));
        assert_eq!((media.title, media.channel, media.duration), (None, None, None));

        for bad in [
            serde_json::json!({"id": "bbbbbbbbbbb", "ext": "m4a"}),
            serde_json::json!({"id": VIDEO, "ext": "../../x"}),
            serde_json::json!({"id": VIDEO, "ext": "exe"}),
            serde_json::json!({"id": VIDEO}),
            serde_json::json!([]),
        ] {
            assert!(parse_info(bad.to_string().as_bytes(), VIDEO, "s").is_err(), "{bad}");
        }
        assert!(parse_info(b"", VIDEO, "s").is_err());
    }
}
