"""Cooperative, bounded discovery and caption runs within one trusted workspace."""

import json
import time
from contextlib import closing, contextmanager
from typing import Annotated
from uuid import uuid4

from pydantic import AwareDatetime, BaseModel, ConfigDict, Field, model_validator

from . import sources as source_store
from .evidence import Origin
from .ingestion import Investigator
from .investigations import Budget, InvestigationId, Queries
from .providers import ChannelRef, Discovery, PageSize, ProviderError, TrackId
from .results import ResultRequest, research_results
from .search import search_clause
from .storage import Store

SCHEMA = (
    """CREATE TABLE runs(
        id TEXT PRIMARY KEY REFERENCES investigations(id) ON DELETE CASCADE,
        actor TEXT NOT NULL, plan TEXT NOT NULL, lease TEXT, until REAL NOT NULL DEFAULT 0,
        progress TEXT NOT NULL DEFAULT '{}', cancelled INTEGER NOT NULL DEFAULT 0)""",
    "CREATE INDEX active_runs ON runs(until)",
)


class RunRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    search: ResultRequest | None = None
    discovery: Queries | None = None
    channel_id: ChannelRef | None = None
    published_after: AwareDatetime | None = None
    published_before: AwareDatetime | None = None
    daily_budget: Budget = 10
    page_size: PageSize = 10
    max_videos: int = Field(20, ge=1, le=100)
    authorized_tracks: dict[Annotated[str, Field(pattern=r"^[a-zA-Z0-9_-]{11}$")], TrackId] = Field(
        default_factory=dict, max_length=100
    )
    origin: Origin | None = None
    run_id: InvestigationId | None = None
    cancel: bool = False
    steps: int = Field(5, ge=1, le=20)
    seconds: int = Field(30, ge=1, le=120)

    @model_validator(mode="after")
    def check(self):
        if self.run_id:
            if self.model_fields_set - {"run_id", "cancel", "steps", "seconds"}:
                raise ValueError("A resumed run uses its original plan")
            return self
        if self.cancel or not self.search or not self.search.query or self.search.other_id:
            raise ValueError("Start with a search query, or supply run_id to resume or cancel")
        search_clause(
            self.search.query,
            self.search.video,
            self.search.channel,
            self.search.language,
            self.search.source_id,
            self.search.match,
            self.search.word_mode,
            self.search.alternatives,
            accent_insensitive=self.search.accent_insensitive,
            case_sensitive=self.search.case_sensitive,
        )
        if self.discovery:
            Discovery(
                query=self.discovery[0],
                channel_id=self.channel_id
                if (self.channel_id and self.channel_id.startswith("UC"))
                else None,
                published_before=self.published_before,
                published_after=self.published_after,
            )
        elif (
            self.authorized_tracks
            or self.channel_id
            or self.published_after
            or self.published_before
        ):
            raise ValueError("Discovery filters and caption imports require discovery queries")
        if bool(self.authorized_tracks) != bool(self.origin):
            raise ValueError("Supply exact authorized video-to-track mappings and origin together")
        return self


@contextmanager
def _claim(store: Store, key: str, actor: str, lease: str):
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        now = time.time()
        row = db.execute(
            "SELECT * FROM runs WHERE id=? AND actor=? AND cancelled=0", (key, actor)
        ).fetchone()
        if not row:
            raise ValueError("Run unavailable or cancelled")
        count = db.execute("SELECT count(*) FROM runs WHERE until>?", (now,)).fetchone()[0]
        if row["until"] > now or count >= store.settings.max_active_runs:
            raise ValueError(f"Run busy or workspace at capacity; resume run_id={key} later")
        db.execute("UPDATE runs SET lease=?,until=? WHERE id=?", (lease, now + 300, key))
    try:
        yield RunRequest.model_validate_json(row["plan"]), json.loads(row["progress"])
    finally:
        with closing(store.connect()) as db, db:
            db.execute("UPDATE runs SET lease=NULL,until=0 WHERE id=? AND lease=?", (key, lease))


def _checkpoint(store: Store, key: str, lease: str, progress: dict):
    with closing(store.connect()) as db, db:
        changed = db.execute(
            """UPDATE runs SET progress=? WHERE id=? AND lease=? AND until>? AND cancelled=0""",
            (json.dumps(progress), key, lease, time.time()),
        )
        if not changed.rowcount:
            raise ValueError("Run cancelled or lease expired")


def _local_videos(store: Store, search: ResultRequest) -> list[str]:
    conditions = [source_store.ACTIVE]
    params: list[object] = []
    for field, value in (
        ("s.video", search.video),
        ("s.id", search.source_id),
        ("s.channel", search.channel),
    ):
        if value is not None:
            conditions.append(f"{field}=?")
            params.append(value)
    with closing(store.connect()) as db:
        stamp = source_store.read_snapshot(db, search.source_id)
        rows = db.execute(
            "SELECT DISTINCT s.video FROM sources s WHERE "
            + " AND ".join(conditions)
            + " ORDER BY s.video",
            [stamp, *params],
        ).fetchall()
    return [row[0] for row in rows]


