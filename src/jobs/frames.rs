//! The parts of frame sampling that do no I/O, so every platform can test them:
//! splitting the decoder's image stream, reading its timestamps, deciding that
//! a picture changed, and holding the stored images to their cap.
use serde::{Deserialize, Serialize};

/// The decoder scales every image so that its longer side is at most this.
pub const MAX_SIDE: u32 = 1280;
/// One sampled image may not be larger than this.
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Side of the square grayscale thumbnail the decoder sends beside each image.
pub const SIGNATURE_SIDE: usize = 16;
pub const SIGNATURE_BYTES: usize = SIGNATURE_SIDE * SIGNATURE_SIDE;
/// A scene score above this is a cut. FFmpeg's own examples use 0.3 to 0.5, and
/// the synthetic hard cuts in the tests score above 0.5 while a caption line
/// appearing on a still picture scores below 0.05.
pub const SCENE_THRESHOLD: f64 = 0.3;
/// Two cuts closer together than this are sampled once.
pub const MIN_GAP_SECONDS: f64 = 0.25;
/// Seconds of video one decoder run covers. A retry resumes after the last finished one.
pub const STRETCH_SECONDS: f64 = 60.0;
/// A thumbnail cell that moved by more than this many of 255 levels has changed.
const CELL_CHANGE: i32 = 24;
/// This many changed cells make a changed picture: a caption line covers more.
const CHANGED_CELLS: usize = 3;
/// So does a shift of the whole picture by this many levels on average.
const MEAN_CHANGE: f64 = 5.0;

/// One image cut out of the decoder's stream, with the size its header states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jpeg {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Why the stream was refused. The caller reports one fixed message for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadStream;

/// Cuts a stream of concatenated JPEG images into single images by following
/// the marker structure, so a marker-like byte pair inside a segment or in the
/// compressed data never ends an image early.
#[derive(Default)]
pub struct JpegSplitter {
    pending: Vec<u8>,
}

impl JpegSplitter {
    /// Add bytes and take every image they complete.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Jpeg>, BadStream> {
        self.pending.extend_from_slice(data);
        let mut images = Vec::new();
        while let Some((length, width, height)) = image_length(&self.pending)? {
            let rest = self.pending.split_off(length);
            let bytes = std::mem::replace(&mut self.pending, rest);
            images.push(Jpeg { bytes, width, height });
        }
        if self.pending.len() > MAX_IMAGE_BYTES {
            return Err(BadStream);
        }
        Ok(images)
    }

    /// The stream must end on an image boundary.
    pub fn finish(&self) -> Result<(), BadStream> {
        if self.pending.is_empty() { Ok(()) } else { Err(BadStream) }
    }
}

/// The length of the complete image at the start of `data`, with its width and
/// height, or `None` while more bytes are needed.
fn image_length(data: &[u8]) -> Result<Option<(usize, u32, u32)>, BadStream> {
    if data.len() < 2 {
        return Ok(None);
    }
    if data[..2] != [0xFF, 0xD8] {
        return Err(BadStream);
    }
    let mut at = 2;
    let mut size = None;
    loop {
        if at + 2 > data.len() {
            return Ok(None);
        }
        if data[at] != 0xFF {
            return Err(BadStream);
        }
        let marker = data[at + 1];
        if marker == 0xFF {
            // A fill byte before a marker.
            at += 1;
            continue;
        }
        at += 2;
        match marker {
            0xD9 => {
                let (width, height) = size.ok_or(BadStream)?;
                if at > MAX_IMAGE_BYTES {
                    return Err(BadStream);
                }
                return Ok(Some((at, width, height)));
            }
            // A second start, a stuffed zero or a restart marker has no place between segments.
            0x00 | 0x01 | 0xD0..=0xD8 => return Err(BadStream),
            _ => {}
        }
        if at + 2 > data.len() {
            return Ok(None);
        }
        let length = usize::from(u16::from_be_bytes([data[at], data[at + 1]]));
        if length < 2 {
            return Err(BadStream);
        }
        if at + length > data.len() {
            return Ok(None);
        }
        if matches!(marker, 0xC0..=0xC2) {
            // Start of frame: precision, then height and width.
            if length < 7 {
                return Err(BadStream);
            }
            let height = u32::from(u16::from_be_bytes([data[at + 3], data[at + 4]]));
            let width = u32::from(u16::from_be_bytes([data[at + 5], data[at + 6]]));
            if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
                return Err(BadStream);
            }
            size = Some((width, height));
        }
        at += length;
        if marker == 0xDA {
            // Compressed data runs to the next marker that is neither a stuffed
            // zero nor a restart marker.
            loop {
                match data[at..].iter().position(|byte| *byte == 0xFF) {
                    None => return Ok(None),
                    Some(offset) => at += offset,
                }
                match data.get(at + 1) {
                    None => return Ok(None),
                    Some(0x00 | 0xD0..=0xD7) => at += 2,
                    Some(0xFF) => at += 1,
                    Some(_) => break,
                }
            }
        }
    }
}

