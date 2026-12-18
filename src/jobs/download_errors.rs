//! Why a URL download failed, told from the downloader's output without
//! keeping any of it. The output is untrusted text: it is matched against
//! fixed patterns in memory and dropped, and the caller only ever sees one of
//! the fixed messages below.
use std::io::Read;
use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;

/// How much of the downloader's error output is held while it is matched.
pub(crate) const STDERR_LIMIT: usize = 64 * 1024;

/// The kinds of failed download a job can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFailure {
    Refused,
    Unavailable,
    NoStream,
    ProxyUnreachable,
    Downloader,
    OverLimit,
    Other,
}

impl DownloadFailure {
    pub const ALL: [Self; 7] = [
        Self::Refused,
        Self::Unavailable,
        Self::NoStream,
        Self::ProxyUnreachable,
        Self::Downloader,
        Self::OverLimit,
        Self::Other,
    ];

    /// The machine-readable name reported as `error_class`.
    pub const fn class(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Unavailable => "unavailable",
            Self::NoStream => "no_stream",
            Self::ProxyUnreachable => "proxy_unreachable",
            Self::Downloader => "downloader",
            Self::OverLimit => "over_limit",
            Self::Other => "other",
        }
    }

    /// The whole of what a caller is told. Nothing from the downloader is added.
    pub const fn message(self) -> &'static str {
        match self {
            Self::Refused => {
                "Download refused by the platform from this network address (HTTP 403 or 429, or a \
                 sign-in challenge). Check whether the address the worker downloads from is blocked \
                 or rate-limited and wait before retrying. Do not use cookies or another source"
            }
            Self::Unavailable => {
                "Video unavailable: private, removed, age-restricted, members-only or blocked in \
                 the worker's region. Check the video ID and that the video is public"
            }
            Self::NoStream => {
                "No stream of the requested kind. Check that the video is not live, upcoming or \
                 still being processed by the platform"
            }
            Self::ProxyUnreachable => {
                "Proxy unreachable. Check that the operator's proxy is running and that the worker \
                 can reach it. Nothing was downloaded directly"
            }
            Self::Downloader => {
                "Downloader missing, outdated or without a required runtime. Install or update \
                 yt-dlp and check that a supported JavaScript runtime is on the worker's PATH"
            }
            Self::OverLimit => {
                "Video is over MAX_MEDIA_SECONDS or the size limit. Check its length against \
                 MAX_MEDIA_SECONDS and the size of its stream against MAX_MEDIA_BYTES for audio \
                 or MAX_VIDEO_BYTES for video"
            }
            Self::Other => {
                "Download failed for another reason. Check the worker's network connection and \
                 free disk space, then retry later"
            }
        }
    }

    /// The class of a stored job error, when it is one of the fixed messages.
    pub fn from_message(message: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|class| class.message() == message)
    }
}

