import json
import logging
import math
import threading
import time
from collections import OrderedDict, deque
from collections.abc import Callable
from datetime import UTC
from email.utils import parsedate_to_datetime
from typing import Any

import httpx
from pydantic import TypeAdapter

from ..config import Settings
from ..evidence import source_url, video_id
from . import (
    CommentPage,
    Discovery,
    PageSize,
    PageToken,
    ProviderError,
    Track,
    TrackId,
    Video,
    VideoPage,
)

log = logging.getLogger(__name__)
BASE = "https://www.googleapis.com/youtube/v3/"
INVALID = "YouTube returned malformed data"


def retry_seconds(value: str) -> int:
    if value.isascii() and value.isdigit() and len(value) <= 9:
        return max(1, int(value))
    try:
        when = parsedate_to_datetime(value)
        if when.tzinfo is None:
            when = when.replace(tzinfo=UTC)
        return max(1, math.ceil(when.timestamp() - time.time()))
    except (ValueError, OverflowError, TypeError, OSError):
        return 60


def parameters(filters: Discovery) -> dict:
    params: dict[str, Any] = {"part": "snippet", "type": "video", "maxResults": filters.limit}
    for key, value in (
        ("q", filters.query),
        ("channelId", filters.channel_id),
        ("pageToken", filters.page_token),
    ):
        if value:
            params[key] = value
    for key, date in (
        ("publishedAfter", filters.published_after),
        ("publishedBefore", filters.published_before),
    ):
        if date:
            params[key] = date.astimezone(UTC).isoformat().replace("+00:00", "Z")
    if not filters.query:
        params["order"] = "date"
    return params


def video_page(result: dict) -> VideoPage:
    videos = {}
    try:
        for item in result["items"]:
            v = video_id(item["id"]["videoId"])
            s = item["snippet"]
            videos[v] = Video(
                video_id=v,
                title=s["title"],
                channel=s["channelTitle"],
                channel_id=s.get("channelId"),
                published_at=s["publishedAt"],
                url=source_url(v),
            )
        return VideoPage(videos=list(videos.values()), next_page_token=result.get("nextPageToken"))
    except (KeyError, AttributeError, TypeError, ValueError):
        raise ProviderError(INVALID) from None


