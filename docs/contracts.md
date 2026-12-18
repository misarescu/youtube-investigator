# Rust evidence contracts

The server embeds [src/mcp_schemas.json](../src/mcp_schemas.json). Edit that file together with the Rust handler, request types and tests. The complete profile has 44 tools. Each tool has a name, description, annotations, input schema for arguments and output schema for `structuredContent`. Resolve local references inside each schema independently. Rust also enforces conditions such as mutually exclusive inputs and positive segment duration.

## Moving to contract 4

| Removed MCP name | Current MCP name | CLI command |
| --- | --- | --- |
| `discover` | `search_videos` | `discover` |
| `metadata` | `get_video_metadata` | `metadata` |
| `search_transcripts` | `find_evidence` | `search` |

The `find_evidence.channel` filter now accepts at most 256 characters, matching the stored channel limit. Refresh cached tool lists. The removed names now return a `Renamed in contract 4: use ...` error hint. `find_evidence`, `get_context`, and `get_transcript` default to `format="compact"` (pass `format="full"` for complete provenance records). Read `structuredContent` directly. Lists appear under `result` or `items`, including empty lists. Successful calls have one matching JSON text block in `compact` (default) or `pretty` mode, and none in `omit` mode. Check `isError` first.

The contract number is independent of the crate version and SQLite schema. Back up the database before changing binaries. A new workspace starts at schema 16. The CLI and servers upgrade v1 schema 12 to 15 in one transaction and refuse earlier layouts.

## Added in v1.6

These additions keep contract 4. Every tool that existed in v1.5 gives the same output for the same input.

