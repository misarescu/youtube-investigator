use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::evidence::{Chapter, Segment, validate_chapters};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Srt,
    Vtt,
    Txt,
    YtTranscript,
}

fn time_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:(\d{2,5}):)?([0-5]\d):([0-5]\d)([.,])(\d{3})$").unwrap())
}

fn yt_ts_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?").unwrap())
}

fn yt_time_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?[ \t]*$").unwrap())
}

fn yt_inline_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?[ \t]+(\S.*)$").unwrap())
}

fn yt_chapter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[ \t]*(?:chapter|capitolul|chapitre|kapitel|capítulo)\s+\d+\s*[:\-–—]\s*(\S.*)$")
            .unwrap()
    })
}

fn lang_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[lang:([a-zA-Z]{2,3}(?:-[a-zA-Z0-9]{1,8}){0,4})\]").unwrap())
}

fn lang_tag_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\[lang:").unwrap())
}

fn vtt_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^WEBVTT(?:[ \t][^\n]*)?(?:\n[^\n]+)*$").unwrap())
}

fn vtt_note_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^NOTE(?:\s|$)").unwrap())
}

fn vtt_voice_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^<v(?:\.[^ >]+)* ([^>]+)>").unwrap())
}

fn block_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n[ \t]*\n(?:[ \t]*\n)*").unwrap())
}

const YT_UI_HEADERS: &[&str] = &[
    "search transcript",
    "transcript",
    "in this video",
    "caută în transcriere",
    "rechercher dans la transcription",
    "transkript durchsuchen",
    "buscar en la transcripción",
];

const HOUR_SINGULAR: &str = r"(?:hour|heure|oră|ora|Stunde|hora)";
const HOUR_PLURAL: &str = r"(?:hours|heures|ore|Stunden|horas)";
const MIN_SINGULAR: &str = r"(?:minute|minut|Minute|minuto)";
const MIN_PLURAL: &str = r"(?:minutes|minute|Minuten|minutos)";
const SEC_SINGULAR: &str = r"(?:second|seconde|secundă|secunda|Sekunde|segundo)";
const SEC_PLURAL: &str = r"(?:seconds|secondes|secunde|Sekunden|segundos)";
const LABEL_SEP: &str = r"(?:,\s*|\s+(?:and|et|și|si|und|y)\s+|\s+)";

fn is_ui_header(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    YT_UI_HEADERS.contains(&lower.as_str())
}

fn parse_hms(caps: &regex::Captures<'_>) -> (u32, u32, u32) {
    let a: u32 = caps[1].parse().unwrap_or(0);
    let b: u32 = caps[2].parse().unwrap_or(0);
    if let Some(c) = caps.get(3) {
        (a, b, c.as_str().parse().unwrap_or(0))
    } else {
        (0, a, b)
    }
}

/// Build (once per shape) the anchored label pattern for an exact timestamp, mirroring
/// Python's `_spoken_label_regex`: the unit set is chosen by the value, so a singular
/// "1 second" never swallows a following "s" that belongs to the cue text.
fn spoken_label_regex(h: u32, m: u32, s: u32, full: bool) -> &'static Regex {
    static CACHE: [OnceLock<Regex>; 128] = [const { OnceLock::new() }; 128];
    let has_s = s > 0 || (h == 0 && m == 0);
    let key = usize::from(h > 0)
        | usize::from(h == 1) << 1
        | usize::from(m > 0) << 2
        | usize::from(m == 1) << 3
        | usize::from(has_s) << 4
        | usize::from(s == 1) << 5
        | usize::from(full) << 6;
    CACHE[key].get_or_init(|| {
        let mut parts: Vec<String> = Vec::with_capacity(3);
        if h > 0 {
            let unit = if h == 1 { HOUR_SINGULAR } else { HOUR_PLURAL };
            parts.push(format!(r"(?P<h>\d+)\s+{unit}"));
        }
        if m > 0 {
            let unit = if m == 1 { MIN_SINGULAR } else { MIN_PLURAL };
            parts.push(format!(r"(?P<m>\d+)\s+{unit}"));
        }
        if has_s {
            let unit = if s == 1 { SEC_SINGULAR } else { SEC_PLURAL };
            parts.push(format!(r"(?P<s>\d+)\s+{unit}"));
        }
        let mut pattern = parts.join(LABEL_SEP);
        if (h > 0 || m > 0) && s == 0 {
            pattern = format!(r"{pattern}(?:{LABEL_SEP}0\s+{SEC_PLURAL})?");
        }
        let anchored = if full {
            format!("^{pattern}$")
        } else {
            format!("^{pattern}")
        };
        Regex::new(&anchored).expect("spoken label pattern")
    })
}

