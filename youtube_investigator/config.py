import logging
from pathlib import Path
from typing import Literal

from pydantic import Field, SecretStr
from pydantic_settings import BaseSettings, SettingsConfigDict


class Settings(BaseSettings):
    model_config = SettingsConfigDict(hide_input_in_errors=True, env_ignore_empty=True)
    evidence_db: Path = Path("evidence.sqlite3")
    youtube_provider: Literal["youtube", "fixture"] = "youtube"
    youtube_api_key: SecretStr | None = None
    youtube_oauth_token: SecretStr | None = None
    import_root: Path | None = None
    audio_archive_root: Path | None = None
    whisper_model: str = "tiny"
    max_segments: int = Field(100_000, ge=1, le=500_000)
    max_transcript_bytes: int = Field(8_388_608, ge=1, le=64 * 1024**2)
    max_media_bytes: int = Field(256 * 1024**2, ge=1, le=2 * 1024**3)
    max_media_seconds: int = Field(3600, ge=1, le=14400)
    worker_concurrency: int = Field(1, ge=1, le=8)
    job_timeout: int = Field(1800, ge=1, le=86400)
    job_memory_mb: int = Field(4096, ge=128, le=131072)
    decode_timeout: int = Field(120, ge=1, le=600)
    youtube_requests_per_minute: int = Field(30, ge=1, le=600)
    youtube_cache_seconds: int = Field(300, ge=0, le=3600)
    discovery_daily_budget: int = Field(100, ge=1, le=1_000_000)


def configure_logging() -> None:
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(name)s %(message)s")
    # Request URLs can contain sensitive investigation queries.
    logging.getLogger("httpx").setLevel(logging.WARNING)
    logging.getLogger("httpcore").setLevel(logging.WARNING)
