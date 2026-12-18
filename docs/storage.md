# Media storage

SQLite, its journals, the model and the working cache stay local. An operator can put authorized recordings under `IMPORT_ROOT` and generated frames and retained videos under `MEDIA_ROOT`. Each root can independently use a local directory, S3-compatible storage or WebDAV. Use a dedicated prefix per workspace and root. Keep the same settings on every client and worker that accesses those roots. Only the worker transfers recordings.

## Choose how to use a NAS

| Access | Best fit | Operator requirements |
| --- | --- | --- |
| WebDAV | The NAS already offers it and most writes are frames | Basic authentication, strong entity tags, ranged GET, MKCOL and MOVE. Uploads restart from zero and cost a full readback. |
| S3 server in Docker | Large retained recordings or unreliable connections | Run and maintain the service, scope keys to prefixes, configure incomplete-upload cleanup. Uploads can resume between parts. |
| NFS mounted by the OS | Trusted machines sharing a reliable network | Mount before startup and use the local backend. Require safe descriptor operations and atomic rename. Check mount availability before writing. |

Keep the database and working cache on local disk in all three cases. Trust a remote root as a whole. An operator must check server-side aliases and symbolic links. The application cannot detect them. A server redirect is always refused and the storage client ignores proxy environment variables.

## Configure the roots

Inject credentials through the process environment. Never put secrets in a URI, command line, transcript, job or repository. A root without a scheme names a local directory. For each of `IMPORT_ROOT` and `MEDIA_ROOT`, append these suffixes to the variable name.

| Suffix | Purpose |
| --- | --- |
| `_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY` | Required S3 pair for this root |
| `_S3_REGION` | Signing region, default `us-east-1` |
| `_S3_ENDPOINT` | Optional HTTPS origin with port if needed, without bucket, path or credentials |
| `_S3_PATH_STYLE` | Defaults to 1 with a custom endpoint, 0 otherwise. Set 0 for bucket-in-host addressing |
| `_USERNAME`, `_PASSWORD` | Required for WebDAV Basic authentication. Supply both through service secrets |
| `_ALLOW_HTTP` | Only 1 permits plaintext HTTP on a private network. Keep it off elsewhere. TLS verification cannot be disabled |

Example for Scaleway Object Storage in Paris, with credentials supplied by the service manager. Replace the example bucket with your own.

```sh
export IMPORT_ROOT=s3://example-research/inputs MEDIA_ROOT=s3://example-research/outputs
export IMPORT_ROOT_S3_REGION=fr-par MEDIA_ROOT_S3_REGION=fr-par
export IMPORT_ROOT_S3_ENDPOINT=https://s3.fr-par.scw.cloud MEDIA_ROOT_S3_ENDPOINT=https://s3.fr-par.scw.cloud
export IMPORT_ROOT_S3_PATH_STYLE=0 MEDIA_ROOT_S3_PATH_STYLE=0
yt-investigator storage check
```

For a self-hosted S3 service with a trusted certificate and path-style addressing, use these settings in a fresh environment with the two key pairs.

```sh
export IMPORT_ROOT=s3://research/recordings MEDIA_ROOT=s3://research/derived
export IMPORT_ROOT_S3_ENDPOINT=https://storage.example.org:9000 MEDIA_ROOT_S3_ENDPOINT=https://storage.example.org:9000
export IMPORT_ROOT_S3_PATH_STYLE=1 MEDIA_ROOT_S3_PATH_STYLE=1
yt-investigator storage check
```