fn match_spoken_label(rest: &str, h: u32, m: u32, s: u32, full: bool) -> Option<usize> {
    // Fast-path reject: spoken labels always begin with an ASCII digit.
    if !rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let caps = spoken_label_regex(h, m, s, full).captures(rest)?;
    // The pattern captures digit runs; require the exact decimal value like Python's literal.
    for (name, value) in [("h", h), ("m", m), ("s", s)] {
        if let Some(found) = caps.name(name) {
            let digits = found.as_str();
            let canonical = digits == "0" || !digits.starts_with('0');
            if !canonical || digits.parse::<u32>().ok() != Some(value) {
                return None;
            }
        }
    }
    Some(caps.get(0)?.end())
}

fn match_glued_cue(line: &str) -> Option<(f64, (u32, u32, u32), String)> {
    let ts = yt_ts_prefix_re().captures(line)?;
    let ts_end = ts.get(0)?.end();
    let rest = line[ts_end..].trim_start_matches([' ', '\t']);
    if rest.is_empty() {
        return None;
    }
    let (h, m, s) = parse_hms(&ts);
    let label_end = match_spoken_label(rest, h, m, s, false)?;
    let body = rest[label_end..].trim_start_matches([' ', '\t']).to_string();
    Some(((h * 3600 + m * 60 + s) as f64, (h, m, s), body))
}

fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn is_youtube_transcript(text: &str) -> bool {
    let norm = normalize_newlines(text);
    let lines: Vec<&str> = norm.split('\n').filter(|l| !l.trim().is_empty()).collect();
    let mut idx = 0;
    while idx < lines.len() && (is_ui_header(lines[idx]) || yt_chapter_re().is_match(lines[idx])) {
        idx += 1;
    }
    if idx >= lines.len() {
        return false;
    }
    let first = lines[idx];
    if yt_time_line_re().is_match(first) || match_glued_cue(first).is_some() {
        return true;
    }
    if yt_inline_re().is_match(first) {
        let timed = lines[idx..]
            .iter()
            .filter(|l| {
                yt_inline_re().is_match(l)
                    || yt_time_line_re().is_match(l)
                    || match_glued_cue(l).is_some()
            })
            .count();
        return timed >= 2;
    }
    false
}

fn looks_like_unparsed_timestamped_text(text: &str) -> bool {
    let norm = normalize_newlines(text);
    norm.split('\n')
        .filter(|l| yt_ts_prefix_re().is_match(l))
        .count()
        >= 3
}

