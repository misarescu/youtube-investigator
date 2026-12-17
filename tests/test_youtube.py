import httpx
import pytest
from fastapi.testclient import TestClient

from youtube_investigator.api import create_app
from youtube_investigator.config import Settings
from youtube_investigator.ingestion import Investigator
from youtube_investigator.providers import Discovery, ProviderError
from youtube_investigator.providers.youtube import YouTube

V = "abcdefghijk"
CHANNEL = "UC" + "0" * 22
ITEM = {
    "id": {"videoId": V},
    "snippet": {
        "channelTitle": "demo",
        "channelId": CHANNEL,
        "publishedAt": "2025-03-01T00:00:00Z",
        "title": "fictional",
    },
}


def provider(handler, **options):
    return YouTube(Settings(youtube_api_key="test-key", **options), httpx.MockTransport(handler))


def test_discovery_pagination_dedupe_cache_and_request_limit():
    calls = []

    def handler(request):
        calls.append(request)
        assert request.url.host == "www.googleapis.com"
        assert request.headers["X-Goog-Api-Key"] == "test-key"
        assert "test-key" not in str(request.url)
        assert request.url.params["publishedAfter"] == "2025-01-01T00:00:00Z"
        assert request.url.params["publishedBefore"] == "2025-06-01T00:00:00Z"
        assert request.url.params["channelId"] == CHANNEL
        assert request.url.params["pageToken"] == "abc"
        return httpx.Response(200, json={"items": [ITEM, ITEM], "nextPageToken": "xyz"})

    yt = provider(handler, youtube_requests_per_minute=1)
    filters = Discovery(
        query="fiction",
        channel_id=CHANNEL,
        page_token="abc",
        published_after="2025-01-01T02:00:00+02:00",
        published_before="2025-06-01T00:00:00Z",
    )
    first = yt.search(filters)
    assert len(first.videos) == 1 and first.next_page_token == "xyz"
    assert yt.search(filters) == first
    with pytest.raises(ProviderError, match="Rate limited"):
        yt.metadata(V)
    assert len(calls) == 1


@pytest.mark.parametrize(
    ("status", "content", "expected"),
    [
        (403, b'{"error":"quotaExceeded"}', 429),
        (429, b"", 429),
        (403, b"private", 403),
        (404, b"", 404),
        (200, b"not JSON", 502),
        (200, b'{"items":[{}]}', 502),
        (200, b'{"items":[]}', 404),
        (503, b"secret", 502),
        (302, b"", 502),
    ],
)
def test_api_failure_maps_status_without_redirect_or_secret_leak(status, content, expected):
    calls = []

    def handler(request):
        calls.append(request)
        return httpx.Response(
            status,
            content=content,
            headers={"Location": "https://example.invalid", "Retry-After": "15"},
        )

    yt = provider(handler)
    with TestClient(create_app(Investigator(provider=yt)), base_url="http://127.0.0.1") as client:
        response = client.get("/metadata", params={"video": V})
        assert response.status_code == expected
        assert "test-key" not in response.text and "secret" not in response.text
        if expected == 429:
            assert response.headers["Retry-After"] == "15"
            assert client.get("/videos", params={"query": "demo"}).status_code == 429
    assert len(calls) == 1


def test_oauth_only_bound_track_and_no_cache():
    calls = []

    def handler(request):
        calls.append(request.url.path)
        assert request.headers["Authorization"] == "Bearer test-token"
        assert "X-Goog-Api-Key" not in request.headers
        if request.url.path.endswith("/captions"):
            return httpx.Response(
                200, json={"items": [{"id": "en1", "snippet": {"videoId": V, "language": "en"}}]}
            )
        assert request.url.path.endswith("/captions/en1")
        assert request.url.params["tfmt"] == "vtt"
        return httpx.Response(200, content=b"WEBVTT\n\n00:01.000 --> 00:02.000\nHello")

    yt = provider(handler, youtube_oauth_token="test-token")
    with pytest.raises(ProviderError, match="unavailable"):
        yt.captions(V, "other")
    with pytest.raises(ValueError):
        yt.captions(V, "../escape")
    app = Investigator(provider=yt)
    app.ingest(V, "authorized test", track_id="en1")
    assert app.store.search("hello")[0]["track_id"] == "en1"
    assert len(calls) == 3


