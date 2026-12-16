import pytest

from youtube_investigator.config import Settings
from youtube_investigator.ingestion import Investigator


@pytest.fixture(autouse=True)
def clean_environment(monkeypatch, tmp_path):
    for field in Settings.model_fields:
        monkeypatch.delenv(field.upper(), raising=False)
    monkeypatch.setenv("EVIDENCE_DB", str(tmp_path / "test.sqlite3"))


@pytest.fixture
def app(tmp_path):
    return Investigator(Settings(youtube_provider="fixture", import_root=tmp_path))


@pytest.fixture
def owner_archive(tmp_path):
    import hashlib
    import json

    root = tmp_path / "archive"
    (root / "catalog").mkdir(parents=True)
    media = root / "original.wav"
    media.write_bytes(b"synthetic recording")
    entry = {
        "video_id": "abcdefghijk",
        "origin": "Synthetic owner archive",
        "file": media.name,
        "sha256": hashlib.sha256(media.read_bytes()).hexdigest(),
        "authorized": True,
        "alignment": "same_timeline",
        "video_duration_ms": 2000,
    }
    (root / "catalog" / "abcdefghijk.json").write_text(json.dumps(entry))
    return root
