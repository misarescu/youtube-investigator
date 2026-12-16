"""Compatibility imports for v0.1 callers. New code should use youtube_investigator."""

from youtube_investigator.config import Settings
from youtube_investigator.evidence import video_id
from youtube_investigator.providers import Discovery
from youtube_investigator.providers.youtube import YouTube, parameters, video_page
from youtube_investigator.storage import Store

__all__ = ["Store", "api", "get_metadata", "search_videos", "video_id"]


def api(resource, **params):
    return YouTube(Settings()).api(resource, **params)


def search_videos(query, limit=10, published_after=None, page_token=None):
    filters = Discovery(
        query=query, limit=limit, published_after=published_after, page_token=page_token
    )
    return video_page(api("search", **parameters(filters))).model_dump()


def get_metadata(video):
    items = api("videos", part="snippet,contentDetails,statistics", id=video_id(video))["items"]
    return items[0] if items else None
