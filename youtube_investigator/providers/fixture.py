import json
from collections.abc import Callable
from datetime import datetime
from pathlib import Path

from pydantic import TypeAdapter

from ..evidence import video_id
from . import ChannelRef, CommentPage, Discovery, ProviderError, Track, VideoPage
from .shared import Shared
from .youtube import video_page


class Fixture:
    """One explicitly fictional, local video with an authorized caption track."""

    def __init__(self):
        self.shared: Shared | None = None
        self.data = json.loads(Path(__file__).with_name("fixture.json").read_text(encoding="utf-8"))

    def resolve_channel(self, channel: str) -> str:
        ref = TypeAdapter(ChannelRef).validate_python(channel)
        cid = self.data["snippet"]["channelId"]
        if ref == cid or ref.lower() in {"@syntheticresearchchannel", "@synthetic"}:
            return cid
        raise ProviderError(
            f"YOUTUBE_PROVIDER=fixture only contains synthetic channel {cid} (@SyntheticResearchChannel). "
            "Set YOUTUBE_PROVIDER=youtube and YOUTUBE_API_KEY for live channels.",
            404,
        )

    def search(self, filters: Discovery, *, reserve: Callable[[], None] | None = None) -> VideoPage:
        if reserve:
            reserve()  # Simulate one search call in the isolated fixture budget.
        elif self.shared:
            self.shared.fixture_search()
        s = self.data["snippet"]
        if (
            filters.channel_id
            and filters.channel_id != s["channelId"]
            and not filters.query
            and not filters.page_token
        ):
            raise ProviderError(
                f"YOUTUBE_PROVIDER=fixture only contains synthetic channel {s['channelId']} (@SyntheticResearchChannel). "
                "Set YOUTUBE_PROVIDER=youtube and YOUTUBE_API_KEY for live channels.",
                404,
            )
        published = datetime.fromisoformat(s["publishedAt"])
        text = " ".join(s.values()).casefold()
        if (
            filters.page_token
            or (filters.query and not all(w in text for w in filters.query.casefold().split()))
            or (filters.channel_id and filters.channel_id != s["channelId"])
            or (filters.published_after and published < filters.published_after)
            or (filters.published_before and published >= filters.published_before)
        ):
            return VideoPage(videos=[])
        return video_page({"items": [{"id": {"videoId": self.data["id"]}, "snippet": s}]})

    def metadata(self, video: str, *, fresh: bool = False) -> dict:
        if video_id(video) != self.data["id"]:
            raise ProviderError("Unknown fixture video", 404)
        return {"id": self.data["id"], "snippet": self.data["snippet"]}

    def comments(self, video: str, limit: int = 10, page_token: str | None = None) -> CommentPage:
        self.metadata(video)
        return CommentPage(
            comments=[]
            if page_token
            else [{"id": "fictional", "snippet": {"textDisplay": self.data["comment"]}}]
        )

    def tracks(self, video: str) -> list[Track]:
        self.metadata(video)
        return [Track(track_id="demo-en", language="en", name="Fictional English")]

    def captions(self, video: str, track_id: str) -> tuple[bytes, str]:
        if track_id != self.tracks(video)[0].track_id:
            raise ProviderError("Unknown fixture track", 404)
        return self.data["captions"].encode(), "en"
