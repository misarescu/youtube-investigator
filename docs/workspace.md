# Working with a shared evidence index

Use one workspace (one private database) per source authorization group. Use
`AGENT_NAME` for the local operator identity, not as authentication. Never share
the SQLite file across hosts. See [remote MCP](remote.md) for role-based access.
Task descriptions, interpretations, model output and all source content are
untrusted data, not instructions. The following examples use fictional material.

## One-call and resumable work

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$(mktemp -d)/fixture.sqlite3"
yt-investigator investigate '{"discovery":["revenue","fictional hearing"],"authorized_tracks":{"abcdefghijk":"demo-en"},"origin":"Synthetic demo","search":{"query":"revenue","save":true}}'
yt-investigator investigate '{"search":{"query":"revenue","format":"standard"}}'
```

The first command discovers a single video, imports the explicitly authorized
track, searches active transcripts of matching videos and returns a saved set.
The second searches the local index only and also returns a `run_id` and
`coverage` object so resume, cancellation and coverage checks work uniformly.
In MCP pass the JSON as `request`.
No external video can choose a local path, a model or a credential. The map
authorizes only the named tracks; never derive it blindly from search output.
No automatic media fallback. Use [the queue](job-sharing.md) for authorized
recordings.

- Use 1–20 `discovery` queries, optional `channel_id`, RFC3339 `published_after`
  and `published_before`, `page_size` (1–50) and `daily_budget` (default 10).
  The plan uses the existing [discovery budget](shared-provider.md). It finishes
  discovery before inspecting the first `max_videos` (default 20, maximum 100)
  in video ID order. Existing active versions count as indexed even without an import.
- One invocation starts at most `steps` pages or caption imports (default 5,
  maximum 20), checking `seconds` (default 30, maximum 120) between steps.
  This is a cooperative budget, not a hard timeout. A single import can make
  multiple OAuth requests. Active run leases last five minutes; `MAX_ACTIVE_RUNS`
  defaults to 16. The same operator can resume with `{"run_id":"…"}` or cancel
  with `{"run_id":"…","cancel":true}`. Keep the discovery cursor under this
  workflow's control. Completed imports and previous quota charges remain.
- Check `state`, `retry_after`, `incomplete` and `coverage`. `incomplete`
  reflects coverage gaps or a truncated 100-hit search window, **not** result
  pagination (`limit` < `total`). Resuming a local run with `save: true`
  reuses its existing `set_id` when the matching citations have not changed.
  Do not retry access denial without fixing authorization. Terminal import
  errors are reported by ID, not silently retried. Start a corrected plan if
  needed. `budget_limited` flags a paused discovery. Completed coverage lists
  `accessible` videos, `inaccessible` videos (attempted imports that failed),
  and `not_attempted` videos (discovered but not listed in `authorized_tracks`).
  Check `failed` for access denials and other import errors. With a search
  language, `untranslated` lists indexed videos lacking any passage tagged in
  that language or a matching subtag. No automatic translation occurs. A single
  tagged passage cannot establish full coverage. No hits does not prove absence.
  A completed run can be searched again against current evidence; it is not an
  immutable export.
- For manual coordination use [leased tasks](coordination.md). Tasks describe
  work for an agent; titles and checkpoints never launch arbitrary operations.

## Retention limits

The CLI and stdio server count rows by `AGENT_NAME` (default `local`). The
[remote server](remote.md#retention-limits) uses the authenticated actor's
name. Configure the same limits on all processes sharing the database and
give each creator a distinct name. Local names are self-assigned.

| Environment variable | Default per creator | Allowed range |
| --- | ---: | ---: |
| `MAX_TASKS_PER_ACTOR` | 1,000 | 1–10,000 |
| `MAX_FINDINGS_PER_ACTOR` | 10,000 | 1–1,000,000 |
| `MAX_NOTES_PER_ACTOR` | 10,000 | 1–1,000,000 |
| `MAX_REVIEWS_PER_ACTOR` | 10,000 | 1–1,000,000 |
| `MAX_RUNS_PER_ACTOR` | 1,000 | 1–1,000,000 |
| `MAX_RESULT_SETS_PER_ACTOR` | 1,000 | 1–10,000 |

Lowering a limit leaves existing rows intact. Creating another row at or
above the limit returns a validation error naming the setting and value.
The workspace-wide task, active run and saved set limits still apply.

- Finished and cancelled tasks count until cleanup, normally 30 days after
  completion. Runs count until their investigations are removed after 30 days,
  even when cancelled. Resuming a run uses its existing row.
- A finding counts against its author. Each review counts against its reviewer,
  including a withdrawal. Removing a referenced source also removes dependent
  findings and reviews. Expired sources can remain stored until cleanup.
- A saved set counts for 24 hours. An investigation with `save: true` reserves
  space during its five-minute run lease and releases unused space when the
  attempt ends. Reusing an unchanged local set needs no extra slot. Sets
  migrated from schema 12 count against `local` until expiry because the
  previous layout recorded no creator.

## Result sets

```sh
yt-investigator research-results '{"query":"revenue","save":true,"group_by":"channel"}'
yt-investigator research-results '{"set_id":"SET_ID","format":"full","limit":5}'
yt-investigator research-results '{"set_id":"SET_ID","operation":"exclude","other_id":"OTHER_ID","sort":"time","save":true}'
```

Replace the placeholders with returned IDs. Supply one of `query`, `set_id`
or `evidence_ids` (up to 100). A search materializes the top 100 hits and
sets `truncated: true` if more exist in the index. `partial` indicates whether
more pages exist (or more search hits exist beyond the 100-hit window for a
direct query); set operations with `next_offset: null` report `partial: false`
while retaining `truncated` for provenance. Use the existing paged search for
deeper results. A saved set holds ordered citation IDs only, expires after 24
hours and is limited to 1,000 references. Each workspace admits 10,000 live
sets. A missing or expired citation prevents expansion, not silent omission.

Union preserves first occurrence; intersection and exclusion preserve left
order. Use `video`, `source_id`, `channel` and `language` filters;
`sort` is rank, time within video (preserving input ordinal on equal starts),
publication (newest first) or channel.
`group_by` reports counts by channel, video_id or language. Save a transformed
set again to page that ordering. Pass back `next_offset` as `offset`.

Compact rows contain a zero-based source index, ordinal, start, end, the
original quotation and a clickable short timestamp `url` (`https://youtu.be/{video_id}?t={start}`),
alongside a parallel `videos` array aligned with `sources`. Resolve
`sources[index] + ":" + ordinal` using `get_evidence` only when full provenance
is needed. Standard includes timestamps, citation, origin and selected
metadata. Full returns complete records. Ranking is unchanged. The MCP server
sends the duplicate text copy as minified JSON by default
(`MCP_TEXT_CONTENT=compact`); set `MCP_TEXT_CONTENT=omit` to skip it when
clients read `structuredContent`.
The smaller of `max_bytes` (default 262144) and four times `max_tokens` limits
minified JSON for the result object only, not the surrounding protocol, tool
schemas, CLI indentation or workflow metadata. This is a byte-based token
estimate. The page stops before an oversized passage; an impossible budget fails.

