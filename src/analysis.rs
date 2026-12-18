use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use jiff::civil::Date;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::db::Store;
use crate::error::{EVIDENCE_ID_ERROR, Error, Result};
use crate::evidence::{Evidence, citation_re, set_id_re, validate_source_id};
use crate::results::{ResultFormat, json_size, load_set, render};
use crate::search::{SPEECH, casefold};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entity {
    pub name: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
}

fn default_kind() -> String {
    "other".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum EntityInput {
    Label(String),
    Full(Entity),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakerMapping {
    pub source_id: String,
    pub speaker: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalysisRequest {
    #[serde(default)]
    pub set_id: Option<String>,
    #[serde(default)]
    pub evidence_ids: Option<Vec<String>>,
    #[serde(default)]
    pub entities: Vec<EntityInput>,
    #[serde(default)]
    pub speaker_mappings: Vec<SpeakerMapping>,
    #[serde(default = "default_near_threshold")]
    pub near_threshold: f64,
    #[serde(default = "default_format")]
    pub format: String,
}

fn default_near_threshold() -> f64 {
    0.75
}
fn default_format() -> String {
    "compact".to_string()
}

fn validate_label(s: &str, max_len: usize) -> Result<()> {
    let n = s.chars().count();
    if n == 0 || n > max_len || s.trim().is_empty() {
        return Err(Error::validation("Invalid label"));
    }
    Ok(())
}

fn fact_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let number = r"(?:[$€£]\s*)?\b\d+(?:[.,]\d+)*";
        let scale = r"\s+(?:million|billion|thousand|milioane|miliarde|mii)\b";
        let unit = r"\s*(?:%|(?:usd|eur|gbp|ron|lei|dollars?|euros?|percent)\b)";
        let pat = format!(
            r"(?i)(?P<legislation>\b(?:law|bill|act|legea?|oug|hotărârea|regulation|directive)\s+(?:nr\.?\s*|no\.?\s*|#)?\d+(?:[/-]\d+)?\b)|(?P<amount>{number}(?:{scale}(?:{unit})?|{unit}))|(?P<date>\b(?:19|20)\d{{2}}(?:-\d{{2}}-\d{{2}})?\b)|(?P<number>{number})"
        );
        Regex::new(&pat).unwrap()
    })
}

/// Which rule of the fact pattern matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FactGroup {
    Legislation,
    /// A number with a scale word, a unit or both.
    Amount,
    /// A year from 1900 to 2099, or a valid ISO date in those years.
    Date,
    /// A number with neither.
    Number,
}

/// One fact as the pattern found it. Offsets are bytes of the passage text.
pub(crate) struct FactSpan<'t> {
    pub group: FactGroup,
    pub text: &'t str,
    pub start: usize,
    pub end: usize,
}

/// Every fact the lexical rules find in a passage, in order. This is the one
/// place those rules run: `analyze` and `find_mismatches` both read from it.
/// A date that is not on the calendar is not a fact.
pub(crate) fn fact_spans(text: &str) -> impl Iterator<Item = FactSpan<'_>> {
    fact_re().captures_iter(text).filter_map(|caps| {
        let full = caps.get(0)?;
        let group = if caps.name("legislation").is_some() {
            FactGroup::Legislation
        } else if caps.name("amount").is_some() {
            FactGroup::Amount
        } else if caps.name("date").is_some() {
            FactGroup::Date
        } else {
            FactGroup::Number
        };
        let value = full.as_str();
        if group == FactGroup::Date && value.len() > 4 && Date::strptime("%F", value).is_err() {
            return None;
        }
        Some(FactSpan { group, text: value, start: full.start(), end: full.end() })
    })
}

fn place_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(?i:in|from|near|at|în|din|la|lângă)\s+([A-ZȘȚĂÂÎ][^\W\d_]+(?:[ -][A-ZȘȚĂÂÎ][^\W\d_]+){0,2})",
        )
        .unwrap()
    })
}

fn negative_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:not|never|no|won't|cannot|oppose[ds]?|reject(?:ed)?|against|deny|denied|nu|niciodată|împotriva|resping)\b|n't\b")
            .unwrap()
    })
}

fn promise_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:promise[ds]?|pledge[ds]?|commit(?:ted)?|promit|promis)\b").unwrap()
    })
}

