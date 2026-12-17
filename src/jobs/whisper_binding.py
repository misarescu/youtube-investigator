"""Optional local inference binding. Rust supplies bounded mono 16 kHz PCM."""

import json
import os
import sys

import numpy as np
from faster_whisper import WhisperModel

options = json.loads(sys.stdin.buffer.readline())
pcm = np.frombuffer(sys.stdin.buffer.read(), dtype="<i2")
audio = pcm.astype(np.float32) / 32768
del pcm
model = WhisperModel(
    os.environ["WHISPER_MODEL"],
    device="cpu",
    compute_type="int8",
    local_files_only=True,
    cpu_threads=int(os.environ["OMP_NUM_THREADS"]),
)
segments, info = model.transcribe(audio, language=options["language"])
rows = []
for segment in segments:
    if len(rows) >= options["max_segments"]:
        raise ValueError("Too many segments")
    rows.append({"start": segment.start, "end": segment.end, "text": segment.text})
sys.stdout.buffer.write(
    json.dumps(
        {"language": info.language, "segments": rows},
        allow_nan=False,
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode()
)
