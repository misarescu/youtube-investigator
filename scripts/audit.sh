#!/bin/sh
# Query OSV with names and versions only. These maintenance notices are tracked
# in issue 19. Fail on any new advisory or a stale exception.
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
    ["chrono RUSTSEC-2026-0543","chrono-tz RUSTSEC-2026-0555"] as $accepted |
    [.results | to_entries[] | .key as $i |
        .value.vulns[]? | "\($q[$i].package.name) \(.id)"] | unique as $hits |
    "\($q|length) locked packages checked",
    ($hits[] | "Advisory: " + .),
    if $hits != $accepted then error("Review new advisories or stale exceptions") else "OK" end
' "$tmp/report"
