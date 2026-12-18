//! Spots where the narration of a video and the text on its screen state
//! different facts close together in time.
//!
//! The answer is a list of candidates and never a verdict. The facts come
//! from the lexical rules in `analysis`: nothing here finds a fact of its own.
//! This module only decides when two extracted values are the same value, and
//! which passages are near enough to compare. Nothing is stored.
//!
//! Some values can show that two passages agree and can never be a candidate
//! themselves. A number written out in words is one. So is a bare number on
//! screen that belongs to the layout: a line of nothing but digits, as in a
//! matrix, an axis or an editor's margin, and the numbers of a numbered list.
//! The digits of a name such as `GPT-6` are not a value at all.
//!
//! Two bare numbers have no unit to show that they count the same thing, so
//! they are compared only when one could be a misstatement of the other: see
//! `Norm::comparable`.
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value, json};

use crate::analysis::{
    Entity, EntityInput, EntityPattern, FactGroup, build_dictionary, byte_to_char_offset, checked_entities,
    fact_spans, mentions,
};
use crate::db::Store;
use crate::db::storage::SELECT_SQL;
use crate::error::{Error, READ_LIMIT, Result};
use crate::evidence::{ASR_METHOD, Evidence, video_id};
use crate::results::ResultFormat;
use crate::search::{Modality, SPEECH, source_condition};
use crate::sources::{self, ACTIVE};
use crate::timeline::NOT_OF_VIDEO;

pub const NO_SPEECH: &str =
    "No transcript is stored for this video. Ingest its captions or transcribe it first";
pub const NO_TEXT: &str =
    "No on-screen text is stored for this video. Run a visual job on it first";
pub const WINDOW: &str = "window_seconds must be between 1 and 60";

/// The window when the caller names none.
pub const DEFAULT_WINDOW: f64 = 5.0;
/// Facts compared in one passage. The analysis rules stop at the same count.
const FACTS: usize = 100;

/// What `find_mismatches` reads.
#[derive(Debug, Clone)]
pub struct MismatchRequest<'a> {
    pub video: &'a str,
    /// Narrows the choice of the speech version, the visual run or both.
    pub source_ids: Option<&'a [String]>,
    /// How far apart in seconds two passages may be and still be compared.
    pub window_seconds: f64,
    /// Supplied entities, in the form `analyze` accepts.
    pub entities: Vec<EntityInput>,
    pub format: ResultFormat,
    pub limit: usize,
    pub offset: usize,
}

/// What two values must share to be compared at all.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Kind {
    /// Dates, amounts, numbers, entities, in that order.
    rank: u8,
    /// The unit of an amount or the kind of an entity. Empty otherwise.
    qualifier: String,
}

const DATE: u8 = 0;
const AMOUNT: u8 = 1;
const NUMBER: u8 = 2;
const ENTITY: u8 = 3;

impl Kind {
    fn name(&self) -> &'static str {
        match self.rank {
            DATE => "date",
            AMOUNT => "amount",
            NUMBER => "number",
            _ => "entity",
        }
    }
}

/// An extracted value in a form two passages can be compared in.
#[derive(Debug, Clone)]
enum Norm {
    /// A year, and the whole date where the passage gives one.
    Date { year: String, day: Option<String> },
    /// Every way the digits can be read: `1.500` is 1500 in Romanian and one
    /// and a half in English. Each reading is digits times ten to a power.
    /// `rounded` is filled for percentages only: each reading as a value and
    /// the size of its last written digit.
    Quantity { readings: Vec<(String, i32)>, rounded: Vec<(f64, f64)> },
    /// The supplied entities a mention may stand for.
    Entity(Vec<usize>),
}

impl Norm {
    /// Whether two values can be the same value. A year agrees with any date
    /// in it, and two numbers agree when any reading of one is a reading of
    /// the other, so an ambiguous separator never makes a candidate. Two
    /// percentages also agree when one is the other rounded: `8%` said over
    /// `7.9%` shown. The coarser one must be written to whole percent or finer.
    fn agrees(&self, other: &Norm) -> bool {
        match (self, other) {
            (Norm::Date { year: a, day: x }, Norm::Date { year: b, day: y }) => match (x, y) {
                (Some(x), Some(y)) => x == y,
                _ => a == b,
            },
            (
                Norm::Quantity { readings: a, rounded: x },
                Norm::Quantity { readings: b, rounded: y },
            ) => {
                a.iter().any(|reading| b.contains(reading))
                    || x.iter().any(|&(one, fine)| {
                        y.iter().any(|&(other, coarse)| {
                            let step = fine.max(coarse);
                            step <= 1.0 && (one - other).abs() <= step / 2.0 + step * 1e-9
                        })
                    })
            }
            (Norm::Entity(a), Norm::Entity(b)) => a.iter().any(|index| b.contains(index)),
            _ => false,
        }
    }
}