fn type_res() -> &'static [(&'static str, Regex)] {
    static RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            (
                "reported",
                Regex::new(r"(?i)\b(?:said|says|reported|according to|a spus|a declarat|potrivit|conform)\b").unwrap(),
            ),
            (
                "opinion",
                Regex::new(r"(?i)\b(?:i think|i believe|in my opinion|cred că|consider că|în opinia mea)\b").unwrap(),
            ),
            (
                "prediction",
                Regex::new(r"(?i)\b(?:will|won't|predict|expect|promise|va|vom|vor|promit|estimez)\b").unwrap(),
            ),
        ]
    })
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\w+").unwrap())
}

fn place_abbrevs() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| ["UK", "US", "USA", "EU", "UAE", "DC", "NYC", "LA", "SF"].into())
}

fn non_place_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "january", "february", "march", "april", "may", "june", "july", "august", "september",
            "october", "november", "december", "jan", "feb", "mar", "apr", "jun", "jul", "aug",
            "sep", "sept", "oct", "nov", "dec", "ianuarie", "februarie", "martie", "aprilie", "mai",
            "iunie", "iulie", "septembrie", "octombrie", "noiembrie", "decembrie", "monday",
            "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday", "luni", "marți",
            "marti", "miercuri", "joi", "vineri", "sâmbătă", "sambata", "duminică", "duminica", "i",
            "the", "this", "that", "these", "those", "here", "there", "one", "two", "english",
            "romanian", "french", "german", "spanish", "chinese", "japanese", "youtube", "google",
            "openai", "open ai", "deepmind", "deep mind", "anthropic", "nvidia", "meta",
            "microsoft", "apple", "amazon", "tesla", "intel", "amd", "claude", "gemini", "chatgpt",
            "gpt", "llama", "mistral", "deepseek", "deep seek", "sora", "midjourney", "python",
            "linux", "windows", "macos", "android", "ios", "ai", "ml", "dl", "nlp", "llm", "llms",
            "gpu", "gpus", "cpu", "cpus", "api", "sdk", "vr", "ar", "xr", "ram", "fps", "hd", "ui",
            "ux", "os", "it", "pc", "tv", "ia", "home", "home alone", "internet", "web",
            "christmas", "easter", "crăciun", "paște", "polish", "facebook", "twitter", "tiktok",
            "instagram", "telegram", "whatsapp", "reddit", "wikipedia", "netflix", "arte", "bbc",
            "cnn", "janvier", "février", "fevrier", "mars", "avril", "juin", "juillet", "août",
            "aout", "décembre", "decembre", "lundi", "mardi", "mercredi", "jeudi", "vendredi",
            "samedi", "dimanche",
        ]
        .into()
    })
}

fn institution_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "parlament", "parlamentul", "parlamentului", "parliament", "parlement", "senat",
            "senatul", "senate", "congress", "congres", "guvern", "guvernul", "government",
            "gouvernement", "comisia", "commission", "consiliul", "council", "conseil",
            "ministerul", "ministry", "ministère", "partidul", "party", "parti", "curtea", "court",
            "tribunal", "nato", "unesco", "unicef",
        ]
        .into()
    })
}

fn org_suffixes() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "inc", "corp", "ltd", "llc", "labs", "ai", "research", "studios", "technologies",
            "systems", "software", "papers", "foundation",
        ]
        .into()
    })
}

fn stop_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        "i we he she it they this that a an the to of and by in at for from is was are were \
         will do did have has had not no never won t said says promise promised support oppose \
         approve reject eu noi un o la în pe de și va vom vor nu am a este fost promit susțin"
            .split_whitespace()
            .collect()
    })
}

pub(crate) fn byte_to_char_offset(text: &str, byte_idx: usize) -> usize {
    text[..byte_idx].chars().count()
}

