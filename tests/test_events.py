import json
from contextlib import closing

import httpx
import pytest
from pydantic import HttpUrl, SecretStr

from youtube_investigator.config import Settings
from youtube_investigator.events import EventRequest, events, notify


def test_ordered_metadata_feed_and_trusted_delivery(app):
    store = app.store
    source = app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")
    request = EventRequest(limit=1)
    first = events(store, request)
    assert first["items"][0]["kind"] == "source_added"
    assert first["items"][0]["resource"] == source.source_id
    app.sources.delete(source.source_id, True)
    removed = events(store, EventRequest(after=first["cursor"]))
    assert [item["kind"] for item in removed["items"]] == ["source_removed"]
    with pytest.raises(ValueError, match="Configure"):
        notify(store, request)
    for endpoint in (
        "http://example.org",
        "https://user@example.org",
        "https://example.org/?token=test",
    ):
        with pytest.raises(ValueError):
            Settings(notification_url=endpoint)
    app.settings.notification_url = HttpUrl("https://example.org/events")
    app.settings.notification_token = SecretStr("offline-test")

    def sent(message):
        assert str(message.url) == "https://example.org/events"
        assert message.headers["Authorization"] == "Bearer offline-test"
        assert json.loads(message.content) == first
        assert b"fixture" not in message.content
        return httpx.Response(204)

    assert notify(store, request, httpx.MockTransport(sent)) == {
        "cursor": first["cursor"],
        "count": 1,
    }
    with pytest.raises(ValueError, match="rejected"):
        notify(
            store,
            request,
            httpx.MockTransport(
                lambda req: httpx.Response(301, headers={"Location": "https://example.net"})
            ),
        )
    with closing(store.connect()) as db, db:
        db.execute("UPDATE feed_state SET floor=?", (removed["cursor"],))
    with pytest.raises(ValueError, match="expired"):
        events(store, EventRequest(after=first["cursor"]))