/// The time base the decoder is told to stamp frames in.
pub const TICKS_PER_SECOND: i64 = 1_000_000;

/// One selected frame as the decoder reports it: its presentation timestamp on
/// the file's own clock, and how different it is from the frame before it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stamp {
    /// In ticks. `None` when the decoder printed something that is not a timestamp.
    pub pts: Option<i64>,
    pub scene_score: f64,
}

/// Reads the decoder's `metadata=print` lines. Any other line is ignored, so
/// nothing the decoder says about a hostile file can pass for a timestamp.
#[derive(Default)]
pub struct StampReader {
    open: Option<Stamp>,
    done: Vec<Stamp>,
}

impl StampReader {
    pub fn line(&mut self, line: &str) {
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("frame:") {
            // The exact integer, not the rounded `pts_time` beside it.
            let pts = rest
                .split_ascii_whitespace()
                .find_map(|field| field.strip_prefix("pts:"))
                .and_then(|value| value.parse::<i64>().ok());
            self.done.extend(self.open.take());
            // An unreadable time is kept as one, so the count still matches the images.
            self.open = Some(Stamp { pts, scene_score: 0.0 });
        } else if let Some(value) = line.strip_prefix("lavfi.scene_score=") {
            if let (Some(open), Ok(score)) = (self.open.as_mut(), value.parse::<f64>()) {
                if score.is_finite() {
                    open.scene_score = score.clamp(0.0, 1.0);
                }
            }
        }
    }

    pub fn finish(mut self) -> Vec<Stamp> {
        self.done.extend(self.open.take());
        self.done
    }
}

/// Video codecs a visual job decodes.
pub const VIDEO_CODECS: &[&str] = &["h264", "hevc", "vp9", "av1"];

/// What the packet listing of a file says about its picture, before anything is decoded.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub codec: String,
    /// Presentation time of the first and the end of the last video packet, in seconds.
    pub video_start: f64,
    pub video_end: f64,
    /// Presentation time of the last frame.
    pub video_last: f64,
    /// Presentation time of the first audio packet, when the file has sound.
    pub audio_start: Option<f64>,
    pub packets: u64,
}

/// Why a packet listing cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFault {
    /// Not a listing with timed video packets.
    Unreadable,
    /// A video codec outside `VIDEO_CODECS`.
    Codec,
}

/// Reads FFmpeg's `framecrc` listing of the first video and audio stream.
/// Stream 0 is the picture and stream 1, when present, the sound.
#[derive(Default)]
pub struct ProbeReader {
    kind: [Option<String>; 2],
    codec: Option<String>,
    /// Seconds per timestamp unit.
    unit: [Option<f64>; 2],
    first: [Option<i64>; 2],
    last: Option<i64>,
    end: Option<i64>,
    packets: u64,
    broken: bool,
}

