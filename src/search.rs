use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::error::{Error, Result};
use crate::evidence::{validate_language, video_id};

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

fn check_boolean_or(raw_queries: &[String]) -> Result<()> {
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
    alternatives: Option<&[String]>,
    _match_mode: MatchMode,
) -> Result<Vec<Vec<String>>> {
    if query.trim().is_empty() {
        return Err(Error::validation(
            "Search query cannot be empty. Provide at least one word to search.",
        ));
    }
    let mut queries = vec![query.to_string()];
    if let Some(alts) = alternatives {
        if alts.len() > 29 {
            return Err(Error::validation("At most 29 search alternatives allowed"));
        }
        for item in alts {
            if item.chars().count() > 1024 {
                return Err(Error::validation("Search alternative exceeds 1024 characters"));
            }
            if item.trim().is_empty() {
                return Err(Error::validation(
                    "Each search alternative must contain at least one word.",
                ));
            }
            queries.push(item.clone());
        }
    }
    let total_chars: usize = queries.iter().map(|q| q.chars().count()).sum();
    if total_chars > 1024 {
        return Err(Error::validation(
            "Search queries exceed 1024 characters in total",
        ));
    }
    check_boolean_or(&queries)?;
    let groups: Vec<Vec<String>> = queries.iter().map(|q| query_words(q)).collect();
    if groups[0].is_empty() {
        return Err(Error::validation(
            "Search query must contain at least one letter or digit.",
        ));
    }
    if groups.iter().any(|g| g.is_empty()) {
        return Err(Error::validation(
            "Each search alternative must contain at least one word.",
        ));
    }
    let total_words: usize = groups.iter().map(Vec::len).sum();
    if total_words > 30 {
        return Err(Error::validation("Search requires 1–30 words in total"));
    }
    Ok(groups)
}

