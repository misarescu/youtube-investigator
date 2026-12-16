import io
import shutil
import subprocess
import wave
from unittest.mock import Mock

import pytest

from youtube_investigator.config import Settings
from youtube_investigator.evidence import Segment, video_id
from youtube_investigator.ingestion import read_import
from youtube_investigator.parsers import parse_transcript
from youtube_investigator.transcription import decode

V = "abcde_Fg-12"


def supports_fd() -> bool:
    if not shutil.which("ffmpeg"):
        return False
    protocols = subprocess.run(
        ["ffmpeg", "-hide_banner", "-protocols"],
        check=False,
        capture_output=True,
        text=True,
        timeout=5,
    )
    return "fd" in protocols.stdout.split()


requires_ffmpeg = pytest.mark.skipif(not supports_fd(), reason="FFmpeg with fd unavailable")


@pytest.mark.parametrize(
    "value",
    [
        V,
        f"https://www.youtube.com/watch?x=1&v={V}#t=3",
        f"https://youtu.be/{V}?si=x",
        f"https://m.youtube.com/shorts/{V}/",
        f"https://youtube.com/live/{V}",
        f"https://www.youtube.com/embed/{V}",
    ],
)
def test_normalization(value):
    assert video_id(value) == V


@pytest.mark.parametrize(
    "value",
    [
        "",
        V + "x",
        f"https://youtube.com.evil/watch?v={V}",
        f"https://someone@youtube.com/watch?v={V}",
        f"file://youtube.com/watch?v={V}",
        f"https://youtu.be/{V}/extra",
        f"https://youtube.com/watch?v={V}&v={V}",
        f"https://youtube.com:8080/watch?v={V}",
        f"//youtu.be/{V}",
    ],
)
def test_reject_ambiguous_urls(value):
    with pytest.raises(ValueError):
        video_id(value)


def test_subtitles_preserve_fraction_multiline_speaker():
    srt = "\ufeff1\r\n01:02:03,450 --> 01:02:05,000\r\nBună\r\nlume\r\n"
    cue = parse_transcript(srt.encode(), "srt")[0]
    assert (cue.start, cue.end, cue.text) == (3723.45, 3725, "Bună\nlume")
    vtt = b"WEBVTT\nKind: captions\n\nNOTE not speech\n\na1\n00:03.250 --> 00:04.500 align:start\n<v Jo>Hello</v>"
    cue = parse_transcript(vtt, "vtt")[0]
    assert (cue.start, cue.end, cue.speaker, cue.text) == (3.25, 4.5, "Jo", "<v Jo>Hello</v>")


def test_json_and_plain_text():
    cue = parse_transcript(
        b'{"segments":[{"start":0,"end":2,"text":" x ","language":"ro","confidence":0.2}]}', "json"
    )[0]
    assert (cue.language, cue.confidence, cue.text) == ("ro", 0.2, " x ")
    assert parse_transcript(b"untimed", "txt", duration=33)[0].end == 33


@pytest.mark.parametrize(
    ("fmt", "data"),
    [
        ("txt", b"unknown duration"),
        ("json", b"[]"),
        ("json", b"{}"),
        ("json", b'[{"start":0,"end":NaN,"text":"x"}]'),
        ("json", b'[{"start":0,"end":3,"text":"x","confidence":2}]'),
        ("json", b"\xff"),
        ("json", b"{"),
        ("vtt", b"WEBVTT\n\n00:60.000 --> 01:12.000\nx"),
        ("vtt", b"WEBVTT\n00:00.000 --> 00:01.000\nx"),
        ("srt", b"1\n00:00:02,000 --> 00:00:01,000\nx"),
        ("srt", b"1\n00:00:01,000 --> 00:00:02,000\nx\n\nbroken"),
        ("srt", b"00:00:01,000 --> 00:00:02,000\nx\n00:00:02,000 --> 00:00:03,000\ny"),
    ],
)
def test_bad_input_fails_whole_import(fmt, data):
    with pytest.raises(ValueError):
        parse_transcript(data, fmt)


