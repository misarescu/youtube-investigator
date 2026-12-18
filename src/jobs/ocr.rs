//! On-screen text: the one pinned engine, what its output must look like, and
//! how the lines of each sample become timed passages.
//!
//! Everything the engine returns is untrusted text. It is checked here, stored
//! as quoted evidence and never interpreted.
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

/// The engine, its package version and its models. One set per release.
pub const ENGINE: &str = "rapidocr";
pub const ENGINE_VERSION: &str = "3.10.1";
pub const MODEL: &str = "PP-OCRv6-small";
pub const MODEL_SOURCE: &str = "RapidAI/RapidOCR v3.10.0, inside the rapidocr 3.10.1 wheel";
pub const MODEL_LICENSE: &str = "Apache-2.0";
/// Changes whenever the binding, or the rules here that drop lines, would
/// read the same frame differently.
pub const BINDING_REVISION: u32 = 2;

/// A model file as the engine's package ships it.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ModelFile {
    pub role: &'static str,
    pub name: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

pub const MODELS: &[ModelFile] = &[
    ModelFile {
        role: "det",
        name: "PP-OCRv6_det_small.onnx",
        sha256: "090f04abcd9d9a7498bc4ebf677e4cb9bdce1fe4197ddb7e529f1ef44e1ff94f",
        bytes: 9_929_594,
    },
    ModelFile {
        role: "rec",
        name: "PP-OCRv6_rec_small.onnx",
        sha256: "6f327246b50388f3c176ae304bd95767ea6dc0c9ae92153ef8cbe210b3c14884",
        bytes: 21_234_383,
    },
];

/// One value for the engine, its version, the binding and every model file.
pub fn model_revision() -> String {
    let files: Vec<_> = MODELS
        .iter()
        .map(|file| json!([file.name, file.bytes, file.sha256]))
        .collect();
    hex::encode(Sha256::digest(
        json!([ENGINE, ENGINE_VERSION, BINDING_REVISION, files]).to_string(),
    ))
}

pub const MAX_LINE_CHARS: usize = 20_000;
/// More lines than any frame of 1280 pixels can hold.
pub const MAX_LINES: usize = 2_000;
/// Passages get at least this length, so one seen at the last instant is valid.
pub const MIN_PASSAGE_SECONDS: f64 = 0.001;

/// The corners of a line in pixels of the frame, clockwise from the top left.
pub type Corners = [[i64; 2]; 4];

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub text: String,
    #[serde(rename = "box")]
    pub corners: Corners,
    pub confidence: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    width: u32,
    height: u32,
    lines: Vec<Line>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    frames: Vec<Page>,
}

/// The engine's output did not have the agreed form.
#[derive(Debug, PartialEq, Eq)]
pub struct Invalid;

/// Check everything the binding wrote for frames of the given sizes. One bad
/// line refuses the whole output.
pub fn parse(data: &[u8], sizes: &[(u32, u32)]) -> Result<Vec<Vec<Line>>, Invalid> {
    let output: Output = serde_json::from_slice(data).map_err(|_| Invalid)?;
    if output.frames.len() != sizes.len() {
        return Err(Invalid);
    }
    let mut pages = Vec::with_capacity(sizes.len());
    for (page, &(width, height)) in output.frames.into_iter().zip(sizes) {
        if (page.width, page.height) != (width, height) || page.lines.len() > MAX_LINES {
            return Err(Invalid);
        }
        for line in &page.lines {
            let inside = line.corners.iter().all(|[x, y]| {
                (0..=i64::from(width)).contains(x) && (0..=i64::from(height)).contains(y)
            });
            let sure = line.confidence.is_finite() && (0.0..=1.0).contains(&line.confidence);
            if !inside
                || !sure
                || line.text.contains('\0')
                || line.text.chars().count() > MAX_LINE_CHARS
            {
                return Err(Invalid);
            }
        }
        pages.push(page.lines);
    }
    Ok(pages)
}

/// The text of one sample: its lines in reading order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub lines: Vec<String>,
    pub boxes: Vec<Corners>,
    /// The lowest confidence of any line.
    pub confidence: f64,
}

