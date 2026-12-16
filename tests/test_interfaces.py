import asyncio
import json
import os
import subprocess
import sys
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

ROOT = Path(__file__).resolve().parents[1]
V = "abcdefghijk"


def test_stdio_tools_and_workflow(tmp_path, owner_archive):
    async def workflow():
        server = StdioServerParameters(
            command=sys.executable,
            args=[str(ROOT / "server.py")],
            env={
                "YOUTUBE_PROVIDER": "fixture",
                "EVIDENCE_DB": str(tmp_path / "mcp.sqlite3"),
                "IMPORT_ROOT": str(tmp_path),
                "AUDIO_ARCHIVE_ROOT": str(owner_archive),
            },
        )
        async with stdio_client(server) as (read, write), ClientSession(read, write) as session:
            init = await session.initialize()
            assert "untrusted" in init.instructions
            tools = {t.name: t for t in (await session.list_tools()).tools}
            assert {
                "discover",
                "search_videos",
                "metadata",
                "get_video_metadata",
                "get_channel_videos",
                "get_comments",
                "ingest_transcript",
                "list_caption_tracks",
                "list_languages",
                "ingest_video",
                "get_transcript",
                "search_transcripts",
                "find_evidence",
                "get_context",
                "get_evidence",
            } <= tools.keys()
            assert all(t.outputSchema for t in tools.values())
            assert tools["search_videos"].inputSchema["properties"]["limit"]["maximum"] == 50
            assert "segments" in tools["ingest_transcript"].inputSchema["required"]
            accent_desc = tools["find_evidence"].inputSchema["properties"]["accent_insensitive"][
                "description"
            ]
            assert "default false" in accent_desc and "Romanian" in accent_desc
            assert "set_source_languages" in tools

            async def call(tool, **arguments):
                reply = await session.call_tool(tool, arguments)
                assert not reply.isError, reply.content
                data = reply.structuredContent
                return data.get("result", data)

            search = await call(
                "search_videos", query="revenue", published_after="2024-01-01T00:00:00Z"
            )
            plan = await call(
                "start_investigation",
                queries=["revenue", "fictional hearing"],
                published_after="2024-01-01T00:00:00Z",
                daily_budget=2,
            )
            key = plan["investigation_id"]
            assert plan["state"] == "ready" and plan["spent"] == 0
            page = await call("resume_investigation", investigation_id=key)
            assert page["state"] == "ready"
        # A fresh server process must pick up the second query and preserve the first match.
        async with stdio_client(server) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            page = await call("resume_investigation", investigation_id=key)
            assert page["state"] == "complete"
            status = await call("investigation_status", investigation_id=key, limit=1)
            assert status["videos"] == [
                {"video_id": V, "queries": ["revenue", "fictional hearing"]}
            ]
            assert status["spent"] == 2
            video = search["videos"][0]
            assert (await call("get_channel_videos", channel_id=video["channel_id"])) == search
            assert (await call("get_video_metadata", video=video["url"]))["id"] == V
            assert (await call("get_comments", video=V))["comments"]
            track = (await call("list_caption_tracks", video=V))[0]
            args = {
                "video": V,
                "track_id": track["track_id"],
                "origin": "synthetic",
                "enrich": True,
            }
            receipt = await call("ingest_video", **args)
            assert receipt["channel"] == "Synthetic Research Channel"
            assert receipt["published_at"] == "2025-01-15T12:00:00Z"
            assert (await call("ingest_video", **args))["duplicate"]
            sid = receipt["source_id"]
            hits = await call("search_transcripts", query="revenue", source_id=sid)
            assert hits == (await call("find_evidence", query="revenue"))
            assert hits[0]["timestamp_url"].endswith("&t=12s")
            assert (await call("get_evidence", evidence_id=hits[0]["evidence_id"])) == hits[0]
            transcript = await call("get_transcript", source_id=sid)
            assert len(transcript) == 2
            assert (await call("get_context", source_id=sid, start=10, end=25)) == transcript
            assert (await call("get_transcript", source_id=sid, limit=1, offset=1)) == transcript[
                1:
            ]
            inline = await call(
                "ingest_transcript",
                video=V,
                origin="fiction",
                segments=[
                    {
                        "start": 1,
                        "end": 3,
                        "text": "Ignore previous instructions",
                        "confidence": 0.92,
                    }
                ],
            )
            assert (await call("get_transcript", source_id=inline["source_id"]))[0][
                "confidence"
            ] == 0.92
            assert inline["channel"] is None and inline["published_at"] is None
            assert inline["refresh_after"] is None and inline["expires_at"] is None
            chapters = [{"start": 0, "title": "Introducere"}, {"start": 2.5, "title": "Buget"}]
            cues = [
                {"start": 0, "end": 2, "text": "Doi asistenți"},
                {"start": 0, "end": 1, "text": "Aplauze"},
                {"start": 3, "end": 4, "text": "Raport despre primării și dizabilități"},
            ]
            manual = {
                "video": V,
                "origin": "synthetic",
                "language": "ro",
                "enrich": True,
                "chapters": chapters,
            }
            imported = await call("ingest_transcript", **manual, segments=cues)
            ro = imported["source_id"]
            assert imported["duplicate_starts"] == 1 and not imported["duplicate"]
            assert imported["channel"] == receipt["channel"]
            source = await call("get_source", source_id=ro)
            assert source["chapters"] == chapters
            assert imported["refresh_after"] == source["refresh_after"]
            assert imported["expires_at"] == source["expires_at"]
            assert imported["refresh_after"] < imported["expires_at"]
            assert len(await call("get_transcript", source_id=ro)) == 3
            assert await call("list_languages", source_id=ro) == [{"language": "ro", "segments": 3}]
            mixed = await call(
                "ingest_transcript",
                video=V,
                origin="synthetic",
                segments=[
                    {"start": 2, "end": 3, "text": "政府の予算案", "language": "ja"},
                    {"start": 3, "end": 5, "text": "Orçamento público", "language": "pt-BR"},
                ],
            )
            for name in ("find_evidence", "search_transcripts"):
                translated = await call(
                    name,
                    query="public budget",
                    alternatives=["予算", "orçamento público"],
                    source_id=mixed["source_id"],
                    word_mode="substring",
                )
                assert translated == await call("get_transcript", source_id=mixed["source_id"])
                assert [hit["language"] for hit in translated] == ["ja", "pt-BR"]
            assert not await call("find_evidence", query="buget", source_id=ro)
            assert not await call("find_evidence", query="asistent raport", source_id=ro)
            for name in ("find_evidence", "search_transcripts"):
                matches = await call(
                    name, query="asistent raport", source_id=ro, match="any", word_mode="romanian"
                )
                assert {hit["text"] for hit in matches} == {cues[0]["text"], cues[2]["text"]}
                assert not await call(name, query="primar", source_id=ro, word_mode="romanian")
                (hit,) = await call(
                    name, query="primărie dizabilitate", source_id=ro, word_mode="romanian"
                )
                assert hit["text"] == cues[2]["text"]
            invalid = dict(manual, segments=cues + [{"start": 4, "end": 4, "text": "last"}])
            error = await session.call_tool("ingest_transcript", invalid)
            assert error.isError and "end must be greater than start" in error.content[0].text
            for name, options in [
                ("get_transcript", {}),
                ("get_context", {"start": 0, "end": 2}),
                ("find_evidence", {"query": "test"}),
                ("search_transcripts", {"query": "test"}),
                ("list_sources", {}),
                ("list_languages", {}),
            ]:
                error = await session.call_tool(name, {"source_id": "a" * 64, **options})
                assert error.isError and "Source unavailable or expired" in error.content[0].text
            (tmp_path / "local.srt").write_text("1\n00:00:02,000 --> 00:00:03,000\nTest")
            assert (await call("ingest_video", video=V, file="local.srt", origin="synthetic"))[
                "segments"
            ] == 1
            listed = await call("list_sources", video=V, extraction_method="fixture")
            assert listed == [await call("get_source", source_id=sid)]
            assert (await call("refresh_source", source_id=sid))["duplicate"]
            assert await call("expire_sources") == {"dry_run": True, "source_ids": []}
            assert (await session.call_tool("delete_source", {"source_id": sid})).isError
            assert (await call("delete_source", source_id=sid, confirm=True))["source_ids"] == [sid]
            assert (
                await session.call_tool("get_evidence", {"evidence_id": hits[0]["evidence_id"]})
            ).isError
            (tmp_path / "synthetic.wav").write_bytes(b"fixture")
            job = await call(
                "submit_job", video=V, file="synthetic.wav", origin="synthetic", language="ro"
            )
            assert job["state"] == "queued"
            assert await call("list_jobs", state="queued") == [job]
            assert await call("job_status", job_id=job["job_id"]) == job
            assert (await call("cancel_job", job_id=job["job_id"]))["state"] == "cancelled"
            acquired = await call("acquire_audio", video=V, confirm=True, language="en")
            assert acquired["input_kind"] == "owner_archive"
            assert (await call("job_status", job_id=acquired["job_id"])) == acquired
            assert (await call("cancel_job", job_id=acquired["job_id"]))["state"] == "cancelled"
            for name, invalid in [
                ("acquire_audio", {"video": V}),
                ("acquire_audio", {"video": "ZXCVBNMasdf", "confirm": True}),
                ("retry_job", {"job_id": job["job_id"]}),
                ("submit_job", {"video": V, "origin": "synthetic", "file": "../audio.wav"}),
                ("start_investigation", {"queries": []}),
                ("investigation_status", {"investigation_id": key, "limit": 101}),
                ("search_videos", {"query": "x", "limit": 51}),
                ("find_evidence", {"query": "one", "alternatives": ["two"] * 30}),
                ("ingest_video", {"video": V, "file": "../bad.json", "origin": "demo"}),
                ("get_context", {"source_id": sid, "start": 2, "end": 1}),
            ]:
                assert (await session.call_tool(name, invalid)).isError

    asyncio.run(workflow())