def test_missing_credentials_and_network_failure():
    yt = YouTube(Settings())
    with pytest.raises(ProviderError, match="YOUTUBE_OAUTH_TOKEN"):
        yt.tracks(V)
    with pytest.raises(ProviderError, match="YOUTUBE_API_KEY"):
        yt.metadata(V)

    def timeout(request):
        raise httpx.ReadTimeout("sensitive URL")

    with pytest.raises(ProviderError, match="network request failed") as info:
        provider(timeout).metadata(V)
    assert "sensitive" not in str(info.value)


def test_comments():
    def handler(request):
        assert request.url.params["textFormat"] == "plainText"
        assert request.url.params["videoId"] == V
        return httpx.Response(
            200,
            json={
                "items": [
                    {
                        "snippet": {
                            "topLevelComment": {"id": "a", "snippet": {"textDisplay": "untrusted"}}
                        }
                    }
                ],
                "nextPageToken": "two",
            },
        )

    result = provider(handler).comments(V, 10)
    assert result.comments[0]["id"] == "a" and result.next_page_token == "two"


def test_api_validation_and_read_only_evidence(app):
    receipt = app.ingest(V, "fixture", track_id="demo-en")
    with TestClient(create_app(app), base_url="http://127.0.0.1") as client:
        for path in (
            "/videos",
            "/videos?query=x&limit=0",
            "/search?query=!",
            "/metadata?video=bad",
        ):
            assert client.get(path).status_code == 422
        assert client.post("/ingest").status_code == 404
        hit = client.get("/search?query=revenue").json()[0]
        assert hit["source_id"] == receipt.source_id
        assert client.get("/search?query=rev+absent&match=any&word_mode=prefix").json() == [hit]
        assert client.get(
            "/search",
            params={"query": "収益", "alternatives": ["venit", "evenu"], "word_mode": "substring"},
        ).json() == [hit]
        assert (
            client.get("/search", params={"query": "a", "alternatives": ["b"] * 30}).status_code
            == 422
        )
        assert client.get("/search?query=rev&match=invalid").status_code == 422
        for path in ("/search?query=absent", "/context?start=1&end=2"):
            assert client.get(path + "&source_id=" + "a" * 64).status_code == 404
            assert client.get(path + "&source_id=" + receipt.source_id).json() == []
        assert client.get("/evidence/" + hit["evidence_id"]).json() == hit
        assert client.get(
            "/context", params={"source_id": receipt.source_id, "start": 11, "end": 13}
        ).json() == [hit]


def test_permissioned_caption_smoke_over_mcp_with_synthetic_responses():
    import asyncio

    from mcp.shared.memory import create_connected_server_and_client_session

    from examples.caption_smoke import Target, verify
    from youtube_investigator.mcp_server import create_server

    calls = []

    def handler(request):
        endpoint = request.url.path.split("/")[-1]
        calls.append(endpoint)
        if endpoint == "search":
            return httpx.Response(200, json={"items": [ITEM], "nextPageToken": "more"})
        if endpoint == "videos":
            return httpx.Response(200, json={"items": [{**ITEM, "id": V}]})
        assert request.headers["Authorization"] == "Bearer synthetic"
        if endpoint == "captions":
            return httpx.Response(
                200,
                json={
                    "items": [
                        {"id": lang, "snippet": {"videoId": V, "language": lang}}
                        for lang in ("en", "ro")
                    ]
                },
            )
        assert endpoint == "ro"
        return httpx.Response(200, content="WEBVTT\n\n00:03.750 --> 00:04.500\nBună ziua".encode())

    app = Investigator(provider=provider(handler, youtube_oauth_token="synthetic"))
    target = Target(
        channel_id=CHANNEL, video_id=V, query="fictional", track_id="ro", language="ro", term="ziua"
    )

    async def workflow():
        async with create_connected_server_and_client_session(create_server(app)) as session:
            await verify(session, target, {"provider": "youtube"})

    asyncio.run(workflow())
    assert calls == ["search", "videos", "captions", "captions", "ro", "captions", "ro"]
    (hit,) = app.store.search("ziua")
    assert (hit["start"], hit["end"], hit["language"]) == (3.75, 4.5, "ro")