impl Norm {
    /// Whether two bare numbers could be one quantity stated two ways: they
    /// lie within a factor of ten of each other, or they have the same digits
    /// at another scale, as 5 million and 5 billion do. 6.5 million said over
    /// a `1` on screen is not a candidate.
    fn comparable(&self, other: &Norm) -> bool {
        let (Norm::Quantity { readings: a, .. }, Norm::Quantity { readings: b, .. }) = (self, other) else {
            return true;
        };
        let value = |(digits, power): &(String, i32)| {
            let value = digits.parse::<f64>().ok()? * 10f64.powi(*power);
            (value.is_finite() && value > 0.0).then_some(value)
        };
        a.iter().any(|one| {
            b.iter().any(|two| {
                (one.0 == two.0 && one.0 != "0")
                    || value(one).zip(value(two)).is_some_and(|(x, y)| x.max(y) < x.min(y) * 10.0)
            })
        })
    }
}

/// One extracted span. Offsets are characters of the passage text.
#[derive(Debug, Clone)]
struct Span {
    text: String,
    start: usize,
    end: usize,
    norm: Norm,
}

/// A passage that states at least one comparable value.
struct Stated {
    ordinal: i64,
    start: f64,
    end: f64,
    values: BTreeMap<Kind, Vec<Span>>,
    /// Values that can show agreement and never make a candidate.
    quiet: BTreeMap<Kind, Vec<Norm>>,
}

impl Stated {
    /// Everything of one kind the passage can agree on.
    fn norms<'a>(&'a self, kind: &Kind) -> impl Iterator<Item = &'a Norm> {
        let loud = self.values.get(kind).into_iter().flatten().map(|span| &span.norm);
        loud.chain(self.quiet.get(kind).into_iter().flatten())
    }

    fn shares(&self, kind: &Kind, other: &Stated) -> bool {
        self.norms(kind).any(|a| other.norms(kind).any(|b| a.agrees(b)))
    }
}

fn digits_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+(?:[.,]\d+)*").unwrap())
}

/// Digits times ten to `power`, without leading or trailing zeros.
fn reading(digits: &str, mut power: i32) -> (String, i32) {
    let mut digits = digits.trim_start_matches('0').to_string();
    while digits.ends_with('0') {
        digits.pop();
        power += 1;
    }
    if digits.is_empty() {
        return ("0".into(), 0);
    }
    (digits, power)
}

/// Every reading of a run of digits with `.` and `,` in it.
fn readings(number: &str, scale: i32) -> Vec<(String, i32)> {
    let mut out = Vec::new();
    for (digits, power) in written(number, scale) {
        let value = reading(&digits, power);
        if !out.contains(&value) {
            out.push(value);
        }
    }
    if out.is_empty() {
        // Neither a grouped number nor a decimal: it equals only itself.
        out.push((number.to_string(), i32::MAX));
    }
    out
}

/// Every reading with its digits as written, so the power of ten is the size
/// of the last written digit.
fn written(number: &str, scale: i32) -> Vec<(String, i32)> {
    let groups: Vec<&str> = number.split(['.', ',']).collect();
    let marks: Vec<char> = number.chars().filter(|c| matches!(c, '.' | ',')).collect();
    if marks.is_empty() {
        return vec![(number.to_string(), scale)];
    }
    let thousands = |list: &[&str]| list.iter().all(|group| group.len() == 3);
    let same = |list: &[char]| list.windows(2).all(|pair| pair[0] == pair[1]);
    let last = groups.len() - 1;
    let mut out = Vec::new();
    // Every mark groups thousands.
    if groups[0].len() <= 3 && thousands(&groups[1..]) && same(&marks) {
        out.push((groups.concat(), scale));
    }
    // The last mark is the decimal point and the marks before it group thousands.
    let leading = &marks[..last - 1];
    if leading.is_empty()
        || (groups[0].len() <= 3
            && thousands(&groups[1..last])
            && same(leading)
            && leading[0] != marks[last - 1])
    {
        let power = scale - i32::try_from(groups[last].len()).unwrap_or(i32::MAX);
        out.push((groups.concat(), power));
    }
    out
}

/// A number with its readings, and for a percentage what each rounds to.
fn quantity_norm(number: &str, scale: i32, unit: Option<&str>) -> Norm {
    let rounded = if unit == Some("percent") {
        written(number, scale)
            .into_iter()
            .filter_map(|(digits, power)| {
                let step = 10f64.powi(power);
                let value = digits.parse::<f64>().ok()? * step;
                value.is_finite().then_some((value, step))
            })
            .collect()
    } else {
        Vec::new()
    };
    Norm::Quantity { readings: readings(number, scale), rounded }
}

