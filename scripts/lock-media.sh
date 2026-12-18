#!/bin/sh
# Resolve the optional bindings' Linux wheels with the pinned image's pip.
# Print a candidate lock for review. Never overwrite the active lock.
set -eu
image=$(awk '/^FROM python:/ {print $2; exit}' Dockerfile)
test -n "$image"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for arch in aarch64 x86_64; do
    set -- --platform "manylinux2014_$arch"
    n=17
    while [ "$n" -le 41 ]; do
        set -- --platform "manylinux_2_${n}_$arch" "$@"
        n=$((n + 1))
    done
    docker run --rm "$image" python3 -m pip install -q --ignore-installed \
        --only-binary=:all: --dry-run --report - "$@" 'faster-whisper==1.2.1' 'rapidocr==3.10.1' \
        > "$tmp/$arch"
done
jq -ers '
    def packages: [.install[] | {
        name: (.metadata.name | ascii_downcase | gsub("_"; "-")),
        version: .metadata.version,
        hash: .download_info.archive_info.hashes.sha256
    }] | sort_by(.name);
    map(packages) as [$arm, $amd] |
    if ($arm | length) == 0 or ($arm | map(del(.hash))) != ($amd | map(del(.hash)))
    then error("Dependency versions differ between platforms") else . end |
    "# Faster-Whisper and RapidOCR bindings only. CPython 3.12 on Linux amd64 and arm64.",
    (range($arm | length) as $i |
        ([$arm[$i].hash, $amd[$i].hash] | unique |
            map(if test("^[a-f0-9]{64}$") then " --hash=sha256:" + . else error("Bad hash") end) | join("")) as $hashes |
        "\($arm[$i].name)==\($arm[$i].version)\($hashes)")
' "$tmp/aarch64" "$tmp/x86_64"
