"""Opt-in Streamable HTTP MCP for one operator-owned workspace."""

import hashlib
import hmac
import logging
import re
from contextlib import AsyncExitStack, asynccontextmanager, closing
from pathlib import Path
from typing import Literal, Self

import uvicorn
from mcp.server.transport_security import TransportSecuritySettings
from pydantic import BaseModel, ConfigDict, Field, model_validator
from pydantic_settings import SettingsError
from starlette.datastructures import Headers
from starlette.responses import Response
from starlette.routing import Route, Router
from starlette.types import ASGIApp, Receive, Scope, Send

from .config import Settings, configure_logging
from .ingestion import Investigator
from .mcp_server import create_server
from .readers import readers
from .web import Window, from_another_site, protect

HOST = "127.0.0.1"
Role = Literal["reader", "investigator", "worker", "reviewer", "administrator"]
READ = {
    "findings",
    "research_results",
    "find_evidence",
    "get_evidence",
    "get_context",
    "get_transcript",
    "list_languages",
    "list_sources",
    "get_source",
    "semantic_search",
}
TOOLS: dict[Role, set[str]] = {
    "reader": READ,
    "investigator": READ | {"investigate", "list_caption_tracks", "analyze", "submit_finding"},
    "worker": READ | {"coordinate"},
    "reviewer": READ | {"review_finding", "audit_citations", "export_evidence"},
    "administrator": READ
    | {"coordinate", "events", "audit_citations", "export_evidence", "diagnostics"},
}


class Actor(BaseModel):
    model_config = ConfigDict(extra="forbid", frozen=True, hide_input_in_errors=True)
    name: str = Field(pattern=r"^[a-zA-Z0-9_.@-]{1,128}$")
    role: Role
    requests_per_minute: int = Field(120, ge=1, le=10000)
    sha256: str = Field(pattern=r"^[a-f0-9]{64}$", repr=False)


class RemoteSettings(Settings):
    evidence_db: Path = Field(...)
    remote_wal: bool = False
    remote_port: int = Field(8765, ge=1024, le=65535)
    reader_pool_size: int = Field(8, ge=1, le=32)
    # Below the 15-second write wait, so one read cannot time out another caller's write.
    read_timeout: int = Field(10, ge=1, le=3600)
    remote_actors: tuple[Actor, ...] = Field(min_length=1, max_length=128, repr=False)

    @model_validator(mode="after")
    def validate_workspace(self) -> Self:
        if not self.evidence_db.is_absolute():
            raise ValueError("Require an absolute workspace database path")
        names = {actor.name for actor in self.remote_actors}
        keys = {actor.sha256 for actor in self.remote_actors}
        if "local" in names or len(names) != len(self.remote_actors) or len(keys) != len(names):
            raise ValueError("Require unique remote identities and keys, excluding local")
        return self


# Largest JSON-RPC request body. No tool exposed to a remote role takes file content.
MAX_BODY_BYTES = 2 * 1024 * 1024


class _Caller:
    """One configured actor: its server, request window and calls in flight."""

    def __init__(self, app: ASGIApp, requests_per_minute: int, concurrency: int):
        self.app = app
        # Every authenticated request counts here, including ones the SDK rejects
        # before a tool runs. Tool calls keep their own audited limit.
        self.window = Window(4 * requests_per_minute + 60)
        self.concurrency = concurrency
        self.active = 0


class _Endpoint:
    def __init__(self, host: str, callers: dict[str, _Caller]):
        self.host = host
        self.callers = callers

    def authenticate(self, headers: Headers) -> _Caller | None:
        values = headers.getlist("authorization")
        if len(values) != 1:
            return None
        match = re.fullmatch(r"(?i:Bearer) ([a-zA-Z0-9_-]{43,128})", values[0])
        if not match:
            return None
        digest = hashlib.sha256(match[1].encode("ascii")).hexdigest()
        return next(
            (c for key, c in self.callers.items() if hmac.compare_digest(key, digest)), None
        )

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        headers = Headers(scope=scope)
        send = protect(send)
        if headers.getlist("host") != [self.host]:
            response = Response(status_code=421)
        elif from_another_site(headers) or scope["query_string"]:
            response = Response(status_code=403)
        elif (caller := self.authenticate(headers)) is None:
            response = Response(status_code=401, headers={"WWW-Authenticate": "Bearer"})
        elif scope["method"] != "POST":
            response = Response(status_code=405, headers={"Allow": "POST"})
        elif (
            not headers.get("content-length", "").isascii()
            or not headers.get("content-length", "").isdigit()
        ):
            response = Response(status_code=411)
        elif int(headers["content-length"]) > MAX_BODY_BYTES:
            response = Response(status_code=413)
        elif not caller.window.admit():
            response = Response(status_code=429, headers={"Retry-After": "60"})
        elif caller.active >= caller.concurrency:
            response = Response(status_code=429, headers={"Retry-After": "1"})
        else:
            clean = [(k, v) for k, v in scope["headers"] if k.lower() != b"authorization"]
            caller.active += 1
            try:
                return await caller.app({**scope, "headers": clean}, receive, send)
            finally:
                caller.active -= 1
        await response(scope, receive, send)


def create_app(settings: RemoteSettings) -> Router:
    host = f"{HOST}:{settings.remote_port}"
    callers = {}
    managers = []
    # One actor may hold at most half of the read connections at a time.
    concurrency = max(2, settings.reader_pool_size // 2)
    for actor in settings.remote_actors:
        config = settings.model_copy(
            update={
                "agent_name": actor.name,
                "import_root": None,
                "audio_archive_root": None,
                "audit_calls": True,
                "actor_requests_per_minute": actor.requests_per_minute,
            }
        )
        service = Investigator(config)
        if settings.remote_wal and not managers:
            with closing(service.store.connect()) as db:
                if db.execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
                    raise RuntimeError("Unable to enable remote workspace WAL")
        server = create_server(
            service,
            allowed=TOOLS[actor.role],
            stateless_http=True,
            json_response=True,
            transport_security=TransportSecuritySettings(allowed_hosts=[host]),
        )
        callers[actor.sha256] = _Caller(
            server.streamable_http_app(), actor.requests_per_minute, concurrency
        )
        managers.append(server.session_manager)

    @asynccontextmanager
    async def lifespan(_: Router):
        pool = readers(settings.evidence_db, size=settings.reader_pool_size)
        with pool.pooled():
            async with AsyncExitStack() as stack:
                for manager in managers:
                    await stack.enter_async_context(manager.run())
                yield

    return Router(
        routes=[Route("/mcp", _Endpoint(host, callers))], lifespan=lifespan, redirect_slashes=False
    )


def main() -> None:
    configure_logging()
    logging.getLogger("mcp").setLevel(logging.CRITICAL)
    try:
        settings = RemoteSettings()
    except (ValueError, SettingsError):
        raise SystemExit(
            "Invalid remote configuration. Check EVIDENCE_DB and REMOTE_ACTORS."
        ) from None
    uvicorn.run(
        create_app(settings),
        host=HOST,
        port=settings.remote_port,
        proxy_headers=False,
        access_log=False,
        ws="none",
        limit_concurrency=256,
    )


if __name__ == "__main__":
    main()
