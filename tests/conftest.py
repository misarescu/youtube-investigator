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