fn unit_of(word: &str) -> Option<&'static str> {
    Some(match word {
        "$" | "usd" | "dollar" | "dollars" => "usd",
        "€" | "eur" | "euro" | "euros" => "eur",
        "£" | "gbp" => "gbp",
        "ron" | "lei" => "ron",
        "%" | "percent" => "percent",
        _ => return None,
    })
}

/// The unit and the readings of an amount or a number, as the fact rules
/// matched it: an optional currency sign, digits, an optional scale word and
/// an optional unit.
fn quantity(text: &str) -> Option<(Option<&'static str>, Norm)> {
    let lower = text.to_lowercase();
    let digits = digits_re().find(&lower)?;
    let mut unit = unit_of(lower[..digits.start()].trim());
    let mut scale = 0;
    for word in lower[digits.end()..].split_whitespace() {
        let word = match word.strip_suffix('%') {
            Some(rest) => {
                unit = Some("percent");
                rest
            }
            None => word,
        };
        match word {
            "thousand" | "mii" => scale = 3,
            "million" | "milioane" => scale = 6,
            "billion" | "miliarde" => scale = 9,
            other => {
                if let Some(named) = unit_of(other) {
                    unit = Some(named);
                }
            }
        }
    }
    Some((unit, quantity_norm(digits.as_str(), scale, unit)))
}

/// What a word adds to a number written out in words.
enum Word {
    Unit(u64),
    Tens(u64),
    Hundred,
    Scale(u32),
}