/// What the downloader listed before it fetched any media. The values come
/// from fixed print templates and are parsed as data.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Listing {
    pub duration: Option<f64>,
    pub live: bool,
    /// Size of the selected stream, exact or estimated.
    pub bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listed {
    id: Option<String>,
    duration: Option<f64>,
    is_live: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selected {
    id: Option<String>,
    filesize: Option<f64>,
    filesize_approx: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Stage {
    #[serde(rename = "listed")]
    Listed(Listed),
    #[serde(rename = "selected")]
    Selected(Selected),
}

/// Read the stage lines printed for `video`. Any other line is ignored.
pub(crate) fn listing(stdout: &[u8], video: &str) -> Listing {
    let mut found = Listing::default();
    for line in stdout.split(|byte| *byte == b'\n') {
        match serde_json::from_slice::<Stage>(line) {
            Ok(Stage::Listed(listed)) if listed.id.as_deref() == Some(video) => {
                found.duration = listed.duration.filter(|d| d.is_finite() && *d >= 0.0);
                found.live = listed.is_live == Some(true);
            }
            Ok(Stage::Selected(selected)) if selected.id.as_deref() == Some(video) => {
                found.bytes = selected
                    .filesize
                    .or(selected.filesize_approx)
                    .filter(|size| size.is_finite() && *size >= 0.0)
                    .map(|size| size as u64);
            }
            _ => {}
        }
    }
    found
}

/// Keep the last `limit` bytes of a stream and read the rest away, so the
/// writer never blocks. A line cut by the limit is dropped.
pub(crate) fn tail(mut pipe: impl Read, limit: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut cut = false;
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                kept.extend_from_slice(&chunk[..count]);
                if kept.len() > limit {
                    let extra = kept.len() - limit;
                    kept.drain(..extra);
                    cut = true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if cut {
        let first = kept.iter().position(|byte| *byte == b'\n').map_or(kept.len(), |at| at + 1);
        kept.drain(..first);
    }
    kept
}

struct Patterns {
    line: Regex,
    proxy: Regex,
    refused: Regex,
    status: Regex,
    unavailable: Regex,
    no_stream: Regex,
    outdated: Regex,
    runtime: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let build = |pattern: &str| Regex::new(pattern).unwrap();
        // The downloader's own label, such as "Unable to download API page: ", may come first.
        let label = r"^(?:[Uu]nable to download [A-Za-z]+(?: [A-Za-z]+){0,3}: |Got error: )?";
        Patterns {
            // The downloader's own line shape: level, extractor tag, video ID.
            line: build(
                r"^(ERROR|WARNING): (?:\[[a-z0-9:_+]{1,32}\] )?(?:[A-Za-z0-9_-]{11}: )?(.*)$",
            ),
            proxy: build(&format!(
                r"{label}(?:\('Unable to connect to proxy'|Socks[A-Za-z]{{0,8}}Connection\(|\(?'?Tunnel connection failed)"
            )),
            refused: build(
                r"^(?:Sign in to confirm you(?:’|')re not a bot|This content isn(?:’|')t available, try again later)",
            ),
            status: build(&format!(r"{label}HTTP Error (?:403|429): ")),
            unavailable: build(
                r"^(?:Private video|Video unavailable|This video is (?:private|unavailable|not available|no longer available|age-restricted|age restricted|only available to |available to )|This video has been removed|This video may be inappropriate|This video requires payment|Sign in to confirm your age|Join this channel to get access|The uploader has not made this video available)",
            ),
            no_stream: build(
                r"^(?:Requested format is not available|No video formats found|This video is DRM protected|This live event will begin|Premieres in |This live stream recording is not available)",
            ),
            outdated: build(r"Confirm you are on the latest version using +yt-dlp -U$"),
            runtime: build(
                r"^(?:No supported JavaScript runtime could be found|[A-Za-z ]{0,24}challenge solving failed|Signature solving failed)",
            ),
        }
    })
}

/// Classify the downloader's error output. Only lines in the downloader's own
/// shape count, and a phrase counts only at the start of what such a line
/// says, so text quoted later in a line cannot pass for another failure.
/// Output that points at two different failures is not guessed at.
pub(crate) fn classify_output(stderr: &[u8]) -> DownloadFailure {
    use DownloadFailure::{Downloader, NoStream, Other, ProxyUnreachable, Refused, Unavailable};

    let p = patterns();
    let text = String::from_utf8_lossy(stderr);
    let mut errors: Vec<DownloadFailure> = Vec::new();
    let (mut refused_warned, mut runtime_warned) = (false, false);
    for line in text.split(['\n', '\r']) {
        let Some(found) = p.line.captures(line.trim_end()) else {
            continue;
        };
        let said = &found[2];
        if &found[1] == "WARNING" {
            refused_warned |= p.status.is_match(said);
            runtime_warned |= p.runtime.is_match(said);
            continue;
        }
        let class = if p.proxy.is_match(said) {
            ProxyUnreachable
        } else if p.refused.is_match(said) || p.status.is_match(said) {
            Refused
        } else if p.unavailable.is_match(said) {
            Unavailable
        } else if p.no_stream.is_match(said) {
            NoStream
        } else if p.outdated.is_match(said) {
            Downloader
        } else {
            continue;
        };
        if !errors.contains(&class) {
            errors.push(class);
        }
    }
    match errors.as_slice() {
        // A refused request can leave the downloader with nothing to parse,
        // which it reports as its own fault.
        [] | [Downloader] if refused_warned => Refused,
        // Without its script runtime the downloader sees no usable stream.
        [NoStream] if runtime_warned => Downloader,
        [class] => *class,
        _ => Other,
    }
}

/// One class for a failed download, from the error output and the listing.
pub(crate) fn classify(
    stderr: &[u8],
    listing: &Listing,
    max_seconds: u64,
    max_bytes: u64,
) -> DownloadFailure {
    let class = classify_output(stderr);
    if class != DownloadFailure::Other {
        return class;
    }
    // A video the downloader skipped for its length, size or liveness ends
    // without an error line. The listing says which it was.
    if listing.live {
        return DownloadFailure::NoStream;
    }
    if listing.duration.is_some_and(|seconds| seconds > max_seconds as f64)
        || listing.bytes.is_some_and(|bytes| bytes > max_bytes)
    {
        return DownloadFailure::OverLimit;
    }
    DownloadFailure::Other
}

#[cfg(test)]
mod tests {
    use super::DownloadFailure::*;
    use super::*;

    const VIDEO: &str = "abcdefghijk";

    fn class(stderr: &str) -> DownloadFailure {
        classify_output(stderr.as_bytes())
    }

    #[test]
    fn every_class_has_one_fixed_message_and_name() {
        let mut names = std::collections::HashSet::new();
        let mut messages = std::collections::HashSet::new();
        for class in DownloadFailure::ALL {
            assert!(names.insert(class.class()));
            assert!(messages.insert(class.message()));
            assert_eq!(DownloadFailure::from_message(class.message()), Some(class));
            assert!(class.message().to_lowercase().contains("check"), "{class:?} names nothing to check");
            assert!(class.message().is_ascii());
        }
        assert_eq!(DownloadFailure::from_message("Audio download failed"), None);
        assert_eq!(DownloadFailure::from_message(""), None);
    }

    #[test]
    fn synthetic_downloader_output_maps_to_each_class() {
        let cases: &[(&str, DownloadFailure)] = &[
            (
                "ERROR: [youtube] abcdefghijk: Sign in to confirm you’re not a bot. Use --cookies",
                Refused,
            ),
            ("ERROR: [youtube] abcdefghijk: Sign in to confirm you're not a bot.", Refused),
            ("ERROR: unable to download video data: HTTP Error 403: Forbidden", Refused),
            (
                "ERROR: [youtube] abcdefghijk: Unable to download webpage: HTTP Error 429: Too Many Requests (caused by <HTTPError 429: Too Many Requests>)",
                Refused,
            ),
            (
                "ERROR: [youtube] abcdefghijk: This content isn’t available, try again later. The current session has been rate-limited",
                Refused,
            ),
            // The platform refused every player request, so nothing could be parsed.
            (
                "WARNING: [youtube] abcdefghijk: Unable to download API page: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)\n\
                 WARNING: [youtube] HTTP Error 403: Forbidden. Retrying (1/3)...\n\
                 ERROR: [youtube] abcdefghijk: Failed to extract any player response; please report this issue on  https://example.invalid/issues , filling out the appropriate issue template. Confirm you are on the latest version using  yt-dlp -U",
                Refused,
            ),
            ("ERROR: [youtube] abcdefghijk: Private video. Sign in if you've been granted access", Unavailable),
            ("ERROR: [youtube] abcdefghijk: Video unavailable. This video has been removed by the uploader", Unavailable),
            ("ERROR: [youtube] abcdefghijk: Sign in to confirm your age. This video may be inappropriate for some users.", Unavailable),
            ("ERROR: [youtube] abcdefghijk: Join this channel to get access to members-only content like this video", Unavailable),
            ("ERROR: [youtube] abcdefghijk: This video is available to this channel's members on level: Fictional", Unavailable),
            ("ERROR: [youtube] abcdefghijk: The uploader has not made this video available in your country", Unavailable),
            (
                "ERROR: [youtube] abcdefghijk: Requested format is not available. Use --list-formats for a list of available formats",
                NoStream,
            ),
            ("ERROR: [youtube] abcdefghijk: This live event will begin in 3 hours.", NoStream),
            ("ERROR: [youtube] abcdefghijk: Premieres in 2 days", NoStream),
            (
                "ERROR: [youtube] abcdefghijk: Unable to download API page: ('Unable to connect to proxy', NewConnectionError(\"HTTPSConnection(host='proxy.invalid', port=1): Failed to establish a new connection\")) (caused by ProxyError('...'))",
                ProxyUnreachable,
            ),
            (
                "ERROR: [youtube] abcdefghijk: Unable to download API page: SocksHTTPSConnection(host='www.youtube.com', port=443): Failed to establish a new connection: [Errno 111] Connection refused (caused by TransportError(\"...\"))",
                ProxyUnreachable,
            ),
            ("ERROR: unable to download video data: SocksHTTPSConnection(host='x.invalid', port=443): Failed", ProxyUnreachable),
            ("ERROR: [youtube] abcdefghijk: Unable to download webpage: Tunnel connection failed: 502 Bad Gateway", ProxyUnreachable),
            (
                "ERROR: [youtube] abcdefghijk: Unable to extract initial player response; please report this issue on  https://example.invalid , filling out the appropriate issue template. Confirm you are on the latest version using  yt-dlp -U",
                Downloader,
            ),
            (
                "WARNING: [youtube] abcdefghijk: n challenge solving failed: Some formats may be missing. Ensure you have a supported JavaScript runtime\n\
                 ERROR: [youtube] abcdefghijk: Requested format is not available. Use --list-formats for a list of available formats",
                Downloader,
            ),
            (
                "WARNING: [youtube] No supported JavaScript runtime could be found. Only deno is enabled by default\n\
                 ERROR: [youtube] abcdefghijk: Requested format is not available.",
                Downloader,
            ),
            ("ERROR: unable to download video data: HTTP Error 404: Not Found", Other),
            ("ERROR: [youtube] abcdefghijk: Unable to download webpage: <urlopen error [Errno -3] Temporary failure in name resolution>", Other),
            ("ERROR: unable to write data: [Errno 28] No space left on device", Other),
            ("", Other),
            ("WARNING: [youtube] abcdefghijk: Some formats may be missing", Other),
        ];
        for (output, expected) in cases {
            assert_eq!(class(output), *expected, "{output}");
            // Carriage returns and trailing blanks do not change a line.
            assert_eq!(class(&format!("\r{output}  \r\n")), *expected, "{output}");
        }
    }

    #[test]
    fn quoted_text_cannot_pass_for_another_class() {
        // A phrase counts only at the start of what a downloader line says.
        for output in [
            "ERROR: [youtube] abcdefghijk: Fictional title: HTTP Error 403: Forbidden was the name of the talk",
            "ERROR: [youtube] abcdefghijk: Unable to download: see 'ERROR: unable to download video data: HTTP Error 403: Forbidden'",
            "[download] ERROR: unable to download video data: HTTP Error 403: Forbidden",
            "  ERROR: unable to download video data: HTTP Error 403: Forbidden",
            "Sign in to confirm you're not a bot",
            "ERROR: [youtube] abcdefghijk: Titled \"Private video\" by its uploader",
            "ERROR: [youtube] abcdefghijk: Chapter 2 - Requested format is not available",
            "ERROR: [youtube] abcdefghijk: A talk about SocksHTTPSConnection( and ('Unable to connect to proxy'",
            "INFO: ERROR: [youtube] abcdefghijk: Private video",
            "ERROR:[youtube] abcdefghijk: Private video",
            "error: [youtube] abcdefghijk: Private video",
            "ERROR: [youtube] abcdefghijk: \u{1b}[31mPrivate video",
            "ERROR: [youtube] abcdefghijk: \0Private video",
            "WARNING: [youtube] abcdefghijk: Private video",
            "WARNING: [youtube] abcdefghijk: Sign in to confirm you're not a bot",
        ] {
            assert_eq!(class(output), Other, "{output}");
        }
        // An unusable stream plus a claim that the downloader is at fault only
        // counts when the downloader itself warned about its runtime.
        assert_eq!(
            class("ERROR: [youtube] abcdefghijk: Requested format is not available. No supported JavaScript runtime could be found"),
            NoStream
        );
        // Lines that point at two different failures are not guessed at.
        assert_eq!(
            class(
                "ERROR: [youtube] abcdefghijk: Private video\n\
                 ERROR: unable to download video data: HTTP Error 403: Forbidden"
            ),
            Other
        );
        assert_eq!(
            class(
                "ERROR: [youtube] abcdefghijk: Requested format is not available\n\
                 ERROR: [youtube] abcdefghijk: Video unavailable"
            ),
            Other
        );
        // The same failure repeated is still one failure.
        assert_eq!(
            class("ERROR: [youtube] abcdefghijk: Private video\nERROR: [youtube] abcdefghijk: Private video"),
            Unavailable
        );
    }

    #[test]
    fn binary_and_oversized_output_is_bounded_and_never_panics() {
        let mut binary: Vec<u8> = (0..=255u8).cycle().take(200_000).collect();
        assert_eq!(classify_output(&binary), Other);
        binary.extend_from_slice(b"\nERROR: [youtube] abcdefghijk: Private video\n");
        assert_eq!(classify_output(&binary), Unavailable);
        assert_eq!(classify_output(&[0xff, 0xfe, b'\n', 0xc3]), Other);
        // One enormous line costs no more than a short one.
        let long = format!("ERROR: {}", "A".repeat(STDERR_LIMIT));
        assert_eq!(class(&long), Other);

        // Only the end of the output is held, and a line cut by the limit is dropped.
        let mut flood = Vec::new();
        flood.extend_from_slice(b"ERROR: [youtube] abcdefghijk: Private video\n");
        flood.extend(std::iter::repeat_n(b'x', 3 * STDERR_LIMIT));
        let kept = tail(flood.as_slice(), STDERR_LIMIT);
        assert!(kept.len() <= STDERR_LIMIT);
        assert_eq!(classify_output(&kept), Other);
        flood.extend_from_slice(b"\nERROR: unable to download video data: HTTP Error 429: Too Many Requests\n");
        let kept = tail(flood.as_slice(), STDERR_LIMIT);
        assert!(kept.len() <= STDERR_LIMIT);
        assert!(kept.starts_with(b"ERROR: unable"), "the cut line is dropped");
        assert_eq!(classify_output(&kept), Refused);
        // A cut that lands inside a matching line cannot leave a false start.
        let mut cut = vec![b'y'; STDERR_LIMIT];
        cut.extend_from_slice(b" tail of a line\nERROR: [youtube] abcdefghijk: Video unavailable\n");
        let kept = tail(cut.as_slice(), STDERR_LIMIT);
        assert!(kept.starts_with(b"ERROR: [youtube]"));
        assert_eq!(tail(&b"short"[..], STDERR_LIMIT), b"short");
        assert_eq!(tail(&b""[..], STDERR_LIMIT), b"");
    }

    #[test]
    fn a_skipped_video_is_classified_from_the_listing() {
        let listed = |line: &str| listing(line.as_bytes(), VIDEO);
        let long = listed(r#"{"listed":{"id":"abcdefghijk","duration":7200,"is_live":false}}"#);
        assert_eq!(long.duration, Some(7200.0));
        assert_eq!(classify(b"", &long, 3600, 1 << 20), OverLimit);
        assert_eq!(classify(b"", &long, 7200, 1 << 20), Other);

        let large = listed(
            "noise\n{\"listed\":{\"id\":\"abcdefghijk\",\"duration\":10,\"is_live\":false}}\n\
             {\"selected\":{\"id\":\"abcdefghijk\",\"filesize\":2097152}}\n",
        );
        assert_eq!(large.bytes, Some(2_097_152));
        assert_eq!(classify(b"", &large, 3600, 1 << 20), OverLimit);
        let estimated = listed(r#"{"selected":{"id":"abcdefghijk","filesize":null,"filesize_approx":2097152.4}}"#);
        assert_eq!(estimated.bytes, Some(2_097_152));

        let live = listed(r#"{"listed":{"id":"abcdefghijk","duration":null,"is_live":true}}"#);
        assert_eq!(classify(b"", &live, 3600, 1 << 20), NoStream);

        // An error line outranks the listing, and the listing of another video,
        // an unknown stage or an extra field is ignored.
        assert_eq!(
            classify(b"ERROR: [youtube] abcdefghijk: Private video", &long, 3600, 1 << 20),
            Unavailable
        );
        for ignored in [
            r#"{"listed":{"id":"bbbbbbbbbbb","duration":7200,"is_live":true}}"#,
            r#"{"listed":{"id":"abcdefghijk","duration":7200,"is_live":true,"title":"x"}}"#,
            r#"{"other":{"id":"abcdefghijk","duration":7200}}"#,
            r#"{"listed":{"id":"abcdefghijk","duration":-5}}"#,
            r#"{"selected":{"id":"abcdefghijk","filesize":-1}}"#,
            r#"["listed"]"#,
            "{\"listed\":",
        ] {
            assert_eq!(classify(b"", &listed(ignored), 3600, 1 << 20), Other, "{ignored}");
        }
    }
}