fn parse_youtube_transcript(
    text: &str,
    max_segments: usize,
    duration: Option<f64>,
) -> Result<(Vec<Segment>, Vec<Chapter>)> {
    let norm = normalize_newlines(text);
    let mut entries: Vec<(f64, (u32, u32, u32), Vec<String>)> = Vec::new();
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut pending_chapter: Option<String> = None;
    let mut seen_content = false;

    let attach_chapter =
        |start: f64, pending: &mut Option<String>, chapters: &mut Vec<Chapter>| -> Result<()> {
            if let Some(title) = pending.take() {
                let ch = Chapter { start, title };
                ch.validate()
                    .map_err(|e| Error::validation(format!("Invalid chapter heading. {e}")))?;
                chapters.push(ch);
            }
            Ok(())
        };

    for line in norm.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if !seen_content && is_ui_header(line) {
            continue;
        }
        if let Some(caps) = yt_chapter_re().captures(line) {
            seen_content = true;
            if entries.last().is_some_and(|e| e.2.is_empty()) {
                return Err(Error::validation(format!(
                    "Empty cue in YouTube transcript entry {}",
                    entries.len()
                )));
            }
            if pending_chapter.is_some() {
                return Err(Error::validation(
                    "Consecutive chapter headings without transcript cues",
                ));
            }
            pending_chapter = Some(caps[1].trim().to_string());
            continue;
        }
        if let Some((start, hms, body)) = match_glued_cue(line) {
            seen_content = true;
            if entries.last().is_some_and(|e| e.2.is_empty()) {
                return Err(Error::validation(format!(
                    "Empty cue in YouTube transcript entry {}",
                    entries.len()
                )));
            }
            if entries.len() >= max_segments {
                return Err(Error::validation("Too many segments"));
            }
            attach_chapter(start, &mut pending_chapter, &mut chapters)?;
            let body_lines = if body.is_empty() {
                Vec::new()
            } else {
                vec![body]
            };
            entries.push((start, hms, body_lines));
            continue;
        }
        if let Some(caps) = yt_time_line_re().captures(line) {
            seen_content = true;
            if entries.last().is_some_and(|e| e.2.is_empty()) {
                return Err(Error::validation(format!(
                    "Empty cue in YouTube transcript entry {}",
                    entries.len()
                )));
            }
            if entries.len() >= max_segments {
                return Err(Error::validation("Too many segments"));
            }
            let (h, m, s) = parse_hms(&caps);
            let start = (h * 3600 + m * 60 + s) as f64;
            attach_chapter(start, &mut pending_chapter, &mut chapters)?;
            entries.push((start, (h, m, s), Vec::new()));
            continue;
        }
        if let Some(caps) = yt_inline_re().captures(line) {
            seen_content = true;
            if entries.last().is_some_and(|e| e.2.is_empty()) {
                return Err(Error::validation(format!(
                    "Empty cue in YouTube transcript entry {}",
                    entries.len()
                )));
            }
            if entries.len() >= max_segments {
                return Err(Error::validation("Too many segments"));
            }
            let (h, m, s) = parse_hms(&caps);
            let start = (h * 3600 + m * 60 + s) as f64;
            attach_chapter(start, &mut pending_chapter, &mut chapters)?;
            entries.push((start, (h, m, s), vec![caps[4].to_string()]));
            continue;
        }
        if entries.is_empty() {
            return Err(Error::validation(
                "Expected a timestamp before YouTube transcript text",
            ));
        }
        let last = entries.last_mut().unwrap();
        if last.2.is_empty() {
            let (h, m, s) = last.1;
            if match_spoken_label(line.trim(), h, m, s, true).is_some() {
                continue;
            }
        }
        last.2.push(line.to_string());
    }

    if pending_chapter.is_some() {
        return Err(Error::validation(
            "Chapter heading at end of transcript has no following cue",
        ));
    }
    if entries.is_empty() {
        return Err(Error::validation("No transcript segments found"));
    }
    if entries.last().unwrap().2.is_empty() {
        return Err(Error::validation(format!(
            "Empty cue in YouTube transcript entry {}",
            entries.len()
        )));
    }
    for idx in 1..entries.len() {
        if entries[idx].0 < entries[idx - 1].0 {
            return Err(Error::validation(format!(
                "Timestamps must not decrease in cue {}",
                idx + 1
            )));
        }
    }
    let last_start = entries.last().unwrap().0;
    if let Some(d) = duration {
        if !d.is_finite() || d <= last_start {
            return Err(Error::validation(
                "Duration must be greater than the final cue start time",
            ));
        }
    }

    // O(N) reverse pass to compute next strictly greater start time for each entry!
    let n = entries.len();
    let mut next_greater: Vec<Option<f64>> = vec![None; n];
    let mut next_val: Option<f64> = None;
    for idx in (0..n).rev() {
        let cur = entries[idx].0;
        if idx + 1 < n && entries[idx + 1].0 > cur {
            next_val = Some(entries[idx + 1].0);
        }
        next_greater[idx] = next_val;
    }

    let mut rows = Vec::with_capacity(n);
    for (idx, (start, _, body_lines)) in entries.into_iter().enumerate() {
        let end = match next_greater[idx] {
            Some(ns) => ns,
            None => duration.unwrap_or(start + 1.0),
        };
        let body = body_lines.join("\n");
        let lang = if let Some(caps) = lang_tag_re().captures(&body) {
            Some(caps[1].to_string())
        } else if lang_tag_prefix_re().is_match(&body) {
            return Err(Error::validation(format!(
                "Invalid [lang:...] tag in cue {}",
                idx + 1
            )));
        } else {
            None
        };
        let seg = Segment {
            start,
            end,
            text: body,
            speaker: None,
            confidence: None,
            language: lang,
        };
        seg.validate()
            .map_err(|e| Error::validation(format!("Invalid cue in entry {}. {e}", idx + 1)))?;
        rows.push(seg);
    }
    validate_chapters(&chapters)
        .map_err(|e| Error::validation(format!("Invalid chapters. {e}")))?;
    Ok((rows, chapters))
}

