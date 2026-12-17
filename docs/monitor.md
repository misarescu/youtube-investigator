# Opt-in monitoring

Each saved monitor belongs to the configured agent and provider within one trusted database.
Creation schedules an immediate first run. Only an explicit tick does work. No daemon starts,
no media or captions are acquired and no notifications are sent. Use the local CLI or the
stdio MCP tool `monitor` with the same JSON object under `request`.

Run this example with an activated virtual environment. It uses fictional evidence.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$(mktemp -d)/monitor.sqlite3"
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Synthetic example'
created=$(yt-investigator monitor '{"action":"create","query":"revenue","interval_seconds":60,"max_runs":4}')
id=$(printf '%s' "$created" | python -c 'import json,sys; print(json.load(sys.stdin)["monitor_id"])')
yt-investigator monitor '{"action":"tick"}'
yt-investigator monitor "{\"action\":\"status\",\"monitor_id\":\"$id\",\"run\":1}"
yt-investigator monitor "{\"action\":\"stop\",\"monitor_id\":\"$id\"}"
```

The first observation adds one citation and its video ID. Resolve the citation separately
with `yt-investigator evidence EVIDENCE_ID`. All results remain unverified.

## Choose one scope at creation

| Input | Observation |
| --- | --- |
| `query` | Up to 100 ranked active local citations and their video IDs using whole-word search. |
| `channel_id`, `topic` or both | First page of up to 50 video IDs from the configured search provider (`channel_id` accepts `UC…` or `@handle`). Uses shared quota, cache and cooldown rules. |
| `entity` | Active findings whose exact subject or object matches the label. |
| `claim_id` | An existing active claim and active findings that share an exact citation with it. |

Ledger observations include up to 100 finding-to-citation references, newest findings first.
The output groups IDs by kind, including `relationship` and `conflict`, alongside `citations`
and `videos`. A conflict records a submitted candidate. Monitoring does no inference.
When the watched claim disappears, its scope becomes empty.

## Scheduling and recovery

Use cron or another trusted scheduler to invoke `yt-investigator monitor '{"action":"tick"}'`
with the same database, provider and agent settings. Each invocation attempts at most one
due schedule, oldest due first. Supply `monitor_id` to check a particular schedule. A tick
never forces early execution. An unscoped tick returns `idle` when nothing is due.

* `interval_seconds` defaults to 3600 and accepts 60–604800. Missed intervals coalesce.
* `daily_budget` defaults to 10 attempts per Pacific day and accepts 1–1000.
  `max_runs` defaults to 24 lifetime attempts and accepts 1–1000. All attempts count,
  including local reads, cache hits, failures and interruptions. Provider limits also apply.
* `stop` is permanent. An in-flight provider call may finish but cannot publish its result.
  After a crash the next check recovers an expired 120-second lease as `interrupted`.
  The last checkpoint survives, and the original interval and budget still apply.
* `status` returns the latest observation or a specific one-based `run`. Times are Unix
  seconds. The schedule state and observation state are independent. Compare `runs` to
  detect a tick that returned the previous observation.

The first observation reports all visible IDs as added. A complete observation compares
against the last complete window plus the most recent partial window. Partial observations
report additions only. Older partial-only IDs can reappear as additions. Failed observations
preserve the checkpoint. A removal means an ID left the observed scope. Search rankings,
provider coverage, expiry and source deletion can all change visibility. No result proves
that a video was deleted or that a statement is true.

Protect the database, queries, labels and backups. Up to 1000 monitors, including stopped
ones, are retained per database. Schedules and their ID-only observation history expire
30 days from creation and are pruned on the next successful monitor operation. Idle databases
and backups require operator cleanup.