- **Analysis.** `submit_job` accepts `analysis`: `speech` (the default), `visual` or `both`. A visual job needs the operator's `MEDIA_ROOT` and a video file (`mp4`, `mov`, `webm` or `mkv`) and is refused otherwise with a fixed message. `language` applies to speech only. With `both` the call queues two jobs with separate work keys and returns the speech job with the visual one in `visual_job`. Each is cancelled and retried on its own.
- **Optional job fields.** A job gains `analysis` (`visual`) only when it samples the picture, and `waiting` (`waiting_for_cache`) only while it is queued for a known reason. Both are left out otherwise, so speech jobs read as before. A visual job reports the extraction method `video-frames`. See [stored media](deployment.md#stored-media-and-the-working-cache).
- **Visual jobs.** `submit_job` accepts `max_images` (1 to 600) to lower the image cap of one visual job. It is refused on a speech job. A visual job reports five more optional fields, all left out on speech jobs: `video_seconds` in place of `audio_seconds` (which stays null), `frames_sampled`, `images_stored`, `cap_reached`, and on a completed job `text_passages`, the number of on-screen text passages in its source. Its `model_revision` identifies the text recognition engine, its version and both model files. `progress`, `eta_seconds` and `real_time_factor` describe the video sampled so far. See [frames from the picture](ingestion.md#frames-from-the-picture).
- **Visual sources.** A finished visual job stores a source with `extraction_method: "video-frames"`, `model: "PP-OCRv6-small"` and one passage for each stretch of on-screen text, with `speaker` and `language` null and `confidence` set to the lowest confidence of its lines. The text is untrusted and returned exactly as it was read. Its `acquisition` has `method: "local_video"` and `alignment: "video_stream"`, omits `decoded_samples_16khz`, and carries `stream_offset_ms` only when picture and sound start more than 100 ms apart. Records of audio are unchanged. `list_sources` and `get_source` count those passages in `segments`.
- **Modality.** Every tool that existed in v1.5 reads speech only, unless the caller passes `modality`. `find_evidence`, `research_results`, `get_context`, `investigate` and CLI `search` and `context` accept `speech` (the default), `ocr`, `notes`, `visual` (both of those) or `any`. Any other value is refused. `notes` returns nothing until notes exist. Asked for more than speech, every item carries `modality` in the `standard` and `full` formats, and an on-screen text item carries `frame`, the citation of the frame it first appeared on as `SOURCE_ID:fN`. A compact page adds `modality` and `frames`, one entry per item, only when it holds something other than speech, the way `quality_flags` is added. Left out, the output is byte for byte what v1.5.0 returns, beside any number of visual sources.
- **Filters that describe speech.** `version` narrows speech and leaves on-screen text as `modality` has it. On-screen text has no speaker and no language tag, so `speakers` and `language` never match it, and a search that asks for both a language and on-screen text says so in `warnings`.
- **A source of the other kind is refused.** `get_transcript`, `speaker_turns`, `label_speaker`, `list_languages`, `set_source_languages` and `semantic_search` are about speech. Given the ID of a visual source, they and every search without `modality` answer with one fixed error that names `get_timeline`, so an agent never takes an empty page for a video with nothing in it. `get_transcript` by `video` never picks a visual source, whatever the `version`. `refresh_source` refuses a visual source: a new visual job reads the picture again.
- **By citation.** `get_evidence`, `research_results` with `evidence_ids` or a saved set, `submit_finding`, `audit_citations` and `export_evidence` take the citation of an on-screen text passage like any other, because the caller named it. The item is always marked `modality: "ocr"` with its `frame`, and once one is on a page every item names its modality. An export labels it in the record, in the citation map and in report headings. `analyze` takes on-screen text from `evidence_ids` only and refuses a saved set that holds any.
- **Sources.** `list_sources` and `get_source` show visual sources. On a page that holds one, every source names its `modality`, `speech` or `visual`, and summary rows add `extraction_method`. `list_sources` accepts `version`, which lists transcripts only. `diagnostics` and `events` report on the whole workspace, so they count visual sources too.

## Added in v1.5.1

These additions keep contract 4 and schema 15.

- **Download failure class.** Every job gains `error_class`. It is null unless `error` is one of the seven fixed URL download messages, and then names the kind: `refused`, `unavailable`, `no_stream`, `proxy_unreachable`, `downloader`, `over_limit` or `other`. The generic `Audio download failed` message is gone. The class is derived from the fixed message, so no stored row changes, and neither field ever contains text from the downloader. See [why a download failed](ingestion.md#why-a-download-failed).

- **Download proxy.** `diagnostics` gains the metric `url_media_proxy_configured`: 1 when the answering process has `URL_MEDIA_PROXY` set, otherwise 0. No tool accepts or returns the value. See [download proxy](ingestion.md#download-proxy).

## Added in v1.5.0

These additions keep contract 4. Existing fields, compact rows, source IDs and citation IDs are unchanged, so a client written for v1.4.1 keeps working.

- **URL audio.** `transcribe_url(url, language?, priority?, no_expiry?)` queues a download of one video's audio for local transcription and returns a job like `submit_job`. It works only when the operator sets `ALLOW_URL_AUDIO=1` and otherwise returns an error naming that switch. See [URL audio](ingestion.md#url-audio-opt-in). It is not read-only, is marked `openWorldHint`, and belongs to the `complete` profile only. `submit_job` refuses files under `url-audio/`, and `retry_job` refuses a URL job while the switch is off. Jobs gain the `input_kind` value `url_audio`, and such a source records `acquisition.method="url_audio"` with `alignment="platform_audio_stream"`.
- **Job progress.** `job_status`, `list_jobs`, `submit_job`, `acquire_audio`, `cancel_job` and `retry_job` return six more fields on every job: `audio_seconds`, `progress`, `eta_seconds`, `real_time_factor`, `flagged_segments` and `device`. Each is null until the worker knows it. See [long recordings](ingestion.md#long-recordings).
- **Quality flags.** `get_evidence` and standard or full items gain `quality_flags` (`repetition`, `overlap`) only on a flagged passage. Compact output gains a `quality_flags` array, one entry per item with an empty list where a passage has none, only when the page has a flagged passage. Compact `analyze` adds `evidence_quality_flags` the same way. Flags live in their own table and never change passage text, source hashes or citations. `export_evidence` reproduces the source record without them.
- **Versions.** `find_evidence`, `research_results` and `investigate` accept `version` (`asr`, `youtube` or `best`). Without it every version is searched, as before. The filter picks a kind, not one source: a video transcribed twice returns hits from both runs under `asr`. `get_transcript` accepts `video` and an optional `version` (default `best`) in place of `source_id`, which is now optional: pass exactly one of `source_id` and `video`. It reads the newest source of that kind, and every item names its `source_id`: pass that ID for later pages, so a job that completes in between cannot switch versions under the reader. See [transcript versions](ingestion.md#transcript-versions).

## Added in v1.4.1

These additions keep contract 4. Existing fields, compact rows and citation IDs are unchanged, so a client written for v1.4.0 keeps working.

- **Paging.** `find_evidence`, `get_context` and `get_transcript` return `total`, `truncated` and `next_offset` in every format. `total` counts every match before `limit` and `offset`. `truncated` is true while matches remain after the page, and `next_offset` is then the offset of the next page, otherwise null. This `truncated` differs from the one in `research_results`, which marks a search cut off at its 100-hit window. Counting costs one more pass over the matches when a page is full. With `fuzzy=true` or `word_mode="substring"` that pass reads every passage in scope, about a second per 200,000 passages for fuzzy matching, so narrow a large workspace with `source_ids`, `videos` or `channel`. A count that outlasts `READ_TIMEOUT` fails the call.
- **Annotations.** Every tool sets all four hints. `readOnlyHint` is true for tools that only read the workspace or an upstream provider, and false for anything that stores or removes evidence, findings, labels, tasks, jobs, monitors or investigations. `destructiveHint` marks the tools that replace or remove stored data: `delete_source`, `expire_sources`, `cancel_job`, `set_source_languages` and `label_speaker`. `openWorldHint` marks tools that can reach the provider and spend its quota. Read-only tools still keep bookkeeping that no caller directs and that is not evidence: `research_results` stores an expiring citation set when `save=true`, provider reads fill the response cache and the daily ledger, `job_status` and `list_jobs` mark jobs whose worker lease lapsed as failed and drop saved transcription windows older than seven days, and `investigation_status` drops investigations past retention and starts a new quota day.
- **Speaker labels.** `label_speaker` attributes the passages overlapping `[start, end)` to a name, or removes those labels with `speaker=null`. See [speaker labels](speakers.md#label-who-said-a-passage). Standard and full items gain `speaker_label` only when a passage has one. Compact output gains `speaker_labels`, one entry per item with null where a passage has none, only when the page has a label. `get_evidence` returns `speaker_label` on a labeled passage, and compact `analyze` adds `evidence_speaker_labels` beside its `evidence` rows. `find_evidence`, `research_results` and `investigate` accept `speakers[]`, and `get_source` lists the names on a version under `speaker_labels`. `export_evidence` reproduces the source record without labels.

## Reproduce the contract

```sh
cargo test --locked --offline --test contracts
cargo test --locked --offline --test rust_integration
```

[The stdio test](../tests/contracts.rs) launches the actual Rust MCP executable against a temporary database and the [fictional provider](../src/fixture.json). It initializes a session, checks advertised schemas, rejects the removed aliases and sends the calls in [contracts/v4.json](../contracts/v4.json) in order. Never cite the synthetic records.

- Compare errors and structured values including nulls, original whitespace and array order. Only the extraction time varies. The test verifies UTC timestamps agree with the source record before substituting the recorded instant.
- Importing a duplicate preserves the source hash and both simultaneous cues. Search and lookup resolve the same unverified quote. Context uses half-open intervals. Compact rows reconstruct a citation as `sources[source_index]:ordinal`. The replay pages a search with `next_offset`, labels a cue, filters by speaker and removes the label, after which the cue reads exactly as before. It ends with the disabled `transcribe_url` error and reads by `version`.
- After shutdown the CLI reopens the workspace and must recover the same citation. The suite also checks that opening unsupported databases leaves their records and schema versions intact.
- That replay runs beside a visual source whose on-screen text repeats the words it searches for, and must not notice it.

A second replay, [contracts/v4-visual.json](../contracts/v4-visual.json), has at least one case for each of the 44 tools and runs against the same kind of workspace. A case without `differs` was recorded from the v1.5.0 server on a workspace with no visual source, so the test fails on any difference from v1.5.0. A case with `differs` was recorded from the current server and says why v1.5.0 could not have answered it: it passes `modality`, another argument added since, or a visual source's ID, or the tool reports on the whole workspace (`diagnostics`, `events` and an unfiltered `list_sources`). Random identifiers, the tool's clock stamps and a few time and size fields are replaced before comparing. To record it again, build the `v1.5.0` tag and run:

```sh
REPLAY_RECORD=v1.5.0 REPLAY_SERVER=/path/to/v1.5.0/yt-investigator-mcp cargo test --locked --offline --test contracts every_tool
REPLAY_RECORD=current cargo test --locked --offline --test contracts every_tool
```

The replay covers a representative workflow. The integration and security tests cover additional tools, profiles and transport limits. Live authorization and speech inference require separate operator checks.