fn parse_seconds(value: &str, vtt: bool) -> Result<f64> {
    let caps = time_re()
        .captures(value)
        .ok_or_else(|| Error::validation("Invalid cue timestamp"))?;
    let sep = &caps[4];
    if (vtt && sep != ".") || (!vtt && caps.get(1).is_none()) {
        return Err(Error::validation("Invalid cue timestamp"));
    }
    let h: f64 = caps
        .get(1)
        .map(|m| m.as_str().parse::<f64>().unwrap_or(0.0))
        .unwrap_or(0.0);
    let m: f64 = caps[2].parse().unwrap_or(0.0);
    let s: f64 = caps[3].parse().unwrap_or(0.0);
    let ms: f64 = caps[5].parse().unwrap_or(0.0);
    Ok(h * 3600.0 + m * 60.0 + s + ms / 1000.0)
}

fn parse_subtitles(text: &str, vtt: bool, max_segments: usize) -> Result<Vec<Segment>> {
    let trimmed = text.trim_matches('\n');
    let mut blocks: Vec<&str> = block_split_re().split(trimmed).collect();
    if vtt {
        if blocks.is_empty() {
            return Err(Error::validation(
                "Expected WEBVTT header followed by a blank line",
            ));
        }
        let header = blocks.remove(0);
        if !vtt_header_re().is_match(header) || header.contains("-->") {
            return Err(Error::validation(
                "Expected WEBVTT header followed by a blank line",
            ));
        }
    }
    let mut rows = Vec::with_capacity(blocks.len().min(max_segments));
    for (idx, block) in blocks.into_iter().enumerate() {
        let number = idx + 1;
        let mut lines: Vec<&str> = block.split('\n').collect();
        if lines.is_empty() {
            continue;
        }
        if vtt
            && (vtt_note_re().is_match(lines[0])
                || matches!(lines[0], "STYLE" | "REGION"))
        {
            if block.contains("-->") {
                return Err(Error::validation(format!(
                    "Unexpected timing in metadata block {number}"
                )));
            }
            continue;
        }
        if rows.len() >= max_segments {
            return Err(Error::validation("Too many segments"));
        }
        if !lines[0].contains("-->")
            && (vtt || (!lines[0].trim().is_empty() && lines[0].trim().chars().all(|c| c.is_ascii_digit())))
        {
            lines.remove(0);
        }
        if lines.len() < 2 || lines[1..].iter().any(|l| l.contains("-->")) {
            return Err(Error::validation(format!(
                "Missing text or cue separator in block {number}"
            )));
        }
        let timing: Vec<&str> = lines[0].split_whitespace().collect();
        if timing.len() < 3 || timing[1] != "-->" || (!vtt && timing.len() != 3) {
            return Err(Error::validation(format!("Invalid timing in block {number}")));
        }
        let body = lines[1..].join("\n");
        let speaker = if vtt {
            vtt_voice_re().captures(&body).map(|c| c[1].to_string())
        } else {
            None
        };
        let start = parse_seconds(timing[0], vtt)
            .map_err(|_| Error::validation(format!("Invalid cue in block {number}")))?;
        let end = parse_seconds(timing[2], vtt)
            .map_err(|_| Error::validation(format!("Invalid cue in block {number}")))?;
        let seg = Segment {
            start,
            end,
            text: body,
            speaker,
            confidence: None,
            language: None,
        };
        seg.validate()
            .map_err(|e| Error::validation(format!("Invalid cue in block {number}. {e}")))?;
        rows.push(seg);
    }
    Ok(rows)
}