fn number_word(word: &str) -> Option<Word> {
    const UNITS: [&str; 20] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = ["twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
    if let Some(value) = UNITS.iter().position(|unit| *unit == word) {
        return Some(Word::Unit(value as u64));
    }
    if let Some(index) = TENS.iter().position(|tens| *tens == word) {
        return Some(Word::Tens((index as u64 + 2) * 10));
    }
    Some(match word {
        "hundred" | "sută" | "suta" | "sute" => Word::Hundred,
        "thousand" | "mii" => Word::Scale(3),
        "million" | "milioane" => Word::Scale(6),
        "billion" | "miliarde" => Word::Scale(9),
        // Romanian. `unu` and `nouă` are left out: they are also other words.
        "doi" | "două" | "doua" => Word::Unit(2),
        "trei" => Word::Unit(3),
        "patru" => Word::Unit(4),
        "cinci" => Word::Unit(5),
        "șase" | "sase" => Word::Unit(6),
        "șapte" | "sapte" => Word::Unit(7),
        "opt" => Word::Unit(8),
        "zece" => Word::Unit(10),
        _ => return None,
    })
}

/// Numbers written out in words, each with its unit if one follows: `four`,
/// `twenty-five percent`, `three hundred million`. A lone `one` is left out,
/// because it is rarely a count.
fn spelled(text: &str) -> Vec<(Option<&'static str>, Norm)> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '%'))
        .filter(|word| !word.is_empty())
        .collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < words.len() && out.len() < FACTS {
        if !matches!(number_word(words[at]), Some(Word::Unit(_) | Word::Tens(_))) {
            at += 1;
            continue;
        }
        let from = at;
        let (mut total, mut current, mut scale) = (0_u64, 0_u64, u32::MAX);
        // What the last word allows next: 2 after a ten, 1 after a unit.
        let mut filled = 0;
        while let Some(word) = words.get(at).and_then(|word| number_word(word)) {
            match word {
                Word::Unit(value) if filled == 0 || (filled == 2 && (1..10).contains(&value)) => {
                    current += value;
                    filled = 1;
                }
                Word::Tens(value) if filled == 0 => {
                    current += value;
                    filled = 2;
                }
                Word::Hundred if (1..10).contains(&current) => {
                    current *= 100;
                    filled = 0;
                }
                // Scales come largest first: two million three hundred thousand.
                Word::Scale(power) if (1..1000).contains(&current) && power < scale => {
                    total += current * 10_u64.pow(power);
                    current = 0;
                    scale = power;
                    filled = 0;
                }
                _ => break,
            }
            at += 1;
        }
        total += current;
        let unit = words.get(at).and_then(|word| unit_of(word));
        if at - from == 1 && total == 1 && unit.is_none() {
            continue;
        }
        out.push((unit, quantity_norm(&total.to_string(), 0, unit)));
    }
    out
}

/// Which bare numbers of an on-screen passage belong to its layout: each
/// byte range is a line without a letter, or the number that starts a line
/// in a run of three or more lines numbered one after another.
fn layout(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    // The number that starts each line, with where its digits end.
    let mut leading: Vec<Option<(u64, std::ops::Range<usize>)>> = Vec::new();
    let mut offset = 0;
    for line in text.split('\n') {
        let range = offset..offset + line.len();
        offset = range.end + 1;
        if !line.chars().any(char::is_alphabetic) {
            out.push(range);
            leading.push(None);
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let digits = line[indent..].bytes().take_while(u8::is_ascii_digit).count();
        let number = line[indent..indent + digits].parse::<u64>().ok();
        leading.push(number.map(|number| (number, range.start..range.start + indent + digits)));
    }
    let mut run: Vec<&std::ops::Range<usize>> = Vec::new();
    let mut last = None;
    for line in leading.iter().chain([&None]) {
        match line {
            Some((number, range)) if run.is_empty() || last.and_then(|n: u64| n.checked_add(1)) == Some(*number) => {
                run.push(range);
                last = Some(*number);
            }
            other => {
                if run.len() >= 3 {
                    out.extend(run.iter().map(|range| (*range).clone()));
                }
                run.clear();
                last = None;
                if let Some((number, range)) = other {
                    run.push(range);
                    last = Some(*number);
                }
            }
        }
    }
    out
}

/// Whether the digits at `start` end a name, as in `GPT-6` or `COVID-19`.
fn in_name(text: &str, start: usize) -> bool {
    let mut before = text[..start].chars().rev();
    matches!(before.next(), Some('-' | '\u{2011}')) && before.next().is_some_and(char::is_alphabetic)
}

/// What one passage states, or nothing when it states no comparable value.
/// A passage over a cap is counted in `incomplete` and compared on what was
/// taken before the cap.
fn stated(
    (ordinal, start, end): (i64, f64, f64),
    text: &str,
    screen: bool,
    entities: &[Entity],
    dictionary: &[EntityPattern],
    incomplete: &mut usize,
) -> Option<Stated> {
    let mut values: BTreeMap<Kind, Vec<Span>> = BTreeMap::new();
    let mut quiet: BTreeMap<Kind, Vec<Norm>> = BTreeMap::new();
    let layout = if screen { layout(text) } else { Vec::new() };
    let mut cut = false;
    for (count, fact) in fact_spans(text).enumerate() {
        if count == FACTS {
            cut = true;
            break;
        }
        let (rank, qualifier, norm) = match fact.group {
            FactGroup::Legislation => continue,
            FactGroup::Date => {
                let year = fact.text[..4].to_string();
                let day = (fact.text.len() > 4).then(|| fact.text.to_string());
                (DATE, String::new(), Norm::Date { year, day })
            }
            FactGroup::Amount | FactGroup::Number if in_name(text, fact.start) => continue,
            FactGroup::Amount | FactGroup::Number => match quantity(fact.text) {
                Some((Some(unit), norm)) => (AMOUNT, unit.to_string(), norm),
                Some((None, norm)) => {
                    if layout.iter().any(|range| range.start <= fact.start && fact.end <= range.end) {
                        quiet.entry(Kind { rank: NUMBER, qualifier: String::new() }).or_default().push(norm);
                        continue;
                    }
                    (NUMBER, String::new(), norm)
                }
                None => continue,
            },
        };
        values.entry(Kind { rank, qualifier }).or_default().push(Span {
            text: fact.text.to_string(),
            start: byte_to_char_offset(text, fact.start),
            end: byte_to_char_offset(text, fact.end),
            norm,
        });
    }
    if !dictionary.is_empty() {
        match mentions(text, dictionary) {
            Ok(found) => {
                for mention in found {
                    let mut by_kind: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
                    for index in mention.indices {
                        by_kind.entry(entities[index].kind.as_str()).or_default().push(index);
                    }
                    for (kind, indices) in by_kind {
                        values.entry(Kind { rank: ENTITY, qualifier: kind.to_string() }).or_default().push(Span {
                            text: mention.text.clone(),
                            start: mention.start,
                            end: mention.end,
                            norm: Norm::Entity(indices),
                        });
                    }
                }
            }
            Err(_) => cut = true,
        }
    }
    for (unit, norm) in spelled(text) {
        let kind = match unit {
            Some(unit) => Kind { rank: AMOUNT, qualifier: unit.to_string() },
            None => Kind { rank: NUMBER, qualifier: String::new() },
        };
        quiet.entry(kind).or_default().push(norm);
    }
    *incomplete += usize::from(cut);
    (!values.is_empty() || !quiet.is_empty()).then_some(Stated { ordinal, start, end, values, quiet })
}

/// Every passage of one source that states a comparable value, in time order.
fn load(
    db: &Connection,
    source_id: &str,
    screen: bool,
    entities: &[Entity],
    dictionary: &[EntityPattern],
    stop: Instant,
    incomplete: &mut usize,
) -> Result<Vec<Stated>> {
    let mut query =
        db.prepare_cached("SELECT p.ordinal,p.start,p.end,p.text FROM passages p WHERE p.source_id=?")?;
    let mut rows = query.query([source_id])?;
    let mut out = Vec::new();
    let mut read = 0_usize;
    while let Some(row) = rows.next()? {
        read += 1;
        if read % 256 == 0 && Instant::now() >= stop {
            return Err(Error::validation(READ_LIMIT));
        }
        let text: String = row.get(3)?;
        let times = (row.get(0)?, row.get(1)?, row.get(2)?);
        out.extend(stated(times, &text, screen, entities, dictionary, incomplete));
    }
    out.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.ordinal.cmp(&b.ordinal)));
    Ok(out)
}

