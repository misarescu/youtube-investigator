"""Explicit, read-only lexical analysis. All annotations are review candidates."""

import re
from dataclasses import dataclass
from datetime import date
from itertools import combinations
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator, model_validator

from .evidence import SourceId
from .results import Citation, SetId, load_set, render, size
from .storage import Store

Label = Annotated[str, Field(min_length=1, max_length=128, pattern=r"\S")]


class Entity(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    name: Label
    kind: Literal["person", "organization", "place", "legislation", "other"] = "other"
    aliases: list[Label] = Field(default_factory=list, max_length=10)
    case_sensitive: bool | None = Field(
        None,
        description="Match exact case. Default null auto-enables case-sensitive matching for 2–3 letter all-caps acronyms (e.g. AI, IA, EU).",
    )


class SpeakerMapping(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    source_id: SourceId
    speaker: Annotated[str, Field(max_length=256, pattern=r"\S")]
    name: Label


class AnalysisRequest(BaseModel):
    """Analyze one saved result set or an explicit selection of active citations."""

    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    set_id: SetId | None = None
    evidence_ids: list[Citation] | None = Field(None, min_length=1, max_length=100)
    entities: list[Entity | Label] = Field(default_factory=list, max_length=32)
    speaker_mappings: list[SpeakerMapping] = Field(default_factory=list, max_length=100)
    near_threshold: float = Field(0.75, ge=0.5, le=1, strict=True)
    format: Literal["compact", "full"] = "compact"

    @field_validator("entities", mode="after")
    @classmethod
    def normalize_entities(cls, value: list[Entity | str]) -> list[Entity]:
        return [Entity(name=item) if isinstance(item, str) else item for item in value]

    @model_validator(mode="after")
    def check_request(self):
        if (self.set_id is None) == (self.evidence_ids is None):
            raise ValueError("Supply exactly one of set_id or evidence_ids")
        if len({(m.source_id, m.speaker) for m in self.speaker_mappings}) != len(
            self.speaker_mappings
        ):
            raise ValueError("Supply only one mapping per source and speaker")
        return self


_NUMBER = r"(?:[$€£]\s*)?\b\d+(?:[.,]\d+)*"
_SCALE = r"\s+(?:million|billion|thousand|milioane|miliarde|mii)\b"
_UNIT = r"\s*(?:%|(?:usd|eur|gbp|ron|lei|dollars?|euros?|percent)\b)"
_FACT = re.compile(
    r"(?P<legislation>\b(?:law|bill|act|legea?|oug|hotărârea|regulation|directive)"
    r"\s+(?:nr\.?\s*|no\.?\s*|#)?\d+(?:[/-]\d+)?\b)"
    rf"|(?P<amount>{_NUMBER}(?:{_SCALE}(?:{_UNIT})?|{_UNIT}))"
    r"|(?P<date>\b(?:19|20)\d{2}(?:-\d{2}-\d{2})?\b)"
    rf"|(?P<number>{_NUMBER})",
    re.IGNORECASE,
)
_PLACE = re.compile(
    r"\b(?i:in|from|near|at|în|din|la|lângă)\s+"
    r"([A-ZȘȚĂÂÎ][^\W\d_]+(?:[ -][A-ZȘȚĂÂÎ][^\W\d_]+){0,2})"
)
_PLACE_ABBREVS = {"UK", "US", "USA", "EU", "UAE", "DC", "NYC", "LA", "SF"}
_NON_PLACE_WORDS = {
    # Calendar months and abbreviations (EN & RO)
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "jan",
    "feb",
    "mar",
    "apr",
    "jun",
    "jul",
    "aug",
    "sep",
    "sept",
    "oct",
    "nov",
    "dec",
    "ianuarie",
    "februarie",
    "martie",
    "aprilie",
    "mai",
    "iunie",
    "iulie",
    "septembrie",
    "octombrie",
    "noiembrie",
    "decembrie",
    # Days of the week (EN & RO)
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "luni",
    "marți",
    "marti",
    "miercuri",
    "joi",
    "vineri",
    "sâmbătă",
    "sambata",
    "duminică",
    "duminica",
    # Pronouns, determiners, languages, common tech/org names and acronyms
    "i",
    "the",
    "this",
    "that",
    "these",
    "those",
    "here",
    "there",
    "one",
    "two",
    "english",
    "romanian",
    "french",
    "german",
    "spanish",
    "chinese",
    "japanese",
    "youtube",
    "google",
    "openai",
    "open ai",
    "deepmind",
    "deep mind",
    "anthropic",
    "nvidia",
    "meta",
    "microsoft",
    "apple",
    "amazon",
    "tesla",
    "intel",
    "amd",
    "claude",
    "gemini",
    "chatgpt",
    "gpt",
    "llama",
    "mistral",
    "deepseek",
    "deep seek",
    "sora",
    "midjourney",
    "python",
    "linux",
    "windows",
    "macos",
    "android",
    "ios",
    "ai",
    "ml",
    "dl",
    "nlp",
    "llm",
    "llms",
    "gpu",
    "gpus",
    "cpu",
    "cpus",
    "api",
    "sdk",
    "vr",
    "ar",
    "xr",
    "ram",
    "fps",
    "hd",
    "ui",
    "ux",
    "os",
    "it",
    "pc",
    "tv",
    "ia",
    "home",
    "home alone",
    "internet",
    "web",
    "christmas",
    "easter",
    "crăciun",
    "paște",
    "polish",
    "facebook",
    "twitter",
    "tiktok",
    "instagram",
    "telegram",
    "whatsapp",
    "reddit",
    "wikipedia",
    "netflix",
    "arte",
    "bbc",
    "cnn",
    "janvier",
    "février",
    "fevrier",
    "mars",
    "avril",
    "juin",
    "juillet",
    "août",
    "aout",
    "décembre",
    "decembre",
    "lundi",
    "mardi",
    "mercredi",
    "jeudi",
    "vendredi",
    "samedi",
    "dimanche",
}
_INSTITUTION_WORDS = {
    "parlament",
    "parlamentul",
    "parlamentului",
    "parliament",
    "parlement",
    "senat",
    "senatul",
    "senate",
    "congress",
    "congres",
    "guvern",
    "guvernul",
    "government",
    "gouvernement",
    "comisia",
    "commission",
    "consiliul",
    "council",
    "conseil",
    "ministerul",
    "ministry",
    "ministère",
    "partidul",
    "party",
    "parti",
    "curtea",
    "court",
    "tribunal",
    "nato",
    "unesco",
    "unicef",
}
_ORG_SUFFIXES = {
    "inc",
    "corp",
    "ltd",
    "llc",
    "labs",
    "ai",
    "research",
    "studios",
    "technologies",
    "systems",
    "software",
    "papers",
    "foundation",
}
_TYPES = (
    ("reported", r"said|says|reported|according to|a spus|a declarat|potrivit|conform"),
    ("opinion", r"i think|i believe|in my opinion|cred că|consider că|în opinia mea"),
    ("prediction", r"will|won't|predict|expect|promise|va|vom|vor|promit|estimez"),
)
_NEGATIVE = re.compile(
    r"\b(?:not|never|no|won't|cannot|oppose[ds]?|reject(?:ed)?|against|deny|denied|"
    r"nu|niciodată|împotriva|resping)\b|n't\b",
    re.IGNORECASE,
)
_PROMISE = re.compile(
    r"\b(?:promise[ds]?|pledge[ds]?|commit(?:ted)?|promit|promis)\b", re.IGNORECASE
)
_STOP_WORDS = (
    "i we he she it they this that a an the to of and by in at for from is was are were "
    "will do did have has had not no never won t said says promise promised support oppose "
    "approve reject eu noi un o la în pe de și va vom vor nu am a este fost promit susțin"
)
_STOP = set(_STOP_WORDS.split())


def _is_place_candidate(
    text: str,
    prep_start: int,
    preposition: str,
    candidate: str,
    start: int,
    end: int,
    non_place_names: set[str],
    non_place_spans: list[tuple[int, int]],
) -> bool:
    # A capitalized preposition inside a proper name (e.g. "Marin La Pen") is not a place cue.
    if preposition[:1].isupper():
        before = text[:prep_start].rstrip()
        if before and before[-1] not in ".!?:;\n([\"'“‘—–-":
            return False
    folded = candidate.casefold()
    if folded in _NON_PLACE_WORDS or folded in non_place_names:
        return False
    tokens = re.split(r"[ -]+", candidate)
    folded_tokens = [token.casefold() for token in tokens]
    if folded_tokens[-1] in _ORG_SUFFIXES or any(t in _INSTITUTION_WORDS for t in folded_tokens):
        return False
    if all(token.isupper() for token in tokens) and candidate not in _PLACE_ABBREVS:
        return False
    return not any(not (end <= s or start >= e) for s, e in non_place_spans)


def _facts(
    text: str,
    non_place_names: set[str],
    non_place_spans: list[tuple[int, int]],
) -> tuple[list[dict], str]:
    """Mask dates and amounts while retaining law identifiers as subject vocabulary."""
    facts = []

    def record(match: re.Match) -> str:
        kind = match.lastgroup
        value = match[0]
        if kind == "date" and len(value) > 4:
            try:
                date.fromisoformat(value)
            except ValueError:
                return value
        facts.append(
            {
                "kind": "amount" if kind == "number" else kind,
                "text": value,
                "start": match.start(),
                "end": match.end(),
            }
        )
        return value if kind == "legislation" else " "

    masked = _FACT.sub(record, text)
    for match in _PLACE.finditer(text):
        candidate = match[1]
        preposition = match[0].split(None, 1)[0]
        if _is_place_candidate(
            text,
            match.start(),
            preposition,
            candidate,
            match.start(1),
            match.end(1),
            non_place_names,
            non_place_spans,
        ):
            facts.append(
                {
                    "kind": "place",
                    "text": candidate,
                    "start": match.start(1),
                    "end": match.end(1),
                }
            )
    return sorted(facts, key=lambda item: item["start"]), masked


def _entity_is_case_sensitive(term: str, explicit: bool | None) -> bool:
    if explicit is not None:
        return explicit
    return 2 <= len(term) <= 3 and term.isalpha() and term.isupper()


def _dictionary(entities: list[Entity]) -> list[tuple[re.Pattern, list[int]]]:
    names: dict[tuple[str, bool], list[int]] = {}
    for index, entity in enumerate(entities):
        seen: set[tuple[str, bool]] = set()
        for raw in [entity.name, *entity.aliases]:
            sensitive = _entity_is_case_sensitive(raw, entity.case_sensitive)
            key = (raw if sensitive else raw.lower(), sensitive)
            if key not in seen:
                seen.add(key)
                names.setdefault(key, []).append(index)
    return [
        (
            re.compile(
                r"(?<!\w)" + re.escape(name) + r"(?!\w)",
                0 if sensitive else re.IGNORECASE,
            ),
            candidates,
        )
        for (name, sensitive), candidates in names.items()
    ]


@dataclass
class _Passage:
    claim: dict
    words: set[str]
    subject: set[str]
    speaker_key: tuple
    negative: bool
    promise: bool
    dates: set[str]
    amounts: set[str]


def _extract(
    row: dict,
    entities: list[Entity],
    dictionary: list,
    non_place_names: set[str],
    speakers: dict,
) -> _Passage:
    text = row["text"]
    mentions = []
    non_place_spans = []
    for pattern, indices in dictionary:
        for match in pattern.finditer(text):
            mentions.append(
                {
                    "text": match[0],
                    "start": match.start(),
                    "end": match.end(),
                    "entity_indices": indices,
                }
            )
            if any(entities[idx].kind != "place" for idx in indices):
                non_place_spans.append((match.start(), match.end()))
            if len(mentions) > 100:
                raise ValueError("More than 100 entity mentions in one passage")
    facts, masked = _facts(text, non_place_names, non_place_spans)
    if len(facts) > 100:
        raise ValueError("More than 100 facts in one passage")
    speaker = (row["source_id"], row["speaker"])
    mapped = speakers.get(speaker)
    kind = next(
        (name for name, cues in _TYPES if re.search(rf"\b(?:{cues})\b", text, re.IGNORECASE)),
        "direct",
    )
    claim = {
        "evidence_id": row["evidence_id"],
        "kind": kind,
        "speaker": row["speaker"],
        "mapped_speaker": mapped,
        "published_at": row["published_at"],
        "facts": facts,
        "mentions": sorted(mentions, key=lambda item: item["start"]),
        "verification_status": "unverified",
    }
    return _Passage(
        claim=claim,
        words=set(re.findall(r"\w+", text.casefold())),
        subject=set(re.findall(r"\w+", masked.casefold())) - _STOP,
        speaker_key=(mapped,) if mapped else speaker,
        negative=bool(_NEGATIVE.search(text)),
        promise=bool(_PROMISE.search(text)),
        dates={f["text"] for f in facts if f["kind"] == "date"},
        amounts={f["text"].casefold() for f in facts if f["kind"] == "amount"},
    )


def _conflicts(a: _Passage, b: _Passage) -> list[str]:
    shared = a.subject & b.subject
    if not shared or len(shared) * 2 < max(len(a.subject), len(b.subject)):
        return []
    reasons = []
    if a.amounts and b.amounts and a.amounts != b.amounts:
        reasons.append("numerical")
    if a.dates and b.dates and a.dates != b.dates:
        reasons.append("temporal")
    opposite = a.negative != b.negative
    same = bool(a.claim["speaker"]) and a.speaker_key == b.speaker_key
    if opposite and same and "reported" not in (a.claim["kind"], b.claim["kind"]):
        reasons.append("position_reversal")
    if (opposite or reasons) and (a.promise or b.promise):
        reasons.append("promise")
    if (opposite or reasons) and not same:
        reasons.append("differing_accounts")
    return reasons


def _cluster_repeats(
    ids: list[str], rows: list[dict], edges: list[tuple[int, int, float]]
) -> list[dict]:
    if not edges:
        return []
    parent = list(range(len(ids)))

    def find(node: int) -> int:
        while parent[node] != node:
            parent[node] = parent[parent[node]]
            node = parent[node]
        return node

    for i, j, _ in edges:
        ri, rj = find(i), find(j)
        if ri != rj:
            if ri < rj:
                parent[rj] = ri
            else:
                parent[ri] = rj

    components: dict[int, set[int]] = {}
    component_scores: dict[int, list[float]] = {}
    for i, j, score in edges:
        root = find(i)
        components.setdefault(root, set()).update((i, j))
        component_scores.setdefault(root, []).append(score)

    clusters = []
    for root in sorted(components):
        members = sorted(components[root])
        member_ids = [ids[idx] for idx in members]
        if len({rows[idx]["text"] for idx in members}) == 1:
            clusters.append({"kind": "exact", "evidence_ids": member_ids})
        else:
            scores = component_scores[root]
            clusters.append(
                {
                    "kind": "near",
                    "evidence_ids": member_ids,
                    "min_similarity": round(min(scores), 4),
                    "max_similarity": round(max(scores), 4),
                }
            )
    return clusters


def _compact_claim(claim: dict) -> dict:
    item = {"evidence_id": claim["evidence_id"], "kind": claim["kind"]}
    for key in ("speaker", "mapped_speaker", "published_at", "facts", "mentions"):
        if claim[key]:
            item[key] = claim[key]
    return item


def analyze(store: Store, request: AnalysisRequest) -> dict:
    """Return original passages and separately keyed, unverified review candidates."""
    if request.set_id:
        ids, partial = load_set(store, request.set_id)
    else:
        ids, partial = request.evidence_ids or [], False
    ids = list(dict.fromkeys(ids))
    if not 1 <= len(ids) <= 100:
        raise ValueError("Select 1–100 citations for analysis")
    rows = store.resolve(ids)
    if sum(len(row["text"]) for row in rows) > 100_000:
        raise ValueError("Select at most 100000 characters of evidence")
    entities = [Entity(name=e) if isinstance(e, str) else e for e in request.entities]
    dictionary = _dictionary(entities)
    non_place_names = {
        name.casefold()
        for entity in entities
        if entity.kind != "place"
        for name in (entity.name, *entity.aliases)
    }
    speakers = {(m.source_id, m.speaker): m.name for m in request.speaker_mappings}
    if speakers.keys() - {(row["source_id"], row["speaker"]) for row in rows}:
        raise ValueError("Speaker mapping does not match the selected evidence")
    passages = [_extract(row, entities, dictionary, non_place_names, speakers) for row in rows]
    timeline = []
    repeat_edges: list[tuple[int, int, float]] = []
    conflicts = []
    for row, passage in zip(rows, passages, strict=True):
        citation = row["evidence_id"]
        if row["published_at"]:
            timeline.append(
                {"kind": "publication", "date": row["published_at"], "evidence_id": citation}
            )
        for day in sorted(passage.dates):
            timeline.append({"kind": "claim", "date": day, "evidence_id": citation})
    for i, j in combinations(range(len(rows)), 2):
        a, b = passages[i], passages[j]
        pair = [ids[i], ids[j]]
        if rows[i]["text"] == rows[j]["text"]:
            repeat_edges.append((i, j, 1.0))
            continue
        if min(len(a.words), len(b.words)) >= 3:
            score = 2 * len(a.words & b.words) / (len(a.words) + len(b.words))
            if score >= request.near_threshold:
                repeat_edges.append((i, j, score))
        if reasons := _conflicts(a, b):
            conflicts.append(
                {
                    "evidence_ids": pair,
                    "reasons": reasons,
                    "shared_terms": sorted(a.subject & b.subject)[:8],
                    "verification_status": "unverified",
                }
            )
    repeats = _cluster_repeats(ids, rows, repeat_edges)
    if request.format == "compact":
        compact = render(rows, "compact")
        report = {
            "method": "lexical-v1",
            "format": "compact",
            "verification_status": "unverified",
            "partial": partial,
            "sources": compact["sources"],
            "videos": compact["videos"],
            "evidence_columns": compact["columns"],
            "evidence": compact["items"],
            "entities": [e.model_dump() for e in entities],
            "claims": [_compact_claim(p.claim) for p in passages],
            "timeline": sorted(timeline, key=lambda item: item["date"]),
            "repeated_quotes": repeats,
            "potential_conflicts": conflicts,
        }
    else:
        report = {
            "method": "lexical-v1",
            "format": "full",
            "verification_status": "unverified",
            "partial": partial,
            "evidence": rows,
            "entities": [e.model_dump() for e in entities],
            "claims": [p.claim for p in passages],
            "timeline": sorted(timeline, key=lambda item: item["date"]),
            "repeated_quotes": repeats,
            "potential_conflicts": conflicts,
        }
    if size(report) > 2_097_152:
        raise ValueError("Analysis exceeds 2 MiB. Select fewer citations")
    return report
