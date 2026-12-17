//! Window planning, stitching and repetition checks for long transcriptions.
//! No I/O happens here, so every platform can test it.
use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: usize = 16_000;
/// The quality flag stored for a passage that looks like a decoding loop.
pub const REPETITION: &str = "repetition";
/// The quality flag stored for a passage whose audio an earlier passage also covers.
pub const OVERLAP: &str = "overlap";
/// A shorter remainder joins the window before it.
const MIN_TAIL_SECONDS: usize = 30;
/// Whisper retries a decode above this ratio. Text that still exceeds it repeats itself.
const COMPRESSION_LIMIT: f64 = 2.4;

/// One recognized segment with times on the whole recording's timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Piece {
    pub start: f64,
    pub end: f64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_logprob: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression_ratio: Option<f64>,
}

/// A half-open range of 16 kHz samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start: usize,
    pub end: usize,
}

impl Window {
    pub fn start_seconds(&self) -> f64 {
        self.start as f64 / SAMPLE_RATE as f64
    }

    pub fn end_seconds(&self) -> f64 {
        self.end as f64 / SAMPLE_RATE as f64
    }
}

/// Split `total` samples into windows of `chunk_seconds` that share `overlap_seconds`.
pub fn plan_windows(total: usize, chunk_seconds: u64, overlap_seconds: u64) -> Vec<Window> {
    let chunk = (chunk_seconds as usize).max(1) * SAMPLE_RATE;
    let overlap = (overlap_seconds as usize * SAMPLE_RATE).min(chunk / 2);
    let step = chunk - overlap;
    let tail = MIN_TAIL_SECONDS * SAMPLE_RATE;
    let mut windows = Vec::new();
    let mut start = 0;
    loop {
        let end = start + chunk;
        if end >= total || total - end < tail {
            windows.push(Window { start, end: total });
            return windows;
        }
        windows.push(Window { start, end });
        start += step;
    }
}

/// Seconds of audio the finished windows cover, counting shared audio once.
pub fn covered_seconds(windows: &[Window], finished: impl Fn(usize) -> bool) -> f64 {
    let mut samples = 0;
    for (index, window) in windows.iter().enumerate() {
        if finished(index) {
            let from = match index {
                0 => window.start,
                _ => window.start.max(windows[index - 1].end),
            };
            samples += window.end.saturating_sub(from);
        }
    }
    samples as f64 / SAMPLE_RATE as f64
}

/// Two windows place the same boundary this far apart at most.
const JITTER_SECONDS: f64 = 0.75;

/// True when the later window's segment lies before the handover. A segment
/// that reaches past the handover is kept whole, since repeating a few words
/// loses nothing and dropping them would.
fn before(piece: &Piece, cut: f64) -> bool {
    (piece.start + piece.end) / 2.0 < cut && piece.end <= cut + JITTER_SECONDS
}

fn shared(a: &Piece, b: &Piece) -> f64 {
    (a.end.min(b.end) - a.start.max(b.start)).max(0.0)
}

/// True when `others` cover the time of `piece`, so its words are a second
/// hearing of theirs. A segment the other window has nothing for is speech
/// only one window recognized, and is never treated as a repeat.
fn repeats(piece: &Piece, others: &[&Piece]) -> bool {
    let mut spans: Vec<(f64, f64)> = others
        .iter()
        .map(|other| (other.start.max(piece.start), other.end.min(piece.end)))
        .filter(|(start, end)| end > start)
        .collect();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut covered = 0.0;
    let mut reach = piece.start;
    for (start, end) in spans {
        if end > reach {
            covered += end - start.max(reach);
            reach = end;
        }
    }
    let length = piece.end - piece.start;
    length - covered <= (2.0 * JITTER_SECONDS).min(length / 2.0)
}

/// Which segments of two neighbouring windows survive a handover at `cut`.
/// The earlier window speaks up to the cut and the later one after it. A
/// segment on the wrong side goes only when the other window repeats it.
fn join(earlier: &[Piece], later: &[Piece], cut: f64) -> (Vec<bool>, Vec<bool>) {
    let early: Vec<&Piece> = earlier.iter().filter(|piece| piece.end <= cut).collect();
    let late: Vec<&Piece> = later.iter().filter(|piece| !before(piece, cut)).collect();
    (
        earlier
            .iter()
            .map(|piece| piece.end <= cut || !repeats(piece, &late))
            .collect(),
        later
            .iter()
            .map(|piece| !before(piece, cut) || !repeats(piece, &early))
            .collect(),
    )
}