impl ProbeReader {
    pub fn line(&mut self, line: &str) {
        let line = line.trim();
        if let Some(header) = line.strip_prefix('#') {
            let Some((name, value)) = header.split_once(':') else {
                return;
            };
            let mut name = name.split_ascii_whitespace();
            let (Some(field), Some(stream)) = (name.next(), name.next()) else {
                return;
            };
            let Some(stream) = stream.parse::<usize>().ok().filter(|stream| *stream < 2) else {
                return;
            };
            let value = value.trim();
            match field {
                "media_type" => self.kind[stream] = Some(value.to_owned()),
                "codec_id" if stream == 0 => self.codec = Some(value.to_owned()),
                "tb" => {
                    let parts = value.split_once('/').and_then(|(num, den)| {
                        Some((num.parse::<u32>().ok()?, den.parse::<u32>().ok()?))
                    });
                    match parts {
                        Some((num, den)) if num > 0 && den > 0 => {
                            self.unit[stream] = Some(f64::from(num) / f64::from(den));
                        }
                        _ => self.broken = true,
                    }
                }
                _ => {}
            }
            return;
        }
        if line.is_empty() {
            return;
        }
        // stream, dts, pts, duration, size, checksum and optional side data.
        let mut fields = line.split(',').map(str::trim);
        let mut number = || fields.next().and_then(|field| field.parse::<i64>().ok());
        let (Some(stream), Some(_dts), Some(pts), Some(duration)) =
            (number(), number(), number(), number())
        else {
            self.broken = true;
            return;
        };
        // A packet without a timestamp prints the lowest integer.
        if !(0..2).contains(&stream) || pts.unsigned_abs() > 1 << 53 || !(0..=1 << 40).contains(&duration) {
            self.broken = true;
            return;
        }
        let stream = stream as usize;
        self.first[stream] = Some(self.first[stream].map_or(pts, |first| first.min(pts)));
        if stream == 0 {
            self.last = Some(self.last.map_or(pts, |last| last.max(pts)));
            self.end = Some(self.end.map_or(pts + duration, |end| end.max(pts + duration)));
            self.packets += 1;
        }
    }

    pub fn finish(self) -> Result<Probe, ProbeFault> {
        let video = self.kind[0].as_deref() == Some("video");
        let (Some(codec), Some(unit), Some(first), Some(last), Some(end), false, true) =
            (self.codec, self.unit[0], self.first[0], self.last, self.end, self.broken, video)
        else {
            return Err(ProbeFault::Unreadable);
        };
        if !VIDEO_CODECS.contains(&codec.as_str()) {
            return Err(ProbeFault::Codec);
        }
        let audio_start = match (self.kind[1].as_deref(), self.unit[1], self.first[1]) {
            (Some("audio"), Some(unit), Some(first)) => Some(first as f64 * unit),
            (None, _, None) => None,
            _ => return Err(ProbeFault::Unreadable),
        };
        Ok(Probe {
            codec,
            video_start: first as f64 * unit,
            video_last: last as f64 * unit,
            video_end: end as f64 * unit,
            audio_start,
            packets: self.packets,
        })
    }
}

/// True when two thumbnails show different pictures: a few cells changed a
/// lot, as when a line of text appears, or the whole picture shifted a little.
pub fn picture_changed(before: &[u8], after: &[u8]) -> bool {
    if before.len() != SIGNATURE_BYTES || after.len() != SIGNATURE_BYTES {
        return true;
    }
    let mut changed = 0;
    let mut total = 0;
    for (a, b) in before.iter().zip(after) {
        let difference = (i32::from(*a) - i32::from(*b)).abs();
        total += difference;
        if difference > CELL_CHANGE {
            changed += 1;
        }
    }
    changed >= CHANGED_CELLS || f64::from(total) / SIGNATURE_BYTES as f64 > MEAN_CHANGE
}

/// Why an image is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    /// The first frame of the video.
    First,
    /// A detected cut.
    Cut,
    /// The picture changed without a cut.
    Picture,
    /// The on-screen text changed while the picture did not.
    Text,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::Cut => "cut",
            Self::Picture => "picture",
            Self::Text => "text",
        }
    }

    /// Shot changes are kept ahead of everything else once the cap is reached.
    fn shot(self) -> bool {
        matches!(self, Self::First | Self::Cut)
    }
}

/// An image that is to be stored, as kept between stretches and across a retry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kept {
    pub time: f64,
    pub sha256: String,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub reason: Reason,
}

/// Holds the images to store at or under the cap while the video is still
/// being read. When the cap is reached it keeps every second image of the
/// lower class and from then on takes only every second new one, and so on.
/// Shot changes are thinned the same way only when nothing else is left.
/// The result depends on the sequence of offers alone, so a resumed job that
/// restores this state ends with the same images as an uninterrupted one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    cap: usize,
    pub kept: Vec<Kept>,
    /// Offers so far, for shot changes and for the rest.
    seen: [u64; 2],
    /// Take one offer in this many, per class.
    stride: [u64; 2],
    pub cap_reached: bool,
}

