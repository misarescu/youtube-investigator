"""Request checks shared by the local API and the remote MCP endpoint."""

import time
from collections import deque

from starlette.datastructures import Headers
from starlette.responses import Response
from starlette.types import ASGIApp, Message, Receive, Scope, Send

# Keep responses out of caches and out of other origins' documents.
PROTECT = (
    (b"cache-control", b"no-store"),
    (b"x-content-type-options", b"nosniff"),
    (b"cross-origin-resource-policy", b"same-origin"),
)


def from_another_site(headers: Headers) -> bool:
    """True when a browser sent the request on behalf of another site or page.

    Browsers add Origin to cross-origin and state-changing requests, and
    Sec-Fetch-Site to every request to a loopback address. Command-line and
    agent clients send neither. An address typed into the browser is "none".
    """
    return "origin" in headers or any(
        value not in ("same-origin", "none") for value in headers.getlist("sec-fetch-site")
    )


def protect(send: Send) -> Send:
    names = {name for name, _ in PROTECT}

    async def protected(message: Message) -> None:
        if message["type"] == "http.response.start":
            kept = [h for h in message.get("headers", ()) if h[0].lower() not in names]
            message = {**message, "headers": [*kept, *PROTECT]}
        await send(message)

    return protected


class LocalOnly:
    """Refuse requests a web page could cause.

    The local API has no credentials, so a cross-site request would otherwise
    spend provider quota or probe the index. The Host name is checked by
    TrustedHostMiddleware inside this layer.
    """

    def __init__(self, app: ASGIApp):
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            return await self.app(scope, receive, send)
        headers = Headers(scope=scope)
        if len(headers.getlist("host")) != 1:
            await Response(status_code=400)(scope, receive, protect(send))
        elif from_another_site(headers):
            await Response(status_code=403)(scope, receive, protect(send))
        else:
            await self.app(scope, receive, protect(send))


class Window:
    """Rolling one-minute count of requests for one caller."""

    def __init__(self, limit: int):
        self.limit = limit
        self.times: deque[float] = deque()

    def admit(self) -> bool:
        now = time.monotonic()
        while self.times and now - self.times[0] >= 60:
            self.times.popleft()
        if len(self.times) >= self.limit:
            return False
        self.times.append(now)
        return True
