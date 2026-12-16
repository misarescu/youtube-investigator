"""Strict, all-or-nothing imports. Preserve cue text and markup as untrusted data."""

import json
import math
import re
from typing import Literal

from pydantic import TypeAdapter, ValidationError

from .evidence import Chapters, Segment

Format = Literal["json", "srt", "vtt", "txt", "yt_transcript"]
_TIME = re.compile(r"(?:(\d{2,5}):)?([0-5]\d):([0-5]\d)([.,])(\d{3})", re.ASCII)
_YT_TIME_LINE = re.compile(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?[ \t]*$", re.ASCII)
_YT_INLINE = re.compile(r"^[ \t]*(\d{1,3}):([0-5]\d)(?::([0-5]\d))?[ \t]+(\S.*)$", re.ASCII)


def _reason(error: ValidationError) -> str:
    # Never include the untrusted segment or chapter in import errors.
    return error.errors(include_input=False)[0]["msg"].removeprefix("Value error, ")


def _seconds(value: str, vtt: bool) -> float:
    match = _TIME.fullmatch(value)
    if not match or (vtt and match[4] != ".") or (not vtt and match[1] is None):
        raise ValueError("Invalid cue timestamp")
    return int(match[1] or 0) * 3600 + int(match[2]) * 60 + int(match[3]) + int(match[5]) / 1000


def _yt_seconds(match: re.Match) -> float:
    first, second, third = match.group(1), match.group(2), match.group(3)
    if third is not None:
        return float(int(first) * 3600 + int(second) * 60 + int(third))
    return float(int(first) * 60 + int(second))


def is_youtube_transcript(text: str) -> bool:
    """Detect YouTube 'Show transcript' panel text (timestamp-line or inline layout)."""
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    lines = [line for line in normalized.split("\n") if line.strip()]
    if not lines:
        return False
    if _YT_TIME_LINE.match(lines[0]):
        return True
    if _YT_INLINE.match(lines[0]):
        timed = sum(bool(_YT_INLINE.match(line) or _YT_TIME_LINE.match(line)) for line in lines)
        return timed >= 2
    return False


def _youtube_transcript(
    text: str, *, max_segments: int, duration: float | None = None
) -> list[Segment]:
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    entries: list[tuple[float, list[str]]] = []
    for line in normalized.split("\n"):
        if match := _YT_TIME_LINE.match(line):
            if entries and not entries[-1][1]:
                raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
            if len(entries) >= max_segments:
                raise ValueError("Too many segments")
            entries.append((_yt_seconds(match), []))
        elif match := _YT_INLINE.match(line):
            if entries and not entries[-1][1]:
                raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
            if len(entries) >= max_segments:
                raise ValueError("Too many segments")
            entries.append((_yt_seconds(match), [match.group(4)]))
        elif not line.strip():
            continue
        else:
            if not entries:
                raise ValueError("Expected a timestamp before YouTube transcript text")
            entries[-1][1].append(line)
    if not entries:
        raise ValueError("No transcript segments found")
    if not entries[-1][1]:
        raise ValueError(f"Empty cue in YouTube transcript entry {len(entries)}")
    for idx in range(1, len(entries)):
        if entries[idx][0] < entries[idx - 1][0]:
            raise ValueError(f"Timestamps must not decrease in cue {idx + 1}")
    starts = [start for start, _ in entries]
    if duration is not None and (not math.isfinite(duration) or duration <= starts[-1]):
        raise ValueError("Duration must be greater than the final cue start time")
    rows = []
    for idx, (start, body_lines) in enumerate(entries):
        next_start = next((s for s in starts[idx + 1 :] if s > start), None)
        if next_start is not None:
            end = next_start
        elif duration is not None:
            end = duration
        else:
            end = start + 1.0
        try:
            rows.append(Segment(start=start, end=end, text="\n".join(body_lines)))
        except ValidationError as exc:
            raise ValueError(f"Invalid cue in entry {idx + 1}. {_reason(exc)}") from None
    return rows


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
        voice = re.match(r"^<v(?:\.[^ >]+)* ([^>]+)>", body) if vtt else None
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
    chapters = []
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
        rows = _youtube_transcript(text, max_segments=max_segments, duration=duration)
    elif fmt == "txt":
        if is_youtube_transcript(text):
            rows = _youtube_transcript(text, max_segments=max_segments, duration=duration)
        else:
            if duration is None:
                raise ValueError("Plain text requires the known duration in seconds")
            rows = [Segment(start=0, end=duration, text=text)]
    else:
        raise ValueError("Expected json, vtt, srt, txt or yt_transcript")
    if not rows:
        raise ValueError("No transcript segments found")
    return rows, chapters