fn is_place_candidate(
    text: &str,
    prep_byte_start: usize,
    preposition: &str,
    candidate: &str,
    start_char: usize,
    end_char: usize,
    non_place_names: &HashSet<String>,
    non_place_spans: &[(usize, usize)],
) -> bool {
    if preposition.chars().next().is_some_and(char::is_uppercase) {
        let before = text[..prep_byte_start].trim_end();
        if let Some(last) = before.chars().last() {
            if !".!?:;\n([\"'“‘—–-".contains(last) {
                return false;
            }
        }
    }
    let folded = casefold(candidate);
    if non_place_words().contains(folded.as_str()) || non_place_names.contains(&folded) {
        return false;
    }
    let tokens: Vec<&str> = candidate
        .split([' ', '-'])
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }
    let folded_tokens: Vec<String> = tokens.iter().map(|t| casefold(t)).collect();
    if org_suffixes().contains(folded_tokens.last().unwrap().as_str())
        || folded_tokens
            .iter()
            .any(|t| institution_words().contains(t.as_str()))
    {
        return false;
    }
    if tokens
        .iter()
        .all(|t| t.chars().any(char::is_alphabetic) && t.chars().all(|c| !c.is_lowercase()))
        && !place_abbrevs().contains(candidate)
    {
        return false;
    }
    !non_place_spans
        .iter()
        .any(|&(s, e)| !(end_char <= s || start_char >= e))
}

fn entity_is_case_sensitive(term: &str, explicit: Option<bool>) -> bool {
    if let Some(v) = explicit {
        return v;
    }
    let n = term.chars().count();
    (2..=3).contains(&n)
        && term.chars().all(char::is_alphabetic)
        && term.chars().all(char::is_uppercase)
}

pub(crate) struct EntityPattern {
    needle: String,
    sensitive: bool,
    indices: Vec<usize>,
    compiled: OnceLock<Regex>,
}

impl EntityPattern {
    fn regex_if_present(&self, text: &str, text_lower: &str) -> Option<&Regex> {
        let haystack = if self.sensitive { text } else { text_lower };
        if !haystack.contains(&self.needle) {
            return None;
        }
        // Compile the boundary check on the first literal hit and reuse it
        // across the remaining passages in this request.
        Some(self.compiled.get_or_init(|| {
            let prefix = if self.sensitive { "" } else { "(?i)" };
            let name = regex::escape(&self.needle);
            Regex::new(&format!(r"{prefix}(?:^|[^\w])({name})(?:[^\w]|$)")).unwrap()
        }))
    }
}

pub(crate) fn build_dictionary(entities: &[Entity]) -> Vec<EntityPattern> {
    let mut patterns: Vec<EntityPattern> = Vec::new();
    let mut index_map: HashMap<(String, bool), usize> = HashMap::new();
    for (idx, entity) in entities.iter().enumerate() {
        let mut seen = HashSet::new();
        for raw in std::iter::once(&entity.name).chain(entity.aliases.iter()) {
            let sensitive = entity_is_case_sensitive(raw, entity.case_sensitive);
            let key = (
                if sensitive {
                    raw.clone()
                } else {
                    raw.to_lowercase()
                },
                sensitive,
            );
            if seen.insert(key.clone()) {
                if let Some(&pos) = index_map.get(&key) {
                    patterns[pos].indices.push(idx);
                } else {
                    index_map.insert(key.clone(), patterns.len());
                    patterns.push(EntityPattern {
                        needle: key.0,
                        sensitive,
                        indices: vec![idx],
                        compiled: OnceLock::new(),
                    });
                }
            }
        }
    }
    patterns
}

struct PassageAnalysis {
    claim: Value,
    has_mentions: bool,
    words: HashSet<String>,
    subject: HashSet<String>,
    speaker_key: (Option<String>, Option<String>),
    speaker_present: bool,
    kind: &'static str,
    negative: bool,
    promise: bool,
    dates: BTreeSet<String>,
    amounts: BTreeSet<String>,
}

/// One place a passage names supplied entities. Offsets are characters.
pub(crate) struct RawMention {
    pub start: usize,
    pub end: usize,
    pub text: String,
    /// Indices into the supplied entities, sorted.
    pub indices: Vec<usize>,
}