def test_confined_files_and_limits(tmp_path, app):
    (tmp_path / "test.txt").write_text("fictional", encoding="utf-8")
    (tmp_path / "alias.txt").symlink_to(tmp_path / "test.txt")
    (tmp_path / "alias").symlink_to(tmp_path, target_is_directory=True)
    for name in (
        "../test.txt",
        "alias.txt",
        "alias/test.txt",
        str(tmp_path / "test.txt"),
        "http://test.txt",
        "file:test.txt",
    ):
        with pytest.raises(ValueError):
            app.ingest(V, "caller", file=name, duration=42)
    with pytest.raises(ValueError, match="disabled"):
        read_import(None, "test.txt", 100)
    with pytest.raises(ValueError, match="size"):
        read_import(tmp_path, "test.txt", 2)
    result = app.ingest(V, "caller", file="test.txt", duration=42)
    assert app.store.transcript(result.source_id)[0]["extraction_method"] == "txt"


def test_media_provider_is_replaceable_and_atomic(tmp_path, app):
    (tmp_path / "sample.mp4").write_bytes(b"fixture")
    app.transcriber = Mock()
    app.transcriber.transcribe.side_effect = ValueError("decoder failed")
    with pytest.raises(ValueError, match="decoder failed"):
        app.ingest(V, "demo", file="sample.mp4")
    assert app.store.search("hello") == []
    app.transcriber.transcribe.side_effect = None
    app.transcriber.transcribe.return_value = ([Segment(start=0, end=2, text="hello")], "en")
    app.ingest(V, "demo", file="sample.mp4")
    assert app.transcriber.transcribe.call_args.args[1] is None
    assert app.store.search("hello")[0]["language"] == "en"


@requires_ffmpeg
def test_ffmpeg_bounds_and_playlist_rejection(tmp_path):
    def decode_bytes(data, settings):
        path = tmp_path / "test.wav"
        path.write_bytes(data)
        with path.open("rb") as stream:
            return decode(stream, settings)

    audio = io.BytesIO()
    with wave.open(audio, "wb") as stream:
        stream.setparams((1, 2, 16000, 0, "NONE", ""))
        stream.writeframes(bytes(64000))
    assert len(decode_bytes(audio.getvalue(), Settings())) == 64000
    with pytest.raises(ValueError, match="MAX_MEDIA_SECONDS"):
        decode_bytes(audio.getvalue(), Settings(max_media_seconds=1))
    with pytest.raises(ValueError, match="decode"):
        decode_bytes(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nhttp://localhost/file\n", Settings()
        )


@requires_ffmpeg
def test_decode_mp4_with_trailing_index(tmp_path):
    path = tmp_path / "sample.mp4"
    subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=480x270:rate=5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=500:duration=2",
            "-shortest",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            str(path),
        ],
        check=True,
    )
    data = path.read_bytes()
    assert data.index(b"mdat") < data.index(b"moov")
    with path.open("rb") as media:
        assert len(decode(media, Settings())) >= 64000


def test_transcriber_uses_complete_local_model_only(tmp_path, monkeypatch):
    import sys
    from types import SimpleNamespace

    from youtube_investigator import transcription
    from youtube_investigator.transcription import Whisper

    pytest.importorskip("numpy")
    model = Mock()
    model.return_value.transcribe.return_value = (
        iter([SimpleNamespace(start=1, end=4, text="Salut")]),
        SimpleNamespace(language="ro"),
    )
    loader = Mock(return_value=str(tmp_path))
    monkeypatch.setitem(sys.modules, "faster_whisper", SimpleNamespace(WhisperModel=model))
    monkeypatch.setitem(sys.modules, "faster_whisper.utils", SimpleNamespace(download_model=loader))
    monkeypatch.setattr(transcription, "decode", lambda *_: bytes(32000))
    whisper = Whisper(Settings(whisper_cpu_threads=3))
    with pytest.raises(ValueError, match="local model"):
        whisper.transcribe(io.BytesIO(), None)
    model.assert_not_called()
    loader.assert_called_once_with("tiny", local_files_only=True)
    (tmp_path / "tokenizer.json").write_text("{}")
    rows, lang = whisper.transcribe(io.BytesIO(), None)
    assert rows[0].text == "Salut" and lang == "ro"
    assert model.call_args.kwargs["local_files_only"] is True
    assert model.call_args.kwargs["cpu_threads"] == 3


