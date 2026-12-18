//! Opt-in video download for `watch_url`. Only the supervised worker child
//! runs yt-dlp, and only where the operator set `ALLOW_URL_VIDEO`.
//!
//! The file is working material. It is written to a folder of its own in the
//! media cache, accounted for there before the downloader starts, and never
//! enters `IMPORT_ROOT`.
use std::fs::{self, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::download_errors::DownloadFailure;
use super::url_audio::{Download, InfoChapter, chapters, download, label, published};
use super::{Jobs, RESUME_SECONDS, URL_VIDEO_DISABLED, now_unix};
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::evidence::Chapter;
use crate::imports::open_import;
use crate::media::{Cache, private_dir};

pub(crate) const ORIGIN: &str = "YouTube video downloaded with yt-dlp";
/// The folder in the media cache that holds one folder per download.
pub(crate) const FOLDER: &str = "url-video";
/// The cache entry kind of a download folder.
pub(crate) const KIND: &str = "download";
/// The tallest picture that is asked for.
pub(crate) const MAX_HEIGHT: i64 = 720;
/// One stream with a picture and no sound, at most 720 pixels high, in a codec
/// the decoder allowlist holds: H.264 first, then VP9, then AV1.
const FORMAT: &str = "bestvideo[height<=720][vcodec^=avc1][ext=mp4]/\
     bestvideo[height<=720][vcodec^=vp09][ext=webm]/bestvideo[height<=720][vcodec^=vp9][ext=webm]/\
     bestvideo[height<=720][vcodec^=av01][ext=mp4]";
/// Printed after the download. The fields are untrusted text and stay data.
const TEMPLATE: &str = "after_move:%(.{id,ext,title,channel,uploader,upload_date,timestamp,duration,\
     chapters,height,vcodec,acodec})j";
pub(crate) const MISMATCH: &str = "Downloaded video does not match the listed video duration";
pub(crate) const UNUSABLE: &str = "Downloaded video is unreadable or larger than MAX_VIDEO_BYTES";

/// What the worker keeps from a download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UrlVideo {
    /// The file's name inside the download folder.
    pub file: String,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    /// Seconds, as the platform lists the video.
    pub duration: f64,
    pub chapters: Vec<Chapter>,
    pub height: i64,
    /// The codec family the downloader named: `h264`, `vp9` or `av1`.
    pub codec: String,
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
    height: Option<f64>,
    vcodec: Option<String>,
    acodec: Option<String>,
}

/// Read the one JSON line yt-dlp printed for `video`, the only video requested.
/// Anything but one stream of the kind that was asked for is refused.
pub(crate) fn parse_info(output: &[u8], video: &str) -> Option<UrlVideo> {
    let line = output
        .split(|byte| *byte == b'\n')
        .rfind(|line| !line.trim_ascii().is_empty())?;
    let info: Info = serde_json::from_slice(line).ok()?;
    if info.id.as_deref() != Some(video) {
        return None;
    }
    let vcodec = info.vcodec.as_deref()?;
    // The format selector asks for these pairs only.
    let (file, codec) = match info.ext.as_deref()? {
        "mp4" if vcodec.starts_with("avc1") => ("video.mp4", "h264"),
        "mp4" if vcodec.starts_with("av01") => ("video.mp4", "av1"),
        "webm" if vcodec.starts_with("vp09") || vcodec.starts_with("vp9") => ("video.webm", "vp9"),
        _ => return None,
    };
    // A stream that carries sound is not the one stream that was asked for.
    if info.acodec.as_deref().is_some_and(|sound| sound != "none") {
        return None;
    }
    let height = info.height.filter(|height| height.fract() == 0.0)? as i64;
    if !(1..=MAX_HEIGHT).contains(&height) {
        return None;
    }
    Some(UrlVideo {
        file: file.into(),
        channel: label(info.channel).or_else(|| label(info.uploader)),
        title: label(info.title),
        published_at: published(info.timestamp, info.upload_date.as_deref()),
        // A partial file is told from the whole video by this, so it is required.
        duration: info.duration.filter(|seconds| seconds.is_finite() && *seconds > 0.0)?,
        chapters: chapters(info.chapters),
        height,
        codec: codec.into(),
    })
}