impl Selector {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            kept: Vec::new(),
            seen: [0, 0],
            stride: [1, 1],
            cap_reached: false,
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// True until the first image has been offered.
    pub fn untouched(&self) -> bool {
        self.seen == [0, 0]
    }

    /// Whether the next offer of this kind would be kept. Lets the caller skip
    /// staging an image that is going to be turned away.
    pub fn takes(&self, reason: Reason) -> bool {
        let class = usize::from(!reason.shot());
        self.seen[class] % self.stride[class] == 0
    }

    /// Offer an image. Returns the images that left the selection, which may
    /// include the one offered.
    pub fn offer(&mut self, image: Kept) -> Vec<Kept> {
        let class = usize::from(!image.reason.shot());
        let take = self.seen[class] % self.stride[class] == 0;
        self.seen[class] += 1;
        if !take {
            self.cap_reached = true;
            return vec![image];
        }
        self.kept.push(image);
        let mut dropped = Vec::new();
        while self.kept.len() > self.cap {
            self.cap_reached = true;
            let class = usize::from(self.kept.iter().any(|kept| !kept.reason.shot()));
            let mut position = 0;
            let before = self.kept.len();
            let mut remaining = Vec::with_capacity(before);
            for kept in self.kept.drain(..) {
                if usize::from(!kept.reason.shot()) != class {
                    remaining.push(kept);
                    continue;
                }
                if position % 2 == 0 {
                    remaining.push(kept);
                } else {
                    dropped.push(kept);
                }
                position += 1;
            }
            self.kept = remaining;
            self.stride[class] = self.stride[class].saturating_mul(2);
            if self.kept.len() == before {
                // A single image of the lower class cannot be halved. It goes.
                if let Some(at) = self.kept.iter().rposition(|kept| usize::from(!kept.reason.shot()) == class) {
                    dropped.push(self.kept.remove(at));
                }
            }
        }
        dropped
    }
}