def investigate(app: Investigator, request: RunRequest) -> dict:
    store = app.store
    actor = app.settings.agent_name
    key = request.run_id
    if not key:
        if not request.discovery:
            key = uuid4().hex
            with closing(store.connect()) as db, db:
                db.execute("BEGIN IMMEDIATE")
                db.execute(
                    """INSERT INTO investigations(id,provider,created,budget,day,spent,state)
                    VALUES(?,?,?,?,?,?,?)""",
                    (key, "local", int(time.time()), 0, "", 0, "complete"),
                )
                db.execute(
                    "INSERT INTO runs(id,actor,plan) VALUES(?,?,?)",
                    (key, actor, request.model_dump_json()),
                )
        else:
            initial = app.investigations.start(
                request.discovery,
                request.daily_budget,
                request.page_size,
                request.channel_id,
                request.published_after,
                request.published_before,
            )
            key = initial.investigation_id
            with closing(store.connect()) as db, db:
                db.execute(
                    "INSERT INTO runs(id,actor,plan) VALUES(?,?,?)",
                    (key, actor, request.model_dump_json()),
                )
    if request.cancel:
        with closing(store.connect()) as db, db:
            if not db.execute(
                "UPDATE runs SET cancelled=1,until=0,lease=NULL WHERE id=? AND actor=?",
                (key, actor),
            ).rowcount:
                raise ValueError("Run unavailable")
        return {"run_id": key, "state": "cancelled"}
    lease = uuid4().hex
    with _claim(store, key, actor, lease) as (plan, progress):
        if not plan.discovery:
            all_videos = _local_videos(store, plan.search)
            accessible = all_videos[: plan.max_videos]
            matching = (
                app.sources.indexed_videos(accessible, plan.search.language)
                if plan.search.language
                else accessible
            )
            untranslated = [video for video in accessible if video not in matching]
            not_examined = len(all_videos) - len(accessible)
            results = research_results(store, plan.search, reuse_set_id=progress.get("set_id"))
            if results.get("set_id") and results["set_id"] != progress.get("set_id"):
                progress["set_id"] = results["set_id"]
                _checkpoint(store, key, lease, progress)
            return {
                "run_id": key,
                "state": "complete",
                "scope": "local_index",
                "results": results,
                "coverage": {
                    "indexed": len(all_videos),
                    "accessible": accessible,
                    "inaccessible": [],
                    "not_attempted": [],
                    "untranslated": untranslated,
                    "requested_language": plan.search.language,
                    "unindexed": [],
                    "failed": {},
                    "not_examined": not_examined,
                    "translation": "not_attempted",
                },
                "incomplete": bool(untranslated or not_examined or results["truncated"]),
            }
        deadline = time.monotonic() + request.seconds
        remaining = request.steps
        status = app.investigations.status(key, limit=plan.max_videos)
        while (
            status.state in {"ready", "provider_error", "access_denied"}
            and remaining
            and time.monotonic() < deadline
        ):
            _checkpoint(store, key, lease, progress)
            status = app.investigations.resume(key)
            remaining -= 1
            if status.state != "ready":
                break
        output = {
            "run_id": key,
            "state": status.state,
            "discovered": status.total_videos,
            "spent": status.spent,
            "budget_limited": status.state == "budget_exhausted",
            "retry_after": status.retry_after,
        }
        if status.state != "complete":
            return {**output, "message": status.message, "incomplete": True}
        status = app.investigations.status(key, limit=plan.max_videos)
        videos = [item.video_id for item in status.videos]
        for video in videos:
            if video in progress:
                continue
            if video in plan.authorized_tracks:
                if not remaining or time.monotonic() >= deadline:
                    return {
                        **output,
                        "state": "ready",
                        "processed": len(progress),
                        "incomplete": True,
                    }
                _checkpoint(store, key, lease, progress)
                remaining -= 1
                try:
                    app.ingest(video, plan.origin, track_id=plan.authorized_tracks[video])
                except ProviderError as error:
                    if error.retry_after:
                        return {
                            **output,
                            "state": "cooldown",
                            "incomplete": True,
                            "retry_after": error.retry_after,
                        }
                    progress[video] = (
                        "access_denied" if error.status in (401, 403) else "provider_error"
                    )
                except ValueError:
                    progress[video] = "invalid_transcript"
                else:
                    progress[video] = "imported"
                _checkpoint(store, key, lease, progress)
        available = app.sources.indexed_videos(videos)
        missing = [video for video in videos if video not in available]
        matching = (
            app.sources.indexed_videos(available, plan.search.language)
            if plan.search.language
            else available
        )
        untranslated = [video for video in available if video not in matching]
        failures = {video: state for video, state in progress.items() if state != "imported"}
        inaccessible = [video for video in missing if video in failures]
        not_attempted = [video for video in missing if video not in failures]
        _checkpoint(store, key, lease, progress)
        results = research_results(store, plan.search, videos=available)
        return {
            **output,
            "results": results,
            "coverage": {
                "indexed": len(available),
                "accessible": available,
                "inaccessible": inaccessible,
                "not_attempted": not_attempted,
                "untranslated": untranslated,
                "requested_language": plan.search.language,
                "unindexed": missing,
                "failed": failures,
                "not_examined": status.total_videos - len(videos),
                "translation": "not_attempted",
            },
            "incomplete": bool(
                missing
                or untranslated
                or failures
                or status.total_videos > len(videos)
                or results["truncated"]
            ),
        }
