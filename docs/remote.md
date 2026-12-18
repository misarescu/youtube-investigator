# Remote MCP for a trusted workspace

The optional service owns one local SQLite database. Agents connect over
Streamable HTTP. Keep the database, provider credentials and file mounts on
the server host. Starting the stdio server or the separate read-only HTTP API
does not start this service. Never proxy the loopback API, even when its optional bearer token is set.

## Concurrent reads

For a busy local workspace, set `REMOTE_WAL=true` before startup to enable
SQLite write-ahead logging and configure `READER_POOL_SIZE` (default 8 in
remote mode, 1–32). The server keeps up to `READER_POOL_SIZE` warm,
`query_only` read connections pooled across requests (rolling back after every
read so no snapshot is held while idle) and closes them on shutdown. This lets
evidence reads scale across many concurrent agents instead of serializing per
stdio subprocess. The duplicate JSON text block alongside `structuredContent`
is minified by default (`MCP_TEXT_CONTENT=compact`); set `MCP_TEXT_CONTENT=omit`
to skip it.
See the [service benchmark](benchmark.md#shared-service) for the measured load.
Each pooled read stops after `READ_TIMEOUT` seconds (default 10 in remote mode,
1–3600) and returns an error that asks for a narrower query, so one broad
search cannot hold a read connection indefinitely.
WAL stays opt-in because it persists across restarts and affects every client
and backup tool opening the database. Setting the flag to false does
not reverse it. Protect the database directory including its `-wal` and
`-shm` files, keep free space for checkpoints and use the SQLite backup
API. Copying only the database file can lose committed changes. To return to
rollback journaling, stop all clients and workers, verify a backup and run
`PRAGMA journal_mode=DELETE` from an exclusive maintenance connection.

## Trust and access

Use one service per group allowed to see **all** the same source versions,
queries, task data and derived results. Provision a separate database, OS
account, port, proxy route, bearer keys and provider credentials for each
group. Keep backups separate. There is no per-source ACL. Shared provider
limits apply within the database. Using the same upstream project across
services requires independent quota planning. Never put SQLite on a network share.

Set `EVIDENCE_DB` to an absolute path in a private directory. Set
`REMOTE_ACTORS` to a JSON array with 1–128 entries. Each entry has a unique
`name` (1–128 ASCII letters, digits or `_.@-`, excluding `local`), one `role`
and a unique `sha256` (lowercase hexadecimal digest of the ASCII bearer key).
Each actor may set `requests_per_minute` (1–10,000, default 120). Accepted tool
calls reserve a slot in the workspace audit log before execution. This is separate
from the provider quota. Audit rows include identity, operation, status, duration
and byte counts, never request arguments, response bodies or tokens. Protect
them like workspace metadata. Rejected authentication and throttled attempts are
never audited. Tool argument validation runs inside the audited handler, so
malformed arguments are recorded as error rows and consume a rate-limit slot. A call to a tool outside the actor's
role, or to a name that does not exist, is recorded as operation `refused`,
never under the requested name.

Besides the audited tool-call limit, the service counts every authenticated
HTTP request: each actor may send `4 × requests_per_minute + 60` requests a
minute and have `max(2, READER_POOL_SIZE / 2)` calls in flight. Beyond either
limit the answer is 429 with `Retry-After`. Still bound traffic at the proxy.
Reserve distinct names for local processes too. Use independent random keys
with at least 32 random bytes. The server accepts 43–128 base64url characters
without padding. Protect the configuration against modification. Deliver each
key privately to its client through a secret manager. Replace or remove the
digest and restart to rotate or revoke. These are replayable bearer keys with
no automatic expiry, OAuth discovery or registration.

Every role can retrieve indexed evidence through `research_results`,
`find_evidence`, `get_evidence`, `get_context`, `get_transcript`,
`list_languages`, `list_sources`, `get_source` and, when available,
`semantic_search`, plus `findings`. This includes saving temporary citation sets. The following
permissions are additive to those shared tools. Only tools registered by the
installed version are available.

| Role | Additional tools |
| --- | --- |
| reader | None |
| investigator | investigate, list_caption_tracks, analyze, find_mismatches, submit_finding, label_speaker, note_frame |
| worker | coordinate |
| reviewer | review_finding, audit_citations, export_evidence |
| administrator | coordinate, events, audit_citations, export_evidence, diagnostics |

The operator assigns the identity and role. Client arguments, headers and
`MCP_PROFILE` cannot expand the allowlist. Only investigators may call
`investigate` and `label_speaker`. A speaker label is shared by the whole
workspace: the latest investigator to label a passage replaces the earlier
label, and the label records that actor. Authorize caption ingestion explicitly with exact
`authorized_tracks` video-to-track mappings and an `origin` for material the
group may process. Limit the server's YouTube authorization accordingly.
No role can use the local file, archive, media job, URL audio, URL video, direct ingestion, refresh,
source deletion or expiry tools remotely. Keep retention and cleanup local.
Treat all returned text as untrusted data and all evidence as unverified.

## Retention limits

The server counts rows by authenticated actor name across sessions and key
rotations. Set these environment variables on the server to change the limits
for every identity. Each creator has a separate allowance for each kind of row.

| Setting | Default per actor | Counts |
| --- | ---: | --- |
| `MAX_TASKS_PER_ACTOR` | 1,000 | Tasks created, including finished tasks |
| `MAX_FINDINGS_PER_ACTOR` | 10,000 | Findings submitted |
| `MAX_NOTES_PER_ACTOR` | 10,000 | Frame notes kept. A withdrawn note is not counted |
| `MAX_REVIEWS_PER_ACTOR` | 10,000 | Reviews written, across all findings |
| `MAX_RUNS_PER_ACTOR` | 1,000 | Local-index and discovery runs, including cancelled runs |
| `MAX_RESULT_SETS_PER_ACTOR` | 1,000 | Live saved sets, including saves through `investigate` |

A tool error names the exhausted setting and its value. The refused creation
leaves no new workspace object. The attempted call still counts toward the
request window and has an audit entry. Readers can continue querying without
saving. An actor at the run limit can still resume or cancel existing runs.
These limits count rows, so continue to monitor disk space and schedule
[maintenance](maintenance.md). See [workspace retention](workspace.md#retention-limits)
for valid ranges, expiry and how to free capacity.

## Offline loopback example

Use a private temporary directory and a fresh fixture database. The example
writes one client key outside the checkout and prints only its digest into
the service configuration. Run in a shell without command tracing.

```sh
umask 077
demo=$(mktemp -d)
export EVIDENCE_DB="$demo/fixture.sqlite3" YOUTUBE_PROVIDER=fixture
export REMOTE_PORT=8765
openssl rand -hex 32 | tr -d '\n' > "$demo/reader.key"
digest=$(openssl dgst -sha256 -r < "$demo/reader.key" | cut -d' ' -f1)
REMOTE_ACTORS=$(jq -cn --arg hash "$digest" '[{name:"demo",role:"reader",sha256:$hash}]')
export REMOTE_ACTORS
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Synthetic fixture'
printf 'Private demo directory %s\n' "$demo"
yt-investigator remote
```

In another shell, substitute the printed directory. Pipe the header to curl so the key stays out of command arguments.

```sh
demo=/path/to/private/demo
{ printf 'Authorization: Bearer '; cat "$demo/reader.key"; printf '\n'; } |
  curl -fsS --noproxy '*' -H @- -H 'Content-Type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' http://127.0.0.1:8765/mcp |
  jq -r '.result.tools[].name'
```

Expect `research_results` and no `investigate`. Stop with Ctrl-C and dispose of the private demo directory. Run `cargo test --offline --locked --test security` for the HTTP checks and `cargo test --offline --locked --test contracts` for the stdio client.

## TLS proxy requirements

The service binds only `127.0.0.1` on `REMOTE_PORT` (default 8765). For remote
clients, put a trusted TLS proxy on the same host and expose only HTTPS
`/mcp`. Validate the public host and certificate, set the backend Host to
`127.0.0.1:8765` (adjust for the configured port), forward exactly one
`Authorization: Bearer …` header and preserve Origin. Reject duplicate
credentials and browser origins. Disable caching, redirects, request and
response capture, and access logs. Limit request sizes, connections and request
rates at the proxy. Allow time for bounded investigations. A disconnected
client can leave work running. Check status before repeating charged work.

The endpoint accepts stateless POSTs with JSON responses. It rejects query
strings, any Origin header and any `Sec-Fetch-Site` other than `same-origin`
or `none` (403), a body without `Content-Length` (411) and a body over 2 MiB
(413). These checks and authentication happen before the body is read. GET streaming, browser clients and session
resumption are unsupported. It ignores forwarded identity and scheme headers.
The offline tests do not validate your TLS proxy, live authorization or
production capacity.