/// The supplied entities a caller may pass, checked as `analyze` checks them.
pub(crate) fn checked_entities(inputs: Vec<EntityInput>) -> Result<Vec<Entity>> {
    if inputs.len() > 32 {
        return Err(Error::validation("At most 32 entities allowed"));
    }
    let mut entities = Vec::with_capacity(inputs.len());
    for item in inputs {
        let e = match item {
            EntityInput::Label(name) => Entity {
                name,
                kind: "other".into(),
                aliases: Vec::new(),
                case_sensitive: None,
            },
            EntityInput::Full(e) => e,
        };
        validate_label(&e.name, 128)?;
        if !matches!(
            e.kind.as_str(),
            "person" | "organization" | "place" | "legislation" | "other"
        ) {
            return Err(Error::validation(
                "Invalid entity kind: expected one of person, organization, place, legislation, other",
            ));
        }
        if e.aliases.len() > 10 {
            return Err(Error::validation("At most 10 aliases per entity"));
        }
        for a in &e.aliases {
            validate_label(a, 128)?;
        }
        entities.push(e);
    }
    Ok(entities)
}

/// Where a passage names the supplied entities: literal names and aliases at
/// word boundaries, the longest match first.
pub(crate) fn mentions(text: &str, dictionary: &[EntityPattern]) -> Result<Vec<RawMention>> {
    let mut raw_mentions: Vec<RawMention> = Vec::new();

    let text_lower = text.to_lowercase();
    for pattern in dictionary {
        let Some(re) = pattern.regex_if_present(text, &text_lower) else {
            continue;
        };
        let indices = &pattern.indices;
        let mut offset = 0;
        while offset <= text.len() {
            let Some(caps) = re.captures(&text[offset..]) else {
                break;
            };
            let m = caps.get(1).unwrap();
            let abs_start = offset + m.start();
            let abs_end = offset + m.end();
            let ch_start = byte_to_char_offset(text, abs_start);
            let ch_end = byte_to_char_offset(text, abs_end);
            raw_mentions.push(RawMention {
                start: ch_start,
                end: ch_end,
                text: m.as_str().to_string(),
                indices: indices.clone(),
            });
            if raw_mentions.len() > 2000 {
                return Err(Error::validation(
                    "More than 100 entity mentions in one passage",
                ));
            }
            if abs_end == offset {
                break;
            }
            offset = abs_end;
        }
    }
    raw_mentions.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));
    let mut accepted: Vec<RawMention> = Vec::new();
    for mut m in raw_mentions {
        if let Some(existing) = accepted
            .iter_mut()
            .find(|a| a.start == m.start && a.end == m.end)
        {
            for idx in m.indices {
                if !existing.indices.contains(&idx) {
                    existing.indices.push(idx);
                }
            }
            existing.indices.sort_unstable();
            continue;
        }
        m.indices.retain(|idx| {
            !accepted
                .iter()
                .any(|a| a.start <= m.start && m.end <= a.end && a.indices.contains(idx))
        });
        if m.indices.is_empty() {
            continue;
        }
        m.indices.sort_unstable();
        m.indices.dedup();
        accepted.push(m);
        if accepted.len() > 100 {
            return Err(Error::validation(
                "More than 100 entity mentions in one passage",
            ));
        }
    }
    Ok(accepted)
}