/// Choose where two neighbouring windows hand over and return what each keeps.
/// Every candidate is a point where the earlier window has no segment in
/// progress: one of its segment ends in the shared audio, or the start of that
/// audio. The choice leaves the fewest seconds heard twice, then lies nearest
/// the middle, where both windows had the most context.
fn handover(earlier: &[Piece], later: &[Piece], from: f64, to: f64) -> (Vec<bool>, Vec<bool>) {
    let middle = (from + to) / 2.0;
    let mut candidates: Vec<f64> = earlier
        .iter()
        .map(|piece| piece.end)
        .filter(|end| *end >= from && *end <= to)
        .collect();
    if !earlier.iter().any(|piece| piece.start < from && piece.end > from) {
        candidates.push(from);
    }
    if candidates.is_empty() {
        candidates.push(to);
    }
    let mut best: Option<(f64, f64, (Vec<bool>, Vec<bool>))> = None;
    for cut in candidates {
        let kept = join(earlier, later, cut);
        let mut twice = 0.0;
        for (a, _) in earlier.iter().zip(&kept.0).filter(|(_, keep)| **keep) {
            for (b, _) in later.iter().zip(&kept.1).filter(|(_, keep)| **keep) {
                twice += shared(a, b);
            }
        }
        let distance = (cut - middle).abs();
        if best
            .as_ref()
            .is_none_or(|(least, nearest, _)| (twice, distance) < (*least, *nearest))
        {
            best = Some((twice, distance, kept));
        }
    }
    best.map(|(_, _, kept)| kept).unwrap_or_default()
}

fn kept(pieces: Vec<Piece>, keep: Vec<bool>) -> impl Iterator<Item = Piece> {
    pieces
        .into_iter()
        .zip(keep)
        .filter_map(|(piece, keep)| keep.then_some(piece))
}

/// Join the segments of every window in time order. No segment is cut, and one
/// is dropped only when the neighbouring window covers the same audio.
pub fn stitch(windows: &[Window], chunks: Vec<Vec<Piece>>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    let mut open: Vec<Piece> = Vec::new();
    for (index, pieces) in chunks.into_iter().enumerate() {
        if index == 0 {
            open = pieces;
            continue;
        }
        let from = windows[index].start_seconds();
        let to = windows[index - 1].end_seconds();
        // Only segments that touch the shared audio can repeat each other.
        let (done, earlier): (Vec<Piece>, Vec<Piece>) =
            open.into_iter().partition(|piece| piece.end <= from);
        let (later, rest): (Vec<Piece>, Vec<Piece>) =
            pieces.into_iter().partition(|piece| piece.start < to);
        let (keep_earlier, keep_later) = handover(&earlier, &later, from, to);
        out.extend(done);
        out.extend(kept(earlier, keep_earlier));
        open = kept(later, keep_later).chain(rest).collect();
    }
    out.extend(open);
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    out
}

