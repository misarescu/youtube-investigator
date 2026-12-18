use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::error::{Error, Result};
use crate::evidence::{ASR_METHOD, validate_language, validate_source_id, video_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlternativeTerm {
    pub term: String,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub accent_insensitive: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SearchAlternative {
    Text(String),
    Detailed(AlternativeTerm),
}

impl SearchAlternative {
    pub fn term(&self) -> &str {
        match self {
            Self::Text(s) => s.as_str(),
            Self::Detailed(d) => d.term.as_str(),
        }
    }

    pub fn case_sensitive(&self, default: bool) -> bool {
        match self {
            Self::Text(_) => default,
            Self::Detailed(d) => d.case_sensitive.unwrap_or(default),
        }
    }

    pub fn accent_insensitive(&self, default: bool) -> bool {
        match self {
            Self::Text(_) => default,
            Self::Detailed(d) => d.accent_insensitive.unwrap_or(default),
        }
    }
}

impl From<&str> for SearchAlternative {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for SearchAlternative {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    #[default]
    All,
    Any,
    Phrase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WordMode {
    #[default]
    Exact,
    Prefix,
    Romanian,
    Substring,
}

/// Which transcripts of a video a read uses when captions and a local
/// speech-recognition run both exist. Leaving it out reads every version.
/// A version is a kind of speech source and never selects on-screen text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Version {
    /// Transcripts produced by the local speech-recognition worker.
    Asr,
    /// Captions and imported transcripts: every source the worker did not produce.
    Youtube,
    /// The worker's transcripts for videos that have one, otherwise the rest.
    Best,
}

impl Version {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "asr" => Ok(Self::Asr),
            "youtube" => Ok(Self::Youtube),
            "best" => Ok(Self::Best),
            _ => Err(Error::validation("Expected version asr, youtube or best")),
        }
    }

    /// A condition on speech sources. `Best` binds one text parameter, the
    /// current time. Reads reach it through `source_condition`, which keeps it
    /// away from visual sources.
    fn condition(self) -> String {
        match self {
            Self::Asr => format!("s.extraction_method='{ASR_METHOD}'"),
            Self::Youtube => format!("s.extraction_method<>'{ASR_METHOD}'"),
            Self::Best => format!(
                "(s.extraction_method='{ASR_METHOD}' OR NOT EXISTS (SELECT 1 FROM sources a \
                 WHERE a.video=s.video AND a.extraction_method='{ASR_METHOD}' \
                 AND (a.expires_at IS NULL OR a.expires_at>?)))"
            ),
        }
    }
}

/// What a read returns: what was said, or what was read off the picture.
/// Every read path separates the two with this type and builds no condition
/// of its own. Left out, a read returns speech.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    /// Captions, imported transcripts and speech recognition.
    #[default]
    Speech,
    /// Text read off the picture.
    Ocr,
    /// What an agent recorded about a frame.
    Notes,
    /// On-screen text and notes.
    Visual,
    /// Speech and everything visual.
    Any,
}

/// The modality an item carries when it is speech.
pub const SPEECH: &str = "speech";
/// The modality an on-screen text passage carries.
pub const OCR: &str = "ocr";
/// `sources.modality` of a source that holds what a video shows.
pub const VISUAL_SOURCE: &str = "visual";

pub const NOT_SPEECH: &str = "This source holds on-screen text, not speech. Read it with get_timeline, \
     or pass modality to a tool that accepts it";
pub const NOT_VISUAL: &str =
    "This source holds speech, not on-screen text. Leave modality out to read it";

impl Modality {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "speech" => Ok(Self::Speech),
            "ocr" => Ok(Self::Ocr),
            "notes" => Ok(Self::Notes),
            "visual" => Ok(Self::Visual),
            "any" => Ok(Self::Any),
            _ => Err(Error::validation(
                "Expected modality speech, ocr, notes, visual or any",
            )),
        }
    }

    /// Whether a source with this `sources.modality` can hold what is asked for.
    pub fn accepts(self, source_modality: &str) -> bool {
        match self {
            Self::Speech => source_modality == SPEECH,
            Self::Ocr | Self::Notes | Self::Visual => source_modality == VISUAL_SOURCE,
            Self::Any => true,
        }
    }

    /// The fixed error for a source this modality does not accept.
    pub fn refusal(self) -> Error {
        Error::validation(if self == Self::Speech { NOT_SPEECH } else { NOT_VISUAL })
    }

    /// Whether the caller asked for anything other than speech.
    pub fn beyond_speech(self) -> bool {
        self != Self::Speech
    }

    /// Whether passages read off the picture are asked for.
    pub fn reads_text(self) -> bool {
        matches!(self, Self::Ocr | Self::Visual | Self::Any)
    }

    /// Whether the notes agents wrote about frames are asked for.
    pub fn reads_notes(self) -> bool {
        matches!(self, Self::Notes | Self::Visual | Self::Any)
    }

    /// Whether an item with this modality is asked for. An item that names
    /// none is speech.
    pub fn holds(self, item: Option<&str>) -> bool {
        let item = item.unwrap_or(SPEECH);
        match self {
            Self::Speech => item == SPEECH,
            Self::Ocr => item == OCR,
            Self::Notes => item == "notes",
            Self::Visual => item != SPEECH,
            Self::Any => true,
        }
    }

    /// The condition on `sources s` for the sources whose passages are read.
    /// Notes are not passages, so `notes` selects none.
    pub fn sources(self) -> &'static str {
        match self {
            Self::Speech => "s.modality='speech'",
            Self::Ocr | Self::Visual => "s.modality='visual'",
            Self::Notes => "0",
            Self::Any => "1",
        }
    }
}

/// A language filter keeps tagged passages only, and on-screen text has no
/// tag. Say so when a search asks for both, so an empty page is not read as
/// a video with nothing on screen.
pub fn untagged_text_warning(language: Option<&str>, modality: Modality) -> Option<String> {
    (language.is_some() && modality.reads_text()).then(|| {
        "On-screen text has no language tag, so the language filter leaves it out".to_string()
    })
}

/// The one condition on `sources s` that every passage read uses. A version
/// narrows the speech sources and leaves visual sources as the modality has
/// them. The flag says that one text parameter, the current time, follows.
pub fn source_condition(modality: Modality, version: Option<Version>) -> (String, bool) {
    let Some(version) = version else {
        return (modality.sources().to_string(), false);
    };
    let stamped = version == Version::Best;
    let speech = format!("({} AND {})", Modality::Speech.sources(), version.condition());
    match modality {
        Modality::Speech => (speech, stamped),
        Modality::Any => (format!("({speech} OR {})", Modality::Visual.sources()), stamped),
        Modality::Ocr | Modality::Notes | Modality::Visual => (modality.sources().to_string(), false),
    }
}