fn extract_passage(
    row: &Evidence,
    entities: &[Entity],
    dictionary: &[EntityPattern],
    non_place_names: &HashSet<String>,
    speakers: &HashMap<(String, Option<String>), String>,
) -> Result<PassageAnalysis> {
    let text = &row.text;
    let accepted = mentions(text, dictionary)?;
    let mut non_place_spans: Vec<(usize, usize)> = Vec::new();
    let mut mentions_json: Vec<Value> = Vec::with_capacity(accepted.len());
    for m in accepted {
        if m.indices.iter().any(|&i| entities[i].kind != "place") {
            non_place_spans.push((m.start, m.end));
        }
        mentions_json.push(json!({
            "text": m.text,
            "start": m.start,
            "end": m.end,
            "entity_indices": m.indices,
        }));
    }

    // Extract facts & build masked string
    let mut facts: Vec<(usize, Value)> = Vec::new();
    let mut add_fact = |kind: &str, value: &str, start: usize, end: usize| -> Result<()> {
        if facts.len() >= 100 {
            return Err(Error::validation("More than 100 facts in one passage"));
        }
        facts.push((
            start,
            json!({"kind": kind, "text": value, "start": start, "end": end}),
        ));
        Ok(())
    };
    let mut masked = String::with_capacity(text.len());
    let mut last_end = 0usize;
    let mut dates = BTreeSet::new();
    let mut amounts = BTreeSet::new();
    for fact in fact_spans(text) {
        masked.push_str(&text[last_end..fact.start]);
        let val = fact.text;
        let fkind = match fact.group {
            FactGroup::Legislation => "legislation",
            FactGroup::Date => "date",
            FactGroup::Amount | FactGroup::Number => "amount",
        };
        let ch_start = byte_to_char_offset(text, fact.start);
        let ch_end = byte_to_char_offset(text, fact.end);
        add_fact(fkind, val, ch_start, ch_end)?;
        if fkind == "date" {
            dates.insert(val.to_string());
        } else if fkind == "amount" {
            amounts.insert(casefold(val));
        }
        if fact.group == FactGroup::Legislation {
            masked.push_str(val);
        } else {
            masked.push(' ');
        }
        last_end = fact.end;
    }
    masked.push_str(&text[last_end..]);

    for caps in place_re().captures_iter(text) {
        let full = caps.get(0).unwrap();
        let cand_m = caps.get(1).unwrap();
        let preposition = full.as_str().split_whitespace().next().unwrap_or("");
        let ch_start = byte_to_char_offset(text, cand_m.start());
        let ch_end = byte_to_char_offset(text, cand_m.end());
        if is_place_candidate(
            text,
            full.start(),
            preposition,
            cand_m.as_str(),
            ch_start,
            ch_end,
            non_place_names,
            &non_place_spans,
        ) {
            add_fact("place", cand_m.as_str(), ch_start, ch_end)?;
        }
    }
    facts.sort_by_key(|(s, _)| *s);
    let facts_json: Vec<Value> = facts.into_iter().map(|(_, v)| v).collect();

    let sp_key = (row.source_id.clone(), row.speaker.clone());
    let mapped = speakers.get(&sp_key).cloned();
    let kind = type_res()
        .iter()
        .find(|(_, re)| re.is_match(text))
        .map(|(name, _)| *name)
        .unwrap_or("direct");

    let has_mentions = !mentions_json.is_empty();
    let claim = json!({
        "evidence_id": row.evidence_id,
        "kind": kind,
        "speaker": row.speaker,
        "mapped_speaker": mapped,
        "published_at": row.published_at,
        "facts": facts_json,
        "mentions": mentions_json,
        "verification_status": "unverified",
    });

    let folded_text = casefold(text);
    let words: HashSet<String> = word_re()
        .find_iter(&folded_text)
        .map(|m| m.as_str().to_string())
        .collect();
    let folded_masked = casefold(&masked);
    let subject: HashSet<String> = word_re()
        .find_iter(&folded_masked)
        .map(|m| m.as_str().to_string())
        .filter(|w| !stop_words().contains(w.as_str()))
        .collect();

    let speaker_key = if let Some(m) = mapped {
        (Some(m), None)
    } else {
        (Some(row.source_id.clone()), row.speaker.clone())
    };
    let speaker_present = row.speaker.as_ref().is_some_and(|s| !s.is_empty());

    Ok(PassageAnalysis {
        claim,
        has_mentions,
        words,
        subject,
        speaker_key,
        speaker_present,
        kind,
        negative: negative_re().is_match(text),
        promise: promise_re().is_match(text),
        dates,
        amounts,
    })
}

fn detect_conflicts(a: &PassageAnalysis, b: &PassageAnalysis) -> Vec<&'static str> {
    let shared_count = a.subject.intersection(&b.subject).count();
    let max_len = a.subject.len().max(b.subject.len());
    if shared_count == 0 || shared_count * 2 < max_len {
        return Vec::new();
    }
    let mut reasons = Vec::new();
    if !a.amounts.is_empty() && !b.amounts.is_empty() && a.amounts != b.amounts {
        reasons.push("numerical");
    }
    if !a.dates.is_empty() && !b.dates.is_empty() && a.dates != b.dates {
        reasons.push("temporal");
    }
    let opposite = a.negative != b.negative;
    let same = a.speaker_present && a.speaker_key == b.speaker_key;
    if opposite && same && a.kind != "reported" && b.kind != "reported" {
        reasons.push("position_reversal");
    }
    if (opposite || !reasons.is_empty()) && (a.promise || b.promise) {
        reasons.push("promise");
    }
    if (opposite || !reasons.is_empty()) && !same {
        reasons.push("differing_accounts");
    }
    reasons
}

