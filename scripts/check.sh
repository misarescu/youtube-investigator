#!/bin/sh
set -eu
python -m pytest -q -rs
python -m unittest -v
ruff check .
ruff format --check .
python examples/offline_mcp.py > /dev/null
python examples/caption_smoke.py --fixture
