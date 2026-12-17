"""Strict, all-or-nothing imports. Preserve cue text and markup as untrusted data."""

import json
import math
import re
from functools import cache
from typing import Literal

from pydantic import TypeAdapter, ValidationError

from .evidence import Chapter, Chapters, Segment

Format = Literal["json", "srt", "vtt", "txt", "yt_transcript"]
_TIME = re.compile(r"(?:(\d{2,5}):)?([0-5]\d):([0-5]\d)([.,])(\d{3})", re.ASCII)
_YT_TS_PREFIX = re.compile(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?", re.ASCII)
_YT_TIME_LINE = re.compile(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?[ \t]*$", re.ASCII)
_YT_INLINE = re.compile(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?[ \t]+(\S.*)$", re.ASCII)
_YT_CHAPTER = re.compile(
    r"^[ \t]*(?:chapter|capitolul|chapitre|kapitel|capítulo)\s+\d+\s*[:\-–—]\s*(\S.*)$",
    re.IGNORECASE,
)
_YT_UI_HEADERS = {
    "search transcript",
    "transcript",
    "in this video",
    "caută în transcriere",
    "rechercher dans la transcription",
    "transkript durchsuchen",
    "buscar en la transcripción",
}
_LANG_TAG = re.compile(r"^\[lang:([a-zA-Z]{2,3}(?:-[a-zA-Z0-9]{1,8}){0,4})\]")
_LANG_TAG_PREFIX = re.compile(r"^\[lang:", re.IGNORECASE)
_HOUR_SINGULAR = r"(?:hour|heure|oră|ora|Stunde|hora)"
_HOUR_PLURAL = r"(?:hours|heures|ore|Stunden|horas)"
_MIN_SINGULAR = r"(?:minute|minut|Minute|minuto)"
_MIN_PLURAL = r"(?:minutes|minute|Minuten|minutos)"
_SEC_SINGULAR = r"(?:second|seconde|secundă|secunda|Sekunde|segundo)"
_SEC_PLURAL = r"(?:seconds|secondes|secunde|Sekunden|segundos)"
_LABEL_SEP = r"(?:,\s*|\s+(?:and|et|și|si|und|y)\s+|\s+)"
# One optional class run. `[^ >]+` already spans dots, so repeating the group
# would only add ways to split it, and with them exponential backtracking.
_VOICE = re.compile(r"^<v(?:\.[^ >]+)? ([^>]+)>")


def _reason(error: ValidationError) -> str:
    # Never include the untrusted segment or chapter in import errors.
    return error.errors(include_input=False)[0]["msg"].removeprefix("Value error, ")


def _seconds(value: str, vtt: bool) -> float:
    match = _TIME.fullmatch(value)
    if not match or (vtt and match[4] != ".") or (not vtt and match[1] is None):
        raise ValueError("Invalid cue timestamp")
    return int(match[1] or 0) * 3600 + int(match[2]) * 60 + int(match[3]) + int(match[5]) / 1000


def _yt_hms(match: re.Match) -> tuple[int, int, int]:
    first, second, third = match.group(1), match.group(2), match.group(3)
    if third is not None:
        return int(first), int(second), int(third)
    return 0, int(first), int(second)


def _yt_seconds(match: re.Match) -> float:
    hours, minutes, seconds = _yt_hms(match)
    return float(hours * 3600 + minutes * 60 + seconds)


@cache
def _label_shape(
    hours: bool, one_hour: bool, minutes: bool, one_minute: bool, seconds: bool, one_second: bool
) -> re.Pattern:
    """Pattern for one of the 64 label shapes. The numbers are captured, not built in."""
    # Match exact singular vs plural units so singular "1 second" never swallows a leading 's'/'S'.
    parts: list[str] = []
    if hours:
        parts.append(rf"(?P<h>[0-9]+)\s+{_HOUR_SINGULAR if one_hour else _HOUR_PLURAL}")
    if minutes:
        parts.append(rf"(?P<m>[0-9]+)\s+{_MIN_SINGULAR if one_minute else _MIN_PLURAL}")
    if seconds:
        parts.append(rf"(?P<s>[0-9]+)\s+{_SEC_SINGULAR if one_second else _SEC_PLURAL}")
    pattern = _LABEL_SEP.join(parts)
    if (hours or minutes) and not seconds:
        pattern = rf"{pattern}(?:{_LABEL_SEP}0\s+{_SEC_PLURAL})?"
    return re.compile(rf"^{pattern}")


def _spoken_label(
    text: str, hours: int, minutes: int, seconds: int, *, whole: bool = False
) -> re.Match | None:
    """Match the spoken form of exactly this timestamp at the start of `text`."""
    pattern = _label_shape(
        bool(hours),
        hours == 1,
        bool(minutes),
        minutes == 1,
        bool(seconds) or not (hours or minutes),
        seconds == 1,
    )
    match = pattern.fullmatch(text) if whole else pattern.match(text)
    if match is None:
        return None
    found = match.groupdict()
    for name, value in (("h", hours), ("m", minutes), ("s", seconds)):
        if name in found and found[name] != str(value):
            return None
    return match


def _match_glued_cue(line: str) -> tuple[float, str] | None:
    """Match YouTube clipboard cues like '0:033 secondsText' or '1:091 minute, 9 secondsText'."""
    ts = _YT_TS_PREFIX.match(line)
    if not ts:
        return None
    rest = line[ts.end() :].lstrip(" \t")
    if not rest:
        return None
    hours, minutes, seconds = _yt_hms(ts)
    label = _spoken_label(rest, hours, minutes, seconds)
    if not label:
        return None
    body = rest[label.end() :].lstrip(" \t")
    return float(hours * 3600 + minutes * 60 + seconds), body


def _is_ui_header(line: str) -> bool:
    return line.strip().casefold() in _YT_UI_HEADERS


def is_youtube_transcript(text: str) -> bool:
    """Detect YouTube 'Show transcript' panel text (standalone, inline or glued clipboard layout)."""
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    lines = [line for line in normalized.split("\n") if line.strip()]
    idx = 0
    while idx < len(lines) and (_is_ui_header(lines[idx]) or _YT_CHAPTER.match(lines[idx])):
        idx += 1
    if idx >= len(lines):
        return False
    first = lines[idx]
    if _YT_TIME_LINE.match(first) or _match_glued_cue(first) is not None:
        return True
    if _YT_INLINE.match(first):
        timed = sum(
            bool(
                _YT_INLINE.match(line)
                or _YT_TIME_LINE.match(line)
                or _match_glued_cue(line) is not None
            )
            for line in lines[idx:]
        )
        return timed >= 2
    return False


def _looks_like_unparsed_timestamped_text(text: str) -> bool:
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    count = sum(bool(_YT_TS_PREFIX.match(line)) for line in normalized.split("\n"))
    return count >= 3


def _youtube_transcript(
    text: str, *, max_segments: int, duration: float | None = None
) -> tuple[list[Segment], Chapters]:
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    entries: list[tuple[float, tuple[int, int, int], list[str]]] = []
    chapters: list[Chapter] = []
    pending_chapter: str | None = None
    seen_content = False

    def attach_chapter(start: float) -> None:
        nonlocal pending_chapter
        if pending_chapter is None:
            return
        try:
            chapters.append(Chapter(start=start, title=pending_chapter))
        except ValidationError as exc:
            raise ValueError(f"Invalid chapter heading. {_reason(exc)}") from None
        pending_chapter = None

    for line in normalized.split("\n"):
        if not line.strip():
            continue
        if not seen_content and _is_ui_header(line):
            continue
        if chap := _YT_CHAPTER.match(line):
            seen_content = True
            if entries and not entries[-1][2]:
                raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
            if pending_chapter is not None:
                raise ValueError("Consecutive chapter headings without transcript cues")
            pending_chapter = chap.group(1).strip()
            continue
        glued = _match_glued_cue(line)
        if glued is not None:
            seen_content = True
            if entries and not entries[-1][2]:
                raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
            if len(entries) >= max_segments:
                raise ValueError("Too many segments")
            start, body = glued
            attach_chapter(start)
            ts = _YT_TS_PREFIX.match(line)
            assert ts is not None
            entries.append((start, _yt_hms(ts), [body] if body else []))
            continue
        if match := _YT_TIME_LINE.match(line):
            seen_content = True
            if entries and not entries[-1][2]:
                raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
            if len(entries) >= max_segments:
                raise ValueError("Too many segments")
            start = _yt_seconds(match)
            attach_chapter(start)
            entries.append((start, _yt_hms(match), []))
            continue
        if match := _YT_INLINE.match(line):
            seen_content = True
            if entries and not entries[-1][2]:
                raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
            if len(entries) >= max_segments:
                raise ValueError("Too many segments")
            start = _yt_seconds(match)
            attach_chapter(start)
            entries.append((start, _yt_hms(match), [match.group(4)]))
            continue
        if not entries:
            raise ValueError("Expected a timestamp before YouTube transcript text")
        # Skip standalone aria-label lines like "3 seconds" immediately under a timestamp line.
        if not entries[-1][2]:
            hms = entries[-1][1]
            if _spoken_label(line.strip(), *hms, whole=True):
                continue
        entries[-1][2].append(line)

    if pending_chapter is not None:
        raise ValueError("Chapter heading at end of transcript has no following cue")
    if not entries:
        raise ValueError("No transcript segments found")
    if not entries[-1][2]:
        raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
    for idx in range(1, len(entries)):
        if entries[idx][0] < entries[idx - 1][0]:
            raise ValueError(f"Timestamps must not decrease in cue {idx + 1}")
    starts = [start for start, _, _ in entries]
    if duration is not None and (not math.isfinite(duration) or duration <= starts[-1]):
        raise ValueError("Duration must be greater than the final cue start time")
    # Starts never decrease, so the next later start is found in one backward pass.
    later: list[float | None] = [None] * len(starts)
    for idx in range(len(starts) - 2, -1, -1):
        later[idx] = starts[idx + 1] if starts[idx + 1] > starts[idx] else later[idx + 1]
    rows = []
    for idx, (start, _, body_lines) in enumerate(entries):
        next_start = later[idx]
        if next_start is not None:
            end = next_start
        elif duration is not None:
            end = duration
        else:
            end = start + 1.0
        body = "\n".join(body_lines)
        lang_match = _LANG_TAG.match(body)
        if lang_match is None and _LANG_TAG_PREFIX.match(body):
            raise ValueError(f"Invalid [lang:...] tag in cue {idx + 1}")
        try:
            rows.append(
                Segment(
                    start=start,
                    end=end,
                    text=body,
                    language=lang_match.group(1) if lang_match else None,
                )
            )
        except ValidationError as exc:
            raise ValueError(f"Invalid cue in entry {idx + 1}. {_reason(exc)}") from None
    try:
        validated_chapters = TypeAdapter(Chapters).validate_python(chapters)
    except ValidationError as exc:
        raise ValueError(f"Invalid chapters. {_reason(exc)}") from None
    return rows, validated_chapters


def _subtitles(text: str, vtt: bool, max_segments: int) -> list[Segment]:
    blocks = re.split(r"\n[ \t]*\n(?:[ \t]*\n)*", text.strip("\n"))
    if vtt:
        header = blocks.pop(0)
        if not re.fullmatch(r"WEBVTT(?:[ \t][^\n]*)?(?:\n[^\n]+)*", header) or "-->" in header:
            raise ValueError("Expected WEBVTT header followed by a blank line")
    rows = []
    for number, block in enumerate(blocks, 1):
        lines = block.split("\n")
        if vtt and (re.match(r"^NOTE(?:\s|$)", lines[0]) or lines[0] in ("STYLE", "REGION")):
            if "-->" in block:
                raise ValueError(f"Unexpected timing in metadata block {number}")
            continue
        if len(rows) >= max_segments:
            raise ValueError("Too many segments")
        if "-->" not in lines[0] and (vtt or lines[0].strip().isdigit()):
            lines.pop(0)
        if len(lines) < 2 or "-->" in "\n".join(lines[1:]):
            raise ValueError(f"Missing text or cue separator in block {number}")
        timing = lines[0].split()
        if len(timing) < 3 or timing[1] != "-->" or (not vtt and len(timing) != 3):
            raise ValueError(f"Invalid timing in block {number}")
        body = "\n".join(lines[1:])
        voice = _VOICE.match(body) if vtt else None
        try:
            rows.append(
                Segment(
                    start=_seconds(timing[0], vtt),
                    end=_seconds(timing[2], vtt),
                    text=body,
                    speaker=voice[1] if voice else None,
                )
            )
        except ValidationError as exc:
            raise ValueError(f"Invalid cue in block {number}. {_reason(exc)}") from None
        except ValueError:
            raise ValueError(f"Invalid cue in block {number}") from None
    return rows


def parse_transcript(
    data: bytes, fmt: Format, *, max_segments: int = 100_000, duration: float | None = None
) -> list[Segment]:
    rows, _ = parse_document(data, fmt, max_segments=max_segments, duration=duration)
    return rows


def parse_document(
    data: bytes, fmt: Format, *, max_segments: int = 100_000, duration: float | None = None
) -> tuple[list[Segment], Chapters]:
    chapters: Chapters = []
    try:
        text = data.decode("utf-8-sig")
    except UnicodeError:
        raise ValueError("Expected a UTF-8 transcript") from None
    if fmt == "json":
        try:
            parsed = json.loads(text)
        except (ValueError, RecursionError):
            raise ValueError("Malformed transcript JSON") from None
        if isinstance(parsed, dict):
            try:
                chapters = TypeAdapter(Chapters).validate_python(parsed.get("chapters", []))
            except ValidationError as exc:
                raise ValueError(f"Invalid chapters. {_reason(exc)}") from None
            parsed = parsed.get("segments")
        if not isinstance(parsed, list) or len(parsed) > max_segments:
            raise ValueError(f"Expected an array of up to {max_segments} segments")
        rows = []
        for i, item in enumerate(parsed, 1):
            try:
                rows.append(Segment.model_validate(item))
            except ValidationError as exc:
                raise ValueError(f"Invalid JSON segment {i}. {_reason(exc)}") from None
    elif fmt in ("vtt", "srt"):
        rows = _subtitles(
            text.replace("\r\n", "\n").replace("\r", "\n"), fmt == "vtt", max_segments
        )
    elif fmt == "yt_transcript":
        rows, chapters = _youtube_transcript(text, max_segments=max_segments, duration=duration)
    elif fmt == "txt":
        if is_youtube_transcript(text):
            rows, chapters = _youtube_transcript(text, max_segments=max_segments, duration=duration)
        elif _looks_like_unparsed_timestamped_text(text):
            raise ValueError(
                "Input contains timestamped lines that could not be parsed as a YouTube transcript. "
                "Check the header/timestamp format or import as SRT/VTT/JSON."
            )
        else:
            if duration is None:
                raise ValueError("Plain text requires the known duration in seconds")
            rows = [Segment(start=0, end=duration, text=text)]
    else:
        raise ValueError("Expected json, vtt, srt, txt or yt_transcript")
    if not rows:
        raise ValueError("No transcript segments found")
    return rows, chapters