fn extent(corners: &Corners) -> (i64, i64, i64) {
    let top = corners.iter().map(|corner| corner[1]).min().unwrap_or(0);
    let bottom = corners.iter().map(|corner| corner[1]).max().unwrap_or(0);
    let left = corners.iter().map(|corner| corner[0]).min().unwrap_or(0);
    (top, bottom, left)
}

/// A stray line is at most this many characters long.
pub const STRAY_CHARS: usize = 2;
/// A line the engine is at least this sure of is never a stray.
pub const STRAY_CONFIDENCE: f64 = 0.9;

/// The writing systems the engine tells apart badly on stylized graphics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    Latin,
    Cyrillic,
    Greek,
    /// Han, kana and hangul.
    Cjk,
    Arabic,
    Hebrew,
}

const SCRIPTS: [Script; 6] =
    [Script::Latin, Script::Cyrillic, Script::Greek, Script::Cjk, Script::Arabic, Script::Hebrew];

fn script(c: char) -> Option<Script> {
    Some(match c as u32 {
        0x41..=0x5A | 0x61..=0x7A | 0xC0..=0x24F | 0x1E00..=0x1EFF if c.is_alphabetic() => Script::Latin,
        0x370..=0x3FF | 0x1F00..=0x1FFF if c.is_alphabetic() => Script::Greek,
        0x400..=0x52F => Script::Cyrillic,
        0x590..=0x5FF => Script::Hebrew,
        0x600..=0x6FF | 0x750..=0x77F => Script::Arabic,
        0x1100..=0x11FF | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        | 0xF900..=0xFAFF | 0x20000..=0x2FA1F => Script::Cjk,
        _ => return None,
    })
}

/// Letters of each script in a text, in the order of `SCRIPTS`.
fn letters(text: &str) -> [usize; 6] {
    let mut counts = [0; 6];
    for found in text.chars().filter_map(script) {
        counts[SCRIPTS.iter().position(|one| *one == found).unwrap_or(0)] += 1;
    }
    counts
}

/// Which lines are stray glyphs: a line of one or two characters, all of them
/// letters of a script that is not the one most of the frame's letters are
/// in, which the engine is less than `STRAY_CONFIDENCE` sure of. A stylized
/// title in English is often read with a few such Han characters beside it.
/// A frame whose scripts tie has no main script, and nothing in it is stray.
fn strays(lines: &[Line]) -> Vec<bool> {
    let mut total = [0; 6];
    for line in lines {
        for (sum, count) in total.iter_mut().zip(letters(&line.text)) {
            *sum += count;
        }
    }
    let most = total.iter().copied().max().unwrap_or(0);
    let main = (most > 0 && total.iter().filter(|count| **count == most).count() == 1)
        .then(|| total.iter().position(|count| *count == most))
        .flatten();
    lines
        .iter()
        .map(|line| {
            let text = line.text.trim();
            let chars = text.chars().count();
            let own = letters(text);
            main.is_some_and(|main| {
                chars <= STRAY_CHARS
                    && line.confidence < STRAY_CONFIDENCE
                    && own[main] == 0
                    && own.iter().sum::<usize>() == chars
            })
        })
        .collect()
}

/// Put the lines of a frame in reading order: rows from the top, and within a
/// row from the left. Lines below `min_confidence` and lines without text are
/// left out, and with `drop_strays` so are stray glyphs of another script.
/// `None` means the frame shows no text.
pub fn read(lines: Vec<Line>, min_confidence: f64, drop_strays: bool) -> Option<Reading> {
    let lines: Vec<Line> = lines
        .into_iter()
        .filter(|line| line.confidence >= min_confidence && !line.text.trim().is_empty())
        .collect();
    let stray = if drop_strays { strays(&lines) } else { vec![false; lines.len()] };
    let mut lines: Vec<(i64, i64, i64, Line)> = lines
        .into_iter()
        .zip(stray)
        .filter(|(_, stray)| !stray)
        .map(|(line, _)| line)
        .map(|line| {
            let (top, bottom, left) = extent(&line.corners);
            (top, bottom, left, line)
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines.sort_by(|a, b| (a.0, a.2).cmp(&(b.0, b.2)).then_with(|| a.3.text.cmp(&b.3.text)));
    // Two lines share a row when the middle of one lies within the height of the other.
    let mut rows: Vec<Vec<(i64, i64, i64, Line)>> = Vec::new();
    for line in lines {
        let middle = (line.0 + line.1) / 2;
        match rows.last_mut() {
            Some(row) if middle >= row[0].0 && middle <= row[0].1 => row.push(line),
            _ => rows.push(vec![line]),
        }
    }
    let mut reading = Reading {
        lines: Vec::new(),
        boxes: Vec::new(),
        confidence: 1.0,
    };
    for mut row in rows {
        row.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.3.text.cmp(&b.3.text)));
        for (_, _, _, line) in row {
            reading.confidence = reading.confidence.min(line.confidence);
            reading.lines.push(line.text);
            reading.boxes.push(line.corners);
        }
    }
    Some(reading)
}