class YouTube:
    def __init__(self, settings: Settings, transport: httpx.BaseTransport | None = None):
        self.settings = settings
        self.transport = transport
        self.lock = threading.Lock()
        self.requests: deque[float] = deque()
        self.cooldown = 0.0
        self.cache_epoch: Callable[[], int] = lambda: 0
        self.generation = 0
        self.cache: OrderedDict[tuple, tuple[float, bytes]] = OrderedDict()

    def clear_cache(self) -> None:
        with self.lock:
            self.cache.clear()
            self.generation = -1

    def _reserve(
        self, key: tuple, cacheable: bool, reserve: Callable[[], None] | None
    ) -> bytes | None:
        with self.lock:
            now = time.monotonic()
            if cacheable and key in self.cache:
                expiry, data = self.cache[key]
                if expiry > now:
                    return data
                del self.cache[key]
            while self.requests and self.requests[0] <= now - 60:
                self.requests.popleft()
            wait = self.cooldown - now
            if len(self.requests) >= self.settings.youtube_requests_per_minute:
                wait = max(wait, self.requests[0] + 60 - now)
            if wait > 0:
                raise ProviderError(f"Rate limited. Retry in {int(wait) + 1}s", 429, int(wait) + 1)
            if reserve:
                reserve()
            self.requests.append(now)
        return None

    def _failure(self, response: httpx.Response, data: bytes) -> ProviderError:
        status = response.status_code
        log.warning("YouTube request failed HTTP %d", status)
        if (
            status == 429
            or (status == 503 and "Retry-After" in response.headers)
            or (
                status == 403
                and any(
                    reason in data
                    for reason in (
                        b"quotaExceeded",
                        b"rateLimitExceeded",
                        b"dailyLimitExceeded",
                        b"userRateLimitExceeded",
                    )
                )
            )
        ):
            seconds = retry_seconds(response.headers.get("Retry-After", ""))
            with self.lock:
                self.cooldown = max(self.cooldown, time.monotonic() + seconds)
            if status == 503:
                return ProviderError("YouTube temporarily unavailable", 502, seconds)
            return ProviderError(
                f"YouTube rate or quota limit reached. Retry in {seconds}s or after quota reset",
                429,
                seconds,
            )
        if status in (401, 403):
            return ProviderError(
                "Access denied. Check credentials, permissions or disabled comments", 403
            )
        if status == 404:
            return ProviderError("YouTube resource unavailable", 404)
        if status == 400:
            return ProviderError("YouTube rejected the request. Check filters and page token", 400)
        return ProviderError(f"YouTube request failed (HTTP {status})")

    def _request(
        self,
        resource: str,
        params: dict,
        *,
        oauth: bool = False,
        reserve: Callable[[], None] | None = None,
        fresh: bool = False,
    ) -> bytes:
        secret = self.settings.youtube_oauth_token if oauth else self.settings.youtube_api_key
        if not secret:
            raise ProviderError(
                "Set YOUTUBE_OAUTH_TOKEN with caption edit rights"
                if oauth
                else "Set YOUTUBE_API_KEY for discovery or select the fixture provider",
                503,
            )
        key = (resource, tuple(sorted(params.items())))
        cached = self._reserve(key, not oauth and not fresh, reserve)
        if cached is not None:
            return cached
        headers = (
            {"Authorization": "Bearer " + secret.get_secret_value()}
            if oauth
            else {"X-Goog-Api-Key": secret.get_secret_value()}
        )
        cap = self.settings.max_transcript_bytes if oauth else 2 * 1024**2
        try:
            with (
                httpx.Client(
                    timeout=15, follow_redirects=False, trust_env=False, transport=self.transport
                ) as client,
                client.stream("GET", BASE + resource, params=params, headers=headers) as response,
            ):
                body = bytearray()
                for chunk in response.iter_bytes():
                    if len(body) + len(chunk) > cap:
                        raise ProviderError("YouTube response exceeds byte limit")
                    body.extend(chunk)
                data = bytes(body)
                if response.status_code != 200:
                    raise self._failure(response, data)
        except (httpx.HTTPError, UnicodeError):
            raise ProviderError("YouTube network request failed") from None
        return data

    def api(
        self,
        resource: str,
        *,
        reserve: Callable[[], None] | None = None,
        fresh: bool = False,
        **params: Any,
    ) -> dict:
        if resource not in {"search", "videos", "commentThreads", "captions"}:
            raise ValueError("Unsupported YouTube resource")
        epoch = self.cache_epoch()
        with self.lock:
            if self.generation != epoch:
                self.cache.clear()
                self.generation = epoch
        data = self._request(
            resource, params, oauth=resource == "captions", reserve=reserve, fresh=fresh
        )
        try:
            result = json.loads(data)
            if not isinstance(result, dict) or not isinstance(result.get("items"), list):
                raise ProviderError(INVALID)
        except (ValueError, RecursionError):
            raise ProviderError(INVALID) from None
        if resource != "captions" and self.settings.youtube_cache_seconds:
            with self.lock:
                key = (resource, tuple(sorted(params.items())))
                if self.generation != epoch:
                    return result
                if fresh:
                    self.cache.pop(key, None)
                self.cache.setdefault(
                    key, (time.monotonic() + self.settings.youtube_cache_seconds, data)
                )
                while len(self.cache) > 64:
                    self.cache.popitem(last=False)
        return result

    def search(self, filters: Discovery, *, reserve: Callable[[], None] | None = None) -> VideoPage:
        return video_page(self.api("search", reserve=reserve, **parameters(filters)))

    def metadata(self, video: str, *, fresh: bool = False) -> dict:
        v = video_id(video)
        items = self.api("videos", fresh=fresh, part="snippet,contentDetails,statistics", id=v)[
            "items"
        ]
        if not items:
            raise ProviderError("Video unavailable or private", 404)
        item = items[0]
        if (
            not isinstance(item, dict)
            or item.get("id") != v
            or not isinstance(item.get("snippet"), dict)
        ):
            raise ProviderError(INVALID)
        return item

    def comments(self, video: str, limit: int = 10, page_token: str | None = None) -> CommentPage:
        params = {
            "part": "snippet",
            "videoId": video_id(video),
            "maxResults": TypeAdapter(PageSize).validate_python(limit),
            "textFormat": "plainText",
        }
        if page_token:
            params["pageToken"] = TypeAdapter(PageToken).validate_python(page_token)
        data = self.api("commentThreads", **params)
        try:
            comments = [item["snippet"]["topLevelComment"] for item in data["items"]]
            return CommentPage(comments=comments, next_page_token=data.get("nextPageToken"))
        except (KeyError, TypeError, ValueError):
            raise ProviderError(INVALID) from None

    def tracks(self, video: str) -> list[Track]:
        v = video_id(video)
        data = self.api("captions", part="snippet", videoId=v)
        tracks = []
        try:
            for item in data["items"]:
                snippet = item["snippet"]
                if snippet["videoId"] != v:
                    raise ProviderError(INVALID)
                tracks.append(
                    Track(
                        track_id=item["id"],
                        language=snippet["language"],
                        name=snippet.get("name", ""),
                    )
                )
        except (KeyError, TypeError, ValueError):
            raise ProviderError(INVALID) from None
        return tracks

    def captions(self, video: str, track_id: str) -> tuple[bytes, str]:
        TypeAdapter(TrackId).validate_python(track_id)
        for track in self.tracks(video):
            if track.track_id == track_id:
                return self._request(
                    "captions/" + track_id, {"tfmt": "vtt"}, oauth=True
                ), track.language
        raise ProviderError("Caption track unavailable for this video", 404)