/// Stretches of container time, each read by one decoder run. The last one has
/// no end, so a frame at the very end of the file is never cut off, and a
/// short remainder joins the stretch before it.
pub fn plan_stretches(duration: f64) -> Vec<(f64, Option<f64>)> {
    let count = ((duration / STRETCH_SECONDS).floor() as usize).max(1);
    (0..count)
        .map(|index| {
            let start = index as f64 * STRETCH_SECONDS;
            (start, (index + 1 < count).then_some(STRETCH_SECONDS))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal image in the layout the decoder writes: headers, a frame
    /// header, a scan and compressed data with stuffed bytes and restart markers.
    fn jpeg(width: u16, height: u16, scan: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        // A comment that contains the end marker and a start marker.
        out.extend([0xFF, 0xFE, 0x00, 0x08, 0xFF, 0xD9, 0xFF, 0xD8, 0xFF, 0xD9]);
        out.extend([0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        out.extend(height.to_be_bytes());
        out.extend(width.to_be_bytes());
        out.extend([0x01, 0x01, 0x11, 0x00]);
        out.extend([0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        out.extend(scan);
        out.extend([0xFF, 0xD9]);
        out
    }

    #[test]
    fn the_image_stream_is_cut_at_real_boundaries_however_it_arrives() {
        let first = jpeg(640, 360, &[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56, 0xFF, 0xFF, 0x00]);
        let second = jpeg(1280, 720, &[]);
        let third = jpeg(2, 2, &[0xAB; 4096]);
        let stream: Vec<u8> = [first.clone(), second.clone(), third.clone()].concat();
        for step in [1, 2, 3, 7, 64, stream.len()] {
            let mut splitter = JpegSplitter::default();
            let mut images = Vec::new();
            for part in stream.chunks(step) {
                images.extend(splitter.push(part).unwrap());
            }
            splitter.finish().unwrap();
            assert_eq!(images.len(), 3, "step {step}");
            assert_eq!(images[0], Jpeg { bytes: first.clone(), width: 640, height: 360 });
            assert_eq!((images[1].width, images[1].height), (1280, 720));
            assert_eq!(images[2].bytes, third);
        }
        // A stream that stops inside an image is not a stream of images.
        let mut splitter = JpegSplitter::default();
        assert_eq!(splitter.push(&stream[..stream.len() - 1]).unwrap().len(), 2);
        assert_eq!(splitter.finish(), Err(BadStream));
    }

    #[test]
    fn anything_but_bounded_images_stops_the_stream() {
        let refused = |bytes: &[u8]| JpegSplitter::default().push(bytes) == Err(BadStream);
        assert!(refused(b"GIF89a"));
        assert!(refused(&[0xFF, 0xD8, 0x00, 0x00]));
        // No frame header, a zero size, and a side longer than the scaler allows.
        assert!(refused(&[0xFF, 0xD8, 0xFF, 0xD9]));
        assert!(refused(&jpeg(0, 10, &[])));
        assert!(refused(&jpeg(1281, 10, &[])));
        assert!(refused(&jpeg(10, 1281, &[])));
        // A segment shorter than its own length field, and a nested start.
        assert!(refused(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x01]));
        assert!(refused(&[0xFF, 0xD8, 0xFF, 0xD8]));
        // An image that never ends is given up at the size limit.
        let mut splitter = JpegSplitter::default();
        let mut endless = jpeg(16, 16, &[]);
        endless.truncate(endless.len() - 2);
        assert_eq!(splitter.push(&endless), Ok(Vec::new()));
        let mut outcome = Ok(Vec::new());
        for _ in 0..=MAX_IMAGE_BYTES / 65_536 {
            outcome = splitter.push(&[0x55; 65_536]);
            if outcome.is_err() {
                break;
            }
        }
        assert_eq!(outcome, Err(BadStream));
    }

    #[test]
    fn only_the_decoders_own_lines_become_timestamps() {
        let mut reader = StampReader::default();
        for line in [
            "[aac @ 0x1] Codec (aac) not on whitelist 'h264'",
            "frame:0    pts:0       pts_time:0",
            "lavfi.scene_score=0.000000",
            "    Last message repeated 1 times",
            "frame:1    pts:2040000   pts_time:2.04",
            "lavfi.scene_score=0.580513",
            "lavfi.other=7",
            "pts:99 frame:9",
            "frame:2    pts:12345678901   pts_time:12345.7",
            "frame:3    pts:nan pts_time:1",
            "lavfi.scene_score=7",
            "frame:4 pts:99999999999999999999 pts_time:1",
            "lavfi.scene_score=nan",
        ] {
            reader.line(line);
        }
        let stamps = reader.finish();
        assert_eq!(stamps.len(), 5);
        assert_eq!(stamps[0], Stamp { pts: Some(0), scene_score: 0.0 });
        assert_eq!(stamps[1], Stamp { pts: Some(2_040_000), scene_score: 0.580513 });
        // The integer keeps what the rounded seconds beside it lose.
        assert_eq!(stamps[2], Stamp { pts: Some(12_345_678_901), scene_score: 0.0 });
        // A time that is not an integer stays in place, so the caller's count and range checks fail.
        assert_eq!(stamps[3], Stamp { pts: None, scene_score: 1.0 });
        assert_eq!(stamps[4], Stamp { pts: None, scene_score: 0.0 });
        let mut leading = StampReader::default();
        leading.line("lavfi.scene_score=0.5");
        assert!(leading.finish().is_empty());
    }

    fn probe(lines: &[&str]) -> Result<Probe, ProbeFault> {
        let mut reader = ProbeReader::default();
        for line in lines {
            reader.line(line);
        }
        reader.finish()
    }

    #[test]
    fn the_packet_listing_gives_the_codec_and_the_exact_span_of_the_picture() {
        let header = [
            "#extradata 0:       46, 0x367d0fae",
            "#software: Lavf63.1.102",
            "#tb 0: 1/10240",
            "#media_type 0: video",
            "#codec_id 0: h264",
            "#dimensions 0: 320x240",
            "#sar 0: 1/1",
            "#tb 1: 1/44100",
            "#media_type 1: audio",
            "#codec_id 1: aac",
        ];
        // Decode order is not presentation order: the first packet shown is not the first listed.
        let packets = [
            "0,      -2048,       4096,     1024,      759, 0xf197056d",
            "0,      -1024,          0,     1024,       17, 0x22b6049b, F=0x0",
            "1,      21026,      21026,     1024,      256, 0xea44782a, S=1, Skip Samples,       10, 0x00240004",
            "0,      88064,      91136,     1024,       16, 0x1916038a, F=0x0",
            "0,      89088,      90112,     1024,       14, 0x117202d8, F=0x0",
            "1,     418338,     418338,      612,      191, 0x1c205b1c",
        ];
        let lines: Vec<&str> = header.iter().chain(&packets).copied().collect();
        let found = probe(&lines).unwrap();
        assert_eq!(found.codec, "h264");
        assert_eq!(found.video_start, 0.0);
        assert_eq!(found.video_end, 9.0);
        assert_eq!(found.video_last, 8.9);
        assert_eq!(found.packets, 4);
        assert!((found.audio_start.unwrap() - 21026.0 / 44100.0).abs() < 1e-12);

        // No sound.
        let silent: Vec<&str> = header[..7].iter().chain(&packets[..2]).copied().collect();
        assert_eq!(probe(&silent).unwrap().audio_start, None);

        // Another codec is named as such, and is not reported as a damaged file.
        let other: Vec<&str> = lines
            .iter()
            .map(|line| if *line == "#codec_id 0: h264" { "#codec_id 0: mpeg4" } else { *line })
            .collect();
        assert_eq!(probe(&other), Err(ProbeFault::Codec));
    }

    #[test]
    fn a_listing_without_timed_video_packets_is_refused() {
        let good = ["#tb 0: 1/1000", "#media_type 0: video", "#codec_id 0: vp9", "0, 0, 0, 100, 5576, 0xe499f35d"];
        assert!(probe(&good).is_ok());
        for bad in [
            // Nothing, a header alone, and sound in the place of the picture.
            &[][..],
            &good[..3],
            &["#tb 0: 1/1000", "#media_type 0: audio", "#codec_id 0: vp9", good[3]],
            // No time base, a zero one, and one that is not a fraction.
            &[good[1], good[2], good[3]],
            &["#tb 0: 1/0", good[1], good[2], good[3]],
            &["#tb 0: fast", good[1], good[2], good[3]],
            // A packet with no timestamp, a third stream, a negative length and text for a number.
            &[good[0], good[1], good[2], "0, 0, -9223372036854775808, 100, 1, 0x0"],
            &[good[0], good[1], good[2], good[3], "2, 0, 0, 100, 1, 0x0"],
            &[good[0], good[1], good[2], "0, 0, 0, -5, 1, 0x0"],
            &[good[0], good[1], good[2], "0, 0, soon, 100, 1, 0x0"],
            &[good[0], good[1], good[2], good[3], "Input #0, matroska"],
            // Sound packets that no header announced.
            &[good[0], good[1], good[2], good[3], "1, 0, 0, 23, 256, 0xea44782a"],
        ] {
            assert_eq!(probe(bad), Err(ProbeFault::Unreadable), "{bad:?}");
        }
    }

    #[test]
    fn a_line_of_text_or_a_shifted_picture_counts_as_a_change_and_noise_does_not() {
        let still = [120u8; SIGNATURE_BYTES];
        let mut noisy = still;
        for (index, cell) in noisy.iter_mut().enumerate() {
            *cell = if index % 2 == 0 { 117 } else { 123 };
        }
        assert!(!picture_changed(&still, &still));
        assert!(!picture_changed(&still, &noisy));
        // A caption line: one row of cells turns bright.
        let mut caption = still;
        caption[13 * SIGNATURE_SIDE + 3..13 * SIGNATURE_SIDE + 13].fill(230);
        assert!(picture_changed(&still, &caption));
        // Two changed cells are not enough. Three are.
        let mut speck = still;
        speck[..2].fill(255);
        assert!(!picture_changed(&still, &speck));
        speck[2] = 255;
        assert!(picture_changed(&still, &speck));
        // A fade of the whole picture.
        assert!(picture_changed(&still, &[127u8; SIGNATURE_BYTES]));
        assert!(!picture_changed(&still, &[124u8; SIGNATURE_BYTES]));
        assert!(picture_changed(&still, &still[..10]));
    }

    fn image(time: f64, reason: Reason) -> Kept {
        Kept {
            time,
            sha256: format!("{:064x}", time as u64),
            bytes: 1,
            width: 16,
            height: 16,
            reason,
        }
    }

    #[test]
    fn the_cap_keeps_shot_changes_ahead_of_other_images_and_spreads_what_it_keeps() {
        // Under the cap everything is kept, in time order.
        let mut selector = Selector::new(600);
        for index in 0..600 {
            let reason = if index % 3 == 0 { Reason::Cut } else { Reason::Picture };
            assert!(selector.offer(image(index as f64, reason)).is_empty());
        }
        assert_eq!(selector.kept.len(), 600);
        assert!(!selector.cap_reached);

        // 10 cuts among 100 picture changes with room for 20.
        let mut selector = Selector::new(20);
        let mut dropped = 0;
        for index in 0..110 {
            let reason = match index {
                0 => Reason::First,
                _ if index % 11 == 0 => Reason::Cut,
                _ if index % 2 == 0 => Reason::Text,
                _ => Reason::Picture,
            };
            let takes = selector.takes(reason);
            let out = selector.offer(image(index as f64, reason));
            assert!(takes || out.len() == 1 && out[0].time == index as f64);
            dropped += out.len();
            assert!(selector.kept.len() <= 20);
        }
        assert!(selector.cap_reached);
        assert_eq!(dropped + selector.kept.len(), 110);
        let shots = selector.kept.iter().filter(|kept| kept.reason.shot()).count();
        assert_eq!(shots, 10);
        assert!(selector.kept.len() >= 15);
        assert!(selector.kept.windows(2).all(|pair| pair[0].time < pair[1].time));
        // The rest are spread over the whole video, not bunched at its start.
        let others: Vec<f64> = selector
            .kept
            .iter()
            .filter(|kept| !kept.reason.shot())
            .map(|kept| kept.time)
            .collect();
        assert!(others.first().unwrap() < &20.0 && others.last().unwrap() > &90.0);

        // More cuts than room: the other images go first, then cuts are thinned.
        let mut selector = Selector::new(4);
        for index in 0..40 {
            let reason = if index % 4 == 1 { Reason::Picture } else { Reason::Cut };
            selector.offer(image(index as f64, reason));
            assert!(selector.kept.len() <= 4);
        }
        assert!(selector.kept.iter().all(|kept| kept.reason == Reason::Cut));
        assert_eq!(selector.kept.len(), 4);
        assert_eq!(selector.kept[0].time, 0.0);

        // A cap of one keeps the first shot change.
        let mut selector = Selector::new(1);
        for index in 0..9 {
            let reason = if index % 2 == 0 { Reason::Cut } else { Reason::Picture };
            selector.offer(image(index as f64, reason));
        }
        assert_eq!(selector.kept, [image(0.0, Reason::Cut)]);
    }

    #[test]
    fn a_restored_selection_continues_exactly_where_it_stopped() {
        let offers: Vec<Kept> = (0..500)
            .map(|index| {
                image(index as f64, if index % 7 == 0 { Reason::Cut } else { Reason::Picture })
            })
            .collect();
        let mut whole = Selector::new(32);
        for offer in &offers {
            whole.offer(offer.clone());
        }
        let mut first = Selector::new(32);
        for offer in &offers[..211] {
            first.offer(offer.clone());
        }
        let mut resumed: Selector =
            serde_json::from_str(&serde_json::to_string(&first).unwrap()).unwrap();
        for offer in &offers[211..] {
            resumed.offer(offer.clone());
        }
        assert_eq!(resumed, whole);
    }

    #[test]
    fn stretches_cover_the_whole_video_and_the_last_one_is_open() {
        assert_eq!(plan_stretches(0.5), [(0.0, None)]);
        assert_eq!(plan_stretches(60.0), [(0.0, None)]);
        assert_eq!(plan_stretches(119.9), [(0.0, None)]);
        assert_eq!(plan_stretches(120.0), [(0.0, Some(60.0)), (60.0, None)]);
        let long = plan_stretches(3600.5);
        assert_eq!(long.len(), 60);
        assert_eq!(long[58], (3480.0, Some(60.0)));
        assert_eq!(long[59], (3540.0, None));
    }
}
