#!/bin/sh
set -eu
for profile in 0 1; do
    image="youtube-investigator:v013-$profile"
    docker build --build-arg WITH_MEDIA="$profile" -t "$image" .
    docker run --rm --network none -e YOUTUBE_PROVIDER=fixture "$image" sh -ec '
        test "$(id -u)" = 10001
        yt-investigator discover revenue | python -c "import json,sys; assert json.load(sys.stdin)[\"videos\"][0][\"video_id\"] == \"abcdefghijk\""
        yt-investigator ingest abcdefghijk --track-id demo-en --origin synthetic
        yt-investigator languages | python -c "import json,sys; assert json.load(sys.stdin) == [{\"language\":\"en\",\"segments\":2}]"
        yt-investigator diagnostics "{}" | python -c "import json,sys; assert json.load(sys.stdin)[\"metrics\"][\"passages\"] == 2"
        yt-investigator maintenance "{}" | python -c "import json,sys; assert json.load(sys.stdin)[\"backup\"][\"schema\"] == 12"
        yt-investigator search revenue | python -c "import json,sys; assert json.load(sys.stdin)[0][\"extraction_method\"] == \"fixture\""
        yt-investigator search venituri --alternative revenue --word-mode substring | python -c "import json,sys; assert json.load(sys.stdin)[0][\"start\"] == 12"
    '
    if [ "$profile" = 1 ]; then
        docker run --rm --network none "$image" sh -ec '
            ffmpeg -hide_banner -protocols | grep -qw fd
            python -c "import faster_whisper, numpy"
        '
    fi
done
