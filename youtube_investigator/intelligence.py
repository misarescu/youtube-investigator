"""Contract for future derived analysis. No inference runs during ingestion."""

from typing import Protocol

from pydantic import BaseModel, Field

from .evidence import Evidence


class SourcedClaim(BaseModel):
    statement: str
    evidence_ids: list[str] = Field(min_length=1)


class ClaimExtractor(Protocol):
    def extract(self, evidence: list[Evidence]) -> list[SourcedClaim]: ...