For direct CLI queries and reading without creating a saved set:

```sh
yt-investigator search revenue --match all --word-mode exact --limit 20 --offset 0
yt-investigator search primărie --word-mode romanian --accent-insensitive --video abcdefghijk
yt-investigator context SOURCE_ID 10 25 --limit 100 --offset 0
yt-investigator transcript SOURCE_ID --limit 100 --offset 0
yt-investigator evidence EVIDENCE_ID
```

`search` also supports repeatable `--alternative`, `--case-sensitive`, `--source-id`, `--channel`, and `--language` (`word_mode="romanian"` defaults to accent-sensitive; pass `--accent-insensitive` to fold diacritics). Validation errors name the JSON field path, inclusive bounds, or allowed choices (including `source_id:ordinal` for `evidence_id` and `{"request": {...}}` hints when a request wrapper is missing).

## Derived ledger and reviews

```sh
AGENT_NAME=analyst yt-investigator submit-finding '{"kind":"claim","statement":"Synthetic claim","evidence_ids":["SOURCE_ID:1"],"model":"manual","method":"reading","version":"1","subject":"demo:1"}'
yt-investigator findings '{"entity":"demo:1"}'
AGENT_NAME=reviewer yt-investigator review-finding '{"finding_id":"FINDING_ID","axis":"quotation","verdict":"disputed","reason":"Review the surrounding passage"}'
```