/// Mark segments that begin more than a second inside audio an earlier segment
/// already covers. It happens where two windows meet and neither has a segment
/// boundary to hand over at, so the words of both are kept and some repeat.
pub fn overlap_flags(pieces: &[Piece]) -> Vec<bool> {
    let mut covered = f64::NEG_INFINITY;
    pieces
        .iter()
        .map(|piece| {
            let flag = piece.start < covered - 1.0;
            covered = covered.max(piece.end);
            flag
        })
        .collect()
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// True when a phrase of one to eight words repeats back to back: four times
/// for one or two words, three times for longer phrases.
fn loops(words: &[String]) -> bool {
    for size in 1..=8usize {
        let needed = if size <= 2 { 4 } else { 3 };
        if words.len() < size * needed {
            break;
        }
        let mut repeats = 1;
        let mut at = size;
        while at + size <= words.len() {
            if words[at..at + size] == words[at - size..at] {
                repeats += 1;
                if repeats >= needed {
                    return true;
                }
                at += size;
            } else {
                // Realign one word later, since a loop can start anywhere.
                at = at - size * (repeats - 1) + 1;
                repeats = 1;
            }
        }
    }
    false
}

/// Mark segments that look like a decoding loop: three or more neighbours with
/// the same words, a phrase repeated back to back inside one segment, or text
/// the model itself measured as highly repetitive. A flag never removes text.
pub fn repetition_flags(pieces: &[Piece]) -> Vec<bool> {
    let texts: Vec<Vec<String>> = pieces.iter().map(|piece| words(&piece.text)).collect();
    let mut flags: Vec<bool> = pieces
        .iter()
        .zip(&texts)
        .map(|(piece, words)| {
            loops(words) || piece.compression_ratio.is_some_and(|r| r > COMPRESSION_LIMIT)
        })
        .collect();
    let mut from = 0;
    while from < texts.len() {
        let mut to = from + 1;
        while to < texts.len() && texts[to] == texts[from] {
            to += 1;
        }
        let letters: usize = texts[from].iter().map(|word| word.chars().count()).sum();
        if to - from >= 3 && letters >= 2 {
            flags[from..to].fill(true);
        }
        from = to;
    }
    flags
}

/// The mean token probability of a segment, as the 0–1 confidence stored with it.
pub fn confidence(avg_logprob: Option<f64>) -> Option<f64> {
    let value = avg_logprob?.exp();
    value
        .is_finite()
        .then(|| (value.clamp(0.0, 1.0) * 1000.0).round() / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(start: f64, end: f64, text: &str) -> Piece {
        Piece {
            start,
            end,
            text: text.into(),
            avg_logprob: None,
            compression_ratio: None,
        }
    }

    fn seconds(windows: &[Window]) -> Vec<(usize, usize)> {
        windows
            .iter()
            .map(|w| (w.start / SAMPLE_RATE, w.end / SAMPLE_RATE))
            .collect()
    }

    #[test]
    fn windows_overlap_and_absorb_a_short_tail() {
        let plan = |total: usize| seconds(&plan_windows(total * SAMPLE_RATE, 600, 15));
        assert_eq!(plan(1), [(0, 1)]);
        assert_eq!(plan(600), [(0, 600)]);
        // 20 seconds past one window is not worth a second model run.
        assert_eq!(plan(620), [(0, 620)]);
        assert_eq!(plan(700), [(0, 600), (585, 700)]);
        assert_eq!(plan(1800), [(0, 600), (585, 1185), (1170, 1770), (1755, 1800)]);
        assert_eq!(seconds(&plan_windows(150 * SAMPLE_RATE, 60, 0)), [(0, 60), (60, 120), (120, 150)]);
    }

    #[test]
    fn coverage_counts_shared_audio_once() {
        let windows = plan_windows(1800 * SAMPLE_RATE, 600, 15);
        assert_eq!(covered_seconds(&windows, |_| true), 1800.0);
        assert_eq!(covered_seconds(&windows, |i| i == 0), 600.0);
        assert_eq!(covered_seconds(&windows, |i| i < 2), 1185.0);
        assert_eq!(covered_seconds(&windows, |_| false), 0.0);
    }

    fn texts(pieces: &[Piece]) -> Vec<&str> {
        pieces.iter().map(|p| p.text.as_str()).collect()
    }

    #[test]
    fn stitching_hands_over_at_a_segment_end_without_repeating_text() {
        let windows = plan_windows(120 * SAMPLE_RATE, 70, 20);
        assert_eq!(seconds(&windows), [(0, 70), (50, 120)]);
        let first = vec![
            piece(0.0, 48.0, "one"),
            piece(48.0, 61.0, "two"),
            piece(61.0, 70.0, "three cut short"),
        ];
        let second = vec![
            piece(50.0, 61.5, "tw"),
            piece(61.5, 80.0, "three in full"),
            piece(80.0, 119.0, "four"),
        ];
        let joined = stitch(&windows, vec![first, second]);
        // 61.0 is the one point where both windows start a new segment.
        assert_eq!(texts(&joined), ["one", "two", "three in full", "four"]);
        assert_eq!(overlap_flags(&joined), [false; 4]);
        assert_eq!(stitch(&windows[..1], vec![vec![piece(0.0, 1.0, "only")]]).len(), 1);
    }

    #[test]
    fn stitching_prefers_the_window_that_heard_a_sentence_in_full() {
        let windows = plan_windows(240 * SAMPLE_RATE, 120, 15);
        assert_eq!(seconds(&windows), [(0, 120), (105, 240)]);
        // Silence until 111, then a sentence the first window only hears the start of.
        let first = vec![piece(60.0, 91.0, "before"), piece(111.0, 120.0, "Bună zi")];
        let second = vec![
            piece(111.3, 117.0, "Bună ziua tuturor."),
            piece(117.0, 124.0, "Începem."),
        ];
        let joined = stitch(&windows, vec![first, second]);
        assert_eq!(texts(&joined), ["before", "Bună ziua tuturor.", "Începem."]);

        // A short remark just after the handover is not mistaken for a repeat.
        let first = vec![piece(100.0, 112.0, "long remark")];
        let second = vec![piece(105.0, 112.2, "ong remark"), piece(112.3, 112.9, "Da.")];
        let joined = stitch(&windows, vec![first, second]);
        assert_eq!(texts(&joined), ["long remark", "Da."]);
    }

    #[test]
    fn stitching_keeps_both_sides_when_no_clean_handover_exists() {
        let windows = plan_windows(240 * SAMPLE_RATE, 120, 15);
        // Each window gave one long segment across the whole shared audio.
        let first = vec![piece(99.0, 120.0, "a long stretch that runs to the en")];
        let second = vec![
            piece(105.0, 135.0, "stretch that runs to the end and on"),
            piece(135.0, 140.0, "after"),
        ];
        let joined = stitch(&windows, vec![first, second]);
        // Nothing spoken is lost. The repeat is visible to the reader as a flag.
        assert_eq!(joined.len(), 3);
        assert_eq!(overlap_flags(&joined), [false, true, false]);
    }

    #[test]
    fn stitching_never_drops_speech_only_one_window_recognized() {
        let windows = plan_windows(1300 * SAMPLE_RATE, 600, 15);
        assert_eq!(seconds(&windows)[..2], [(0, 600), (585, 1185)]);
        // The later window recognized nothing before 601.
        let first = vec![
            piece(570.0, 588.0, "a"),
            piece(588.0, 593.0, "b"),
            piece(593.0, 599.5, "only the first window heard this"),
        ];
        let second = vec![piece(601.0, 610.0, "c")];
        let joined = stitch(&windows[..2], vec![first, second]);
        assert_eq!(texts(&joined), ["a", "b", "only the first window heard this", "c"]);
        assert_eq!(overlap_flags(&joined), [false; 4]);

        // The earlier window recognized nothing between 586 and 596.
        let first = vec![piece(570.0, 586.0, "a"), piece(596.0, 599.0, "tail")];
        let second = vec![
            piece(585.0, 589.5, "only the second"),
            piece(589.5, 598.5, "window heard this tail"),
            piece(598.5, 605.0, "c"),
        ];
        let joined = stitch(&windows[..2], vec![first, second]);
        assert_eq!(
            texts(&joined),
            ["a", "only the second", "window heard this tail", "c"]
        );

        // Neither side covers the other: both stay and the repeat is flagged.
        let first = vec![piece(570.0, 586.0, "a"), piece(590.0, 600.0, "long tail")];
        let second = vec![piece(595.0, 605.0, "tail c")];
        let joined = stitch(&windows[..2], vec![first, second]);
        assert_eq!(texts(&joined), ["a", "long tail", "tail c"]);
        assert_eq!(overlap_flags(&joined), [false, false, true]);
    }

    #[test]
    fn stitching_without_shared_audio_keeps_every_segment() {
        let windows = plan_windows(120 * SAMPLE_RATE, 60, 0);
        let joined = stitch(
            &windows,
            vec![vec![piece(0.0, 59.0, "a"), piece(59.0, 60.0, "b")], vec![piece(60.0, 119.0, "c")]],
        );
        assert_eq!(texts(&joined), ["a", "b", "c"]);
        let empty = stitch(&windows, vec![Vec::new(), vec![piece(60.5, 61.0, "late")]]);
        assert_eq!(texts(&empty), ["late"]);
        let quiet = stitch(&windows, vec![vec![piece(1.0, 2.0, "early")], Vec::new()]);
        assert_eq!(texts(&quiet), ["early"]);
    }

    #[test]
    fn repetition_marks_runs_loops_and_compressible_text() {
        let mut pieces = vec![
            piece(0.0, 1.0, "Bună ziua."),
            piece(1.0, 2.0, "Mulțumesc."),
            piece(2.0, 3.0, "mulțumesc"),
            piece(3.0, 4.0, "Mulțumesc!"),
            piece(4.0, 5.0, "Da, da."),
            piece(5.0, 6.0, "și așa mai departe și așa mai departe și așa mai departe"),
            piece(6.0, 7.0, "nu nu nu nu"),
            piece(7.0, 8.0, "Nu, nu, nu se poate."),
            piece(8.0, 9.0, "Text obișnuit."),
        ];
        pieces[8].compression_ratio = Some(3.1);
        assert_eq!(
            repetition_flags(&pieces),
            [false, true, true, true, false, true, true, false, true]
        );
        // Two equal neighbours are ordinary speech.
        let pair = vec![piece(0.0, 1.0, "Da."), piece(1.0, 2.0, "Da.")];
        assert_eq!(repetition_flags(&pair), [false, false]);
        // A loop that starts mid-sentence is still found.
        let late = vec![piece(0.0, 1.0, "a b c d c d c d c d")];
        assert_eq!(repetition_flags(&late), [true]);
    }

    #[test]
    fn confidence_is_a_bounded_probability() {
        assert_eq!(confidence(None), None);
        assert_eq!(confidence(Some(0.0)), Some(1.0));
        assert_eq!(confidence(Some(-0.2)), Some(0.819));
        assert_eq!(confidence(Some(f64::NAN)), None);
        assert_eq!(confidence(Some(3.0)), Some(1.0));
    }
}
