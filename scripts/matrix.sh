#!/bin/sh
# Reproduce the offline core checks without mounting a checkout or credentials.
set -eu
if [ "$#" = 0 ]; then set -- 3.11 3.12 3.13 3.14 3.15; fi
for version do
    case "$version" in 3.1[1-5]) ;; *) exit 2 ;; esac
    image="youtube-investigator:check-$version"
    docker build -q -t "$image" --build-arg PYTHON="$version" -f - . <<'DOCKER'
ARG PYTHON
FROM python:${PYTHON}-slim-trixie
WORKDIR /app
COPY pyproject.toml README.md LICENSE ./
COPY youtube_investigator ./youtube_investigator
ENV PATH="/venv/bin:$PATH"
RUN python -m venv /venv && python -m pip install --no-cache-dir -e '.[dev]'
DOCKER
    COPYFILE_DISABLE=1 tar --format=ustar -cf - cli.py core.py server.py test_core.py example.json \
        tests/*.py examples/*.py scripts/*.py scripts/check.sh contracts/*.json | \
        docker run --rm --network none -i "$image" sh -ec 'tar xf -; python -V; sh scripts/check.sh'
done