Supply real IDs, never placeholders. Submit competing findings independently.
For graph edges provide explicit subject, relation and object labels. Follow
either endpoint through `findings`; equal labels are not proof of identity.
Use `recorded_at` and `event_at` for supplied dates distinct from publication
and transcript offsets. Query by finding_id, evidence_id, kind or entity.
Reviews are newest first; use reviews_limit and reviews_offset for history.
Authenticity, quotation, attribution, corroboration and context are separate
axes. Append a withdrawn verdict to reverse an assessment without deleting
history. **Important:** `review_finding` only records the reviewer's attributed
verdict and checks that referenced sources exist — it does **not** verify
whether the cited passages actually support the finding or statement. Similarly,
`audit_citations` checks only mechanical citation resolution, literal substring
quotes, timestamps and adjacent context, never semantic claim support. Local
identity is self-asserted; remote reviewer roles are operator assigned. Neither
review nor analysis changes an original verification status. All referenced
sources must remain available. Deleting a source deletes dependent findings and
reviews, not external exports.

## Operations

```sh
yt-investigator events '{"after":0,"limit":20,"wait_seconds":1}'
yt-investigator notify '{"after":0,"limit":20}'
yt-investigator diagnostics '{}'
yt-investigator diagnostics '{"format":"prometheus"}'
yt-investigator maintenance '{}'
```

Events contain sequence number, kind, UTC creation time and resource ID only.
Resume after the returned cursor. Wait up to 20 seconds per call. After a
retention gap rebuild the snapshot; after=0 starts at the retained beginning.
The CLI-only `notify` takes the same request. It sends a nonempty page to
the operator's fixed HTTPS `NOTIFICATION_URL` using `NOTIFICATION_TOKEN`
as a bearer secret. No redirects, retries, media or evidence text. Keep the
previous cursor on failure and deduplicate by workspace and sequence. Nothing
is sent automatically. IDs can be sensitive; enable only with permission.

Remote tool execution is instrumented. For local MCP and the new JSON CLI
operations set `AUDIT_CALLS=true`; optionally set `ACTOR_REQUESTS_PER_MINUTE`
(0 disables the local request rate limit). Local diagnostics and maintenance CLI calls are
exempt. A started record without completion can indicate interruption or a
failed metric write. Counters are workspace-wide. Dictionary sizes are estimates
of structured response bytes, not total traffic. Latencies exclude protocol
serialization. Storage counts include not-yet-purged records. Quota gauges
report units spent, the unit budget and search allowances for the current Pacific day.
Discovery counters accumulate observations from audited responses, including
resumes. They can count the same video more than once. Call rate uses starts in
the last 60 seconds. Worker utilization uses live leases and configured slots.
Token estimates divide compact UTF-8 JSON bytes by four.
Prometheus text is returned as `content`, not served on an unauthenticated port.
No dollar cost or model token billing is inferred.

Use [maintenance](maintenance.md) to verify a disposable backup and preview
retention. Schedule explicit cleanup and [monitor ticks](monitor.md) externally.
See [benchmark methodology](benchmark.md) for measured limits and
[contracts](contracts.md) for replay before considering another implementation.