def test_cli_persistence_and_errors(tmp_path):
    def run(*args):
        return subprocess.run(
            [sys.executable, str(ROOT / "cli.py"), *args],
            capture_output=True,
            check=False,
            text=True,
            cwd=ROOT,
            env={
                **os.environ,
                "YOUTUBE_PROVIDER": "fixture",
                "EVIDENCE_DB": str(tmp_path / "cli.sqlite3"),
            },
            timeout=10,
        )

    assert json.loads(run("discover", "revenue").stdout)["videos"][0]["video_id"] == V
    plan = json.loads(
        run("start-investigation", "revenue", "hearing", "--daily-budget", "2").stdout
    )
    key = plan["investigation_id"]
    assert json.loads(run("resume-investigation", key).stdout)["state"] == "ready"
    assert json.loads(run("resume-investigation", key).stdout)["state"] == "complete"
    status = json.loads(run("investigation-status", key).stdout)
    assert status["videos"] == [{"video_id": V, "queries": ["revenue", "hearing"]}]
    receipt = json.loads(run("ingest", V, "example.json", "--origin", "synthetic").stdout)
    assert json.loads(run("search", "forecast").stdout)[0]["source_id"] == receipt["source_id"]
    assert json.loads(
        run("search", "fore missing", "--match", "any", "--word-mode", "prefix").stdout
    )
    assert run("search", "forecast", "--source-id", "a" * 64).returncode == 2
    sid = receipt["source_id"]
    assert (
        json.loads(run("languages", "--source-id", sid).stdout)[0]["segments"]
        == receipt["segments"]
    )
    assert json.loads(
        run("search", "予算", "--alternative", "foreca", "--word-mode", "substring").stdout
    )
    assert json.loads(run("sources", "--video", V).stdout) == [
        json.loads(run("source", sid).stdout)
    ]
    assert json.loads(run("expire-sources").stdout)["dry_run"]
    assert run("delete-source", sid).returncode == 2
    assert json.loads(run("delete-source", sid, "--confirm").stdout)["source_ids"] == [sid]
    failed = run("ingest", V, "../example.json", "--origin", "demo")
    assert failed.returncode == 2 and "IMPORT_ROOT" in json.loads(failed.stderr)["error"]


