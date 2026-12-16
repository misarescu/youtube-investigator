"""Ephemeral anonymous speaker analysis on one indexed timeline."""

import math
from typing import Annotated

from pydantic import BaseModel, ConfigDict, Field, model_validator

from .evidence import Origin, SourceId
from .storage import Store

Label = Annotated[str, Field(pattern=r"^SPEAKER_[0-9]{2,4}$")]
Description = Annotated[str, Field(max_length=256, pattern=r"\S")]


class _Input(BaseModel):
    model_config = ConfigDict(
        extra="forbid", strict=True, allow_inf_nan=False, hide_input_in_errors=True
    )


class Turn(_Input):
    start: float = Field(ge=0, le=1e9)
    end: float = Field(gt=0, le=1e9)
    label: Label | None = None
    embedding: list[float] | None = Field(None, min_length=2, max_length=512, repr=False)

    @model_validator(mode="after")
    def check(self):
        if self.end <= self.start:
            raise ValueError("Turn end must exceed start in seconds")
        if (self.label is None) == (self.embedding is None):
            raise ValueError("Supply exactly one anonymous label or embedding per turn")
        if self.embedding is not None and not any(self.embedding):
            raise ValueError("Zero speaker embedding")
        return self


class Attribution(_Input):
    """A caller's explicit interpretation, never inferred from a voice."""

    label: Label
    name: Description
    basis: Origin


class SpeakerRequest(_Input):
    """Ordered turns from one authorized local model on the indexed source timeline."""

    source_id: SourceId
    model: Description
    model_revision: Description
    turns: list[Turn] = Field(min_length=1, max_length=100)
    threshold: float | None = Field(None, gt=0, le=1)
    attributions: list[Attribution] = Field(default_factory=list, max_length=100)

    @model_validator(mode="after")
    def check(self):
        dimensions = {len(turn.embedding or []) for turn in self.turns}
        if len(dimensions) != 1:
            raise ValueError("Use all labels or all embeddings of the same dimension")
        if self.threshold is not None and 0 in dimensions:
            raise ValueError("Cosine threshold applies only to embeddings")
        if any(a.start > b.start for a, b in zip(self.turns, self.turns[1:])):
            raise ValueError("Supply turns in nondecreasing start order")
        return self


def _cluster(turns: list[Turn], threshold: float) -> list[tuple[str, list[str]]]:
    exemplars: dict[str, list[float]] = {}
    assignments = []
    for index, turn in enumerate(turns):
        assert turn.embedding is not None
        scale = max(map(abs, turn.embedding))
        scaled = [value / scale for value in turn.embedding]
        norm = math.hypot(*scaled)
        vector = [value / norm for value in scaled]
        matches = [
            label
            for label, anchor in exemplars.items()
            if vector == anchor or math.fsum(a * b for a, b in zip(vector, anchor)) >= threshold
        ]
        if len(matches) == 1:
            assignments.append((matches[0], []))
        else:
            label = f"SPEAKER_{index:02d}"
            if not matches:
                exemplars[label] = vector
            assignments.append((label, matches))
    return assignments


def speaker_turns(store: Store, request: SpeakerRequest) -> dict:
    """Align local diarization or cluster precomputed speaker vectors without saving either."""
    turns = request.turns
    rows = store.context(request.source_id, turns[0].start, max(t.end for t in turns), limit=201)
    if len(rows) > 200:
        raise ValueError("Time window exceeds 200 citations. Narrow the request")

    threshold = None
    if turns[0].embedding is not None:
        threshold = request.threshold or 0.8
        assignments = _cluster(turns, threshold)
    else:
        assignments = [(t.label, []) for t in turns]
    labels = {label for label, _ in assignments}
    if any(item.label not in labels for item in request.attributions):
        raise ValueError("Attribution references an unknown speaker label")

    aligned = []
    by_citation: dict[str, set[str]] = {}
    count = 0
    for index, (turn, (label, candidates)) in enumerate(zip(turns, assignments)):
        overlaps = []
        for row in rows:
            start = max(row["start"], turn.start)
            end = min(row["end"], turn.end)
            if start >= end:
                continue
            count += 1
            if count > 1000:
                raise ValueError("More than 1000 turn overlaps. Narrow the request")
            citation = row["evidence_id"]
            by_citation.setdefault(citation, set()).add(label)
            overlaps.append({"evidence_id": citation, "start": start, "end": end})
        if not overlaps:
            raise ValueError(f"Turn {index + 1} has no overlapping evidence")
        aligned.append(
            {
                "start": turn.start,
                "end": turn.end,
                "label": label,
                "candidate_labels": candidates,
                "overlaps": overlaps,
            }
        )
    for item in aligned:
        for overlap in item["overlaps"]:
            overlap["multiple_speakers"] = len(by_citation[overlap["evidence_id"]]) > 1
        item["ambiguous"] = bool(item["candidate_labels"]) or any(
            overlap["multiple_speakers"] for overlap in item["overlaps"]
        )
    return {
        "source_id": request.source_id,
        "video_id": rows[0]["video_id"],
        "extraction_method": rows[0]["extraction_method"],
        "verification_status": "unverified",
        "provenance": {
            "model": request.model,
            "model_revision": request.model_revision,
            "method": "local_cosine_exemplars_v1" if threshold else "supplied_labels_v1",
            "threshold": threshold,
        },
        "turns": aligned,
        "attributions": [
            {**item.model_dump(), "method": "caller_supplied", "verification_status": "unverified"}
            for item in request.attributions
        ],
    }
