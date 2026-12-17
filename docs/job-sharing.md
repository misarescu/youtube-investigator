# Shared transcription jobs

Each successful submission returns a new `job_id`. Keep that ID for status, cancellation
and retry. Equal `work_id` values mean the submissions share one worker attempt. Job
listing and pagination show one entry per subscriber. Anyone with access to this local
queue can list and cancel handles. Use separate databases for separate trust domains.

## Try it offline

Run these commands with the Rust CLI on PATH with no
worker watching the temporary database. The synthetic file is a queue fixture only.

```sh
demo="$(mktemp -d)"
export IMPORT_ROOT="$demo/media" EVIDENCE_DB="$demo/queue.sqlite3"
mkdir "$IMPORT_ROOT"
printf 'synthetic fixture' > "$IMPORT_ROOT/demo.wav"
yt-investigator submit-job abcdefghijk demo.wav --origin fixture
yt-investigator submit-job abcdefghijk demo.wav --origin fixture --priority 2
yt-investigator jobs --state queued
yt-investigator cancel-job FIRST_JOB_ID
yt-investigator job-status SECOND_JOB_ID
yt-investigator cancel-job SECOND_JOB_ID
```

Replace the placeholders with the two returned job IDs. Note that `submit-job` requires `IMPORT_ROOT` explicitly (it does not fall back to the current working directory), `yt-investigator retry-job JOB_ID` requeues a failed job with its original input, and executing queued jobs requires [local inference dependencies](ingestion.md#local-transcription-faster-whisper) and `yt-investigator worker`. The second job stays queued
after the first cancellation. The last cancellation releases the queue slot and, for
running work, revokes the worker lease. A cancelled handle stays cancelled even when
other subscribers receive a source. Cancellation cannot undo committed evidence.

## Sharing and retries

- Only queued and running work can be joined. Every caller passes the usual input
  checks, including explicit confirmation and current catalog permission for
  `acquire_audio`. Matching requests share the same video ID, input kind, root,
  requested language (including automatic detection), and model configuration.
  Local requests also match the relative file name, descriptor identity and origin.
  Windows uses the opened file's volume serial number and file index. Replacing a
  recording or model file with a different file of the same size and timestamps
  creates separate work.
  Archive requests match the entire validated catalog fingerprint.
  [URL audio](ingestion.md#url-audio-opt-in) requests match the video ID and
  `no_expiry`, so two agents asking for the same video share one download.
- Use identical settings, stable read-only inputs and the same immutable model on
  every process. Submission checks file metadata for configured model directories.
  The worker computes the
  actual model revision from local content. Changed model settings require a fresh
  submission. A misconfigured worker can fail a claimed job.
- A failed job stays failed until its subscriber explicitly retries. Retry preserves
  the handle and original input, creates a fresh attempt or joins matching active work,
  and leaves other failed handles alone. Workers still recheck the file or approved
  catalog entry. Changed inputs require fresh submissions. A later submission after
  success runs again and may resolve to the same evidence version.
- A retry continues a long recording after its last finished
  [window](ingestion.md#long-recordings) when the audio, model, language request
  and window settings are unchanged. Otherwise it starts again. Progress, ETA and
  real-time factor are the same for every subscriber of one attempt.

## Capacity and ordering

`MAX_QUEUED_JOBS` defaults to 1,000 distinct waiting attempts. Joining existing
work remains possible when full, up to 1,000 active subscribers per attempt.
`WORKER_CONCURRENCY` separately limits running attempts. The limits exclude terminal
history, which remains in SQLite. Configure all processes consistently.

`priority` (CLI `--priority`) accepts integers from 0 to 10 and defaults to 0.
Each point of the highest active subscriber priority advances the attempt's place
by one minute of queue time. A new priority-10 submission cannot pass work that
has already waited ten minutes. Equal priorities use arrival order. Cancellation
removes the subscriber's priority. Running work is never preempted.

On Linux and macOS, run `cargo test --locked --offline --test worker` for offline supervisor, sharing, retry, cancellation and authorization checks. The tests use synthetic substitutes for FFmpeg and inference.