/// The latest end among the passages up to each position, so a scan backwards
/// can stop as soon as nothing earlier reaches the window.
fn reach(list: &[Stated]) -> Vec<f64> {
    let mut latest = f64::NEG_INFINITY;
    list.iter()
        .map(|passage| {
            latest = latest.max(passage.end);
            latest
        })
        .collect()
}

/// The passages of `others` whose times lie within `window` of `one`, in order.
fn near(one: &Stated, others: &[Stated], reach: &[f64], window: f64) -> Vec<usize> {
    let after = others.partition_point(|other| other.start <= one.end + window);
    let mut found: Vec<usize> = (0..after)
        .rev()
        .take_while(|&index| reach[index] >= one.start - window)
        .filter(|&index| others[index].end >= one.start - window)
        .collect();
    found.reverse();
    found
}

/// Whether every value of one kind in a passage is also stated nearby on the
/// other side.
fn echoed(spans: &[Span], kind: &Kind, others: &[Stated], nearby: &[usize]) -> bool {
    spans.iter().all(|span| {
        nearby.iter().any(|&index| others[index].norms(kind).any(|other| span.norm.agrees(other)))
    })
}

fn pick(
    db: &Connection,
    video: &str,
    stamp: &str,
    modality: Modality,
    order: &str,
    named: &[String],
) -> Result<Option<String>> {
    let (condition, _) = source_condition(modality, None);
    let only = if named.is_empty() {
        String::new()
    } else {
        format!(" AND s.id IN ({})", vec!["?"; named.len()].join(","))
    };
    let mut bound = vec![Sql::Text(video.to_string()), Sql::Text(stamp.to_string())];
    bound.extend(named.iter().cloned().map(Sql::Text));
    Ok(db
        .prepare_cached(&format!(
            "SELECT s.id FROM sources s WHERE s.video=? AND {ACTIVE} AND {condition}{only} ORDER BY {order} LIMIT 1"
        ))?
        .query_row(params_from_iter(bound.iter()), |row| row.get(0))
        .optional()?)
}

fn spans(list: &[Span], entities: &[Entity]) -> Value {
    list.iter()
        .map(|span| {
            let mut out = json!({"text": span.text, "start": span.start, "end": span.end});
            if let Norm::Entity(indices) = &span.norm {
                out["entities"] = indices.iter().map(|&index| json!(entities[index].name)).collect();
            }
            out
        })
        .collect()
}

fn texts(list: &[Span]) -> Value {
    list.iter().map(|span| json!(span.text)).collect()
}

fn side(row: &Evidence, list: &[Span], entities: &[Entity], full: bool) -> Value {
    let mut out = if full {
        serde_json::to_value(row).unwrap_or_default()
    } else {
        let mut out = json!({
            "evidence_id": row.evidence_id,
            "start": row.start,
            "end": row.end,
            "text": row.text,
            "timestamp_url": row.timestamp_url,
        });
        if row.modality.as_deref() != Some(SPEECH) {
            out["frame"] = json!(row.frame);
            out["confidence"] = json!(row.confidence);
        }
        out
    };
    out["values"] = spans(list, entities);
    out
}

