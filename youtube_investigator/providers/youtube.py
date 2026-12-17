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
    ChannelId,
    ChannelRef,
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
from .shared import Shared

log = logging.getLogger(__name__)
BASE = "https://www.googleapis.com/youtube/v3/"
INVALID = "YouTube returned malformed data"


# Seconds allowed for one provider response, start to finish.
TIMEOUT = 15
# Longest wait a provider response may impose. The cooldown is shared by every
# actor on the workspace, so one response must not close the provider for longer.
MAX_RETRY_SECONDS = 86_400


def retry_seconds(value: str) -> int:
    if value.isascii() and value.isdigit() and len(value) <= 9:
        return min(MAX_RETRY_SECONDS, max(1, int(value)))
    try:
        when = parsedate_to_datetime(value)
        if when.tzinfo is None:
            when = when.replace(tzinfo=UTC)
        return min(MAX_RETRY_SECONDS, max(1, math.ceil(when.timestamp() - time.time())))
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


def _decode(data: bytes, *, allow_missing_items: bool = False) -> dict:
    try:
        result = json.loads(data)
        if not isinstance(result, dict):
            raise ProviderError(INVALID)
        items = result.get("items")
        if items is None and allow_missing_items and isinstance(result.get("pageInfo"), dict):
            result["items"] = []
        elif not isinstance(items, list):
            raise ProviderError(INVALID)
        return result
    except (ValueError, RecursionError):
        raise ProviderError(INVALID) from None


def _metadata(data: dict, video: str) -> dict:
    if not data["items"]:
        raise ProviderError("Video unavailable or private", 404)
    item = data["items"][0]
    if (
        not isinstance(item, dict)
        or item.get("id") != video
        or not isinstance(item.get("snippet"), dict)
    ):
        raise ProviderError(INVALID)
    return item


def _comments(data: dict) -> CommentPage:
    try:
        comments = [item["snippet"]["topLevelComment"] for item in data["items"]]
        return CommentPage(comments=comments, next_page_token=data.get("nextPageToken"))
    except (KeyError, TypeError, ValueError):
        raise ProviderError(INVALID) from None


def _channel_id(data: dict) -> str:
    if not data["items"]:
        raise ProviderError("Channel handle not found", 404)
    item = data["items"][0]
    if not isinstance(item, dict) or not isinstance(item.get("id"), str):
        raise ProviderError(INVALID)
    try:
        return TypeAdapter(ChannelId).validate_python(item["id"])
    except ValueError:
        raise ProviderError(INVALID) from None


class YouTube:
    def __init__(self, settings: Settings, transport: httpx.BaseTransport | None = None):
        self.settings = settings
        self.shared: Shared | None = None
        self.transport = transport
        self.lock = threading.Lock()
        self.requests: deque[float] = deque()
        self.cooldown = 0.0
        self.cache_epoch: Callable[[], int] = lambda: 0
        self.generation = 0
        self.cache: OrderedDict[tuple, tuple[float, bytes]] = OrderedDict()

    def clear_cache(self) -> None:
        if self.shared:
            self.shared.clear()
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
        headers = (
            {"Authorization": "Bearer " + secret.get_secret_value()}
            if oauth
            else {"X-Goog-Api-Key": secret.get_secret_value()}
        )
        if self.shared:

            def download() -> bytes:
                body = self._download(resource, params, headers, oauth)
                if not oauth:
                    result = _decode(body, allow_missing_items=resource == "channels")
                    if resource == "search":
                        video_page(result)
                    elif resource == "videos":
                        _metadata(result, params["id"])
                    elif resource == "channels":
                        _channel_id(result)
                    else:
                        _comments(result)
                    for credential in (
                        self.settings.youtube_api_key,
                        self.settings.youtube_oauth_token,
                    ):
                        if credential and credential.get_secret_value().encode() in body:
                            raise ProviderError(INVALID)
                return body

            return self.shared.request(
                resource, params, download, oauth=oauth, reserve=reserve, fresh=fresh
            )
        key = (resource, tuple(sorted(params.items())))
        cached = self._reserve(key, not oauth and not fresh, reserve)
        if cached is not None:
            return cached
        return self._download(resource, params, headers, oauth)

    def _download(self, resource: str, params: dict, headers: dict, oauth: bool) -> bytes:
        cap = self.settings.max_transcript_bytes if oauth else 2 * 1024**2
        # The client timeout restarts with every chunk. This one covers the whole response.
        deadline = time.monotonic() + TIMEOUT
        # Ask for an uncompressed body so the byte limit counts what the network delivered.
        headers = {**headers, "Accept-Encoding": "identity"}
        try:
            with (
                httpx.Client(
                    timeout=TIMEOUT,
                    follow_redirects=False,
                    trust_env=False,
                    transport=self.transport,
                ) as client,
                client.stream("GET", BASE + resource, params=params, headers=headers) as response,
            ):
                body = bytearray()
                for chunk in response.iter_bytes(65536):
                    if len(body) + len(chunk) > cap:
                        raise ProviderError("YouTube response exceeds byte limit")
                    if time.monotonic() > deadline:
                        raise ProviderError("YouTube network request failed")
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
        if resource not in {"search", "videos", "commentThreads", "captions", "channels"}:
            raise ValueError("Unsupported YouTube resource")
        if self.shared:
            return _decode(
                self._request(
                    resource, params, oauth=resource == "captions", reserve=reserve, fresh=fresh
                ),
                allow_missing_items=resource == "channels",
            )
        epoch = self.cache_epoch()
        with self.lock:
            if self.generation != epoch:
                self.cache.clear()
                self.generation = epoch
        data = self._request(
            resource, params, oauth=resource == "captions", reserve=reserve, fresh=fresh
        )
        result = _decode(data, allow_missing_items=resource == "channels")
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

    def resolve_channel(self, channel: str) -> str:
        ref = TypeAdapter(ChannelRef).validate_python(channel)
        if ref.startswith("UC"):
            return ref
        return _channel_id(self.api("channels", part="id", forHandle=ref))

    def search(self, filters: Discovery, *, reserve: Callable[[], None] | None = None) -> VideoPage:
        return video_page(self.api("search", reserve=reserve, **parameters(filters)))

    def metadata(self, video: str, *, fresh: bool = False) -> dict:
        v = video_id(video)
        return _metadata(
            self.api("videos", fresh=fresh, part="snippet,contentDetails,statistics", id=v), v
        )

    def comments(self, video: str, limit: int = 10, page_token: str | None = None) -> CommentPage:
        params = {
            "part": "snippet",
            "videoId": video_id(video),
            "maxResults": TypeAdapter(PageSize).validate_python(limit),
            "textFormat": "plainText",
        }
        if page_token:
            params["pageToken"] = TypeAdapter(PageToken).validate_python(page_token)
        return _comments(self.api("commentThreads", **params))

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