Grant the input identity only `s3:GetObject` on `arn:aws:s3:::research/recordings/*`. Grant the output identity `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on `arn:aws:s3:::research/derived/*`. No bucket listing, creation or administration permission is needed. Apply a bucket lifecycle rule to abandon incomplete multipart uploads after a suitable recovery interval. Aborting can fail during an outage.

For WebDAV create separate input and output collections and grant the input account read-only access. Grant the output account read, create, overwrite, MOVE and delete within its collection. Inject the username and password for each root, then run the probe.

```sh
export IMPORT_ROOT=webdav+https://storage.example.org/recordings/
export MEDIA_ROOT=webdav+https://storage.example.org/derived/
yt-investigator storage check
```

WebDAV supports HTTP Basic only. Prefer HTTPS with a trusted certificate. For an explicitly trusted private network, `webdav+http://` also requires the corresponding root’s `_ALLOW_HTTP=1`. HTTP exposes reusable credentials and media on the connection. Private DNS names rely on the operator to resolve them to private addresses. No setting disables certificate verification.

The worker makes missing folders below the base collection with MKCOL. It uploads to a temporary sibling, verifies the size and SHA-256 by reading the object back, then publishes it with MOVE. A crash may leave a temporary file until retry or deletion. The final length is checked before delivery is recorded. An interrupted WebDAV upload starts at byte zero, including for large retained videos. Download resume still works. If ranged reads or MOVE fail on your NAS, choose S3 or mount NFS.

`storage check` is CLI-only. Place a small file of 2 to 1,024 bytes under `.yi-probe/read` in the input prefix for its read test. It never writes there. For outputs it writes, checks and deletes a unique test object under `.yi-probe/`. It reports a round-trip time in milliseconds and whether the server honored a range. For S3 output it also starts and aborts a multipart session without sending parts. On an input root the multipart flag describes only the protocol because the probe cannot test upload permissions.

## Queue and recover

```sh
yt-investigator submit-job abcdefghijk interviews/first.mp4 --origin 'Authorized recording' --analysis both
yt-investigator worker --once
yt-investigator jobs
yt-investigator diagnostics '{}'
```

Use a relative key of at most 1,024 UTF-8 bytes with slash separators. Empty components, dot components, backslashes, controls and `url-audio/` are refused. Submission reads only size and a strong entity tag in a single HEAD request within ten seconds. `MAX_MEDIA_BYTES` defaults to 256 MiB for speech. `MAX_VIDEO_BYTES` defaults to 1 GiB for visual jobs and has an 8 GiB ceiling. Both limits apply when requesting both analyses.

A worker copies the recording into a private, seekable file before decoding. It resumes partial downloads with a conditional range request and restarts if the server ignores the range. A changed entity tag, size or known SHA-256 fails the job. Submit the new version separately. The first download establishes the digest for that key, tag and size. A server that changes content without changing its entity tag violates the cache contract.

The worker makes up to five retries after transient failures with delays of 2, 4, 8, 16 and 32 seconds. A request stalls after 60 seconds without progress. `TRANSFER_TIMEOUT` defaults to 3,600 seconds (60–86,400) and is separate from `JOB_TIMEOUT`. Use `retry_job` after a failed input. A partial can survive for seven days unless evicted sooner. URL downloads still run one at a time. Remote input jobs use `WORKER_CONCURRENCY`.

A completed visual job is usable from the cache while its outputs are pending. S3 objects of 16 MiB or more use 16 MiB parts. The worker checkpoints the upload ID and finished part tags in SQLite, then confirms the final size. A failed delivery stays pending for the next pass after ten minutes. A lost worker lease can also delay recovery. Run a continuous worker for ongoing delivery. `worker --once` handles at most one job and drains eligible transfers within one transfer budget. Check `diagnostics.storage` for pending counts and oldest ages before stopping a worker.

## Size and protect the cache

Set `MEDIA_CACHE_DIR` to a private, durable directory dedicated to this database, outside all roots. With remote roots the default appends `.media-cache` to the database filename. Local-only workspaces keep the v1.6 default of `media-cache` beside the database. Drain pending work before changing cache locations. `MEDIA_CACHE_MAX_BYTES` defaults to 20 GiB (1 GiB–1 TiB). Allow at least the largest input plus pending uploads, staging for concurrent workers, and space for views. A visual job reserves 512 KiB per allowed image, twice that with remote output. Before writing larger batches, it checks that both the previous checkpoint and the new frames fit. A retained URL video needs a second copy while it moves into remote storage. For example, reserve at least 1 GiB + 600 MiB for a 1 GiB remote visual input with the default 600-image cap and a remote output, before counting other jobs.

Reservations are all or nothing. The cache evicts least recently used files first, skipping active inputs and pending uploads. Queued work reports `waiting_for_cache` or `waiting_for_upload` when space is temporarily unavailable. Jobs that cannot fit even alone fail. A lost cache can mean lost evidence while uploads are pending. Do not edit the cache manually. Its cap covers indexed content and reservations, excluding filesystem overhead and foreign files.

Only `get_frame` can fetch an image on demand. It checks the source, limits the request to one 2 MiB frame and ten seconds, verifies size and SHA-256, then checks availability again. Only local clients can receive a path to an evictable view. Other clients can ask for inline bytes. Recordings, credentials and storage keys are never returned by this operation.

## Moving a root and deleting evidence

Drain transfers, stop writers, back up SQLite and copy the entire prefix, preserving the relative keys and bytes. Change the environment for every client and worker. Verify representative citations and run the probe before restarting. No sync command or database rewrite is required. Keep `AUDIO_ARCHIVE_ROOT` local. URL audio requires a local `IMPORT_ROOT` and uses its dedicated `url-audio/` folder. For remote imports, use inline text for transcript ingestion or import files from a separate local session.

Removal and expiry hide citations immediately. The last reference queues deletion, which can be delayed by an unavailable server. Deletion is not forensic erasure. Versioned buckets can keep earlier versions, and snapshots and backups may retain bytes. Configure retention and deletion policies at the storage provider. A mounted NFS share is usable as a local media directory if the OS provides the required filesystem semantics. Keep SQLite on local disk.

## Live verification

For a disposable S3 output prefix, the manual test below uploads 1 GiB of generated data, reconnects between parts, interrupts a download, resumes it, verifies SHA-256 and confirms deletion. Run only with explicit authorization and adequate capacity.

```sh
cargo test --offline --locked --lib storage::transport::s3::tests::live_s3_resume -- --exact --ignored --nocapture
```

For an empty disposable WebDAV output collection, these manual checks use generated data only. The large check sends up to 1.5 GiB and reads back 1 GiB. Allow time for both directions. Remove the disposable collection after testing.

```sh
cargo test --offline --locked --lib storage::transport::webdav::tests::live_webdav_range -- --exact --ignored --nocapture
cargo test --offline --locked --lib storage::transport::webdav::tests::live_webdav_large -- --exact --ignored --nocapture
```

### Results on 2026-12-18

- Self-hosted S3 over private HTTP passed the CLI check and the 1 GiB test. A slow connection exposed a timeout during an earlier attempt. With progress-based timeouts, the client reconnected after 32 parts, completed all 64, resumed the interrupted download, verified SHA-256 and confirmed deletion. Only one test key was available. A separate read-only identity and its denial of writes remain unverified. Scaleway and AWS S3 were not tested live.
- Self-hosted WebDAV over private HTTP passed stable HEAD, exact 206 bytes 1048576–2097151 of a 4 MiB sample, MKCOL, PUT, MOVE, DELETE and subsequent 404. The CLI and Rust backend passed the small-file checks. Interrupting a direct 1 GiB PUT halfway left a readable 512 MiB partial file. Two direct large PUT attempts timed out or disconnected during concurrent S3 testing. [The separate Rust backend check](https://github.com/misarescu/youtube-investigator/issues/37) confirmed that an interrupted upload left the final name absent. It then passed a fresh 1 GiB PUT, full SHA-256 readback, MOVE, final length check and deletion. Both self-hosted checks used private HTTP. HTTPS certificate trust remains unverified.
- Local storage and loopback S3 and WebDAV servers produced identical speech and visual source IDs, passages, citations, frame hashes and timings on synthetic recordings with FFmpeg, Faster-Whisper and RapidOCR.
