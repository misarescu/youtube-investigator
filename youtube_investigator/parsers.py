"""Strict, all-or-nothing imports. Preserve cue text and markup as untrusted data."""

import json
import re
from typing import Literal

from pydantic import TypeAdapter, ValidationError

from .evidence import Chapters, Segment

Format = Literal["json", "srt", "vtt", "txt"]
_TIME = re.compile(r"(?:(\d{2,5}):)?([0-5]\d):([0-5]\d)([.,])(\d{3})", re.ASCII)


def _reason(error: ValidationError) -> str:
    # Never include the untrusted segment or chapter in import errors.
    return error.errors(include_input=False)[0]["msg"].removeprefix("Value error, ")


def _seconds(value: str, vtt: bool) -> float:
    match = _TIME.fullmatch(value)
    if not match or (vtt and match[4] != ".") or (not vtt and match[1] is None):
        raise ValueError("Invalid cue timestamp")
    return int(match[1] or 0) * 3600 + int(match[2]) * 60 + int(match[3]) + int(match[5]) / 1000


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
    elif fmt == "txt":
        if duration is None:
            raise ValueError("Plain text requires the known duration in seconds")
        rows = [Segment(start=0, end=duration, text=text)]
    else:
        raise ValueError("Expected json, vtt, srt or txt")
    if not rows:
        raise ValueError("No transcript segments found")
    return rows, chapters
