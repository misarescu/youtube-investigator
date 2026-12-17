"""Check every locked crate and wheel against the OSV advisory database.

Sends package names and versions from Cargo.lock and locks/*.txt to api.osv.dev
and nothing else. Exits 1 when a locked version has an advisory that is not
listed in ACCEPTED.
"""

import json
import re
import sys
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
API = "https://api.osv.dev/v1/querybatch"

# Advisories reviewed and accepted, each with the reason. Remove an entry as soon
# as it no longer applies. Never list an advisory that describes a vulnerability
# reachable from this code.
ACCEPTED = {
    "RUSTSEC-2026-0543": "chrono: maintenance notice, no vulnerability. Replacement is tracked.",
    "RUSTSEC-2026-0555": "chrono-tz: maintenance notice, no vulnerability. Replacement is tracked.",
}


def locked() -> list[tuple[str, str, str]]:
    """Every (ecosystem, name, version) the release builds from."""
    found = set()
    cargo = tomllib.loads((ROOT / "Cargo.lock").read_text())
    for package in cargo["package"]:
        if package.get("source", "").startswith("registry+"):
            found.add(("crates.io", package["name"], package["version"]))
    for lock in sorted((ROOT / "locks").glob("*.txt")):
        for line in lock.read_text().splitlines():
            if pin := re.match(r"([A-Za-z0-9_.-]+)==([^\s;\\]+)", line.strip()):
                found.add(("PyPI", pin[1], pin[2]))
    return sorted(found)


def advisories(packages: list[tuple[str, str, str]]) -> dict[tuple[str, str, str], list[str]]:
    hits = {}
    for start in range(0, len(packages), 500):
        batch = packages[start : start + 500]
        body = json.dumps(
            {
                "queries": [
                    {"package": {"name": name, "ecosystem": ecosystem}, "version": version}
                    for ecosystem, name, version in batch
                ]
            }
        ).encode()
        request = urllib.request.Request(
            API, body, {"Content-Type": "application/json", "User-Agent": "lock-audit"}
        )
        with urllib.request.urlopen(request, timeout=60) as response:
            results = json.load(response)["results"]
        if len(results) != len(batch):
            raise RuntimeError("OSV answered for a different number of packages than were sent")
        for package, result in zip(batch, results, strict=True):
            if ids := [item["id"] for item in result.get("vulns", ())]:
                hits[package] = ids
    return hits


def main() -> int:
    packages = locked()
    hits = advisories(packages)
    open_ids = 0
    for (ecosystem, name, version), ids in sorted(hits.items()):
        for advisory in ids:
            reason = ACCEPTED.get(advisory)
            open_ids += reason is None
            print(
                f"{'accepted' if reason else 'OPEN':8} {advisory} {ecosystem} {name} {version}"
                + (f" ({reason})" if reason else "")
            )
    unused = sorted(set(ACCEPTED) - {advisory for ids in hits.values() for advisory in ids})
    for advisory in unused:
        print(f"stale    {advisory} no longer matches a locked package. Remove it from ACCEPTED")
    print(f"{len(packages)} locked packages checked, {open_ids} open advisories")
    return 1 if open_ids or unused else 0


if __name__ == "__main__":
    sys.exit(main())
