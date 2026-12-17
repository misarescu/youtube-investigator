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

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDocument {
    pub segments: Vec<Segment>,
    pub chapters: Vec<Chapter>,
    pub warnings: Vec<String>,
}

fn format_line_snippet(line: &str) -> String {
    let clean = line.trim_end_matches('\r');
    if clean.chars().count() <= 120 {
        clean.to_string()
    } else {
        let prefix: String = clean.chars().take(117).collect();
        format!("{prefix}...")
    }
}

fn parse_error_at(msg: impl std::fmt::Display, line_no: usize, line: &str) -> Error {
    let snippet = format_line_snippet(line);
    Error::validation(format!("{msg} (line {line_no}: \"{snippet}\")"))
}

fn first_nonempty_line(text: &str) -> (usize, &str) {
    text.split('\n')
        .enumerate()
        .find(|(_, l)| !l.trim().is_empty())
        .map(|(idx, l)| (idx + 1, l))
        .unwrap_or((1, ""))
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

const YT_UI_HEADERS: &[&str] = &[
    "search transcript",
    "transcript",
    "in this video",
    "chapters",
    "caută în transcriere",
    "capitole",
    "rechercher dans la transcription",
    "chapitres",
    "transkript durchsuchen",
    "kapitel",
    "buscar en la transcripción",
    "capítulos",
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
/// The unit set is chosen by the value, so a singular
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
    // The pattern captures digit runs; require the exact decimal value.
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

struct YtEntry {
    start: f64,
    hms: (u32, u32, u32),
    body_lines: Vec<String>,
    line_no: usize,
    raw_line: String,
    first_body_line_no: Option<usize>,
}

fn parse_youtube_transcript(
    text: &str,
    max_segments: usize,
    duration: Option<f64>,
) -> Result<ParsedDocument> {
    let norm = normalize_newlines(text);
    let mut entries: Vec<YtEntry> = Vec::new();
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut chapter_lines: Vec<(usize, String)> = Vec::new();
    let mut pending_chapter: Option<(usize, String, String)> = None;
    let mut warnings: Vec<String> = Vec::new();
    let mut seen_content = false;

    let attach_chapter = |start: f64,
                          pending: &mut Option<(usize, String, String)>,
                          chapters: &mut Vec<Chapter>,
                          chapter_lines: &mut Vec<(usize, String)>|
     -> Result<()> {
        if let Some((ch_line, title, ch_raw)) = pending.take() {
            let ch = Chapter { start, title };
            ch.validate()
                .map_err(|e| parse_error_at(format!("Invalid chapter heading. {e}"), ch_line, &ch_raw))?;
            chapters.push(ch);
            chapter_lines.push((ch_line, ch_raw));
        }
        Ok(())
    };

    for (idx, line) in norm.split('\n').enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            continue;
        }
        if !seen_content && is_ui_header(line) {
            continue;
        }
        if let Some(caps) = yt_chapter_re().captures(line) {
            seen_content = true;
            if let Some(last) = entries.last() {
                if last.body_lines.is_empty() {
                    return Err(parse_error_at(
                        format!("Empty cue in YouTube transcript entry {}", entries.len()),
                        last.line_no,
                        &last.raw_line,
                    ));
                }
            }
            if let Some((prev_line, prev_title, _)) = pending_chapter.take() {
                warnings.push(format!(
                    "Dropped empty chapter heading '{prev_title}' at line {prev_line} (no transcript cues before next chapter)"
                ));
            }
            pending_chapter = Some((line_no, caps[1].trim().to_string(), line.to_string()));
            continue;
        }
        if let Some((start, hms, body)) = match_glued_cue(line) {
            seen_content = true;
            if let Some(last) = entries.last() {
                if last.body_lines.is_empty() {
                    return Err(parse_error_at(
                        format!("Empty cue in YouTube transcript entry {}", entries.len()),
                        last.line_no,
                        &last.raw_line,
                    ));
                }
            }
            if entries.len() >= max_segments {
                return Err(parse_error_at("Too many segments", line_no, line));
            }
            attach_chapter(start, &mut pending_chapter, &mut chapters, &mut chapter_lines)?;
            let (body_lines, first_body_line_no) = if body.is_empty() {
                (Vec::new(), None)
            } else {
                (vec![body], Some(line_no))
            };
            entries.push(YtEntry {
                start,
                hms,
                body_lines,
                line_no,
                raw_line: line.to_string(),
                first_body_line_no,
            });
            continue;
        }
        if let Some(caps) = yt_time_line_re().captures(line) {
            seen_content = true;
            if let Some(last) = entries.last() {
                if last.body_lines.is_empty() {
                    return Err(parse_error_at(
                        format!("Empty cue in YouTube transcript entry {}", entries.len()),
                        last.line_no,
                        &last.raw_line,
                    ));
                }
            }
            if entries.len() >= max_segments {
                return Err(parse_error_at("Too many segments", line_no, line));
            }
            let (h, m, s) = parse_hms(&caps);
            let start = (h * 3600 + m * 60 + s) as f64;
            attach_chapter(start, &mut pending_chapter, &mut chapters, &mut chapter_lines)?;
            entries.push(YtEntry {
                start,
                hms: (h, m, s),
                body_lines: Vec::new(),
                line_no,
                raw_line: line.to_string(),
                first_body_line_no: None,
            });
            continue;
        }
        if let Some(caps) = yt_inline_re().captures(line) {
            seen_content = true;
            if let Some(last) = entries.last() {
                if last.body_lines.is_empty() {
                    return Err(parse_error_at(
                        format!("Empty cue in YouTube transcript entry {}", entries.len()),
                        last.line_no,
                        &last.raw_line,
                    ));
                }
            }
            if entries.len() >= max_segments {
                return Err(parse_error_at("Too many segments", line_no, line));
            }
            let (h, m, s) = parse_hms(&caps);
            let start = (h * 3600 + m * 60 + s) as f64;
            attach_chapter(start, &mut pending_chapter, &mut chapters, &mut chapter_lines)?;
            entries.push(YtEntry {
                start,
                hms: (h, m, s),
                body_lines: vec![caps[4].to_string()],
                line_no,
                raw_line: line.to_string(),
                first_body_line_no: Some(line_no),
            });
            continue;
        }
        if entries.is_empty() {
            return Err(parse_error_at(
                "Expected a timestamp before YouTube transcript text",
                line_no,
                line,
            ));
        }
        let last = entries.last_mut().unwrap();
        if last.body_lines.is_empty() {
            let (h, m, s) = last.hms;
            if match_spoken_label(line.trim(), h, m, s, true).is_some() {
                continue;
            }
        }
        if last.first_body_line_no.is_none() {
            last.first_body_line_no = Some(line_no);
        }
        last.body_lines.push(line.to_string());
    }

    if let Some((prev_line, prev_title, _)) = pending_chapter.take() {
        warnings.push(format!(
            "Dropped empty chapter heading '{prev_title}' at line {prev_line} (no following transcript cue)"
        ));
    }
    if entries.is_empty() {
        let (ln, ltxt) = first_nonempty_line(&norm);
        return Err(parse_error_at("No transcript segments found", ln, ltxt));
    }
    if let Some(last) = entries.last() {
        if last.body_lines.is_empty() {
            return Err(parse_error_at(
                format!("Empty cue in YouTube transcript entry {}", entries.len()),
                last.line_no,
                &last.raw_line,
            ));
        }
    }
    for idx in 1..entries.len() {
        if entries[idx].start < entries[idx - 1].start {
            return Err(parse_error_at(
                format!("Timestamps must not decrease in cue {}", idx + 1),
                entries[idx].line_no,
                &entries[idx].raw_line,
            ));
        }
    }
    let last_entry = entries.last().unwrap();
    if let Some(d) = duration {
        if !d.is_finite() || d <= last_entry.start {
            return Err(parse_error_at(
                "Duration must be greater than the final cue start time",
                last_entry.line_no,
                &last_entry.raw_line,
            ));
        }
    }

    // O(N) reverse pass to compute next strictly greater start time for each entry!
    let n = entries.len();
    let mut next_greater: Vec<Option<f64>> = vec![None; n];
    let mut next_val: Option<f64> = None;
    for idx in (0..n).rev() {
        let cur = entries[idx].start;
        if idx + 1 < n && entries[idx + 1].start > cur {
            next_val = Some(entries[idx + 1].start);
        }
        next_greater[idx] = next_val;
    }

    let mut rows = Vec::with_capacity(n);
    for (idx, entry) in entries.into_iter().enumerate() {
        let end = match next_greater[idx] {
            Some(ns) => ns,
            None => duration.unwrap_or(entry.start + 1.0),
        };
        let body = entry.body_lines.join("\n");
        let lang = if let Some(caps) = lang_tag_re().captures(&body) {
            Some(caps[1].to_string())
        } else if lang_tag_prefix_re().is_match(&body) {
            let tag_line_no = entry.first_body_line_no.unwrap_or(entry.line_no);
            let tag_line = entry
                .body_lines
                .first()
                .map(String::as_str)
                .unwrap_or(&entry.raw_line);
            return Err(parse_error_at(
                format!("Invalid [lang:...] tag in cue {}", idx + 1),
                tag_line_no,
                tag_line,
            ));
        } else {
            None
        };
        let seg = Segment {
            start: entry.start,
            end,
            text: body,
            speaker: None,
            confidence: None,
            language: lang,
        };
        seg.validate().map_err(|e| {
            parse_error_at(
                format!("Invalid cue in entry {}. {e}", idx + 1),
                entry.line_no,
                &entry.raw_line,
            )
        })?;
        rows.push(seg);
    }
    if chapters.len() > 100 {
        return Err(parse_error_at(
            "Invalid chapters. At most 100 chapters allowed",
            chapter_lines[100].0,
            &chapter_lines[100].1,
        ));
    }
    for (ch, (ch_line, ch_raw)) in chapters.iter().zip(chapter_lines.iter()) {
        ch.validate().map_err(|e| {
            parse_error_at(format!("Invalid chapters. {e}"), *ch_line, ch_raw)
        })?;
    }
    for i in 1..chapters.len() {
        if chapters[i - 1].start >= chapters[i].start {
            return Err(parse_error_at(
                "Invalid chapters. Chapter starts must be strictly increasing in seconds",
                chapter_lines[i].0,
                &chapter_lines[i].1,
            ));
        }
    }
    Ok(ParsedDocument {
        segments: rows,
        chapters,
        warnings,
    })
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

fn split_subtitle_blocks(text: &str) -> Vec<Vec<(usize, &str)>> {
    let mut blocks = Vec::new();
    let mut current: Vec<(usize, &str)> = Vec::new();
    for (idx, line) in text.split('\n').enumerate() {
        if line.trim_matches([' ', '\t']).is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push((idx + 1, line));
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

fn parse_subtitles(text: &str, vtt: bool, max_segments: usize) -> Result<Vec<Segment>> {
    let mut blocks = split_subtitle_blocks(text);
    if vtt {
        if blocks.is_empty() {
            return Err(parse_error_at(
                "Expected WEBVTT header followed by a blank line",
                1,
                text.split('\n').next().unwrap_or(""),
            ));
        }
        let header = blocks.remove(0);
        let header_text = header
            .iter()
            .map(|(_, l)| *l)
            .collect::<Vec<_>>()
            .join("\n");
        if !vtt_header_re().is_match(&header_text) || header_text.contains("-->") {
            let (ln, ltxt) = header
                .iter()
                .find(|(_, l)| l.contains("-->"))
                .copied()
                .unwrap_or(header[0]);
            return Err(parse_error_at(
                "Expected WEBVTT header followed by a blank line",
                ln,
                ltxt,
            ));
        }
    }
    let mut rows = Vec::with_capacity(blocks.len().min(max_segments));
    for (idx, mut lines) in blocks.into_iter().enumerate() {
        let number = idx + 1;
        if lines.is_empty() {
            continue;
        }
        if vtt
            && (vtt_note_re().is_match(lines[0].1)
                || matches!(lines[0].1, "STYLE" | "REGION"))
        {
            if let Some(&(ln, ltxt)) = lines.iter().find(|(_, l)| l.contains("-->")) {
                return Err(parse_error_at(
                    format!("Unexpected timing in metadata block {number}"),
                    ln,
                    ltxt,
                ));
            }
            continue;
        }
        if rows.len() >= max_segments {
            return Err(parse_error_at("Too many segments", lines[0].0, lines[0].1));
        }
        let fallback_line = lines[0];
        if !lines[0].1.contains("-->")
            && (vtt
                || (!lines[0].1.trim().is_empty()
                    && lines[0].1.trim().chars().all(|c| c.is_ascii_digit())))
        {
            lines.remove(0);
        }
        if lines.len() < 2 {
            let (ln, ltxt) = lines.first().copied().unwrap_or(fallback_line);
            return Err(parse_error_at(
                format!("Missing text or cue separator in block {number}"),
                ln,
                ltxt,
            ));
        }
        if let Some(&(ln, ltxt)) = lines[1..].iter().find(|(_, l)| l.contains("-->")) {
            return Err(parse_error_at(
                format!("Missing text or cue separator in block {number}"),
                ln,
                ltxt,
            ));
        }
        let (timing_ln, timing_line) = lines[0];
        let timing: Vec<&str> = timing_line.split_whitespace().collect();
        if timing.len() < 3 || timing[1] != "-->" || (!vtt && timing.len() != 3) {
            return Err(parse_error_at(
                format!("Invalid timing in block {number}"),
                timing_ln,
                timing_line,
            ));
        }
        let body = lines[1..]
            .iter()
            .map(|(_, l)| *l)
            .collect::<Vec<_>>()
            .join("\n");
        let speaker = if vtt {
            vtt_voice_re().captures(&body).map(|c| c[1].to_string())
        } else {
            None
        };
        let start = parse_seconds(timing[0], vtt).map_err(|_| {
            parse_error_at(format!("Invalid cue in block {number}"), timing_ln, timing_line)
        })?;
        let end = parse_seconds(timing[2], vtt).map_err(|_| {
            parse_error_at(format!("Invalid cue in block {number}"), timing_ln, timing_line)
        })?;
        let seg = Segment {
            start,
            end,
            text: body,
            speaker,
            confidence: None,
            language: None,
        };
        seg.validate().map_err(|e| {
            parse_error_at(
                format!("Invalid cue in block {number}. {e}"),
                timing_ln,
                timing_line,
            )
        })?;
        rows.push(seg);
    }
    Ok(rows)
}

/// Detect whether pasted raw transcript text is VTT, SRT, or plain/YouTube panel text.
pub fn detect_raw_format(text: &str) -> Format {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let norm = normalize_newlines(clean);
    let mut lines = norm
        .split('\n')
        .map(|l| l.trim_end_matches([' ', '\t']))
        .skip_while(|l| l.is_empty());
    let first = lines.next().unwrap_or("");
    if first == "WEBVTT" || first.starts_with("WEBVTT ") || first.starts_with("WEBVTT\t") {
        return Format::Vtt;
    }
    let has_arrow = |line: &str| line.split_whitespace().nth(1) == Some("-->");
    if has_arrow(first) {
        return Format::Srt;
    }
    if !first.trim().is_empty() && first.trim().chars().all(|c| c.is_ascii_digit()) {
        if let Some(second) = lines.next() {
            if !second.is_empty() && has_arrow(second) {
                return Format::Srt;
            }
        }
    }
    Format::Txt
}

pub fn parse_document(
    data: &[u8],
    fmt: Format,
    max_segments: usize,
    duration: Option<f64>,
) -> Result<(Vec<Segment>, Vec<Chapter>)> {
    let parsed = parse_document_with_warnings(data, fmt, max_segments, duration)?;
    Ok((parsed.segments, parsed.chapters))
}

pub fn parse_document_with_warnings(
    data: &[u8],
    fmt: Format,
    max_segments: usize,
    duration: Option<f64>,
) -> Result<ParsedDocument> {
    let raw = std::str::from_utf8(data)
        .map_err(|_| Error::validation("Expected a UTF-8 transcript"))?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let norm = normalize_newlines(text);
    let mut chapters = Vec::new();
    let mut warnings = Vec::new();
    let rows = match fmt {
        Format::Json => {
            let parsed: Value = serde_json::from_str(text).map_err(|e| {
                let line_no = e.line().max(1);
                let offending = norm.split('\n').nth(line_no - 1).unwrap_or("");
                parse_error_at("Malformed transcript JSON", line_no, offending)
            })?;
            let (first_ln, first_line) = first_nonempty_line(&norm);
            let segs_val = match parsed {
                Value::Object(mut map) => {
                    if let Some(ch_val) = map.remove("chapters") {
                        chapters = serde_json::from_value(ch_val).map_err(|_| {
                            parse_error_at("Invalid chapters.", first_ln, first_line)
                        })?;
                        validate_chapters(&chapters).map_err(|e| {
                            parse_error_at(format!("Invalid chapters. {e}"), first_ln, first_line)
                        })?;
                    }
                    map.remove("segments").unwrap_or(Value::Null)
                }
                other => other,
            };
            let arr = segs_val.as_array().ok_or_else(|| {
                parse_error_at(
                    format!("Expected an array of up to {max_segments} segments"),
                    first_ln,
                    first_line,
                )
            })?;
            if arr.len() > max_segments {
                return Err(parse_error_at(
                    format!("Expected an array of up to {max_segments} segments"),
                    first_ln,
                    first_line,
                ));
            }
            let mut out = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let item_preview = item.to_string();
                let seg: Segment = serde_json::from_value(item.clone()).map_err(|e| {
                    parse_error_at(
                        format!("Invalid JSON segment {}. {e}", i + 1),
                        first_ln,
                        &item_preview,
                    )
                })?;
                seg.validate().map_err(|e| {
                    parse_error_at(
                        format!("Invalid JSON segment {}. {e}", i + 1),
                        first_ln,
                        &item_preview,
                    )
                })?;
                out.push(seg);
            }
            out
        }
        Format::Vtt => parse_subtitles(&norm, true, max_segments)?,
        Format::Srt => parse_subtitles(&norm, false, max_segments)?,
        Format::YtTranscript => {
            let parsed = parse_youtube_transcript(text, max_segments, duration)?;
            chapters = parsed.chapters;
            warnings = parsed.warnings;
            parsed.segments
        }
        Format::Txt => {
            if is_youtube_transcript(text) {
                let parsed = parse_youtube_transcript(text, max_segments, duration)?;
                chapters = parsed.chapters;
                warnings = parsed.warnings;
                parsed.segments
            } else if looks_like_unparsed_timestamped_text(text) {
                let (ln, line) = norm
                    .split('\n')
                    .enumerate()
                    .find(|(_, l)| {
                        !l.trim().is_empty() && !is_ui_header(l) && !yt_chapter_re().is_match(l)
                    })
                    .map(|(i, l)| (i + 1, l))
                    .unwrap_or_else(|| first_nonempty_line(&norm));
                return Err(parse_error_at(
                    "Input contains timestamped lines that could not be parsed as a YouTube transcript. \
                     Check the header/timestamp format or import as SRT/VTT/JSON.",
                    ln,
                    line,
                ));
            } else {
                let (first_ln, first_line) = first_nonempty_line(&norm);
                let d = duration.ok_or_else(|| {
                    parse_error_at(
                        "Plain text requires the known duration in seconds",
                        first_ln,
                        first_line,
                    )
                })?;
                let seg = Segment {
                    start: 0.0,
                    end: d,
                    text: text.to_string(),
                    speaker: None,
                    confidence: None,
                    language: None,
                };
                seg.validate()
                    .map_err(|e| parse_error_at(e, first_ln, first_line))?;
                vec![seg]
            }
        }
    };
    if rows.is_empty() {
        let (ln, line) = first_nonempty_line(&norm);
        return Err(parse_error_at("No transcript segments found", ln, line));
    }
    Ok(ParsedDocument {
        segments: rows,
        chapters,
        warnings,
    })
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