pub fn acronym_warnings(
    query: &str,
    alternatives: Option<&[String]>,
    case_sensitive: bool,
) -> Vec<String> {
    if case_sensitive {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut acronyms = Vec::new();
    let iter = std::iter::once(query)
        .chain(alternatives.into_iter().flat_map(|a| a.iter().map(String::as_str)));
    for text in iter {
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
    groups: &[Vec<String>],
    match_mode: MatchMode,
    mode: WordMode,
    accent_insensitive: bool,
    case_sensitive: bool,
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
                    g.iter()
                        .map(|w| romanian_forms(w, accent_insensitive))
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
            // Only bypass UDF when no phrase adjacency or exact-accent/case check is needed.
            let needs_phrase =
                (primary_phrase && groups[0].len() > 1) || groups[1..].iter().any(|a| a.len() > 1);
            let matcher: Option<Matcher> = if accent_insensitive && !case_sensitive && !needs_phrase
            {
                None
            } else {
                let check_sets: Vec<Vec<HashSet<String>>> = if case_sensitive {
                    groups
                        .iter()
                        .zip(variants.iter())
                        .map(|(raw_g, var_g)| {
                            raw_g
                                .iter()
                                .zip(var_g.iter())
                                .map(|(raw, forms)| {
                                    forms.iter().map(|f| apply_case_pattern(raw, f)).collect()
                                })
                                .collect()
                        })
                        .collect()
                } else {
                    variants
                        .into_iter()
                        .map(|g| g.into_iter().map(|f| f.into_iter().collect()).collect())
                        .collect()
                };
                let all_match = match_mode == MatchMode::All;
                Some(Arc::new(move |text: &str| {
                    let norm = if case_sensitive {
                        if accent_insensitive {
                            strip_accents(text, true)
                        } else if text.is_ascii() {
                            text.to_string()
                        } else {
                            let nfc: String = text.nfc().collect();
                            translate_cedillas_case(&nfc)
                        }
                    } else if accent_insensitive {
                        strip_accents(text, false)
                    } else {
                        romanian_text(text)
                    };
                    let toks = words(&norm);
                    if primary_phrase {
                        if has_phrase(&toks, &check_sets[0]) {
                            return true;
                        }
                    } else if all_match {
                        if check_sets[0].iter().all(|s| toks.iter().any(|w| s.contains(w))) {
                            return true;
                        }
                    } else if check_sets[0].iter().any(|s| toks.iter().any(|w| s.contains(w))) {
                        return true;
                    }
                    check_sets[1..].iter().any(|alt| has_phrase(&toks, alt))
                }))
            };
            (exprs, matcher)
        }
        WordMode::Exact | WordMode::Prefix => {
            let suffix = if mode == WordMode::Prefix { "*" } else { "" };
            let primary = if primary_phrase {
                phrase_expr(&groups[0], suffix)
            } else {
                groups[0]
                    .iter()
                    .map(|w| format!("\"{w}\"{suffix}"))
                    .collect::<Vec<_>>()
                    .join(operator)
            };
            let mut exprs = Vec::with_capacity(groups.len());
            exprs.push(primary);
            for alt in &groups[1..] {
                exprs.push(phrase_expr(alt, suffix));
            }
            let matcher: Option<Matcher> = if case_sensitive {
                let norm_case = move |text: &str| -> String {
                    if accent_insensitive {
                        strip_accents(text, true)
                    } else if text.is_ascii() {
                        text.to_string()
                    } else {
                        text.nfc().collect()
                    }
                };
                let norm_groups: Vec<Vec<String>> = groups
                    .iter()
                    .map(|g| g.iter().map(|w| norm_case(w)).collect())
                    .collect();
                let phrase_sets: Vec<Vec<HashSet<String>>> = norm_groups
                    .iter()
                    .map(|g| {
                        g.iter()
                            .map(|w| {
                                let mut s = HashSet::with_capacity(1);
                                s.insert(w.clone());
                                s
                            })
                            .collect()
                    })
                    .collect();
                let is_prefix = mode == WordMode::Prefix;
                let all_match = match_mode == MatchMode::All;
                Some(Arc::new(move |text: &str| {
                    let norm = norm_case(text);
                    let toks = words(&norm);
                    if primary_phrase {
                        let ok = if is_prefix {
                            has_prefix_phrase(&toks, &norm_groups[0])
                        } else {
                            has_phrase(&toks, &phrase_sets[0])
                        };
                        if ok {
                            return true;
                        }
                    } else if is_prefix {
                        let ok = if all_match {
                            norm_groups[0]
                                .iter()
                                .all(|t| toks.iter().any(|w| w.starts_with(t.as_str())))
                        } else {
                            norm_groups[0]
                                .iter()
                                .any(|t| toks.iter().any(|w| w.starts_with(t.as_str())))
                        };
                        if ok {
                            return true;
                        }
                    } else {
                        let ok = if all_match {
                            norm_groups[0].iter().all(|t| toks.iter().any(|w| w == t))
                        } else {
                            norm_groups[0].iter().any(|t| toks.iter().any(|w| w == t))
                        };
                        if ok {
                            return true;
                        }
                    }
                    for (idx, alt) in norm_groups[1..].iter().enumerate() {
                        if is_prefix {
                            if has_prefix_phrase(&toks, alt) {
                                return true;
                            }
                        } else if has_phrase(&toks, &phrase_sets[idx + 1]) {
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

fn build_substring_matcher(
    groups: &[Vec<String>],
    match_mode: MatchMode,
    accent_insensitive: bool,
    case_sensitive: bool,
) -> Result<Matcher> {
    let primary_phrase =
        match_mode == MatchMode::Phrase || (match_mode == MatchMode::Any && groups.len() > 1);
    let normalize = move |text: &str| -> String {
        if accent_insensitive {
            strip_accents(text, case_sensitive)
        } else if case_sensitive {
            if text.is_ascii() {
                text.to_string()
            } else {
                text.nfc().collect()
            }
        } else {
            fold_nfc(text)
        }
    };

    let primary: Vec<String> = groups[0].iter().map(|w| normalize(w)).collect();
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

    let mut alt_single = Vec::new();
    let mut alt_phrases = Vec::new();
    for alt in &groups[1..] {
        if alt.len() == 1 {
            alt_single.push(normalize(&alt[0]));
        } else {
            let pat = alt
                .iter()
                .map(|w| regex::escape(&normalize(w)))
                .collect::<Vec<_>>()
                .join(r"[^\w]+");
            alt_phrases.push(Regex::new(&pat).map_err(|e| Error::validation(e.to_string()))?);
        }
    }

    // Fast-path: if every searchable term contains a non-ASCII character, pure ASCII passages can never match.
    let all_terms_non_ascii = {
        let primary_non_ascii = if all_match || primary_phrase {
            primary.iter().any(|w| !w.is_ascii())
        } else {
            primary.iter().all(|w| !w.is_ascii())
        };
        let alts_non_ascii = alt_single.iter().all(|w| !w.is_ascii())
            && groups[1..]
                .iter()
                .filter(|a| a.len() > 1)
                .all(|a| a.iter().any(|w| !normalize(w).is_ascii()));
        primary_non_ascii && alts_non_ascii
    };

    Ok(Arc::new(move |text: &str| {
        if all_terms_non_ascii && text.is_ascii() {
            return false;
        }
        let folded = normalize(text);
        if let Some(ref re) = primary_regex {
            if re.is_match(&folded) {
                return true;
            }
        } else if all_match {
            if primary.iter().all(|w| folded.contains(w.as_str())) {
                return true;
            }
        } else if primary.iter().any(|w| folded.contains(w.as_str())) {
            return true;
        }
        if alt_single.iter().any(|w| folded.contains(w.as_str())) {
            return true;
        }
        alt_phrases.iter().any(|re| re.is_match(&folded))
    }))
}

pub fn keywords(
    query: &str,
    match_mode: MatchMode,
    word_mode: WordMode,
    alternatives: Option<&[String]>,
    accent_insensitive: bool,
    case_sensitive: bool,
) -> Result<String> {
    let groups = parse_groups(query, alternatives, match_mode)?;
    let (expr, _) = build_fts(&groups, match_mode, word_mode, accent_insensitive, case_sensitive)?;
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
    pub match_mode: MatchMode,
    pub word_mode: WordMode,
    pub alternatives: Option<&'a [String]>,
    pub videos: Option<&'a [String]>,
    pub accent_insensitive: bool,
    pub case_sensitive: bool,
}

pub fn search_clause(query: &str, opts: &SearchOptions<'_>) -> Result<(String, Vec<String>, Option<Matcher>)> {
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
    if let Some(sid) = opts.source_id {
        conditions.push("s.id=?".into());
        params.push(sid.to_string());
    }
    if let Some(lang) = opts.language {
        let (lsql, lparams) = language_condition(lang)?;
        conditions.push(lsql);
        params.extend(lparams);
    }

    let groups = parse_groups(query, opts.alternatives, opts.match_mode)?;
    let (join, order, matcher) = if opts.word_mode == WordMode::Substring {
        let m = build_substring_matcher(
            &groups,
            opts.match_mode,
            opts.accent_insensitive,
            opts.case_sensitive,
        )?;
        ("", "p.id", Some(m))
    } else {
        conditions.push("transcript_fts MATCH ?".into());
        let (expr, m) = build_fts(
            &groups,
            opts.match_mode,
            opts.word_mode,
            opts.accent_insensitive,
            opts.case_sensitive,
        )?;
        params.push(expr);
        (
            "JOIN transcript_fts ON transcript_fts.rowid=p.id ",
            "bm25(transcript_fts),p.id",
            m,
        )
    };
    if matcher.is_some() {
        conditions.push("matches_query(p.text)".into());
    }
    let clause = format!("{join}WHERE {} ORDER BY {order}", conditions.join(" AND "));
    Ok((clause, params, matcher))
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