pub fn parse_document(
    data: &[u8],
    fmt: Format,
    max_segments: usize,
    duration: Option<f64>,
) -> Result<(Vec<Segment>, Vec<Chapter>)> {
    let raw = std::str::from_utf8(data)
        .map_err(|_| Error::validation("Expected a UTF-8 transcript"))?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut chapters = Vec::new();
    let rows = match fmt {
        Format::Json => {
            let parsed: Value = serde_json::from_str(text)
                .map_err(|_| Error::validation("Malformed transcript JSON"))?;
            let segs_val = match parsed {
                Value::Object(mut map) => {
                    if let Some(ch_val) = map.remove("chapters") {
                        chapters = serde_json::from_value(ch_val)
                            .map_err(|_| Error::validation("Invalid chapters."))?;
                        validate_chapters(&chapters)
                            .map_err(|e| Error::validation(format!("Invalid chapters. {e}")))?;
                    }
                    map.remove("segments").unwrap_or(Value::Null)
                }
                other => other,
            };
            let arr = segs_val.as_array().ok_or_else(|| {
                Error::validation(format!("Expected an array of up to {max_segments} segments"))
            })?;
            if arr.len() > max_segments {
                return Err(Error::validation(format!(
                    "Expected an array of up to {max_segments} segments"
                )));
            }
            let mut out = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let seg: Segment = serde_json::from_value(item.clone())
                    .map_err(|e| Error::validation(format!("Invalid JSON segment {}. {e}", i + 1)))?;
                seg.validate()
                    .map_err(|e| Error::validation(format!("Invalid JSON segment {}. {e}", i + 1)))?;
                out.push(seg);
            }
            out
        }
        Format::Vtt => parse_subtitles(&normalize_newlines(text), true, max_segments)?,
        Format::Srt => parse_subtitles(&normalize_newlines(text), false, max_segments)?,
        Format::YtTranscript => {
            let (r, c) = parse_youtube_transcript(text, max_segments, duration)?;
            chapters = c;
            r
        }
        Format::Txt => {
            if is_youtube_transcript(text) {
                let (r, c) = parse_youtube_transcript(text, max_segments, duration)?;
                chapters = c;
                r
            } else if looks_like_unparsed_timestamped_text(text) {
                return Err(Error::validation(
                    "Input contains timestamped lines that could not be parsed as a YouTube transcript. \
                     Check the header/timestamp format or import as SRT/VTT/JSON.",
                ));
            } else {
                let d = duration.ok_or_else(|| {
                    Error::validation("Plain text requires the known duration in seconds")
                })?;
                let seg = Segment {
                    start: 0.0,
                    end: d,
                    text: text.to_string(),
                    speaker: None,
                    confidence: None,
                    language: None,
                };
                seg.validate()?;
                vec![seg]
            }
        }
    };
    if rows.is_empty() {
        return Err(Error::validation("No transcript segments found"));
    }
    Ok((rows, chapters))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yt_transcript_linearly() {
        let mut lines = vec!["Transcript".to_string()];
        for i in 0..2000 {
            let s = i * 2;
            lines.push(format!("{}:{:02}", s / 60, s % 60));
            lines.push(format!("Cue {i}"));
        }
        let data = lines.join("\n");
        let (rows, ch) = parse_document(data.as_bytes(), Format::Txt, 100_000, None).unwrap();
        assert_eq!(rows.len(), 2000);
        assert!(ch.is_empty());
        assert_eq!(rows[0].start, 0.0);
        assert_eq!(rows[0].end, 2.0);
    }
}