@pytest.mark.parametrize(
    ("fmt", "data"),
    [
        ("json", b'[{"start":0,"end":0,"text":"private"}]'),
        ("srt", b"1\n00:00:02,000 --> 00:00:01,000\nprivate"),
        ("vtt", b"WEBVTT\n\n00:02.000 --> 00:02.000\nprivate"),
    ],
)
def test_interval_errors_do_not_blame_or_expose_text(fmt, data):
    with pytest.raises(ValueError, match="end must be greater than start") as exc:
        parse_transcript(data, fmt)
    assert "private" not in str(exc.value)
    with pytest.raises(ValueError, match="non-whitespace"):
        Segment(start=0, end=2, text="   ")


@pytest.mark.parametrize(
    "chapters",
    [
        [{"start": 3, "title": "A"}, {"start": 3, "title": "B"}],
        [{"start": 2, "title": "A"}, {"start": 1, "title": "B"}],
        [{"start": 0, "title": "  "}],
        [{"start": -1, "title": "A"}],
        [{"start": 1, "title": "A" * 257}],
        [{"start": i, "title": "A"} for i in range(101)],
    ],
)
def test_bad_chapter_fails_entire_import(app, tmp_path, chapters):
    import json

    path = tmp_path / "source.json"
    path.write_text(
        json.dumps({"segments": [{"start": 1, "end": 2, "text": "test"}], "chapters": chapters})
    )
    with pytest.raises(ValueError, match="Invalid chapters"):
        app.ingest(V, "demo", file=path.name)
    assert not app.sources.list_sources()


def test_youtube_show_transcript_parser_both_layouts_and_batch_intake(app, tmp_path):
    from youtube_investigator.ingestion import BatchIngestRequest

    panel = (
        "0:00\nDear Fellow Scholars\n"
        "4:12\nSpoken line at 4:12\n"
        "4:12\n[laughter]\n"
        "1:02:15\nWhat a time to be alive!\n"
    )
    rows = parse_transcript(panel.encode(), "txt", duration=3750)
    assert [(r.start, r.end, r.text) for r in rows] == [
        (0.0, 252.0, "Dear Fellow Scholars"),
        (252.0, 3735.0, "Spoken line at 4:12"),
        (252.0, 3735.0, "[laughter]"),
        (3735.0, 3750.0, "What a time to be alive!"),
    ]
    inline = "0:00 First line\n0:05 Second line\n1:00:00 Third line\n"
    rows_inline = parse_transcript(inline.encode(), "txt")
    assert [(r.start, r.end, r.text) for r in rows_inline] == [
        (0.0, 5.0, "First line"),
        (5.0, 3600.0, "Second line"),
        (3600.0, 3601.0, "Third line"),
    ]
    for bad in (b"0:05\nLater\n0:02\nEarlier\n", b"0:00\n0:05\nNo text\n"):
        with pytest.raises(ValueError):
            parse_transcript(bad, "txt")
    with pytest.raises(ValueError, match="Duration"):
        parse_transcript(panel.encode(), "txt", duration=100)

    (tmp_path / "qDpU-JsDfz4.txt").write_text(panel, encoding="utf-8")
    (tmp_path / "abcdefghijk.txt").write_text(inline, encoding="utf-8")
    batch = app.ingest_batch(
        BatchIngestRequest(
            files=["qDpU-JsDfz4.txt", "abcdefghijk.txt"],
            origin="YouTube Show transcript",
            channel="Two Minute Papers",
            language="en",
        )
    )
    assert batch["total"] == 2 and batch["imported"] == 2 and batch["failed"] == 0
    first_sid = batch["results"][0]["receipt"]["source_id"]
    first_cues = app.store.transcript(first_sid)
    assert first_cues[0]["extraction_method"] == "youtube_transcript"
    assert first_cues[0]["channel"] == "Two Minute Papers"
    assert [c["text"] for c in first_cues[1:3]] == ["Spoken line at 4:12", "[laughter]"]
    assert app.sources.inspect(first_sid).expires_at is None

    # Repeat batch reports duplicates; explicit items handle per-item errors visibly.
    (tmp_path / "broken.txt").write_text("plain text without duration", encoding="utf-8")
    mixed = app.ingest_batch(
        BatchIngestRequest(
            origin="batch",
            items=[
                {
                    "video": "abcdefghijk",
                    "file": "abcdefghijk.txt",
                    "channel": "Two Minute Papers",
                    "language": "en",
                    "origin": "YouTube Show transcript",
                },
                {"video": "bbbbbbbbbbb", "file": "broken.txt"},
            ],
        )
    )
    assert mixed["duplicates"] == 1 and mixed["failed"] == 1
    assert mixed["results"][1]["status"] == "error"