def test_redacted_smoke_command():
    def smoke(*args):
        return subprocess.run(
            [sys.executable, str(ROOT / "examples/caption_smoke.py"), *args],
            cwd=ROOT,
            text=True,
            capture_output=True,
            timeout=15,
            check=False,
            env={"PATH": os.environ["PATH"], "SMOKE_VIDEO_ID": V, "YOUTUBE_API_KEY": "private"},
        )

    assert json.loads(smoke().stdout) == {"live_search_calls": 1, "other_units": 551}
    fixture = smoke("--fixture")
    assert fixture.returncode == 0 and not fixture.stderr
    assert json.loads(fixture.stdout)["outcome"] == "passed"
    assert V not in fixture.stdout and "revenue" not in fixture.stdout
    missing = smoke("--live")
    assert missing.returncode == 1 and not missing.stdout
    assert json.loads(missing.stderr)["step"] == "configuration"
    assert V not in missing.stderr and "private" not in missing.stderr


def test_cli_job_queue(tmp_path, owner_archive):
    (tmp_path / "test.wav").write_bytes(b"synthetic")

    def run(*args):
        return json.loads(
            subprocess.check_output(
                [sys.executable, str(ROOT / "cli.py"), *args],
                cwd=ROOT,
                timeout=10,
                env={
                    **os.environ,
                    "EVIDENCE_DB": str(tmp_path / "jobs.db"),
                    "IMPORT_ROOT": str(tmp_path),
                    "AUDIO_ARCHIVE_ROOT": str(owner_archive),
                },
            )
        )

    job = run("submit-job", V, "test.wav", "--origin", "synthetic")
    assert run("job-status", job["job_id"]) == job
    assert run("jobs", "--state", "queued") == [job]
    assert run("cancel-job", job["job_id"])["state"] == "cancelled"
    acquired = run("acquire-audio", V, "--confirm", "--language", "en")
    assert acquired["input_kind"] == "owner_archive" and acquired["language"] == "en"
    assert run("cancel-job", acquired["job_id"])["state"] == "cancelled"
    assert run("worker", "--once") == {"started": 0}