/// The cache entry of one piece of work: the start of its work key, which a
/// retry keeps and no other active job shares.
pub(crate) fn entry(work_key: &str) -> String {
    format!("{FOLDER}/{}", &work_key[..16])
}

fn folder(settings: &Settings, work_key: &str) -> Result<PathBuf> {
    Cache::new(settings).path(&entry(work_key))
}

/// The download a failed attempt left for its retry, if its file is there.
fn stored(settings: &Settings, work_key: &str) -> Option<UrlVideo> {
    let dir = folder(settings, work_key).ok()?;
    let data = fs::read(dir.join("info.json")).ok()?;
    let found: UrlVideo = serde_json::from_slice(&data).ok()?;
    let known = matches!(found.file.as_str(), "video.mp4" | "video.webm");
    (known && fs::symlink_metadata(dir.join(&found.file)).is_ok_and(|meta| meta.is_file()))
        .then_some(found)
}

/// Open the downloaded file through a descriptor walk from the cache
/// directory that follows no link, as local recordings are opened.
pub(crate) fn open(settings: &Settings, work_key: &str, found: &UrlVideo) -> Result<File> {
    let limit = usize::try_from(settings.max_video_bytes).unwrap_or(usize::MAX);
    let name = format!("{}/{}", entry(work_key), found.file);
    open_import(Some(&settings.cache_dir()), &name, limit).map_err(|_| Error::archive(UNUSABLE))
}

impl Jobs {
    /// Download one video stream of a validated video ID into the media cache,
    /// or reuse the download a failed attempt left for its retry. Nothing from
    /// a caller reaches the command line.
    pub(crate) fn fetch_video(&self, lease: &str, video: &str, work_key: &str) -> Result<UrlVideo> {
        let settings = &self.store.settings;
        if !settings.allow_url_video {
            return Err(Error::archive(URL_VIDEO_DISABLED));
        }
        if let Some(found) = stored(settings, work_key) {
            // Nothing is asked of the platform, so the next download may start.
            self.release_download_lock(lease);
            return Ok(found);
        }
        let failed = |class: DownloadFailure| Error::archive(class.message());
        let cache = Cache::new(settings);
        let name = entry(work_key);
        let dir = cache.path(&name)?;
        // The folder is in the books at its largest before anything is written
        // to it. The claim already reserved that much for this job.
        self.with_tx(|db| cache.record(db, &name, KIND, settings.max_video_bytes, Some(work_key), now_unix()))?;
        let fresh = (|| -> std::io::Result<()> {
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() => fs::remove_dir_all(&dir)?,
                Ok(_) => fs::remove_file(&dir)?,
                Err(_) => {}
            }
            if let Some(parent) = dir.parent() {
                private_dir(parent)?;
                // The downloader is given a path, so a link in it would send
                // the file somewhere else. The decoder would refuse it later.
                if !fs::symlink_metadata(parent)?.is_dir() {
                    return Err(std::io::ErrorKind::InvalidInput.into());
                }
            }
            // A new, empty folder that only this user can enter.
            fs::DirBuilder::new().mode(0o700).create(&dir)
        })();
        fresh.map_err(|_| failed(DownloadFailure::Other))?;

