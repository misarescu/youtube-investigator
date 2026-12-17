#!/bin/sh
set -eu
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
    printf '%s' "$out" | jq -e '
        .discover.videos[0].video_id == "abcdefghijk" and
        .languages == [{"language":"en","segments":2}] and
        .diagnostics.metrics.passages == 2 and
        .maintenance.backup.schema == 15 and
        .search[0].extraction_method == "fixture" and
        .substring[0].start == 12
    ' >/dev/null
    if [ "$profile" = 0 ]; then
        docker run --rm --network none "$image" sh -ec '
            if command -v python3 || command -v python; then
                echo "Unexpected interpreter in core image" >&2
                exit 1
            fi
        '
    else
        docker run --rm --network none "$image" sh -ec '
            ffmpeg -hide_banner -protocols | grep -qw fd
            python3 -I -c "import faster_whisper, numpy"
            yt-investigator worker --once | grep -q "\"started\": 0"
        '
    fi
done