@pytest.mark.parametrize("failure", ["missing", "denied", "timeout"])
def test_failed_caption_import_leaves_no_evidence(failure):
    def handler(request):
        if request.url.path.endswith("/captions"):
            track = {"id": "ro", "snippet": {"videoId": V, "language": "ro"}}
            return httpx.Response(200, json={"items": [] if failure == "missing" else [track]})
        if failure == "timeout":
            raise httpx.ReadTimeout("private")
        return httpx.Response(403, content=b"private")

    app = Investigator(provider=provider(handler, youtube_oauth_token="synthetic"))
    with pytest.raises(ProviderError) as error:
        app.ingest(V, "synthetic", track_id="ro")
    assert error.value.status == {"missing": 404, "denied": 403, "timeout": 502}[failure]
    assert "private" not in str(error.value)
    assert app.store.search("private") == []


def test_disabled_comments():
    yt = provider(
        lambda _: httpx.Response(403, json={"error": {"errors": [{"reason": "commentsDisabled"}]}})
    )
    with pytest.raises(ProviderError, match="disabled comments") as error:
        yt.comments(V)
    assert error.value.status == 403


def test_channel_handle_resolution_and_fixture_channel_notice(app):
    from youtube_investigator.monitor import MonitorRequest, monitor
    from youtube_investigator.workflow import RunRequest, investigate

    calls = []

    def handler(request):
        calls.append((request.url.path.split("/")[-1], dict(request.url.params)))
        if request.url.path.endswith("/channels"):
            if request.url.params.get("forHandle") == "@ARTEtvDocumentare":
                return httpx.Response(200, json={"items": [{"id": CHANNEL}]})
            # Real YouTube Data API v3 omits "items" when forHandle has zero matches.
            return httpx.Response(
                200,
                json={
                    "kind": "youtube#channelListResponse",
                    "pageInfo": {"totalResults": 0, "resultsPerPage": 5},
                },
            )
        return httpx.Response(200, json={"items": [ITEM]})

    yt = provider(handler)
    assert yt.resolve_channel(CHANNEL) == CHANNEL
    assert not calls
    assert yt.resolve_channel("@ARTEtvDocumentare") == CHANNEL
    assert yt.resolve_channel("@ARTEtvDocumentare") == CHANNEL
    assert len(calls) == 1
    with pytest.raises(ProviderError, match="Channel handle not found") as err:
        yt.resolve_channel("@UnknownHandle")
    assert err.value.status == 404

    # @handle works in start_investigation, investigate, and monitor.
    live_app = Investigator(Settings(youtube_provider="youtube", youtube_api_key="test-key"), yt)
    plan = live_app.investigations.start(["europe"], channel_id="@ARTEtvDocumentare")
    assert plan.queries[0].filters.channel_id == CHANNEL
    run = investigate(
        live_app,
        RunRequest(
            discovery=["europe"],
            channel_id="@ARTEtvDocumentare",
            search={"query": "europe"},
        ),
    )
    assert run["state"] == "complete" and run["discovered"] == 1
    mon = monitor(live_app, MonitorRequest(action="create", channel_id="@ARTEtvDocumentare"))
    assert mon["state"] == "scheduled"
    ticked = monitor(live_app, MonitorRequest(action="tick", monitor_id=mon["monitor_id"]))
    assert ticked["observation"]["added"]["videos"] == [V]

    # Fixture provider resolves its synthetic handle and reports a clear error for live channels.
    assert app.provider.resolve_channel("@SyntheticResearchChannel") == CHANNEL
    assert (
        app.investigations.start(["revenue"], channel_id="@SyntheticResearchChannel")
        .queries[0]
        .filters.channel_id
        == CHANNEL
    )
    with pytest.raises(ProviderError, match="YOUTUBE_PROVIDER=fixture"):
        app.provider.resolve_channel("@ARTEtvDocumentare")
    with pytest.raises(ProviderError, match="YOUTUBE_PROVIDER=fixture"):
        app.provider.search(Discovery(channel_id="UC" + "1" * 22))