        // One download at a time across every worker on this workspace, and
        // counted against the day from the moment the downloader starts.
        let fetched = self.metered(lease, |meter| {
            download(
                settings,
                &Download {
                    dir: &dir,
                    video,
                    output: "video.%(ext)s",
                    format: FORMAT,
                    max_bytes: settings.max_video_bytes,
                    template: TEMPLATE,
                    prefix: "video.",
                },
                meter,
                |output| parse_info(output, video),
            )
        });
        let found = match fetched {
            Ok(found) => found,
            Err(error) => {
                self.discard_video(work_key);
                return Err(error);
            }
        };
        // The downloader's own limit is advisory when the platform lists no
        // size, so the file is measured before it is used.
        let bytes = fs::symlink_metadata(dir.join(&found.file))
            .ok()
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len());
        let Some(bytes) = bytes.filter(|bytes| (1..=settings.max_video_bytes).contains(bytes)) else {
            self.discard_video(work_key);
            return Err(failed(DownloadFailure::OverLimit));
        };
        // Lets a retry reuse this download without asking the platform again.
        let note = serde_json::to_vec(&found).map_err(|_| failed(DownloadFailure::Other))?;
        fs::write(dir.join("info.json"), &note).map_err(|_| failed(DownloadFailure::Other))?;
        self.with_tx(|db| {
            cache.record(db, &name, KIND, bytes + note.len() as u64, Some(work_key), now_unix())
        })?;
        Ok(found)
    }

    /// Drop a download that is finished with or cannot be used, with its folder.
    pub(crate) fn discard_video(&self, work_key: &str) {
        let cache = Cache::new(&self.store.settings);
        let _ = self.with_tx(|db| cache.forget(db, &entry(work_key)));
    }

    /// Remove the download of an attempt this supervisor just finished, unless
    /// the job is queued, running or failed within the retry period. Downloads
    /// of older attempts go with the cache sweep, by the same period.
    pub(crate) fn sweep_video(&self, ended: &str) -> Result<()> {
        let cache = Cache::new(&self.store.settings);
        let name = format!("{FOLDER}/{ended}");
        let cutoff = now_unix() - RESUME_SECONDS;
        self.with_tx(|db| {
            let wanted = db
                .prepare(
                    "SELECT 1 FROM media_jobs WHERE input_kind='url_video' AND substr(work_key,1,16)=?1 \
                     AND (state IN ('queued','running') OR (state='failed' AND coalesce(updated,created)>?2))",
                )?
                .exists(params![ended, cutoff])?;
            if !wanted && Cache::recorded(db, &name)?.is_some() {
                cache.forget(db, &name)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = r#"{"id":"abcdefghijk","ext":"mp4","title":"Titlu","channel":"Canal","duration":12.5,"height":720,"vcodec":"avc1.64001F","acodec":"none","chapters":[{"start_time":0,"title":"Start"}]}"#;

    #[test]
    fn one_video_only_stream_of_an_allowed_codec_is_accepted() {
        let found = parse_info(LINE.as_bytes(), "abcdefghijk").unwrap();
        assert_eq!((found.file.as_str(), found.codec.as_str(), found.height), ("video.mp4", "h264", 720));
        assert_eq!(found.duration, 12.5);
        assert_eq!(found.chapters.len(), 1);
        let webm = LINE.replace("\"mp4\"", "\"webm\"").replace("avc1.64001F", "vp09.00.31.08");
        assert_eq!(parse_info(webm.as_bytes(), "abcdefghijk").unwrap().codec, "vp9");
        let av1 = LINE.replace("avc1.64001F", "av01.0.05M.08");
        assert_eq!(parse_info(av1.as_bytes(), "abcdefghijk").unwrap().codec, "av1");
    }

    #[test]
    fn anything_else_is_refused() {
        for (from, to) in [
            ("\"id\":\"abcdefghijk\"", "\"id\":\"zyxwvutsrqp\""),
            ("\"height\":720", "\"height\":1080"),
            ("\"height\":720", "\"height\":0"),
            ("\"height\":720", "\"height\":\"720\""),
            ("avc1.64001F", "hev1.1.6.L93"),
            ("\"ext\":\"mp4\"", "\"ext\":\"mkv\""),
            ("\"ext\":\"mp4\"", "\"ext\":\"webm\""),
            ("\"acodec\":\"none\"", "\"acodec\":\"mp4a.40.2\""),
            ("\"duration\":12.5", "\"duration\":0"),
            ("\"duration\":12.5,", ""),
        ] {
            let line = LINE.replace(from, to);
            assert_ne!(line, LINE);
            assert!(parse_info(line.as_bytes(), "abcdefghijk").is_none(), "{to}");
        }
        assert!(parse_info(b"not json", "abcdefghijk").is_none());
        assert!(parse_info(b"", "abcdefghijk").is_none());
    }
}
