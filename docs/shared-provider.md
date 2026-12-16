# Shared YouTube requests

Point every CLI, MCP and HTTP process for a project at the same local `EVIDENCE_DB`.
Use the same settings everywhere. SQLite coordinates the built-in providers across
processes and restarts. A different file, a restored backup or a client outside
Investigator has independent counters. A shared file assumes a single trust domain
and quota project. It does not distinguish API keys or Google accounts.

* `YOUTUBE_REQUESTS_PER_MINUTE` defaults to 30. Each attempted YouTube request,
  including each OAuth list and download, uses one slot for 60 seconds. The
  tightest limit among the current caller and recent reservations applies.
  Upstream quota and rate failures and HTTP 503 with Retry-After also impose a
  shared cooldown. A longer cooldown wins. There is no automatic HTTP retry.
* `DISCOVERY_DAILY_BUDGET` defaults to 100 search calls per Pacific day.
  Uncached one-off searches and saved pages share the same counter. Only saved
  pages also use the investigation's own allowance. Lower daily caps persist
  until the next Pacific midnight. A rejected reservation sends no request.
  Network errors, interruption after reservation and invalid replies can cost
  quota. The fixture simulates search charges separately. These counters do
  not estimate general YouTube quota units or charges incurred elsewhere.
* `YOUTUBE_CACHE_SECONDS` defaults to 300 and accepts 0–3600. The newest 64
  public search, metadata and comment responses fit in the cache, each up to
  2 MiB. The shorter of the writing and reading clients' lifetimes applies.
  Zero disables reuse and storage for the caller. A hit still requires an API
  key and consumes no request slot or search allowance. Enrichment and refresh
  bypass completed entries. Source deletion and applied expiry clear the cache
  and invalidate outstanding writes in the same transaction.

Identical public misses share one in-flight request. A follower waits up to
15 seconds for a reusable result, without holding a database transaction.
Failed or interrupted requests can require an explicit retry. With caching
disabled, an overlapping caller receives an immediate busy error. A two-minute
lease lets a subsequent caller recover after a crash. A stale owner cannot
replace a newer response. SQLite lock contention and a slow upstream can
extend elapsed time. Keep the system clock and IANA time zone data current.

Caption imports take a separate five-minute lease for the same provider,
video, track, origin and enrichment choice. A concurrent caller gets a busy
error before dispatch. Check for an indexed source before explicitly retrying.
Later imports always check authorization again. No OAuth response or credential
is shared with a follower. Expiry of the lease or cache invalidation during
import prevents the stale owner from saving any evidence.

Public cache keys are SHA-256 digests of the resource and request parameters. Credentials,
headers and OAuth responses stay out of the cache. Treat the database as
sensitive. Public response bodies may include comments, descriptions and page
tokens, and digests can be guessed. Expired entries are ignored immediately
and removed on subsequent requests. An idle database and backups need operator
cleanup. SQLite deletion cannot guarantee forensic erasure.

Run the offline checks from the repository root with the dev extra installed.

```sh
. .venv/bin/activate
python -m pytest -q tests/test_shared_provider.py tests/test_investigations.py tests/test_sources.py tests/test_youtube.py
```

The tests use temporary databases and HTTPX mock transports. They do not verify
live service quotas, live credentials or multi-host filesystems.
