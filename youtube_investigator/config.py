import logging
from pathlib import Path
from typing import Literal

from pydantic import Field, HttpUrl, SecretStr, field_validator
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
    semantic_model: Path | None = None
    notification_url: HttpUrl | None = None
    notification_token: SecretStr | None = None

    max_segments: int = Field(100_000, ge=1, le=500_000)
    max_transcript_bytes: int = Field(8_388_608, ge=1, le=64 * 1024**2)
    max_media_bytes: int = Field(256 * 1024**2, ge=1, le=2 * 1024**3)
    max_media_seconds: int = Field(3600, ge=1, le=14400)
    worker_concurrency: int = Field(1, ge=1, le=8)
    worker_nice: int = Field(10, ge=0, le=19)
    whisper_cpu_threads: int = Field(2, ge=1, le=32)
    ffmpeg_threads: int = Field(1, ge=1, le=16)
    job_cpu_seconds: int = Field(0, ge=0, le=86400)
    max_queued_jobs: int = Field(1000, ge=1, le=100_000)
    mcp_profile: Literal["essential", "research", "complete"] = "complete"
    mcp_text_content: Literal["pretty", "compact", "omit"] = "compact"
    reader_pool_size: int = Field(4, ge=1, le=32)
    agent_name: str = Field("local", min_length=1, max_length=128, pattern=r"^[a-zA-Z0-9_.@-]+$")
    max_active_runs: int = Field(16, ge=1, le=256)
    audit_calls: bool = False
    actor_requests_per_minute: int = Field(0, ge=0, le=100000)
    job_timeout: int = Field(1800, ge=1, le=86400)
    job_memory_mb: int = Field(4096, ge=128, le=131072)
    decode_timeout: int = Field(120, ge=1, le=600)
    youtube_requests_per_minute: int = Field(30, ge=1, le=600)
    youtube_cache_seconds: int = Field(300, ge=0, le=3600)
    discovery_daily_budget: int = Field(100, ge=1, le=1_000_000)
    read_timeout: int = Field(30, ge=1, le=3600)

    @field_validator("notification_url")
    @classmethod
    def trusted_https(cls, url):
        if url and (
            url.scheme != "https" or url.username or url.password or url.query or url.fragment
        ):
            raise ValueError(
                "Notification destination must use HTTPS without credentials, query or fragment"
            )
        return url


def _not_from_sdk(record: logging.LogRecord) -> bool:
    # The MCP SDK reports a rejected request through the root logger and quotes its arguments.
    return "mcp" not in Path(record.pathname).parts


def configure_logging() -> None:
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(name)s %(message)s")
    # Request URLs can contain sensitive investigation queries.
    logging.getLogger("httpx").setLevel(logging.WARNING)
    logging.getLogger("httpcore").setLevel(logging.WARNING)
    # Request arguments can contain queries and transcript text.
    logging.getLogger().addFilter(_not_from_sdk)
