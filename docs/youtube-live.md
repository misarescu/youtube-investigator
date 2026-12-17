# Live YouTube access, discovery and retention

Live YouTube access uses the official YouTube Data API v3 only — no scraping, no unofficial caption fallback, and no silent switch to fixture data.

## Credentials and live commands

Use a dedicated database and inject a restricted `YOUTUBE_API_KEY` through your secret manager. Authorized caption downloads also require a current `YOUTUBE_OAUTH_TOKEN` with `https://www.googleapis.com/auth/youtube.force-ssl` and permission to edit that video's captions (an API key alone cannot download captions). Token refresh is external.

```sh
export YOUTUBE_PROVIDER=youtube EVIDENCE_DB="$PWD/investigation.sqlite3"
yt-investigator discover 'public hearing' --published-after 2025-01-01T00:00:00Z --limit 5
yt-investigator discover --channel-id @ExampleHandle --limit 10
yt-investigator metadata VIDEO_ID
yt-investigator comments VIDEO_ID --limit 10
yt-investigator tracks VIDEO_ID
yt-investigator ingest VIDEO_ID --track-id TRACK_ID --origin 'Authorized channel captions' --enrich
```

- `get_channel_videos`, `search_videos`, `start_investigation`, `investigate`, `monitor`, CLI `discover --channel-id`, CLI `start-investigation --channel-id`, and HTTP `/videos` accept either a `UC…` channel ID or an `@handle` (resolved via cached `channels.list?part=id&forHandle=`).
- `get_video_metadata`'s `contentDetails.caption` field can report `"false"` even when transcripts exist in the YouTube "Show transcript" panel — do not rely on it to judge transcript availability.
- Under `YOUTUBE_PROVIDER=fixture`, only synthetic channel `UC0000000000000000000000` (`@SyntheticResearchChannel`) exists; other channel lookups return an explicit 404.
- `discover` also accepts `--published-before`, `--page-token`, and `--limit` (default `10`); `comments` accepts `--page-token` and `--limit` (default `10`).

## Resumable discovery investigations

Save 1–20 queries and shared filters before any API call, then resume one page at a time across restarts (the standalone Rust binary bundles IANA tzdata; Python `zoneinfo` requires the system IANA time zone database):

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$PWD/discovery.sqlite3"
plan=$(yt-investigator start-investigation revenue 'fictional hearing' --daily-budget 2)
id=$(printf '%s' "$plan" | python -c 'import json,sys; print(json.load(sys.stdin)["investigation_id"])')
yt-investigator resume-investigation "$id"
yt-investigator resume-investigation "$id"
yt-investigator investigation-status "$id" --limit 10 --offset 0
```

- CLI `start-investigation` also accepts `--page-size` (default `10`), `--channel-id`, `--published-after`, and `--published-before`.
- In MCP, call `start_investigation`, `resume_investigation`, and `investigation_status`. `start_investigation` accepts top-level fields (`{"queries": [...]}`) and also accepts the `{"request": {...}}` envelope used by `investigate`, `research_results`, and `monitor`.

- Each uncached search page charges 1 search call against the investigation's daily budget (default 10) and the shared per-database `DISCOVERY_DAILY_BUDGET` (default 100) using `America/Los_Angeles` Pacific days. See the [YouTube quota schedule](https://developers.google.com/youtube/v3/determine_quota_cost).
- Check `state`, `message`, and `retry_after` before resuming again (`budget_exhausted`, `cooldown`, `running` with 120-second lease recovery, `invalid_page_token`, `provider_error`, `access_denied`). No automatic retries occur.
- Saved investigations expire after 30 days without affecting independently imported evidence.

## Source inventory, refresh and retention

```sh
yt-investigator sources --video abcdefghijk --extraction-method fixture --added-after 2025-01-01T00:00:00Z
yt-investigator sources --view summary
yt-investigator source SOURCE_ID
yt-investigator languages --video abcdefghijk
yt-investigator set-languages SOURCE_ID fr pl
yt-investigator refresh-source SOURCE_ID
yt-investigator expire-sources --limit 50
yt-investigator expire-sources --apply --limit 100
yt-investigator delete-source SOURCE_ID --confirm
```

- `sources --view summary` (and MCP `list_sources(view="summary")`) returns a compact 7-field inventory (`source_id`, `video_id`, `title`, `channel`, `language`, `languages`, `segments`) instead of full provenance, chapters, and deadlines. `sources` also accepts `--source-id`, `--added-before`, `--limit` (default `20`), and `--offset` (default `0`). The corresponding MCP tools are `list_sources`, `get_source`, `list_languages`, `set_source_languages`, `refresh_source`, `expire_sources`, and `delete_source`.

- Live `youtube_captions` and enriched local imports (unless `no_expiry=true`) receive a 25-day `refresh_after` reminder and 30-day `expires_at` deadline under [YouTube Developer Policies III.E](https://developers.google.com/youtube/terms/developer-policies).
- `refresh_source` renews deadlines in place when content is unchanged (same `source_id` and citations), or creates a new immutable version if content changed.
- Expired sources are hidden immediately on all reads. Schedule physical cleanup with `yt-investigator expire-sources --apply --limit 100` until `source_ids` is empty.
- Local imports without `enrich` (including caller-supplied `channel`/`title`/`published_at`), `no_expiry=true` local imports, and fixture tracks have no automatic deadline — manage your own consent and retention obligations.

## Authorized caption smoke check

Run `python examples/caption_smoke.py` to print the quota estimate, `python examples/caption_smoke.py --fixture` for the offline fixture check, or `--live` with `YOUTUBE_API_KEY`, `YOUTUBE_OAUTH_TOKEN`, `SMOKE_CHANNEL_ID`, `SMOKE_VIDEO_ID`, `SMOKE_QUERY`, `SMOKE_TRACK_ID`, `SMOKE_LANGUAGE`, and `SMOKE_TERM` in the process environment. Only redacted date/outcome JSON is printed.