/// Candidates for one video: pairs of a speech passage and an on-screen text
/// passage within the window of each other that state a fact of the same
/// kind with no value in common. A pair is left out when everything each side
/// states is also stated nearby on the other side, as it is where burned-in
/// captions repeat the narration a line early or late.
pub fn find_mismatches(store: &Store, request: MismatchRequest<'_>) -> Result<Value> {
    let video = video_id(request.video)?;
    let window = request.window_seconds;
    if !window.is_finite() || !(1.0..=60.0).contains(&window) {
        return Err(Error::validation(WINDOW));
    }
    if !(1..=100).contains(&request.limit) || request.offset > 10_000_000 {
        return Err(Error::validation("Invalid page size or offset"));
    }
    if request.source_ids.is_some_and(|ids| ids.is_empty() || ids.len() > 100) {
        return Err(Error::validation("Expected 1–100 source_ids"));
    }
    let entities = checked_entities(request.entities)?;
    let dictionary = build_dictionary(&entities);

    // The comparison runs outside SQLite, so it keeps the read's deadline itself.
    let stop = Instant::now() + Duration::from_secs(store.settings.read_timeout);
    let db = store.read()?;
    db.execute_batch("BEGIN")?;
    let stamp = sources::read_snapshot_sources(&db, None, request.source_ids, Modality::Any)?;

    let mut counts = [0_i64; 2];
    {
        let sql = format!(
            "SELECT s.modality,count(*) FROM sources s WHERE s.video=? AND {ACTIVE} GROUP BY s.modality"
        );
        let mut query = db.prepare_cached(&sql)?;
        let mut rows = query.query(params![video, stamp])?;
        while let Some(row) = rows.next()? {
            let modality: String = row.get(0)?;
            counts[usize::from(modality != SPEECH)] = row.get(1)?;
        }
    }
    // A named source narrows the choice among sources of its own kind only.
    let mut named: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    for id in request.source_ids.unwrap_or_default() {
        let modality: Option<String> = db
            .prepare_cached("SELECT s.modality FROM sources s WHERE s.id=? AND s.video=?")?
            .query_row(params![id, video], |row| row.get(0))
            .optional()?;
        let Some(modality) = modality else {
            return Err(Error::validation(NOT_OF_VIDEO));
        };
        named[usize::from(modality != SPEECH)].push(id.clone());
    }
    let by_version = format!("s.extraction_method='{ASR_METHOD}' DESC,s.added DESC,s.id");
    let speech_id = pick(&db, &video, &stamp, Modality::Speech, &by_version, &named[0])?
        .ok_or_else(|| Error::source_unavailable(NO_SPEECH))?;
    let visual_id = pick(&db, &video, &stamp, Modality::Ocr, "s.added DESC,s.id", &named[1])?
        .ok_or_else(|| Error::source_unavailable(NO_TEXT))?;

    let mut incomplete = 0_usize;
    let said = load(&db, &speech_id, false, &entities, &dictionary, stop, &mut incomplete)?;
    let shown = load(&db, &visual_id, true, &entities, &dictionary, stop, &mut incomplete)?;
    let (said_reach, shown_reach) = (reach(&said), reach(&shown));

    // Whether a kind of value in an on-screen passage is echoed by the speech
    // near it. Worked out once for each passage and kind that needs it.
    let mut shown_echoed: HashMap<(usize, Kind), bool> = HashMap::new();
    let mut page: Vec<(usize, usize, Kind)> = Vec::new();
    let mut total = 0_usize;
    for (index, speech) in said.iter().enumerate() {
        if index % 64 == 0 && Instant::now() >= stop {
            return Err(Error::validation(READ_LIMIT));
        }
        let nearby = near(speech, &shown, &shown_reach, window);
        for &other in &nearby {
            let screen = &shown[other];
            for (kind, ours) in &speech.values {
                let Some(theirs) = screen.values.get(kind) else {
                    continue;
                };
                if speech.shares(kind, screen) {
                    continue;
                }
                if kind.rank == NUMBER && !ours.iter().any(|a| theirs.iter().any(|b| a.norm.comparable(&b.norm))) {
                    continue;
                }
                if echoed(ours, kind, &shown, &nearby) {
                    let echo = *shown_echoed.entry((other, kind.clone())).or_insert_with(|| {
                        echoed(theirs, kind, &said, &near(screen, &said, &said_reach, window))
                    });
                    if echo {
                        continue;
                    }
                }
                if total >= request.offset && page.len() < request.limit {
                    page.push((index, other, kind.clone()));
                }
                total += 1;
            }
        }
    }

    let full = request.format == ResultFormat::Full;
    let mut listed: Vec<Value> = Vec::with_capacity(page.len());
    for (index, other, kind) in &page {
        let (speech, screen) = (&said[*index], &shown[*other]);
        let (ours, theirs) = (&speech.values[kind], &screen.values[kind]);
        let qualifier = (!kind.qualifier.is_empty()).then_some(kind.qualifier.as_str());
        let row = |source_id: &str, ordinal: i64| -> Result<Evidence> {
            let mut row = db
                .prepare_cached(&format!("{SELECT_SQL}WHERE s.id=? AND p.ordinal=?"))?
                .query_row(params![stamp, source_id, ordinal], Store::row_to_evidence)?;
            row.modality.get_or_insert_with(|| SPEECH.to_string());
            Ok(row)
        };
        let screen_row = row(&visual_id, screen.ordinal)?;
        if request.format == ResultFormat::Compact {
            let frame = screen_row.frame.as_deref().and_then(|cited| cited.rsplit(':').next());
            listed.push(json!([
                kind.name(),
                qualifier,
                speech.ordinal.to_string(),
                speech.start,
                speech.end,
                texts(ours),
                screen.ordinal.to_string(),
                screen.start,
                screen.end,
                texts(theirs),
                frame,
            ]));
            continue;
        }
        let speech_row = row(&speech_id, speech.ordinal)?;
        let mut candidate = Map::new();
        candidate.insert("kind".into(), json!(kind.name()));
        match kind.rank {
            AMOUNT => candidate.insert("unit".into(), json!(qualifier)),
            ENTITY => candidate.insert("entity_kind".into(), json!(qualifier)),
            _ => None,
        };
        candidate.insert("speech".into(), side(&speech_row, ours, &entities, full));
        candidate.insert("screen".into(), side(&screen_row, theirs, &entities, full));
        candidate.insert("frame".into(), json!(screen_row.frame));
        candidate.insert("verification_status".into(), json!("unverified"));
        listed.push(Value::Object(candidate));
    }
    drop(db);

    let end = request.offset + page.len();
    let truncated = end < total;
    let mut out = Map::new();
    out.insert("method".into(), json!("lexical-v2"));
    out.insert("format".into(), serde_json::to_value(request.format).unwrap_or_default());
    out.insert("total".into(), json!(total));
    out.insert("truncated".into(), json!(truncated));
    out.insert("next_offset".into(), if truncated { json!(end) } else { Value::Null });
    out.insert("verification_status".into(), json!("unverified"));
    out.insert("video_id".into(), json!(video));
    out.insert("speech_source_id".into(), json!(speech_id));
    out.insert("visual_source_id".into(), json!(visual_id));
    out.insert("source_counts".into(), json!({"speech": counts[0], "visual": counts[1]}));
    out.insert("window_seconds".into(), json!(window));
    out.insert("incomplete_passages".into(), json!(incomplete));
    if request.format == ResultFormat::Compact {
        out.insert(
            "columns".into(),
            json!([
                "kind",
                "qualifier",
                "speech_ref",
                "speech_start",
                "speech_end",
                "speech_values",
                "screen_ref",
                "screen_start",
                "screen_end",
                "screen_values",
                "frame_ref"
            ]),
        );
    }
    out.insert("candidates".into(), Value::Array(listed));
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(text: &str) -> Norm {
        quantity(text).unwrap().1
    }

    fn unit(text: &str) -> Option<&'static str> {
        quantity(text).unwrap().0
    }

    #[test]
    fn a_number_agrees_with_every_way_its_digits_can_be_read() {
        // Romanian groups thousands with a point and English with a comma.
        for (a, b) in [
            ("1.500", "1500"),
            ("1.500", "1,5"),
            ("1,500", "1500"),
            ("1.234.567", "1234567"),
            ("1.234,56", "1,234.56"),
            ("2,50", "2.5"),
            ("5 million", "5,000,000"),
            ("5 milioane", "5000000"),
            ("3 mii", "3.000"),
            ("1,5 miliarde", "1500000000"),
            ("007", "7"),
            ("0", "0,0"),
        ] {
            assert!(number(a).agrees(&number(b)), "{a} and {b}");
            assert!(number(b).agrees(&number(a)), "{b} and {a}");
        }
        for (a, b) in [("1972", "1976"), ("1.500", "15"), ("2,5", "25"), ("5 million", "5"), ("1.2.3", "123")] {
            assert!(!number(a).agrees(&number(b)), "{a} and {b}");
        }
    }

    #[test]
    fn a_percentage_agrees_with_what_it_rounds_to() {
        for (a, b) in [
            ("8%", "7.9%"),
            ("48 percent", "48.1%"),
            ("7.9%", "7.94%"),
            ("48,1%", "48%"),
            ("8%", "8.5%"),
        ] {
            assert!(number(a).agrees(&number(b)), "{a} and {b}");
            assert!(number(b).agrees(&number(a)), "{b} and {a}");
        }
        // Not a rounding of the other, or not a percentage, or rounded to tens.
        for (a, b) in [("8%", "7.4%"), ("8%", "9%"), ("50%", "48.1%"), ("8", "7.9"), ("8 million", "7.9 million")] {
            assert!(!number(a).agrees(&number(b)), "{a} and {b}");
        }
    }

    #[test]
    fn bare_numbers_are_comparable_within_a_factor_of_ten_or_at_another_scale() {
        for (a, b) in [("12", "21"), ("300", "350"), ("5 million", "5 billion"), ("1.5", "15"), ("99", "10"), ("1,5", "9")] {
            assert!(number(a).comparable(&number(b)), "{a} and {b}");
            assert!(number(b).comparable(&number(a)), "{b} and {a}");
        }
        for (a, b) in [("6.5 million", "1"), ("6.5 million", "44"), ("300", "12"), ("0", "7"), ("0", "0.0"), ("1.2.3", "5")] {
            assert!(!number(a).comparable(&number(b)), "{a} and {b}");
        }
    }

    #[test]
    fn numbers_in_words_are_read_with_their_unit() {
        let read = |text: &str| -> Vec<(Option<&str>, Norm)> { spelled(text) };
        for (text, unit, digits) in [
            ("these four models", None, "4"),
            ("Twenty-five percent of them", Some("percent"), "25"),
            ("three hundred million dollars", Some("usd"), "300000000"),
            ("two million three hundred thousand", None, "2300000"),
            ("nineteen", None, "19"),
            ("one hundred", None, "100"),
            ("patru milioane lei", Some("ron"), "4000000"),
        ] {
            let found = read(text);
            assert_eq!(found.len(), 1, "{text}");
            assert_eq!(found[0].0, unit, "{text}");
            assert!(found[0].1.agrees(&number(digits)), "{text}");
        }
        // Two numbers side by side stay two numbers.
        assert_eq!(read("two three").len(), 2);
        // A lone `one` is rarely a count, and a scale word alone is none.
        assert!(read("one of the best, a million times").is_empty());
        assert!(read("eight percent")[0].1.agrees(&number("7.9%")));
    }

    #[test]
    fn layout_numbers_and_names_make_no_candidate() {
        let mut incomplete = 0;
        let mut read = |text: &str, screen: bool| stated((1, 0.0, 1.0), text, screen, &[], &[], &mut incomplete);
        let bare = Kind { rank: NUMBER, qualifier: String::new() };
        // A matrix, an axis and a margin of line numbers are lines without a letter.
        let code = read("12\ntheorem sum : 2 + 2 = 4\n13\n0.1 0.5 0.3\n[1, 2]", true).unwrap();
        let loud: Vec<&str> = code.values[&bare].iter().map(|span| span.text.as_str()).collect();
        assert_eq!(loud, ["2", "2", "4"]);
        assert_eq!(code.quiet[&bare].len(), 7);
        // The same text said aloud has no layout.
        assert_eq!(read("12\n13", false).unwrap().values[&bare].len(), 2);
        // Three lines numbered one after another are a list or a listing.
        let list = read("7 import Mathlib\n8 open Nat\n9 def f := 30\nSeen 5 times", true).unwrap();
        let loud: Vec<&str> = list.values[&bare].iter().map(|span| span.text.as_str()).collect();
        assert_eq!(loud, ["30", "5"]);
        // Two such lines are not, and neither are lines out of order.
        assert_eq!(read("7 apples\n8 pears", true).unwrap().values[&bare].len(), 2);
        assert_eq!(read("7 apples\n9 pears\n8 plums", true).unwrap().values[&bare].len(), 3);
        // A unit or a year on a line of its own is still a value.
        let slide = read("48.1%\n1976", true).unwrap();
        assert!(slide.quiet.is_empty());
        assert_eq!(slide.values.len(), 2);
        // The digits of a name are not a number.
        assert!(read("GPT-6 and COVID-19", false).is_none());
        assert_eq!(read("from -6 to 3-4", false).unwrap().values[&bare].len(), 3);
    }

    #[test]
    fn a_unit_is_named_the_same_however_it_is_written() {
        for (text, named) in [
            ("$5", Some("usd")),
            ("5 dollars", Some("usd")),
            ("5 million USD", Some("usd")),
            ("€ 20", Some("eur")),
            ("20 euros", Some("eur")),
            ("£3", Some("gbp")),
            ("50 lei", Some("ron")),
            ("50 RON", Some("ron")),
            ("5 milioane lei", Some("ron")),
            ("12%", Some("percent")),
            ("12 percent", Some("percent")),
            ("12", None),
            ("5 million", None),
        ] {
            assert_eq!(unit(text), named, "{text}");
        }
    }

    #[test]
    fn a_year_agrees_with_a_date_in_it_and_two_dates_only_when_equal() {
        let date = |year: &str, day: Option<&str>| Norm::Date { year: year.into(), day: day.map(Into::into) };
        assert!(date("1976", None).agrees(&date("1976", Some("1976-05-01"))));
        assert!(!date("1972", None).agrees(&date("1976", Some("1976-05-01"))));
        assert!(!date("1976", Some("1976-05-02")).agrees(&date("1976", Some("1976-05-01"))));
    }

    #[test]
    fn passages_are_near_when_the_gap_between_them_is_within_the_window() {
        let at = |ordinal: i64, start: f64, end: f64| Stated {
            ordinal,
            start,
            end,
            values: BTreeMap::new(),
            quiet: BTreeMap::new(),
        };
        // A caption that stays up for a minute reaches a line said at its end.
        let shown = vec![at(1, 0.0, 60.0), at(2, 10.0, 12.0), at(3, 30.0, 31.0), at(4, 70.0, 71.0)];
        let lasting = reach(&shown);
        assert_eq!(near(&at(1, 20.0, 24.0), &shown, &lasting, 5.0), vec![0]);
        assert_eq!(near(&at(1, 13.0, 25.0), &shown, &lasting, 5.0), vec![0, 1, 2]);
        assert_eq!(near(&at(1, 65.0, 65.5), &shown, &lasting, 5.0), vec![0, 3]);
        assert_eq!(near(&at(1, 65.1, 65.5), &shown, &lasting, 4.0), Vec::<usize>::new());
        assert_eq!(near(&at(1, 80.0, 81.0), &shown, &lasting, 5.0), Vec::<usize>::new());
    }
}
