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
        .maintenance.backup.schema == 16 and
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
            python3 -I -c "import faster_whisper, numpy, rapidocr, cv2"
            yt-investigator worker --once | grep -q "\"started\": 0"
        '
        # Sample the picture of a clip that FFmpeg makes here: two colour cards and one cut.
        visual="$(docker run --rm --network none -e YOUTUBE_PROVIDER=fixture \
            -e IMPORT_ROOT=/tmp/imports -e MEDIA_ROOT=/data/media "$image" sh -ec '
            mkdir /tmp/imports
            ffmpeg -nostdin -v error -f lavfi -i "color=c=navy:s=320x180:r=10:d=3" \
                -f lavfi -i "color=c=white:s=320x180:r=10:d=3" \
                -filter_complex "[0:v][1:v]concat=n=2:v=1:a=0" -c:v libx264 -pix_fmt yuv420p \
                /tmp/imports/clip.mp4
            id="$(yt-investigator submit-job abcdefghijk clip.mp4 --origin synthetic --analysis visual \
                | sed -n "s/.*\"job_id\": *\"\([a-f0-9]*\)\".*/\1/p")"
            yt-investigator worker --once >/dev/null
            job="$(yt-investigator job-status "$id")"
            files="$(find /data/media -type f -name "*.jpg" -perm 600 | wc -l)"
            printf "{\"job\":%s,\"files\":%s}\n" "$job" "$files"
        ')"
        printf '%s' "$visual" | jq -e '
            .job.state == "completed" and .job.analysis == "visual" and
            .job.video_seconds == 6 and .job.images_stored == 2 and .files == 2 and
            .job.text_passages == 0
        ' >/dev/null
        # Read two synthetic slides with the real engine and the models inside its
        # package. Nothing can be downloaded: the container has no network.
        text="$(docker run --rm --network none -e YOUTUBE_PROVIDER=fixture -e OCR_INTERVAL_SECONDS=1 \
            -e IMPORT_ROOT=/tmp/imports -e MEDIA_ROOT=/data/media "$image" sh -ec '
            mkdir /tmp/imports
            python3 -I -c "
from PIL import Image, ImageDraw, ImageFont
for name, words in ((\"a\", \"SYNTHETIC CAPTION\"), (\"b\", \"SECOND SLIDE 2026\")):
    card = Image.new(\"RGB\", (1280, 720), (24, 40, 72))
    ImageDraw.Draw(card).text((160, 300), words, font=ImageFont.load_default(72), fill=(255, 255, 255))
    card.save(\"/tmp/\" + name + \".png\")
"
            ffmpeg -nostdin -v error -loop 1 -t 3 -r 10 -i /tmp/a.png -loop 1 -t 3 -r 10 -i /tmp/b.png \
                -filter_complex "[0:v][1:v]concat=n=2:v=1:a=0" -c:v libx264 -pix_fmt yuv420p \
                /tmp/imports/slides.mp4
            id="$(yt-investigator submit-job abcdefghijk slides.mp4 --origin synthetic --analysis visual \
                | sed -n "s/.*\"job_id\": *\"\([a-f0-9]*\)\".*/\1/p")"
            yt-investigator worker --once >/dev/null
            job="$(yt-investigator job-status "$id")"
            source="$(printf "%s" "$job" | sed -n "s/.*\"source_id\": *\"\([a-f0-9]*\)\".*/\1/p")"
            # On-screen text is not a transcript: it is read only when asked for.
            if yt-investigator transcript "$source" >/dev/null 2>&1; then exit 1; fi
            test "$(yt-investigator search caption)" = "[]"
            printf "{\"job\":%s,\"passages\":%s}\n" "$job" \
                "$(yt-investigator context "$source" 0 6 --modality ocr)"
        ')"
        printf '%s' "$text" | jq -e '
            .job.state == "completed" and .job.text_passages == 2 and
            ([.passages[] | [.start, .end, .text]] ==
                [[0, 3, "SYNTHETIC CAPTION"], [3, 6, "SECOND SLIDE 2026"]]) and
            (.passages | all(.extraction_method == "video-frames" and .model == "PP-OCRv6-small" and
                .modality == "ocr" and (.frame | test(":f[12]$"))))
        ' >/dev/null
    fi
done
