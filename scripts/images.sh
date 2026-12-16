#!/bin/sh
set -eu
PYTHON_HOST="${PYTHON_HOST:-python3}"
for profile in 0 1; do
    image="youtube-investigator:v1-$profile"
    docker build --build-arg WITH_MEDIA="$profile" -t "$image" .
    out="$(docker run --rm --network none -e YOUTUBE_PROVIDER=fixture "$image" sh -ec '
        test "$(id -u)" = 10001
        d="$(yt-investigator discover revenue)"
        yt-investigator ingest abcdefghijk --track-id demo-en --origin synthetic >/dev/null
        l="$(yt-investigator languages)"
        diag="$(yt-investigator diagnostics "{}")"
        maint="$(yt-investigator maintenance "{}")"
        s1="$(yt-investigator search revenue)"
        s2="$(yt-investigator search venituri --alternative revenue --word-mode substring)"
        printf "{\"discover\":%s,\"languages\":%s,\"diagnostics\":%s,\"maintenance\":%s,\"search\":%s,\"substring\":%s}\n" \
            "$d" "$l" "$diag" "$maint" "$s1" "$s2"
    ')"
    printf '%s' "$out" | "$PYTHON_HOST" -c '
import json, sys
data = json.load(sys.stdin)
assert data["discover"]["videos"][0]["video_id"] == "abcdefghijk"
assert data["languages"] == [{"language": "en", "segments": 2}]
assert data["diagnostics"]["metrics"]["passages"] == 2
assert data["maintenance"]["backup"]["schema"] == 12
assert data["search"][0]["extraction_method"] == "fixture"
assert data["substring"][0]["start"] == 12
'
    if [ "$profile" = 0 ]; then
        docker run --rm --network none "$image" sh -ec '
            ! command -v python3 >/dev/null 2>&1
            ! command -v python >/dev/null 2>&1
        '
    else
        docker run --rm --network none "$image" sh -ec '
            ffmpeg -hide_banner -protocols | grep -qw fd
            python -c "import faster_whisper, numpy"
        '
    fi
done
