"""Optional local inference binding. Rust supplies bounded mono 16 kHz PCM."""

import json
import math
import os
import sys

import numpy as np
from faster_whisper import WhisperModel


class Limit(Exception):
    """The output passed a configured bound. No other device would change that."""


def number(value):
    return float(value) if value is not None and math.isfinite(value) else None


def run(device, compute_type):
    model = WhisperModel(
        os.environ["WHISPER_MODEL"],
        device=device,
        compute_type=compute_type,
        local_files_only=True,
        cpu_threads=int(os.environ["OMP_NUM_THREADS"]),
    )
    segments, info = model.transcribe(
        audio, language=options["language"], vad_filter=options["vad"]
    )
    rows = []
    for segment in segments:
        if len(rows) >= options["max_segments"]:
            raise Limit
        rows.append(
            {
                "start": segment.start,
                "end": segment.end,
                "text": segment.text,
                "avg_logprob": number(segment.avg_logprob),
                "compression_ratio": number(segment.compression_ratio),
            }
        )
    return {"language": info.language, "segments": rows, "device": device}


options = json.loads(sys.stdin.buffer.readline())
pcm = np.frombuffer(sys.stdin.buffer.read(), dtype="<i2")
audio = pcm.astype(np.float32) / 32768
del pcm
result = None
if options["device"] == "cuda":
    try:
        result = run("cuda", "float16")
    except Limit:
        raise
    except Exception:
        # No usable GPU, driver or library: the CPU gives the same transcript, slower.
        result = None
if result is None:
    result = run("cpu", "int8")
sys.stdout.buffer.write(
    json.dumps(
        result,
        allow_nan=False,
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode()
)