/// Text compared across samples: whitespace runs count as one space.
fn normalized(lines: &[String]) -> String {
    lines
        .iter()
        .flat_map(|line| line.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Text that stayed on screen from `start` until `end`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextPassage {
    pub start: f64,
    pub end: f64,
    /// The original lines of the first sample, joined by line breaks.
    pub text: String,
    pub confidence: f64,
    /// SHA-256 of the sampled image where the text first appeared.
    pub frame: String,
    /// One box per line of `text`, in pixels of that image.
    pub boxes: Vec<Corners>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    start: f64,
    frame: String,
    reading: Reading,
}

/// The on-screen text exceeds what one source may hold.
#[derive(Debug, PartialEq, Eq)]
pub struct TooMuch;

/// Follows the text from sample to sample. Kept with a job's progress, so a
/// retry continues in the middle of a passage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Texts {
    pub passages: Vec<TextPassage>,
    open: Option<Open>,
    /// The normalized text of the last sample. Empty when it showed none.
    last: String,
    bytes: usize,
}

impl Texts {
    /// Take the text of the sample at `time`, whose image has the hash `frame`.
    /// True when the text on screen is not what the sample before it showed.
    pub fn sample(
        &mut self,
        time: f64,
        frame: &str,
        reading: Option<Reading>,
        max_passages: usize,
        max_bytes: usize,
    ) -> Result<bool, TooMuch> {
        let now = reading.as_ref().map(|reading| normalized(&reading.lines)).unwrap_or_default();
        if now == self.last {
            return Ok(false);
        }
        self.close(time, max_passages, max_bytes)?;
        self.last = now;
        self.open = reading.map(|reading| Open {
            start: time,
            frame: frame.to_owned(),
            reading,
        });
        Ok(true)
    }

    /// End the passage on screen, if any, at `time`.
    fn close(&mut self, time: f64, max_passages: usize, max_bytes: usize) -> Result<(), TooMuch> {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        let end = time.max(open.start + MIN_PASSAGE_SECONDS);
        // A passage holds at most MAX_LINE_CHARS characters. A frame with more
        // text than that becomes several passages over the same time.
        let mut lines = open.reading.lines.into_iter().zip(open.reading.boxes).peekable();
        while lines.peek().is_some() {
            let (mut text, mut boxes, mut chars) = (String::new(), Vec::new(), 0);
            while let Some((line, _)) = lines.peek() {
                let more = line.chars().count() + usize::from(!text.is_empty());
                if !text.is_empty() && chars + more > MAX_LINE_CHARS {
                    break;
                }
                let (line, corners) = lines.next().unwrap();
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&line);
                boxes.push(corners);
                chars += more;
            }
            self.bytes += text.len();
            if self.passages.len() >= max_passages || self.bytes > max_bytes {
                return Err(TooMuch);
            }
            self.passages.push(TextPassage {
                start: open.start,
                end,
                text,
                confidence: open.reading.confidence,
                frame: open.frame.clone(),
                boxes,
            });
        }
        Ok(())
    }

    /// The passages of the whole video, which ends at `end`.
    pub fn finish(
        mut self,
        end: f64,
        max_passages: usize,
        max_bytes: usize,
    ) -> Result<Vec<TextPassage>, TooMuch> {
        self.close(end, max_passages, max_bytes)?;
        Ok(self.passages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, left: i64, top: i64, confidence: f64) -> Line {
        Line {
            text: text.into(),
            corners: [[left, top], [left + 100, top], [left + 100, top + 20], [left, top + 20]],
            confidence,
        }
    }

    fn page(lines: &str) -> Vec<u8> {
        format!(r#"{{"frames":[{{"width":640,"height":360,"lines":[{lines}]}}]}}"#).into_bytes()
    }

    #[test]
    fn output_is_checked_line_by_line() {
        let good = r#"{"text":"Știință","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.0}"#;
        let pages = parse(&page(good), &[(640, 360)]).unwrap();
        assert_eq!(pages[0][0].text, "Știință");
        assert_eq!(parse(&page(""), &[(640, 360)]).unwrap(), vec![Vec::new()]);
        // The frame must be the one that was sent.
        assert_eq!(parse(&page(good), &[(640, 361)]), Err(Invalid));
        assert_eq!(parse(&page(good), &[]), Err(Invalid));
        assert_eq!(parse(&page(good), &[(640, 360), (640, 360)]), Err(Invalid));
        let long = "a".repeat(MAX_LINE_CHARS + 1);
        for bad in [
            r#"{"text":"a","box":[[0,0],[641,0],[640,360],[0,360]],"confidence":1.0}"#.to_owned(),
            r#"{"text":"a","box":[[0,-1],[640,0],[640,360],[0,360]],"confidence":1.0}"#.to_owned(),
            r#"{"text":"a","box":[[0,0],[640,0],[640,360]],"confidence":1.0}"#.to_owned(),
            r#"{"text":"a","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.01}"#.to_owned(),
            r#"{"text":"a","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":-0.1}"#.to_owned(),
            r#"{"text":"a","box":[[0,0],[640,0],[640,360],[0,360]]}"#.to_owned(),
            r#"{"text":"a\u0000","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.0}"#.to_owned(),
            r#"{"text":"\ud800","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.0}"#.to_owned(),
            r#"{"text":7,"box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.0}"#.to_owned(),
            r#"{"text":"a","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.0,"more":1}"#.to_owned(),
            format!(r#"{{"text":"{long}","box":[[0,0],[640,0],[640,360],[0,360]],"confidence":1.0}}"#),
        ] {
            assert_eq!(parse(&page(&bad), &[(640, 360)]), Err(Invalid), "{}", &bad[..bad.len().min(90)]);
            // A good line beside it does not save the output.
            assert_eq!(parse(&page(&format!("{good},{bad}")), &[(640, 360)]), Err(Invalid));
        }
        assert_eq!(parse(b"\xff", &[]), Err(Invalid));
        assert_eq!(parse(br#"{"frames":[],"note":"x"}"#, &[]), Err(Invalid));
    }

    #[test]
    fn lines_are_read_by_row_then_from_the_left() {
        let reading = read(
            vec![
                line("right", 300, 12, 0.9),
                line("below", 40, 200, 0.7),
                line("left", 20, 8, 0.8),
                line("   ", 0, 100, 0.1),
            ],
            0.0,
            true,
        )
        .unwrap();
        assert_eq!(reading.lines, ["left", "right", "below"]);
        assert_eq!(reading.confidence, 0.7);
        assert_eq!(reading.boxes[2][0], [40, 200]);
        assert_eq!(read(vec![line(" ", 0, 0, 0.9)], 0.0, true), None);
        // The threshold drops lines, and its default of zero drops none.
        let kept = read(vec![line("sure", 0, 0, 0.9), line("unsure", 0, 50, 0.2)], 0.5, true).unwrap();
        assert_eq!(kept.lines, ["sure"]);
        assert_eq!(read(vec![line("unsure", 0, 50, 0.0)], 0.0, true).unwrap().confidence, 0.0);
    }

    #[test]
    fn stray_glyphs_of_another_script_are_left_out() {
        let texts = |lines: Vec<Line>| read(lines, 0.0, true).map(|reading| reading.lines).unwrap_or_default();
        // A stylized English title read with four Han characters beside it.
        let title = |confidence: f64| {
            vec![
                line("Two Minute Papers", 0, 0, 0.95),
                line("中", 0, 40, confidence),
                line("高", 150, 40, confidence),
                line("小", 0, 80, confidence),
                line("国", 0, 120, confidence),
            ]
        };
        assert_eq!(texts(title(0.5)), ["Two Minute Papers"]);
        // With the rule switched off, every line the engine read is kept.
        assert_eq!(read(title(0.5), 0.0, false).unwrap().lines.len(), 5);
        // The engine was sure of them, so they stay.
        assert_eq!(texts(title(STRAY_CONFIDENCE)).len(), 5);
        // Longer text in another script is content, however unsure.
        assert_eq!(texts(vec![line("Learn Chinese today", 0, 0, 0.9), line("中文课", 0, 40, 0.3)]).len(), 2);
        // In a frame mostly in that script nothing is stray, and the lone Latin letters are.
        let page = vec![line("人工智能的未来", 0, 0, 0.9), line("中", 0, 40, 0.4), line("AI", 0, 80, 0.4)];
        assert_eq!(texts(page), ["人工智能的未来", "中"]);
        // Digits and signs belong to no script and are never stray.
        assert_eq!(texts(vec![line("Score", 0, 0, 0.9), line("42", 0, 40, 0.2), line("→", 0, 80, 0.2)]).len(), 3);
        // Romanian and Cyrillic letters are told apart, and accents are Latin.
        assert_eq!(texts(vec![line("Știință și artă", 0, 0, 0.9), line("ță", 0, 40, 0.2), line("Ж", 0, 80, 0.2)]), ["Știință și artă", "ță"]);
        // Scripts that tie leave no main script.
        assert_eq!(texts(vec![line("ab", 0, 0, 0.2), line("中国", 0, 40, 0.2)]).len(), 2);
    }

    fn shown(text: &str) -> Option<Reading> {
        read(vec![line(text, 0, 0, 0.9)], 0.0, true)
    }

    #[test]
    fn equal_text_on_consecutive_samples_is_one_passage() {
        let mut texts = Texts::default();
        let big = usize::MAX;
        assert!(!texts.sample(0.0, "a", None, big, big).unwrap());
        assert!(texts.sample(2.0, "b", shown("Bun  venit"), big, big).unwrap());
        // Only the spacing differs, so the passage goes on with its first text.
        assert!(!texts.sample(4.0, "c", shown("Bun venit"), big, big).unwrap());
        assert!(texts.sample(6.0, "d", shown("Bun venit!"), big, big).unwrap());
        assert!(texts.sample(8.0, "e", None, big, big).unwrap());
        assert!(texts.sample(9.0, "f", shown("Sfârșit"), big, big).unwrap());
        let snapshot = serde_json::to_string(&texts).unwrap();
        let texts: Texts = serde_json::from_str(&snapshot).unwrap();
        let passages = texts.finish(9.0, big, big).unwrap();
        let seen: Vec<_> = passages
            .iter()
            .map(|p| (p.start, p.end, p.text.as_str(), p.frame.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (2.0, 6.0, "Bun  venit", "b"),
                (6.0, 8.0, "Bun venit!", "d"),
                (9.0, 9.0 + MIN_PASSAGE_SECONDS, "Sfârșit", "f"),
            ]
        );
    }

    #[test]
    fn a_source_holds_a_bounded_amount_of_text() {
        let mut texts = Texts::default();
        texts.sample(0.0, "a", shown("one"), 1, 100).unwrap();
        texts.sample(1.0, "b", shown("two"), 1, 100).unwrap();
        assert_eq!(texts.sample(2.0, "c", shown("three"), 1, 100), Err(TooMuch));
        let mut texts = Texts::default();
        texts.sample(0.0, "a", shown("12345"), 9, 4).unwrap();
        assert_eq!(texts.finish(1.0, 9, 4), Err(TooMuch));
        // A frame with more text than one passage holds becomes several.
        let lines = (0..3).map(|row| line(&"x".repeat(MAX_LINE_CHARS - 1), 0, row * 30, 0.9)).collect();
        let mut texts = Texts::default();
        texts.sample(0.0, "a", read(lines, 0.0, true), 9, usize::MAX).unwrap();
        let passages = texts.finish(5.0, 9, usize::MAX).unwrap();
        assert_eq!(passages.len(), 3);
        assert!(passages.iter().all(|p| p.boxes.len() == 1 && p.start == 0.0 && p.end == 5.0));
    }

    #[test]
    fn the_revision_covers_every_model_file() {
        let revision = model_revision();
        assert_eq!(revision.len(), 64);
        assert_eq!(MODELS.len(), 2);
        assert!(MODELS.iter().all(|file| file.sha256.len() == 64 && file.bytes > 0));
    }
}