def test_raw_youtube_clipboard_glued_cues_chapters_and_unparsed_rejection(app, tmp_path):
    from youtube_investigator.parsers import parse_document

    raw_clipboard = (
        "Search transcript\n\n"
        "Chapter 1: Opening\n"
        "0:033 secondsAceastă filmare arată Parlamentul.\n"
        "1:091 minute, 9 seconds[lang:fr] Mais j'ai vu la suite.\n"
        "Chapter 2: Politicians and influencers\n"
        "2:002 minutes[lang:pl] Dzień dobry.\n"
        "1:02:051 hour, 2 minutes, 5 secondsClosing remarks.\n"
    )
    rows, chapters = parse_document(raw_clipboard.encode(), "txt", duration=3750)
    assert [(r.start, r.end, r.text, r.language) for r in rows] == [
        (3.0, 69.0, "Această filmare arată Parlamentul.", None),
        (69.0, 120.0, "[lang:fr] Mais j'ai vu la suite.", "fr"),
        (120.0, 3725.0, "[lang:pl] Dzień dobry.", "pl"),
        (3725.0, 3750.0, "Closing remarks.", None),
    ]
    assert [(c.start, c.title) for c in chapters] == [
        (3.0, "Opening"),
        (120.0, "Politicians and influencers"),
    ]
    # Also ensure chapter lines inside standard timestamp-line panel TXT are not glued to cues.
    panel_with_chapters = (
        "Chapter 1: Intro\n"
        "0:00\nFirst sentence.\n"
        "0:10\nBut\n"
        "Chapter 2: Politicians and influencers\n"
        "0:20\nNext sentence.\n"
    )
    (tmp_path / "YeGbwLskmCI.txt").write_text(panel_with_chapters, encoding="utf-8")
    receipt = app.ingest("YeGbwLskmCI", "YouTube panel", file="YeGbwLskmCI.txt")
    cues = app.store.transcript(receipt.source_id)
    assert [c["text"] for c in cues] == ["First sentence.", "But", "Next sentence."]
    source = app.sources.inspect(receipt.source_id)
    assert [(c.start, c.title) for c in source.chapters] == [
        (0.0, "Intro"),
        (20.0, "Politicians and influencers"),
    ]
    # Unrecognized timestamped text must fail visibly instead of silently storing 1 giant cue.
    unrecognized = "Unknown custom header\n0:01foo\n0:02bar\n0:03baz\n"
    with pytest.raises(ValueError, match="timestamped lines"):
        parse_document(unrecognized.encode(), "txt", duration=100)


def test_glued_cue_singular_units_and_spaceless_lang_tags():
    from youtube_investigator.parsers import parse_document

    sample = (
        "Search transcript\n\n"
        "0:011 secondstill lowercase\n"
        "1:001 minuteStarting right now\n"
        "3:013 minutes, 1 secondSpain, Elbis. So uh...\n"
        "4:004 minutes[lang:fr]De la politique\n"
        "4:054 minutes, 5 seconds[lang:fr][muzyka]\n"
        "1:00:001 hourSomething at one hour\n"
    )
    rows, _ = parse_document(sample.encode(), "txt", duration=3700)
    assert [(r.start, r.text, r.language) for r in rows] == [
        (1.0, "still lowercase", None),
        (60.0, "Starting right now", None),
        (181.0, "Spain, Elbis. So uh...", None),
        (240.0, "[lang:fr]De la politique", "fr"),
        (245.0, "[lang:fr][muzyka]", "fr"),
        (3600.0, "Something at one hour", None),
    ]
    with pytest.raises(ValueError, match=r"Invalid \[lang:\.\.\.\] tag"):
        parse_document(b"0:00 [lang:bad_123]Oops\n0:05 Ok\n", "txt")