pub type Matcher = Arc<dyn Fn(&str) -> bool + Send + Sync>;

const NOUN_ENDINGS: &[&[&str]] = &[
    &["ărie", "ăria", "ăriei", "ării", "ăriile", "ăriilor"],
    &["itate", "itatea", "ității", "ități", "itățile", "ităților"],
];

const FOLDED_NOUN_ENDINGS: &[&[&str]] = &[
    &["arie", "aria", "ariei", "arii", "ariile", "ariilor"],
    &["itate", "itatea", "itatii", "itati", "itatile", "itatilor"],
];

const CONSONANT_ENDINGS: &[&str] = &["ilor", "ului", "ul", "ii", "i"];

pub fn casefold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ς' => out.push('σ'),
            _ => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

pub fn fold_nfc(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    casefold(text).nfc().collect()
}

fn translate_cedillas_lower(text: &str) -> String {
    if !text.contains('ş') && !text.contains('ţ') {
        return text.to_string();
    }
    text.chars()
        .map(|c| match c {
            'ş' => 'ș',
            'ţ' => 'ț',
            _ => c,
        })
        .collect()
}

fn translate_cedillas_case(text: &str) -> String {
    if !text.contains(['ş', 'ţ', 'Ş', 'Ţ']) {
        return text.to_string();
    }
    text.chars()
        .map(|c| match c {
            'ş' => 'ș',
            'ţ' => 'ț',
            'Ş' => 'Ș',
            'Ţ' => 'Ț',
            _ => c,
        })
        .collect()
}

fn romanian_text(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let lowered: String = text.to_lowercase().nfc().collect();
    translate_cedillas_lower(&lowered)
}

pub fn strip_accents(text: &str, preserve_case: bool) -> String {
    if text.is_ascii() {
        return if preserve_case {
            text.to_string()
        } else {
            text.to_ascii_lowercase()
        };
    }
    let base = if preserve_case {
        text.to_string()
    } else {
        casefold(text)
    };
    let stripped: String = base.nfd().filter(|c| !is_combining_mark(*c)).collect();
    stripped.nfc().collect()
}

pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start {
            if !(is_combining_mark(ch) || ch == '\u{200c}' || ch == '\u{200d}') {
                out.push(text[s..idx].to_string());
                start = None;
            }
        }
    }
    if let Some(s) = start {
        out.push(text[s..].to_string());
    }
    out
}

