"""Optional text recognition binding. Rust supplies bounded JPEG frames."""

import hashlib
import json
import os
import socket
import sys

NOT_INSTALLED = 3
NOT_PINNED = 4


class NoSocket(socket.socket):
    def __init__(self, *_args, **_kwargs):
        raise OSError("This process has no network")


def refuse(*_args, **_kwargs):
    raise OSError("This process has no network")


# The engine can download models it does not find. Nothing here may.
socket.socket = NoSocket
socket.create_connection = refuse
socket.getaddrinfo = refuse

options = json.loads(sys.stdin.buffer.readline())
frames = [sys.stdin.buffer.read(frame["bytes"]) for frame in options["frames"]]
if any(len(data) != frame["bytes"] for data, frame in zip(frames, options["frames"])):
    sys.exit(1)

try:
    from importlib.metadata import version

    import cv2
    import numpy as np
    import rapidocr
    from rapidocr import RapidOCR

    cv2.setNumThreads(options["threads"])
    engine_version = version("rapidocr")
except Exception:
    sys.exit(NOT_INSTALLED)
if engine_version != options["version"]:
    sys.exit(NOT_PINNED)

# Only the files this release pins are ever handed to the runtime.
root = os.path.join(os.path.dirname(os.path.abspath(rapidocr.__file__)), "models")
paths = {}
for model in options["models"]:
    path = os.path.join(root, model["name"])
    try:
        with open(path, "rb") as source:
            content = source.read(model["bytes"] + 1)
    except OSError:
        sys.exit(NOT_PINNED)
    if len(content) != model["bytes"] or hashlib.sha256(content).hexdigest() != model["sha256"]:
        sys.exit(NOT_PINNED)
    paths[model["role"]] = path
    del content

engine = RapidOCR(
    params={
        "Global.log_level": "critical",
        # Every recognized line is returned. Rust applies OCR_MIN_CONFIDENCE.
        "Global.text_score": 0.0,
        "Global.use_cls": False,
        "Det.model_path": paths["det"],
        "Rec.model_path": paths["rec"],
        "EngineConfig.onnxruntime.intra_op_num_threads": options["threads"],
        "EngineConfig.onnxruntime.inter_op_num_threads": 1,
    }
)

results = []
for data, frame in zip(frames, options["frames"]):
    image = cv2.imdecode(np.frombuffer(data, dtype=np.uint8), cv2.IMREAD_COLOR)
    if image is None:
        sys.exit(1)
    height, width = image.shape[:2]
    if (width, height) != (frame["width"], frame["height"]):
        sys.exit(1)
    found = engine(image)
    lines = []
    if found.txts is not None:
        for box, text, score in zip(found.boxes, found.txts, found.scores):
            lines.append(
                {
                    "text": text,
                    # Pixels of the frame as given, clockwise from the top left corner.
                    "box": [
                        [min(max(round(float(x)), 0), width), min(max(round(float(y)), 0), height)]
                        for x, y in box
                    ],
                    "confidence": float(score),
                }
            )
    results.append({"width": width, "height": height, "lines": lines})

sys.stdout.buffer.write(
    json.dumps(
        {"frames": results},
        allow_nan=False,
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode()
)
