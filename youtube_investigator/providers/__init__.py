from collections.abc import Callable
from typing import Annotated, Protocol, runtime_checkable

from pydantic import AwareDatetime, BaseModel, ConfigDict, Field, model_validator

from ..config import Settings
from ..evidence import Language

ChannelId = Annotated[str, Field(pattern=r"^UC[a-zA-Z0-9_-]{22}$", max_length=24)]
ChannelRef = Annotated[
    str,
    Field(
        pattern=r"^(?:UC[a-zA-Z0-9_-]{22}|@[a-zA-Z0-9_.-]{3,30})$",
        max_length=31,
        description="YouTube channel ID (UC...) or @handle.",
    ),
]
PageSize = Annotated[int, Field(ge=1, le=50)]
PageToken = Annotated[str, Field(min_length=1, max_length=512)]
TrackId = Annotated[str, Field(pattern=r"^[a-zA-Z0-9_-]{1,256}={0,2}$")]


class ProviderError(RuntimeError):
    def __init__(self, message: str, status: int = 502, retry_after: int | None = None):
        super().__init__(message)
        self.status = status
        self.retry_after = retry_after


class Discovery(BaseModel):
    model_config = ConfigDict(str_strip_whitespace=True, extra="forbid")
    query: str | None = Field(None, min_length=1, max_length=256)
    channel_id: ChannelId | None = None
    published_after: AwareDatetime | None = None
    published_before: AwareDatetime | None = None
    limit: PageSize = 10
    page_token: PageToken | None = None

    @model_validator(mode="after")
    def check_filters(self):
        if not (self.query or self.channel_id):
            raise ValueError("Supply query or channel_id")
        if (
            self.published_before
            and self.published_after
            and self.published_after >= self.published_before
        ):
            raise ValueError("published_after must precede published_before")
        return self


class Video(BaseModel):
    video_id: str
    title: str
    channel: str
    channel_id: str | None = None
    published_at: str
    url: str


class VideoPage(BaseModel):
    videos: list[Video] = Field(max_length=50)
    next_page_token: PageToken | None = None


class CommentPage(BaseModel):
    comments: list[dict]
    next_page_token: str | None = None


class Track(BaseModel):
    track_id: TrackId
    language: Language
    name: str


@runtime_checkable
class CachedProvider(Protocol):
    cache_epoch: Callable[[], int]

    def clear_cache(self) -> None: ...


class Provider(Protocol):
    def search(self, filters: Discovery, *, reserve: Callable[[], None] | None = None) -> VideoPage:
        """Call reserve once immediately before an uncached search request."""
        ...

    def resolve_channel(self, channel: str) -> str: ...
    def metadata(self, video: str, *, fresh: bool = False) -> dict: ...
    def comments(self, video: str, limit: int, page_token: str | None) -> CommentPage: ...
    def tracks(self, video: str) -> list[Track]: ...
    def captions(self, video: str, track_id: str) -> tuple[bytes, str]: ...


def make_provider(settings: Settings) -> Provider:
    if settings.youtube_provider == "fixture":
        from .fixture import Fixture

        return Fixture()
    from .youtube import YouTube

    return YouTube(settings)
