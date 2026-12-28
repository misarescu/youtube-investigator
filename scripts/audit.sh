#!/bin/sh
# Query OSV with names and versions only. Fail on any unreviewed advisory. See ARCHITECTURE.md for the reviewed ones.
set -eu
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
awk -F '"' '
    /^name = / { name=$2 }
    /^version = "/ { version=$2 }
    /^source = "registry\+/ { print "crates.io", name, version }
' Cargo.lock > "$tmp/packages"
awk -F '[= ]+' '/^[a-zA-Z0-9_.-]+==/ { print "PyPI", $1, $2 }' locks/media.txt >> "$tmp/packages"
jq -Rn '{queries: [inputs | split(" ") |
    {package:{ecosystem:.[0], name:.[1]}, version:.[2]}]}' < "$tmp/packages" > "$tmp/query"
curl --fail --silent --show-error --max-time 60 -H 'Content-Type: application/json' \
    --data-binary @"$tmp/query" https://api.osv.dev/v1/querybatch > "$tmp/report"
jq -er --slurpfile request "$tmp/query" '
    $request[0].queries as $q |
    if (.results | type) != "array" or (.results | length) != ($q | length)
      then error("Incomplete OSV response") else . end |
    [.results | to_entries[] | .key as $i |
        .value.vulns[]? | "\($q[$i].package.ecosystem) \($q[$i].package.name) \($q[$i].version) \(.id) \(.modified)"] | unique as $hits |
    # OSV querybatch can truncate the reviewed revision to microseconds.
    "crates.io chrono 0.4.46 RUSTSEC-2026-0543 2026-11-17T10:15:02.344223" as $revision |
    "PyPI pillow 13.0.0 GHSA-rr9w-vmjp-9cg9 2026-12-22T00:45:13.627279" as $pillow |
    [$revision + "Z", $revision + "779Z", $pillow + "Z", $pillow + "936Z"] as $reviewed |
    "\($q|length) locked packages checked",
    ($hits[] | "Advisory: " + .),
    if (($hits - $reviewed) | length) > 0 then error("Review advisories") else "OK" end
' "$tmp/report"
