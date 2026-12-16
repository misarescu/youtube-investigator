import itertools
import json
import re
from typing import Annotated, Literal
from urllib.parse import parse_qs, urlsplit

from pydantic import AfterValidator, BaseModel, ConfigDict, Field, field_validator, model_validator

ID = re.compile(r"[A-Za-z0-9_-]{11}")
Language = Annotated[str, Field(pattern=r"^[a-zA-Z]{2,3}(-[a-zA-Z0-9]{1,8}){0,4}$")]
Languages = Annotated[list[Language], Field(min_length=1, max_length=16)]
Origin = Annotated[str, Field(min_length=1, max_length=1024, pattern=r"\S")]
SourceId = Annotated[str, Field(pattern=r"^[0-9a-f]{64}$")]
Limit = Annotated[int, Field(ge=1, le=100)]
Offset = Annotated[int, Field(ge=0, le=10_000_000)]


def video_id(value: str) -> str:
    if ID.fullmatch(value):
        return value
    error = ValueError("Expected an 11-character YouTube ID or a supported YouTube URL")
    if len(value) > 2048 or any(ord(c) <= 32 for c in value) or "\\" in value:
        raise error
    u = urlsplit(value)
    if u.scheme not in ("https", "http") or u.netloc.lower() != u.hostname:
        raise error
    if u.hostname == "youtu.be":
        candidate = u.path.removeprefix("/").removesuffix("/")
    elif u.hostname in {"www.youtube.com", "youtube.com", "m.youtube.com", "music.youtube.com"}:
        if u.path == "/watch":
            values = parse_qs(u.query, keep_blank_values=True, max_num_fields=50).get("v", [])
            candidate = values[0] if len(values) == 1 else ""
        else:
            match = re.fullmatch(r"/(?:shorts|embed|live)/([^/]+)/?", u.path)
            candidate = match[1] if match else ""
    else:
        raise error
    if not ID.fullmatch(candidate):
        raise error
    return candidate


def source_url(video: str) -> str:
    return f"https://www.youtube.com/watch?v={video_id(video)}"


class Segment(BaseModel):
    model_config = ConfigDict(extra="forbid", allow_inf_nan=False, hide_input_in_errors=True)
    start: float = Field(ge=0, le=1e9, strict=True)
    end: float = Field(le=1e9, strict=True, description="Seconds, strictly greater than start")
    text: str = Field(min_length=1, max_length=20000)
    speaker: str | None = Field(None, max_length=256)
    confidence: float | None = Field(None, ge=0, le=1, strict=True)
    language: Language | None = None

    @model_validator(mode="after")
    def check(self):
        if self.end <= self.start:
            raise ValueError("Segment end must be greater than start in seconds")
        if not self.text.strip() or "\x00" in self.text:
            raise ValueError("Segment text must contain non-whitespace and no NUL characters")
        return self


class Chapter(BaseModel):
    """A supplied heading at a video timestamp, separate from spoken words."""

    model_config = ConfigDict(extra="forbid", allow_inf_nan=False, hide_input_in_errors=True)
    start: float = Field(ge=0, le=1e9, strict=True)
    title: str = Field(min_length=1, max_length=256, pattern=r"\S")

    @field_validator("title")
    @classmethod
    def check_title(cls, value: str) -> str:
        if "\x00" in value:
            raise ValueError("Chapter title cannot contain NUL characters")
        return value


def _ordered_chapters(chapters: list[Chapter]) -> list[Chapter]:
    if any(a.start >= b.start for a, b in itertools.pairwise(chapters)):
        raise ValueError("Chapter starts must be strictly increasing in seconds")
    return chapters


Chapters = Annotated[list[Chapter], Field(max_length=100), AfterValidator(_ordered_chapters)]


class Acquisition(BaseModel):
    """Recording checks, independent of speech recognition and factual verification."""

    model_config = ConfigDict(extra="forbid", frozen=True)
    method: Literal["owner_archive"] = "owner_archive"
    sha256: Annotated[str, Field(pattern=r"^[0-9a-f]{64}$")]
    alignment: Literal["owner_attested_zero_offset"] = "owner_attested_zero_offset"
    video_duration_ms: int = Field(gt=0)
    decoded_samples_16khz: int = Field(gt=0)


class Provenance(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True, validate_assignment=True)
    origin: Origin
    channel: str | None = Field(None, min_length=1, max_length=256)
    title: str | None = Field(None, min_length=1, max_length=256)
    published_at: str | None = Field(None, max_length=64)
    language: Language | None = None
    languages: Languages | None = None
    extraction_method: str = "import"
    track_id: str | None = None
    model: str | None = None
    model_revision: str | None = None
    acquisition: Acquisition | None = None

    @field_validator("acquisition", mode="before")
    @classmethod
    def parse_acquisition(cls, value):
        # SQLite stores the optional acquisition record as a single JSON value.
        return Acquisition.model_validate_json(value) if isinstance(value, str) else value

    @field_validator("languages", mode="before")
    @classmethod
    def parse_languages(cls, value):
        if isinstance(value, str):
            value = json.loads(value)
        if isinstance(value, list):
            seen = set()
            deduped = []
            for item in value:
                key = item.lower() if isinstance(item, str) else item
                if key not in seen:
                    seen.add(key)
                    deduped.append(item)
            return deduped
        return value


class Receipt(BaseModel):
    source_id: SourceId
    segments: int
    duplicate: bool
    duplicate_starts: int = Field(
        0, description="Extra segments sharing a start time, all retained"
    )
    channel: str | None = None
    title: str | None = None
    published_at: str | None = None
    refresh_after: str | None = Field(
        None, description="UTC reminder to refresh with authorization"
    )
    expires_at: str | None = Field(
        None, description="UTC time when this version becomes unavailable"
    )


class Evidence(Segment, Provenance):
    evidence_id: str
    source_id: SourceId
    video: str
    video_id: str
    source_url: str
    timestamp_url: str
    added: str
    extracted_at: str
    verification_status: Literal["unverified"] = "unverified"
    related_entities: list[str] = Field(default_factory=list)
    related_claims: list[str] = Field(default_factory=list)