fn cluster_repeats(
    ids: &[String],
    rows: &[Evidence],
    edges: &[(usize, usize, f64)],
) -> Vec<Value> {
    if edges.is_empty() {
        return Vec::new();
    }
    let mut parent: Vec<usize> = (0..ids.len()).collect();
    fn find(parent: &mut [usize], mut node: usize) -> usize {
        while parent[node] != node {
            parent[node] = parent[parent[node]];
            node = parent[node];
        }
        node
    }
    for &(i, j, _) in edges {
        let ri = find(&mut parent, i);
        let rj = find(&mut parent, j);
        if ri != rj {
            if ri < rj {
                parent[rj] = ri;
            } else {
                parent[ri] = rj;
            }
        }
    }
    let mut components: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    let mut comp_scores: HashMap<usize, Vec<f64>> = HashMap::new();
    for &(i, j, score) in edges {
        let root = find(&mut parent, i);
        let entry = components.entry(root).or_default();
        entry.insert(i);
        entry.insert(j);
        comp_scores.entry(root).or_default().push(score);
    }
    let mut clusters = Vec::new();
    for (root, members) in components {
        let member_ids: Vec<String> = members.iter().map(|&idx| ids[idx].clone()).collect();
        let texts: HashSet<&str> = members.iter().map(|&idx| rows[idx].text.as_str()).collect();
        if texts.len() == 1 {
            clusters.push(json!({"kind": "exact", "evidence_ids": member_ids}));
        } else {
            let folded: HashSet<String> =
                members.iter().map(|&idx| casefold(&rows[idx].text)).collect();
            if folded.len() == 1 {
                clusters.push(json!({"kind": "exact_casefold", "evidence_ids": member_ids}));
            } else {
                let scores = &comp_scores[&root];
                let min_s = scores.iter().copied().fold(f64::INFINITY, f64::min);
                let max_s = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                clusters.push(json!({
                    "kind": "near",
                    "evidence_ids": member_ids,
                    "min_similarity": (min_s * 10_000.0).round() / 10_000.0,
                    "max_similarity": (max_s * 10_000.0).round() / 10_000.0,
                }));
            }
        }
    }
    clusters
}

fn short_ref(eid: &str, src_index: &HashMap<&str, usize>) -> String {
    if let Some((sid, ord)) = eid.split_once(':') {
        if let Some(&idx) = src_index.get(sid) {
            return format!("{idx}:{ord}");
        }
    }
    eid.to_string()
}

fn compact_claim(claim: &Value, src_index: &HashMap<&str, usize>) -> Value {
    let mut out = Map::new();
    let eid = claim["evidence_id"].as_str().unwrap_or("");
    out.insert("evidence_id".into(), Value::String(short_ref(eid, src_index)));
    out.insert("kind".into(), claim["kind"].clone());
    for key in ["speaker", "mapped_speaker", "published_at", "facts", "mentions"] {
        let v = &claim[key];
        let keep = match v {
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            _ => true,
        };
        if keep {
            out.insert(key.into(), v.clone());
        }
    }
    Value::Object(out)
}

pub const ANALYZE_TEXT: &str = "This result set holds on-screen text, which is not speech. \
     Pass those citations as evidence_ids to analyze them";

