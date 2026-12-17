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
* `YOUTUBE_DAILY_BUDGET` sets one limit on all provider units per Pacific day
  (default 10,000, range 1–1,000,000,000). `DISCOVERY_DAILY_BUDGET` also limits
  search calls (default 100). A saved page additionally uses its investigation's
  own search allowance. The lowest limits seen during the day persist until
  midnight in `America/Los_Angeles`, including on daylight saving transitions.
* `YOUTUBE_CACHE_SECONDS` defaults to 300 and accepts 0–3600. The newest 64
  public search, channel, metadata and comment responses fit in the cache, each up to
  2 MiB. The shorter of the writing and reading clients' lifetimes applies.
  Zero disables reuse and storage for the caller. A hit still requires an API
  key and consumes no units, request slot or search allowance. Enrichment and refresh
  bypass completed entries. Source deletion and applied expiry clear the cache
  and invalidate outstanding writes in the same transaction.

## Daily ledger

| YouTube Data API request | Units per dispatch |
| --- | ---: |
| `channels.list` for a handle, `videos.list`, `commentThreads.list` | 1 |
| `search.list` | 1 |
| `captions.list` | 50 |
| `captions.download` | 200 |

[YouTube's quota schedule](https://developers.google.com/youtube/v3/determine_quota_cost)
gives search its own bucket. The local ledger counts search in both the
combined budget and the search limit. It cannot observe charges made by other
applications. Each page, fresh lookup and authorized download is a separate
request. The workspace reserves units, any search allowance and a minute slot
in one transaction before dispatch. A rejected reservation sends no request
and returns a retry delay. Network failures, interruption after reservation
and invalid replies still count. Failed live calls never use fixtures.

`yt-investigator diagnostics '{}'` reports `youtube_units_spent` and
`youtube_unit_budget` alongside `youtube_search_spent` and `youtube_search_budget`
for the current Pacific day. Synthetic calls simulate the same charges under
the separate `fixture_` prefix. Schema 13 carries forward each search recorded
by schema 12 as one unit. Earlier non-search requests were never recorded.

## Concurrent requests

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

Run `cargo test --locked --offline` from the repository root for fixture and quota checks. Live credentials, service quotas and multi-host filesystems are outside the offline tests.