/// Strip English possessives (`'s` / `’s` / `'S` / `’S`) preceded by >=2 alnum chars and not followed by alnum.
fn strip_possessives(query: &str) -> String {
    let chars: Vec<(usize, char)> = query.char_indices().collect();
    let mut out = String::with_capacity(query.len());
    let mut i = 0;
    while i < chars.len() {
        let (_, ch) = chars[i];
        if (ch == '\'' || ch == '\u{2019}')
            && i >= 2
            && chars[i - 1].1.is_alphanumeric()
            && chars[i - 2].1.is_alphanumeric()
            && i + 1 < chars.len()
            && matches!(chars[i + 1].1, 's' | 'S')
            && (i + 2 == chars.len() || !chars[i + 2].1.is_alphanumeric())
        {
            i += 2;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

pub fn query_words(query: &str) -> Vec<String> {
    words(&strip_possessives(query))
}

pub fn romanian_forms(word: &str, accent_insensitive: bool) -> Vec<String> {
    let w = if accent_insensitive {
        strip_accents(word, false)
    } else {
        romanian_text(word)
    };
    if w.is_empty() || !w.chars().all(|c| c.is_alphabetic()) {
        return vec![w];
    }
    let table = if accent_insensitive {
        FOLDED_NOUN_ENDINGS
    } else {
        NOUN_ENDINGS
    };
    for family in table {
        for ending in *family {
            if let Some(prefix) = w.strip_suffix(ending) {
                if prefix.chars().count() >= 2 {
                    return family.iter().map(|f| format!("{prefix}{f}")).collect();
                }
            }
        }
    }
    let suffix = CONSONANT_ENDINGS
        .iter()
        .copied()
        .find(|s| w.ends_with(s))
        .unwrap_or("");
    let mut stem = w.strip_suffix(suffix).unwrap_or(&w).to_string();
    let vowels: &[char] = if accent_insensitive {
        &['a', 'e', 'i', 'o', 'u']
    } else {
        &['a', 'e', 'i', 'o', 'u', 'ă', 'â', 'î']
    };
    let last_ch = match stem.chars().last() {
        Some(c) => c,
        None => return vec![w],
    };
    if stem.chars().count() < 4 || vowels.contains(&last_ch) {
        return vec![w];
    }
    if accent_insensitive {
        let mut forms = Vec::with_capacity(6);
        forms.push(stem.clone());
        for s in CONSONANT_ENDINGS {
            forms.push(format!("{stem}{s}"));
        }
        return forms;
    }
    if matches!(suffix, "i" | "ii" | "ilor") && matches!(last_ch, 'ț' | 'ș') {
        stem.pop();
        stem.push(if last_ch == 'ț' { 't' } else { 's' });
    }
    let mut forms = Vec::with_capacity(9);
    forms.push(stem.clone());
    for s in CONSONANT_ENDINGS {
        forms.push(format!("{stem}{s}"));
    }
    if let Some(lc) = stem.chars().last() {
        if matches!(lc, 't' | 's') {
            let mut plural = stem.clone();
            plural.pop();
            plural.push(if lc == 't' { 'ț' } else { 'ș' });
            for s in ["i", "ii", "ilor"] {
                forms.push(format!("{plural}{s}"));
            }
        }
    }
    forms
}

#[derive(Debug, Clone)]
struct TermGroup {
    words: Vec<String>,
    case_sensitive: bool,
    accent_insensitive: bool,
}

fn check_boolean_or(raw_queries: &[&str]) -> Result<()> {
    for item in raw_queries {
        let toks = words(item);
        if toks.len() > 1 && toks.iter().any(|t| t == "OR") {
            return Err(Error::validation(
                "Boolean 'OR' is not supported in queries. \
                 Use match='any' or pass separate terms in alternatives.",
            ));
        }
    }
    Ok(())
}

fn parse_groups(
    query: &str,
    alternatives: Option<&[SearchAlternative]>,
    _match_mode: MatchMode,
    accent_insensitive: bool,
    case_sensitive: bool,
) -> Result<Vec<TermGroup>> {
    if query.trim().is_empty() {
        return Err(Error::validation(
            "Search query cannot be empty. Provide at least one word to search.",
        ));
    }
    let mut raw_terms = vec![(query, case_sensitive, accent_insensitive)];
    if let Some(alts) = alternatives {
        if alts.len() > 29 {
            return Err(Error::validation("At most 29 search alternatives allowed"));
        }
        for item in alts {
            let term = item.term();
            if term.chars().count() > 1024 {
                return Err(Error::validation("Search alternative exceeds 1024 characters"));
            }
            if term.trim().is_empty() {
                return Err(Error::validation(
                    "Each search alternative must contain at least one word.",
                ));
            }
            raw_terms.push((
                term,
                item.case_sensitive(case_sensitive),
                item.accent_insensitive(accent_insensitive),
            ));
        }
    }
    let total_chars: usize = raw_terms.iter().map(|(q, _, _)| q.chars().count()).sum();
    if total_chars > 1024 {
        return Err(Error::validation(
            "Search queries exceed 1024 characters in total",
        ));
    }
    let just_terms: Vec<&str> = raw_terms.iter().map(|(q, _, _)| *q).collect();
    check_boolean_or(&just_terms)?;
    let groups: Vec<TermGroup> = raw_terms
        .into_iter()
        .map(|(q, cs, ai)| TermGroup {
            words: query_words(q),
            case_sensitive: cs,
            accent_insensitive: ai,
        })
        .collect();
    if groups[0].words.is_empty() {
        return Err(Error::validation(
            "Search query must contain at least one letter or digit.",
        ));
    }
    if groups.iter().any(|g| g.words.is_empty()) {
        return Err(Error::validation(
            "Each search alternative must contain at least one word.",
        ));
    }
    let total_words: usize = groups.iter().map(|g| g.words.len()).sum();
    if total_words > 30 {
        return Err(Error::validation("Search requires 1–30 words in total"));
    }
    Ok(groups)
}

pub fn acronym_warnings(
    query: &str,
    alternatives: Option<&[SearchAlternative]>,
    case_sensitive: bool,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut acronyms = Vec::new();
    let mut check = |text: &str, cs: bool| {
        if cs {
            return;
        }
        for token in query_words(text) {
            let n = token.chars().count();
            if (2..=3).contains(&n)
                && token.chars().all(|c| c.is_alphabetic())
                && token.chars().all(|c| c.is_uppercase())
                && seen.insert(token.clone())
            {
                acronyms.push(token);
            }
        }
    };
    check(query, case_sensitive);
    if let Some(alts) = alternatives {
        for alt in alts {
            check(alt.term(), alt.case_sensitive(case_sensitive));
        }
    }
    if acronyms.is_empty() {
        return Vec::new();
    }
    let joined = acronyms.join(", ");
    vec![format!(
        "Short uppercase term(s) ({joined}) searched case-insensitively; \
         set case_sensitive=true to avoid matching lowercase words (e.g. French j'ai, Romanian ai)."
    )]
}

fn has_phrase(toks: &[String], phrase_sets: &[HashSet<String>]) -> bool {
    let width = phrase_sets.len();
    if width == 0 || toks.len() < width {
        return false;
    }
    if width == 1 {
        let s = &phrase_sets[0];
        return toks.iter().any(|w| s.contains(w));
    }
    for idx in 0..=(toks.len() - width) {
        if (0..width).all(|off| phrase_sets[off].contains(&toks[idx + off])) {
            return true;
        }
    }
    false
}

fn has_prefix_phrase(toks: &[String], terms: &[String]) -> bool {
    let width = terms.len();
    if width == 0 || toks.len() < width {
        return false;
    }
    if width == 1 {
        let t = &terms[0];
        return toks.iter().any(|w| w.starts_with(t.as_str()));
    }
    for idx in 0..=(toks.len() - width) {
        if (0..width - 1).all(|off| toks[idx + off] == terms[off])
            && toks[idx + width - 1].starts_with(terms[width - 1].as_str())
        {
            return true;
        }
    }
    false
}

fn apply_case_pattern(template: &str, form: &str) -> String {
    let has_alpha = template.chars().any(|c| c.is_alphabetic());
    if has_alpha && template.chars().filter(|c| c.is_alphabetic()).all(|c| c.is_uppercase()) {
        return form.to_uppercase();
    }
    let mut chars = template.chars();
    if let Some(first) = chars.next() {
        if first.is_uppercase() && chars.all(|c| !c.is_uppercase()) {
            let mut fchars = form.chars();
            if let Some(fc) = fchars.next() {
                let mut out: String = fc.to_uppercase().collect();
                out.push_str(fchars.as_str());
                return out;
            }
        }
    }
    form.to_string()
}

fn phrase_expr(toks: &[String], suffix: &str) -> String {
    if toks.len() == 1 {
        return format!("\"{}\"{}", toks[0], suffix);
    }
    if !suffix.is_empty() {
        let head: Vec<String> = toks[..toks.len() - 1]
            .iter()
            .map(|w| format!("\"{w}\""))
            .collect();
        return format!("{} + \"{}\"*" , head.join(" + "), toks[toks.len() - 1]);
    }
    toks.iter()
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(" + ")
}

fn build_fts(
    groups: &[TermGroup],
    match_mode: MatchMode,
    mode: WordMode,
) -> Result<(String, Option<Matcher>)> {
    let primary_phrase =
        match_mode == MatchMode::Phrase || (match_mode == MatchMode::Any && groups.len() > 1);
    let operator = if match_mode == MatchMode::All {
        " AND "
    } else {
        " OR "
    };

    let (expressions, matcher): (Vec<String>, Option<Matcher>) = match mode {
        WordMode::Romanian => {
            let variants: Vec<Vec<Vec<String>>> = groups
                .iter()
                .map(|g| {
                    g.words
                        .iter()
                        .map(|w| romanian_forms(w, g.accent_insensitive))
                        .collect()
                })
                .collect();
            let mut exprs = Vec::with_capacity(variants.len());
            for (idx, group) in variants.iter().enumerate() {
                let joiner = if idx > 0 || primary_phrase {
                    " AND "
                } else {
                    operator
                };
                let parts: Vec<String> = group
                    .iter()
                    .map(|forms| {
                        let inner = forms
                            .iter()
                            .map(|f| format!("\"{f}\""))
                            .collect::<Vec<_>>()
                            .join(" OR ");
                        format!("({inner})")
                    })
                    .collect();
                exprs.push(parts.join(joiner));
            }

            // Fast-path: SQLite FTS5 unicode61 already folds Romanian diacritics, cedillas, and case.
            // Bypass UDF only when all groups are accent-insensitive and case-insensitive without phrases.
            let needs_phrase =
                (primary_phrase && groups[0].words.len() > 1) || groups[1..].iter().any(|a| a.words.len() > 1);
            let all_fast = groups.iter().all(|g| g.accent_insensitive && !g.case_sensitive);
            let matcher: Option<Matcher> = if all_fast && !needs_phrase {
                None
            } else {
                struct RoGroup {
                    cs: bool,
                    ai: bool,
                    sets: Vec<HashSet<String>>,
                }
                let check_groups: Vec<RoGroup> = groups
                    .iter()
                    .zip(variants.into_iter())
                    .map(|(g, var_g)| {
                        let sets = if g.case_sensitive {
                            g.words
                                .iter()
                                .zip(var_g.iter())
                                .map(|(raw, forms)| {
                                    forms.iter().map(|f| apply_case_pattern(raw, f)).collect()
                                })
                                .collect()
                        } else {
                            var_g.into_iter().map(|f| f.into_iter().collect()).collect()
                        };
                        RoGroup {
                            cs: g.case_sensitive,
                            ai: g.accent_insensitive,
                            sets,
                        }
                    })
                    .collect();
                let all_match = match_mode == MatchMode::All;
                fn ro_toks_for<'a>(
                    cache: &'a mut HashMap<(bool, bool), Vec<String>>,
                    text: &str,
                    cs: bool,
                    ai: bool,
                ) -> &'a [String] {
                    cache.entry((cs, ai)).or_insert_with(|| {
                        let norm = if cs {
                            if ai {
                                strip_accents(text, true)
                            } else if text.is_ascii() {
                                text.to_string()
                            } else {
                                let nfc: String = text.nfc().collect();
                                translate_cedillas_case(&nfc)
                            }
                        } else if ai {
                            strip_accents(text, false)
                        } else {
                            romanian_text(text)
                        };
                        words(&norm)
                    })
                }
                Some(Arc::new(move |text: &str| {
                    let mut cache: HashMap<(bool, bool), Vec<String>> = HashMap::new();
                    let g0 = &check_groups[0];
                    let g0_cs = g0.cs;
                    let g0_ai = g0.ai;
                    let hit0 = {
                        let toks0 = ro_toks_for(&mut cache, text, g0_cs, g0_ai);
                        if primary_phrase {
                            has_phrase(toks0, &g0.sets)
                        } else if all_match {
                            g0.sets.iter().all(|s| toks0.iter().any(|w| s.contains(w)))
                        } else {
                            g0.sets.iter().any(|s| toks0.iter().any(|w| s.contains(w)))
                        }
                    };
                    if hit0 {
                        return true;
                    }
                    for g in &check_groups[1..] {
                        let toks = ro_toks_for(&mut cache, text, g.cs, g.ai);
                        if has_phrase(toks, &g.sets) {
                            return true;
                        }
                    }
                    false
                }))
            };
            (exprs, matcher)
        }
        WordMode::Exact | WordMode::Prefix => {
            let suffix = if mode == WordMode::Prefix { "*" } else { "" };
            let primary = if primary_phrase {
                phrase_expr(&groups[0].words, suffix)
            } else {
                groups[0]
                    .words
                    .iter()
                    .map(|w| format!("\"{w}\"{suffix}"))
                    .collect::<Vec<_>>()
                    .join(operator)
            };
            let mut exprs = Vec::with_capacity(groups.len());
            exprs.push(primary);
            for alt in &groups[1..] {
                exprs.push(phrase_expr(&alt.words, suffix));
            }
            let any_case_sensitive = groups.iter().any(|g| g.case_sensitive);
            let matcher: Option<Matcher> = if any_case_sensitive {
                #[derive(Clone, Copy, PartialEq, Eq, Hash)]
                enum NormKind {
                    Folded,
                    CsAccentFolded,
                    CsExact,
                }
                fn norm_text_exact(kind: NormKind, text: &str) -> String {
                    match kind {
                        NormKind::Folded => strip_accents(text, false),
                        NormKind::CsAccentFolded => strip_accents(text, true),
                        NormKind::CsExact => {
                            if text.is_ascii() {
                                text.to_string()
                            } else {
                                text.nfc().collect()
                            }
                        }
                    }
                }
                fn exact_toks_for<'a>(
                    cache: &'a mut [Option<Vec<String>>; 3],
                    text: &str,
                    kind: NormKind,
                ) -> &'a [String] {
                    let slot = match kind {
                        NormKind::Folded => 0,
                        NormKind::CsAccentFolded => 1,
                        NormKind::CsExact => 2,
                    };
                    cache[slot].get_or_insert_with(|| words(&norm_text_exact(kind, text)))
                }
                struct CompiledGroup {
                    kind: NormKind,
                    terms: Vec<String>,
                    sets: Vec<HashSet<String>>,
                }
                let compiled: Vec<CompiledGroup> = groups
                    .iter()
                    .map(|g| {
                        let kind = if !g.case_sensitive {
                            NormKind::Folded
                        } else if g.accent_insensitive {
                            NormKind::CsAccentFolded
                        } else {
                            NormKind::CsExact
                        };
                        let terms: Vec<String> =
                            g.words.iter().map(|w| norm_text_exact(kind, w)).collect();
                        let sets: Vec<HashSet<String>> = terms
                            .iter()
                            .map(|w| {
                                let mut s = HashSet::with_capacity(1);
                                s.insert(w.clone());
                                s
                            })
                            .collect();
                        CompiledGroup { kind, terms, sets }
                    })
                    .collect();
                let is_prefix = mode == WordMode::Prefix;
                let all_match = match_mode == MatchMode::All;
                Some(Arc::new(move |text: &str| {
                    let mut cache: [Option<Vec<String>>; 3] = [None, None, None];
                    let g0 = &compiled[0];
                    let hit0 = {
                        let toks0 = exact_toks_for(&mut cache, text, g0.kind);
                        if primary_phrase {
                            if is_prefix {
                                has_prefix_phrase(toks0, &g0.terms)
                            } else {
                                has_phrase(toks0, &g0.sets)
                            }
                        } else if is_prefix {
                            if all_match {
                                g0.terms
                                    .iter()
                                    .all(|t| toks0.iter().any(|w| w.starts_with(t.as_str())))
                            } else {
                                g0.terms
                                    .iter()
                                    .any(|t| toks0.iter().any(|w| w.starts_with(t.as_str())))
                            }
                        } else if all_match {
                            g0.terms.iter().all(|t| toks0.iter().any(|w| w == t))
                        } else {
                            g0.terms.iter().any(|t| toks0.iter().any(|w| w == t))
                        }
                    };
                    if hit0 {
                        return true;
                    }
                    for g in &compiled[1..] {
                        let toks = exact_toks_for(&mut cache, text, g.kind);
                        if is_prefix {
                            if has_prefix_phrase(toks, &g.terms) {
                                return true;
                            }
                        } else if has_phrase(toks, &g.sets) {
                            return true;
                        }
                    }
                    false
                }))
            } else {
                None
            };
            (exprs, matcher)
        }
        WordMode::Substring => {
            return Err(Error::validation(
                "Expected word_mode exact, prefix, romanian or substring",
            ));
        }
    };

    let expr = if expressions.len() == 1 {
        expressions.into_iter().next().unwrap()
    } else {
        expressions
            .into_iter()
            .map(|e| format!("({e})"))
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    Ok((expr, matcher))
}