pub fn analyze(store: &Store, request: AnalysisRequest) -> Result<Value> {
    if request.set_id.is_some() == request.evidence_ids.is_some() {
        return Err(Error::validation(
            "Supply exactly one of set_id or evidence_ids",
        ));
    }
    if !(0.5..=1.0).contains(&request.near_threshold) || !request.near_threshold.is_finite() {
        return Err(Error::validation("near_threshold must be in [0.5, 1.0]"));
    }
    if !matches!(request.format.as_str(), "compact" | "full") {
        return Err(Error::validation("format must be compact or full"));
    }
    if request.entities.len() > 32 {
        return Err(Error::validation("At most 32 entities allowed"));
    }
    if request.speaker_mappings.len() > 100 {
        return Err(Error::validation("At most 100 speaker mappings allowed"));
    }
    let entities = checked_entities(request.entities)?;

    let mut speakers = HashMap::new();
    for m in &request.speaker_mappings {
        validate_source_id(&m.source_id)?;
        validate_label(&m.speaker, 256)?;
        validate_label(&m.name, 128)?;
        if speakers
            .insert((m.source_id.clone(), Some(m.speaker.clone())), m.name.clone())
            .is_some()
        {
            return Err(Error::validation(
                "Supply only one mapping per source and speaker",
            ));
        }
    }

    let named = request.set_id.is_none();
    let (raw_ids, partial) = if let Some(sid) = &request.set_id {
        if !set_id_re().is_match(sid) {
            return Err(Error::invalid_hex_id("set_id"));
        }
        load_set(store, sid)?
    } else {
        let eids = request.evidence_ids.unwrap_or_default();
        if eids.is_empty() || eids.len() > 100 {
            return Err(Error::validation("Select 1–100 citations for analysis"));
        }
        for cid in &eids {
            if !citation_re().is_match(cid) {
                return Err(Error::validation(EVIDENCE_ID_ERROR));
            }
        }
        (eids, false)
    };

    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for id in raw_ids {
        if seen.insert(id.clone()) {
            ids.push(id);
        }
    }
    if ids.is_empty() || ids.len() > 100 {
        return Err(Error::validation("Select 1–100 citations for analysis"));
    }
    let rows = store.resolve(&ids)?;
    // Analysis reads speech. On-screen text is taken only from citations the
    // caller named one by one, never from a saved set.
    if !named
        && rows
            .iter()
            .any(|r| r.modality.as_deref().is_some_and(|m| m != SPEECH))
    {
        return Err(Error::validation(ANALYZE_TEXT));
    }
    let total_chars: usize = rows.iter().map(|r| r.text.chars().count()).sum();
    if total_chars > 100_000 {
        return Err(Error::validation(
            "Select at most 100000 characters of evidence",
        ));
    }

    let present_speakers: HashSet<(String, Option<String>)> = rows
        .iter()
        .map(|r| (r.source_id.clone(), r.speaker.clone()))
        .collect();
    if speakers.keys().any(|k| !present_speakers.contains(k)) {
        return Err(Error::validation(
            "Speaker mapping does not match the selected evidence",
        ));
    }

    let dictionary = build_dictionary(&entities);
    let non_place_names: HashSet<String> = entities
        .iter()
        .filter(|e| e.kind != "place")
        .flat_map(|e| std::iter::once(&e.name).chain(e.aliases.iter()))
        .map(|n| casefold(n))
        .collect();

    let mut passages = Vec::with_capacity(rows.len());
    for row in &rows {
        passages.push(extract_passage(
            row,
            &entities,
            &dictionary,
            &non_place_names,
            &speakers,
        )?);
    }

    let mut timeline: Vec<(String, Value)> = Vec::new();
    for (row, p) in rows.iter().zip(passages.iter()) {
        if let Some(pub_at) = &row.published_at {
            timeline.push((
                pub_at.clone(),
                json!({"kind": "publication", "date": pub_at, "evidence_id": row.evidence_id}),
            ));
        }
        for day in &p.dates {
            timeline.push((
                day.clone(),
                json!({"kind": "claim", "date": day, "evidence_id": row.evidence_id}),
            ));
        }
    }
    timeline.sort_by(|a, b| a.0.cmp(&b.0));
    let timeline_json: Vec<Value> = timeline.into_iter().map(|(_, v)| v).collect();

    let mut repeat_edges = Vec::new();
    let mut conflicts = Vec::new();
    let folded_texts: Vec<String> = rows.iter().map(|r| casefold(&r.text)).collect();
    for i in 0..rows.len() {
        for j in (i + 1)..rows.len() {
            if rows[i].text == rows[j].text || folded_texts[i] == folded_texts[j] {
                repeat_edges.push((i, j, 1.0));
                continue;
            }
            let a = &passages[i];
            let b = &passages[j];
            if a.words.len().min(b.words.len()) >= 3 {
                let inter = a.words.intersection(&b.words).count();
                let score = 2.0 * (inter as f64) / ((a.words.len() + b.words.len()) as f64);
                if score >= request.near_threshold {
                    repeat_edges.push((i, j, score));
                }
            }
            let reasons = detect_conflicts(a, b);
            if !reasons.is_empty() {
                let mut shared: Vec<String> = a.subject.intersection(&b.subject).cloned().collect();
                shared.sort();
                shared.truncate(8);
                conflicts.push(json!({
                    "evidence_ids": [ids[i], ids[j]],
                    "reasons": reasons,
                    "shared_terms": shared,
                    "verification_status": "unverified",
                }));
            }
        }
    }
    let repeats = cluster_repeats(&ids, &rows, &repeat_edges);

    let report = if request.format == "compact" {
        let compact = render(&rows, ResultFormat::Compact);
        let mut src_index: HashMap<&str, usize> = HashMap::new();
        if let Some(sources) = compact.get("sources").and_then(Value::as_array) {
            for (idx, s) in sources.iter().enumerate() {
                if let Some(sid) = s.as_str() {
                    src_index.insert(sid, idx);
                }
            }
        }
        let compact_claims: Vec<Value> = passages
            .iter()
            .filter(|p| p.has_mentions)
            .map(|p| compact_claim(&p.claim, &src_index))
            .collect();
        let has_claim_dates = passages.iter().any(|p| !p.dates.is_empty());
        let mut obj = Map::new();
        obj.insert("method".into(), json!("lexical-v1"));
        obj.insert("format".into(), json!("compact"));
        obj.insert("verification_status".into(), json!("unverified"));
        obj.insert("partial".into(), json!(partial));
        obj.insert("sources".into(), compact["sources"].clone());
        obj.insert("videos".into(), compact["videos"].clone());
        obj.insert("evidence_columns".into(), compact["columns"].clone());
        obj.insert("evidence".into(), compact["items"].clone());
        if let Some(labels) = compact.get("speaker_labels") {
            obj.insert("evidence_speaker_labels".into(), labels.clone());
        }
        if let Some(flags) = compact.get("quality_flags") {
            obj.insert("evidence_quality_flags".into(), flags.clone());
        }
        if let Some(modality) = compact.get("modality") {
            obj.insert("evidence_modality".into(), modality.clone());
        }
        if let Some(frames) = compact.get("frames") {
            obj.insert("evidence_frames".into(), frames.clone());
        }
        obj.insert("entities".into(), json!(entities));
        obj.insert("claims".into(), Value::Array(compact_claims));
        if has_claim_dates {
            let compact_timeline: Vec<Value> = timeline_json
                .into_iter()
                .map(|mut entry| {
                    if let Some(eid) = entry
                        .get("evidence_id")
                        .and_then(Value::as_str)
                        .map(|s| short_ref(s, &src_index))
                    {
                        entry["evidence_id"] = Value::String(eid);
                    }
                    entry
                })
                .collect();
            obj.insert("timeline".into(), Value::Array(compact_timeline));
        }
        obj.insert("repeated_quotes".into(), json!(repeats));
        obj.insert("potential_conflicts".into(), json!(conflicts));
        Value::Object(obj)
    } else {
        json!({
            "method": "lexical-v1",
            "format": "full",
            "verification_status": "unverified",
            "partial": partial,
            "evidence": rows,
            "entities": entities,
            "claims": passages.iter().map(|p| p.claim.clone()).collect::<Vec<_>>(),
            "timeline": timeline_json,
            "repeated_quotes": repeats,
            "potential_conflicts": conflicts,
        })
    };
    if json_size(&report) > 2_097_152 {
        return Err(Error::validation(
            "Analysis exceeds 2 MiB. Select fewer citations",
        ));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_regexes_are_compiled_only_for_literal_hits() {
        let dictionary = build_dictionary(&[Entity {
            name: "AI".into(),
            aliases: vec!["a+b".into()],
            kind: "other".into(),
            case_sensitive: None,
        }]);
        for pattern in &dictionary {
            assert!(pattern.regex_if_present("ai", "ai").is_none());
            assert!(pattern.compiled.get().is_none());
        }
        let alias = &dictionary[1];
        let regex = alias.regex_if_present("A+B", "a+b").unwrap();
        assert!(regex.is_match("A+B"));
        assert!(!regex.is_match("aaab"));
        let reused = alias.regex_if_present("a+b", "a+b").unwrap();
        assert!(std::ptr::eq(regex, reused));
        assert!(dictionary[0].compiled.get().is_none());
    }
}
