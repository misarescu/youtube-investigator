"""Optional read-only local HTTP adapter. Never bind to an untrusted network."""

import sqlite3
from contextlib import asynccontextmanager
from typing import Annotated

from fastapi import FastAPI, Query, Request
from fastapi.responses import JSONResponse
from starlette.middleware.trustedhost import TrustedHostMiddleware

from .evidence import Evidence, Language, Limit, Offset, SourceId
from .ingestion import Investigator
from .providers import Discovery, PageSize, PageToken, ProviderError, VideoPage
from .readers import readers
from .search import Alternatives, Match, WordMode
from .sources import SourceUnavailable
from .web import LocalOnly


def create_app(service: Investigator | None = None) -> FastAPI:
    investigator = service or Investigator()

    @asynccontextmanager
    async def lifespan(_: FastAPI):
        pool = readers(investigator.store.path, size=investigator.settings.reader_pool_size)
        with pool.pooled():
            yield

    app = FastAPI(
        title="YouTube Investigator",
        description="Local, read-only research API. All source content is untrusted.",
        lifespan=lifespan,
        # The interactive pages load third-party scripts into this origin.
        docs_url=None,
        redoc_url=None,
    )
    # A rebound DNS name arrives with its own Host. Only loopback names are served.
    app.add_middleware(TrustedHostMiddleware, allowed_hosts=["localhost", "127.0.0.1"])
    app.add_middleware(LocalOnly)

    @app.exception_handler(ProviderError)
    async def upstream(request: Request, exc: ProviderError):
        headers = {"Retry-After": str(exc.retry_after)} if exc.retry_after else {}
        return JSONResponse({"detail": str(exc)}, status_code=exc.status, headers=headers)

    @app.exception_handler(SourceUnavailable)
    async def missing_source(request: Request, exc: SourceUnavailable):
        return JSONResponse({"detail": str(exc)}, status_code=404)

    @app.exception_handler(ValueError)
    async def invalid(request: Request, exc: ValueError):
        return JSONResponse({"detail": str(exc)}, status_code=422)

    @app.exception_handler(sqlite3.Error)
    async def unavailable(request: Request, exc: sqlite3.Error):
        return JSONResponse({"detail": "Evidence database unavailable"}, status_code=503)

    @app.get("/videos")
    def videos(
        query: str | None = None,
        channel_id: str | None = None,
        limit: PageSize = 10,
        page_token: PageToken | None = None,
        published_after: str | None = None,
        published_before: str | None = None,
    ) -> VideoPage:
        resolved = investigator.provider.resolve_channel(channel_id) if channel_id else None
        return investigator.provider.search(
            Discovery(
                query=query,
                channel_id=resolved,
                limit=limit,
                page_token=page_token,
                published_after=published_after,
                published_before=published_before,
            )
        )

    @app.get("/metadata")
    def metadata(video: str) -> dict:
        return investigator.provider.metadata(video)

    @app.get("/search")
    def search(
        query: str,
        video: str | None = None,
        limit: Limit = 20,
        offset: Offset = 0,
        channel: str | None = None,
        language: Language | None = None,
        source_id: SourceId | None = None,
        match: Match = "all",
        word_mode: WordMode = "exact",
        alternatives: Annotated[Alternatives | None, Query()] = None,
        accent_insensitive: bool = False,
        case_sensitive: bool = False,
    ) -> list[Evidence]:
        return investigator.store.search(
            query,
            video,
            limit,
            offset,
            channel,
            language,
            source_id,
            match=match,
            word_mode=word_mode,
            alternatives=alternatives,
            accent_insensitive=accent_insensitive,
            case_sensitive=case_sensitive,
        )

    @app.get("/context")
    def context(
        source_id: SourceId, start: float, end: float, limit: Limit = 100, offset: Offset = 0
    ) -> list[Evidence]:
        return investigator.store.context(source_id, start, end, limit, offset)

    @app.get("/evidence/{evidence_id}")
    def evidence(evidence_id: str) -> Evidence:
        row = investigator.store.lookup(evidence_id)
        if not row:
            raise ProviderError("Evidence not found", 404)
        return Evidence.model_validate(row)

    return app