fn normalize_sub(text: &str, ai: bool, cs: bool) -> String {
    if ai {
        strip_accents(text, cs)
    } else if cs {
        if text.is_ascii() {
            text.to_string()
        } else {
            text.nfc().collect()
        }
    } else {
        fold_nfc(text)
    }
}

fn sub_norm_for<'a>(
    cache: &'a mut HashMap<(bool, bool), String>,
    text: &str,
    ai: bool,
    cs: bool,
) -> &'a str {
    cache
        .entry((ai, cs))
        .or_insert_with(|| normalize_sub(text, ai, cs))
        .as_str()
}

fn build_substring_matcher(groups: &[TermGroup], match_mode: MatchMode) -> Result<Matcher> {
    let primary_phrase =
        match_mode == MatchMode::Phrase || (match_mode == MatchMode::Any && groups.len() > 1);

    let primary: Vec<String> = groups[0]
        .words
        .iter()
        .map(|w| normalize_sub(w, groups[0].accent_insensitive, groups[0].case_sensitive))
        .collect();
    let p0_ai = groups[0].accent_insensitive;
    let p0_cs = groups[0].case_sensitive;
    let all_match = match_mode == MatchMode::All;
    let primary_regex = if primary_phrase && primary.len() > 1 {
        let pat = primary
            .iter()
            .map(|w| regex::escape(w))
            .collect::<Vec<_>>()
            .join(r"[^\w]+");
        Some(Regex::new(&pat).map_err(|e| Error::validation(e.to_string()))?)
    } else {
        None
    };

    enum SubAlt {
        Single { term: String, ai: bool, cs: bool },
        Phrase { re: Regex, ai: bool, cs: bool },
    }
    let mut alts = Vec::with_capacity(groups.len().saturating_sub(1));
    let mut alts_non_ascii = true;
    for alt in &groups[1..] {
        let norm_words: Vec<String> = alt
            .words
            .iter()
            .map(|w| normalize_sub(w, alt.accent_insensitive, alt.case_sensitive))
            .collect();
        if alt.words.len() == 1 {
            alts_non_ascii &= !norm_words[0].is_ascii();
            alts.push(SubAlt::Single {
                term: norm_words.into_iter().next().unwrap(),
                ai: alt.accent_insensitive,
                cs: alt.case_sensitive,
            });
        } else {
            alts_non_ascii &= norm_words.iter().any(|w| !w.is_ascii());
            let pat = norm_words
                .iter()
                .map(|w| regex::escape(w))
                .collect::<Vec<_>>()
                .join(r"[^\w]+");
            alts.push(SubAlt::Phrase {
                re: Regex::new(&pat).map_err(|e| Error::validation(e.to_string()))?,
                ai: alt.accent_insensitive,
                cs: alt.case_sensitive,
            });
        }
    }

    // Fast-path: if every searchable term contains a non-ASCII character, pure ASCII passages can never match.
    let all_terms_non_ascii = {
        let primary_non_ascii = if all_match || primary_phrase {
            primary.iter().any(|w| !w.is_ascii())
        } else {
            primary.iter().all(|w| !w.is_ascii())
        };
        primary_non_ascii && alts_non_ascii
    };

    Ok(Arc::new(move |text: &str| {
        if all_terms_non_ascii && text.is_ascii() {
            return false;
        }
        let mut cache: HashMap<(bool, bool), String> = HashMap::new();
        let hit0 = {
            let folded0 = sub_norm_for(&mut cache, text, p0_ai, p0_cs);
            if let Some(ref re) = primary_regex {
                re.is_match(folded0)
            } else if all_match {
                primary.iter().all(|w| folded0.contains(w.as_str()))
            } else {
                primary.iter().any(|w| folded0.contains(w.as_str()))
            }
        };
        if hit0 {
            return true;
        }
        for alt in &alts {
            match alt {
                SubAlt::Single { term, ai, cs } => {
                    if sub_norm_for(&mut cache, text, *ai, *cs).contains(term.as_str()) {
                        return true;
                    }
                }
                SubAlt::Phrase { re, ai, cs } => {
                    if re.is_match(sub_norm_for(&mut cache, text, *ai, *cs)) {
                        return true;
                    }
                }
            }
        }
        false
    }))
}

/// Optimal String Alignment / Damerau-Levenshtein bounded by `max_dist`.
fn damerau_levenshtein_bounded(a: &[char], b: &[char], max_dist: usize) -> usize {
    let m = a.len();
    let n = b.len();
    if m.abs_diff(n) > max_dist {
        return max_dist + 1;
    }
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let width = n + 1;
    let mut prev2 = vec![0usize; width];
    let mut prev1: Vec<usize> = (0..width).collect();
    let mut curr = vec![0usize; width];
    for i in 1..=m {
        curr[0] = i;
        let mut row_min = i;
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut d = (prev1[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(prev2[j - 2] + 1);
            }
            curr[j] = d;
            if d < row_min {
                row_min = d;
            }
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[n]
}

fn asr_key(folded: &str) -> Vec<char> {
    let chars: Vec<char> = folded.chars().collect();
    let mut raw: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match (c, next) {
            ('p', Some('h')) => {
                raw.push('f');
                i += 2;
                continue;
            }
            ('c', Some('k')) => {
                raw.push('k');
                i += 2;
                continue;
            }
            ('q', Some('u')) => {
                raw.push('k');
                raw.push('w');
                i += 2;
                continue;
            }
            ('e', Some('e')) | ('e', Some('a')) | ('i', Some('e')) | ('e', Some('i')) => {
                raw.push('i');
                i += 2;
                continue;
            }
            ('o', Some('o')) => {
                raw.push('u');
                i += 2;
                continue;
            }
            ('c', _) => {
                let is_end = i + 1 == chars.len();
                let prev_consonant = i > 0
                    && !matches!(chars[i - 1], 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
                if is_end && prev_consonant {
                    raw.push('s');
                    raw.push('i');
                } else if matches!(next, Some('e' | 'i' | 'y')) {
                    raw.push('s');
                } else {
                    raw.push('k');
                }
            }
            _ => raw.push(c),
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(raw.len());
    for ch in raw {
        if out.last().copied() != Some(ch) {
            out.push(ch);
        }
    }
    out
}

fn fuzzy_token_matches(
    q_chars: &[char],
    q_asr: &[char],
    cand_chars: &[char],
    cand_str: &str,
    case_sensitive: bool,
    prefix_mode: bool,
    extra_exact: Option<&HashSet<String>>,
) -> bool {
    if q_chars == cand_chars {
        return true;
    }
    if prefix_mode && cand_chars.starts_with(q_chars) {
        return true;
    }
    if let Some(forms) = extra_exact {
        if forms.contains(cand_str) {
            return true;
        }
    }
    if case_sensitive && q_chars.len() <= 3 {
        return false;
    }
    let min_len = q_chars.len().min(cand_chars.len());
    let max_d = if min_len <= 3 {
        0
    } else if min_len <= 5 {
        1
    } else {
        2
    };
    if max_d > 0 && damerau_levenshtein_bounded(q_chars, cand_chars, max_d) <= max_d {
        return true;
    }
    if !case_sensitive
        && q_chars.len() >= 5
        && cand_chars.len() >= 5
        && q_chars.len().abs_diff(cand_chars.len()) <= 4
    {
        let cand_asr = asr_key(cand_str);
        if q_asr.len().min(cand_asr.len()) >= 5
            && damerau_levenshtein_bounded(q_asr, &cand_asr, 1) <= 1
        {
            return true;
        }
    }
    false
}

struct FuzzyWord {
    chars: Vec<char>,
    asr: Vec<char>,
    ro_forms: Option<HashSet<String>>,
}

struct FuzzyGroup {
    cs: bool,
    ai: bool,
    words: Vec<FuzzyWord>,
    joined_chars: Vec<char>,
    joined_asr: Vec<char>,
    pair_joins: Vec<(Vec<char>, Vec<char>)>,
}

fn norm_for_fuzzy(s: &str, cs: bool, ai: bool) -> String {
    if cs {
        if ai {
            strip_accents(s, true)
        } else if s.is_ascii() {
            s.to_string()
        } else {
            s.nfc().collect()
        }
    } else {
        strip_accents(s, false)
    }
}

fn fuzzy_toks_for<'a>(
    cache: &'a mut HashMap<(bool, bool), (Vec<String>, Vec<Vec<char>>)>,
    text: &str,
    cs: bool,
    ai: bool,
) -> &'a (Vec<String>, Vec<Vec<char>>) {
    let key = if cs { (true, ai) } else { (false, true) };
    cache.entry(key).or_insert_with(|| {
        let toks = words(&norm_for_fuzzy(text, key.0, key.1));
        let tok_chars = toks.iter().map(|t| t.chars().collect()).collect();
        (toks, tok_chars)
    })
}

fn fuzzy_match_word_anywhere(
    fw: &FuzzyWord,
    cs: bool,
    prefix_mode: bool,
    toks: &[String],
    tok_chars: &[Vec<char>],
) -> bool {
    for (i, tc) in tok_chars.iter().enumerate() {
        if fuzzy_token_matches(
            &fw.chars,
            &fw.asr,
            tc,
            &toks[i],
            cs,
            prefix_mode,
            fw.ro_forms.as_ref(),
        ) {
            return true;
        }
    }
    if fw.chars.len() >= 4 {
        for i in 0..toks.len().saturating_sub(1) {
            let sum_len = tok_chars[i].len() + tok_chars[i + 1].len();
            if sum_len.abs_diff(fw.chars.len()) > 4 {
                continue;
            }
            let joined = format!("{}{}", toks[i], toks[i + 1]);
            let jc: Vec<char> = joined.chars().collect();
            if fuzzy_token_matches(&fw.chars, &fw.asr, &jc, &joined, cs, prefix_mode, None) {
                return true;
            }
        }
        if fw.chars.len() >= 9 {
            for i in 0..toks.len().saturating_sub(2) {
                let sum_len =
                    tok_chars[i].len() + tok_chars[i + 1].len() + tok_chars[i + 2].len();
                if sum_len.abs_diff(fw.chars.len()) > 4 {
                    continue;
                }
                let joined = format!("{}{}{}", toks[i], toks[i + 1], toks[i + 2]);
                let jc: Vec<char> = joined.chars().collect();
                if fuzzy_token_matches(&fw.chars, &fw.asr, &jc, &joined, cs, prefix_mode, None) {
                    return true;
                }
            }
        }
    }
    false
}

fn fuzzy_match_joined_window(
    g: &FuzzyGroup,
    prefix_mode: bool,
    toks: &[String],
    tok_chars: &[Vec<char>],
) -> bool {
    let k = g.words.len();
    if k <= 1 || k > 4 || g.joined_chars.len() < 4 || toks.is_empty() {
        return false;
    }
    let max_w = (k + 1).min(toks.len());
    for w in 1..=max_w {
        for start in 0..=(toks.len() - w) {
            let sum_len: usize = tok_chars[start..start + w].iter().map(Vec::len).sum();
            if sum_len.abs_diff(g.joined_chars.len()) > 4 {
                continue;
            }
            if w == 1 {
                if fuzzy_token_matches(
                    &g.joined_chars,
                    &g.joined_asr,
                    &tok_chars[start],
                    &toks[start],
                    g.cs,
                    prefix_mode,
                    None,
                ) {
                    return true;
                }
            } else {
                let joined = toks[start..start + w].concat();
                let jc: Vec<char> = joined.chars().collect();
                if fuzzy_token_matches(
                    &g.joined_chars,
                    &g.joined_asr,
                    &jc,
                    &joined,
                    g.cs,
                    prefix_mode,
                    None,
                ) {
                    return true;
                }
            }
        }
    }
    false
}

fn fuzzy_match_group_phrase(
    g: &FuzzyGroup,
    prefix_mode: bool,
    toks: &[String],
    tok_chars: &[Vec<char>],
) -> bool {
    let k = g.words.len();
    if k == 1 {
        return fuzzy_match_word_anywhere(&g.words[0], g.cs, prefix_mode, toks, tok_chars);
    }
    if fuzzy_match_joined_window(g, prefix_mode, toks, tok_chars) {
        return true;
    }
    if toks.len() < k {
        return false;
    }
    for start in 0..=(toks.len() - k) {
        if (0..k).all(|off| {
            let fw = &g.words[off];
            fuzzy_token_matches(
                &fw.chars,
                &fw.asr,
                &tok_chars[start + off],
                &toks[start + off],
                g.cs,
                prefix_mode,
                fw.ro_forms.as_ref(),
            )
        }) {
            return true;
        }
    }
    false
}

fn build_fuzzy_matcher(
    groups: &[TermGroup],
    match_mode: MatchMode,
    word_mode: WordMode,
) -> Result<Matcher> {
    let primary_phrase =
        match_mode == MatchMode::Phrase || (match_mode == MatchMode::Any && groups.len() > 1);
    let prefix_mode = word_mode == WordMode::Prefix;
    let romanian_mode = word_mode == WordMode::Romanian;
    let compiled: Vec<FuzzyGroup> = groups
        .iter()
        .map(|g| {
            let norm_words: Vec<String> = g
                .words
                .iter()
                .map(|w| norm_for_fuzzy(w, g.case_sensitive, g.accent_insensitive))
                .collect();
            let fwords: Vec<FuzzyWord> = g
                .words
                .iter()
                .zip(norm_words.iter())
                .map(|(raw, nw)| {
                    let chars: Vec<char> = nw.chars().collect();
                    let asr = if g.case_sensitive {
                        Vec::new()
                    } else {
                        asr_key(nw)
                    };
                    let ro_forms = if romanian_mode {
                        let forms = romanian_forms(raw, !g.case_sensitive || g.accent_insensitive);
                        Some(if g.case_sensitive {
                            forms.into_iter().map(|f| apply_case_pattern(raw, &f)).collect()
                        } else {
                            forms.into_iter().collect()
                        })
                    } else {
                        None
                    };
                    FuzzyWord {
                        chars,
                        asr,
                        ro_forms,
                    }
                })
                .collect();
            let joined = norm_words.concat();
            let joined_chars: Vec<char> = joined.chars().collect();
            let joined_asr = if g.case_sensitive {
                Vec::new()
            } else {
                asr_key(&joined)
            };
            let pair_joins: Vec<(Vec<char>, Vec<char>)> = norm_words
                .windows(2)
                .map(|w| {
                    let j = format!("{}{}", w[0], w[1]);
                    let jc: Vec<char> = j.chars().collect();
                    let ja = if g.case_sensitive { Vec::new() } else { asr_key(&j) };
                    (jc, ja)
                })
                .collect();
            FuzzyGroup {
                cs: g.case_sensitive,
                ai: g.accent_insensitive,
                words: fwords,
                joined_chars,
                joined_asr,
                pair_joins,
            }
        })
        .collect();

    let all_match = match_mode == MatchMode::All;
    Ok(Arc::new(move |text: &str| {
        let mut cache: HashMap<(bool, bool), (Vec<String>, Vec<Vec<char>>)> = HashMap::new();
        let g0 = &compiled[0];
        let hit0 = {
            let (toks0, tc0) = fuzzy_toks_for(&mut cache, text, g0.cs, g0.ai);
            if primary_phrase {
                fuzzy_match_group_phrase(g0, prefix_mode, toks0, tc0)
            } else if g0.words.len() == 1 {
                fuzzy_match_word_anywhere(&g0.words[0], g0.cs, prefix_mode, toks0, tc0)
            } else if all_match {
                if fuzzy_match_joined_window(g0, prefix_mode, toks0, tc0) {
                    true
                } else {
                    let mut idx = 0;
                    let mut ok = true;
                    while idx < g0.words.len() {
                        if fuzzy_match_word_anywhere(&g0.words[idx], g0.cs, prefix_mode, toks0, tc0)
                        {
                            idx += 1;
                            continue;
                        }
                        if idx + 1 < g0.words.len() {
                            let (ref pc, ref pa) = g0.pair_joins[idx];
                            if toks0.iter().zip(tc0.iter()).any(|(t, tc)| {
                                fuzzy_token_matches(pc, pa, tc, t, g0.cs, prefix_mode, None)
                            }) {
                                idx += 2;
                                continue;
                            }
                        }
                        ok = false;
                        break;
                    }
                    ok
                }
            } else {
                fuzzy_match_joined_window(g0, prefix_mode, toks0, tc0)
                    || g0
                        .words
                        .iter()
                        .any(|fw| fuzzy_match_word_anywhere(fw, g0.cs, prefix_mode, toks0, tc0))
            }
        };
        if hit0 {
            return true;
        }
        for g in &compiled[1..] {
            let (toks, tc) = fuzzy_toks_for(&mut cache, text, g.cs, g.ai);
            if fuzzy_match_group_phrase(g, prefix_mode, toks, tc) {
                return true;
            }
        }
        false
    }))
}

pub fn keywords(
    query: &str,
    match_mode: MatchMode,
    word_mode: WordMode,
    alternatives: Option<&[SearchAlternative]>,
    accent_insensitive: bool,
    case_sensitive: bool,
) -> Result<String> {
    let groups = parse_groups(
        query,
        alternatives,
        match_mode,
        accent_insensitive,
        case_sensitive,
    )?;
    let (expr, _) = build_fts(&groups, match_mode, word_mode)?;
    Ok(expr)
}

pub fn language_condition(language: &str) -> Result<(String, Vec<String>)> {
    let tag = validate_language(language)?.to_ascii_lowercase();
    let glob = format!("{tag}-*");
    let sql = "((p.language IS NOT NULL AND (lower(p.language)=? OR lower(p.language) GLOB ?)) \
         OR (p.language IS NULL AND (\
         (s.language IS NOT NULL AND (lower(s.language)=? OR lower(s.language) GLOB ?)) \
         OR (s.languages IS NOT NULL AND EXISTS (\
         SELECT 1 FROM json_each(s.languages) WHERE lower(value)=? OR lower(value) GLOB ?)))))"
        .to_string();
    Ok((sql, vec![tag.clone(), glob.clone(), tag.clone(), glob.clone(), tag, glob]))
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions<'a> {
    pub video: Option<&'a str>,
    pub channel: Option<&'a str>,
    pub language: Option<&'a str>,
    pub source_id: Option<&'a str>,
    pub source_ids: Option<&'a [String]>,
    pub match_mode: MatchMode,
    pub word_mode: WordMode,
    pub alternatives: Option<&'a [SearchAlternative]>,
    pub videos: Option<&'a [String]>,
    pub accent_insensitive: bool,
    pub case_sensitive: bool,
    pub fuzzy: bool,
    /// Keep passages attributed to one of these names: the manual label, or
    /// the speaker in the source record where no label is set.
    pub speakers: Option<&'a [String]>,
    /// Read one kind of transcript per video. `None` reads every version.
    pub version: Option<Version>,
    /// Speech unless the caller asks for on-screen text.
    pub modality: Modality,
}

/// The manual label of a passage, else the speaker recorded at ingestion.
pub const EFFECTIVE_SPEAKER_SQL: &str = "coalesce((SELECT l.speaker FROM speaker_labels l \
     WHERE l.source_id=p.source_id AND l.ordinal=p.ordinal),p.speaker)";

/// The stored form of a label: trimmed and NFC, with no accent or case folding.
pub fn validate_speaker(name: &str) -> Result<String> {
    let stored: String = name.trim().nfc().collect();
    if stored.is_empty() || stored.chars().count() > 256 || stored.chars().any(char::is_control) {
        return Err(Error::validation(
            "Speaker must be 1–256 characters without control characters",
        ));
    }
    Ok(stored)
}

/// The names a `speakers` filter matches exactly: each value as given, which an
/// ingested tag may equal, and its trimmed NFC form, which a label always has.
pub fn speaker_candidates(names: &[String]) -> Result<Vec<String>> {
    if names.is_empty() || names.len() > 20 {
        return Err(Error::validation("Expected 1–20 speakers"));
    }
    let mut out: Vec<String> = Vec::with_capacity(names.len() * 2);
    for name in names {
        if name.is_empty() || name.chars().nth(256).is_some() {
            return Err(Error::validation("Speaker must be 1–256 characters"));
        }
        let stored: String = name.trim().nfc().collect();
        for candidate in [name.clone(), stored] {
            if !candidate.is_empty() && !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    Ok(out)
}

pub struct SearchClause {
    pub join: &'static str,
    pub where_sql: String,
    pub order_sql: &'static str,
    pub params: Vec<String>,
    pub matcher: Option<Matcher>,
}

/// What a query is matched against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    /// Stored passages, `passages p`, through `transcript_fts`.
    Passages,
    /// What agents wrote about frames, `frame_notes n`, through `note_fts`.
    Notes,
}

pub fn search_clause_parts(query: &str, opts: &SearchOptions<'_>) -> Result<SearchClause> {
    clause_for(query, opts, Target::Passages)
}

/// The same filters and query rules for `frame_notes n` joined to `sources s`.
/// A note has no language tag, speaker or transcript version, so a language
/// or speakers filter matches none and a version is not applied.
pub fn note_clause_parts(query: &str, opts: &SearchOptions<'_>) -> Result<SearchClause> {
    clause_for(query, opts, Target::Notes)
}

fn clause_for(query: &str, opts: &SearchOptions<'_>, target: Target) -> Result<SearchClause> {
    let notes = target == Target::Notes;
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<String> = Vec::new();

    if let Some(videos) = opts.videos {
        if videos.len() > 100 {
            return Err(Error::validation("Too many videos"));
        }
        if videos.is_empty() {
            conditions.push("0".into());
        } else {
            let marks = vec!["?"; videos.len()].join(",");
            conditions.push(format!("s.video IN ({marks})"));
            for v in videos {
                params.push(video_id(v)?);
            }
        }
    }
    if let Some(v) = opts.video {
        conditions.push("s.video=?".into());
        params.push(video_id(v)?);
    }
    if let Some(ch) = opts.channel {
        if ch.chars().nth(256).is_some() {
            return Err(Error::validation("Channel exceeds 256 characters"));
        }
        conditions.push("s.channel=?".into());
        params.push(ch.to_string());
    }
    if let Some(sids) = opts.source_ids {
        if sids.len() > 100 {
            return Err(Error::validation("At most 100 source_ids allowed"));
        }
        if sids.is_empty() {
            conditions.push("0".into());
        } else {
            let marks = vec!["?"; sids.len()].join(",");
            conditions.push(format!("s.id IN ({marks})"));
            for sid in sids {
                params.push(validate_source_id(sid)?);
            }
        }
    }
    if let Some(sid) = opts.source_id {
        conditions.push("s.id=?".into());
        params.push(validate_source_id(sid)?);
    }
    if let Some(lang) = opts.language {
        let (lsql, lparams) = language_condition(lang)?;
        if notes {
            conditions.push("0".into());
        } else {
            conditions.push(lsql);
            params.extend(lparams);
        }
    }
    if let Some(names) = opts.speakers {
        let names = speaker_candidates(names)?;
        if notes {
            conditions.push("0".into());
        } else {
            let marks = vec!["?"; names.len()].join(",");
            conditions.push(format!("{EFFECTIVE_SPEAKER_SQL} IN ({marks})"));
            params.extend(names);
        }
    }
    if notes {
        let wanted = if opts.modality.reads_notes() { Modality::Visual.sources() } else { "0" };
        conditions.push(wanted.into());
    } else {
        let (sources, stamped) = source_condition(opts.modality, opts.version);
        conditions.push(sources);
        if stamped {
            params.push(crate::sources::iso_micros(crate::sources::now_utc()));
        }
    }

    let groups = parse_groups(
        query,
        opts.alternatives,
        opts.match_mode,
        opts.accent_insensitive,
        opts.case_sensitive,
    )?;
    let (scan_order, index, index_join, index_order, text) = if notes {
        (
            "n.id",
            "note_fts MATCH ?",
            "JOIN note_fts ON note_fts.rowid=n.id ",
            "bm25(note_fts),n.id",
            "matches_query(n.note)",
        )
    } else {
        (
            "p.id",
            "transcript_fts MATCH ?",
            "JOIN transcript_fts ON transcript_fts.rowid=p.id ",
            "bm25(transcript_fts),p.id",
            "matches_query(p.text)",
        )
    };
    let (join, order_sql, matcher) = if opts.fuzzy {
        let m = build_fuzzy_matcher(&groups, opts.match_mode, opts.word_mode)?;
        ("", scan_order, Some(m))
    } else if opts.word_mode == WordMode::Substring {
        let m = build_substring_matcher(&groups, opts.match_mode)?;
        ("", scan_order, Some(m))
    } else {
        conditions.push(index.into());
        let (expr, m) = build_fts(&groups, opts.match_mode, opts.word_mode)?;
        params.push(expr);
        (index_join, index_order, m)
    };
    if matcher.is_some() {
        conditions.push(text.into());
    }
    let where_sql = conditions.join(" AND ");
    Ok(SearchClause {
        join,
        where_sql,
        order_sql,
        params,
        matcher,
    })
}

pub fn search_clause(query: &str, opts: &SearchOptions<'_>) -> Result<(String, Vec<String>, Option<Matcher>)> {
    let parts = search_clause_parts(query, opts)?;
    let clause = format!("{}WHERE {} ORDER BY {}", parts.join, parts.where_sql, parts.order_sql);
    Ok((clause, parts.params, parts.matcher))
}

pub fn _word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\w+").unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn romanian_inflections_and_possessives() {
        assert_eq!(query_words("Anthropic's model"), vec!["Anthropic", "model"]);
        let forms = romanian_forms("primărie", false);
        assert!(forms.contains(&"primării".to_string()));
        assert!(!forms.contains(&"primarii".to_string()));
        let folded = romanian_forms("primărie", true);
        assert!(folded.contains(&"primarii".to_string()));
        let asistent = romanian_forms("asistent", false);
        assert!(asistent.contains(&"asistenți".to_string()));
    }

    #[test]
    fn rejects_boolean_or() {
        let err = keywords("foo OR bar", MatchMode::All, WordMode::Exact, None, false, false);
        assert!(err.is_err());
    }
}
