# Evidence exports and citation audits

Use `export_evidence` and `audit_citations` over MCP with a single `request` object.
The CLI accepts the same object as JSON or reads it from standard input with `-`.
Use standard input for sensitive material. The tools return data in memory and accept
no destination or file path. They make no requests to URLs found in the evidence.

## Reproduce an offline bundle

From the repository root with the development environment active, use a temporary
database and the fictional fixture. Never cite it as real evidence.

```sh
export YOUTUBE_PROVIDER=fixture EVIDENCE_DB="$(mktemp -d)/demo.sqlite3"
yt-investigator ingest abcdefghijk --track-id demo-en --origin 'Synthetic demo'
yt-investigator research-results '{"query":"revenue","save":true}' |
  python -c 'import json,sys
print(json.dumps(dict(set_id=json.load(sys.stdin)["set_id"],confirm=True,format="bundle")))' |
  yt-investigator export-evidence - |
  python -c 'import hashlib,json,sys
result=json.load(sys.stdin)
digest=lambda s: hashlib.sha256(s.encode("utf-8")).hexdigest()
assert digest(result["content"]) == result["sha256"]
bundle=json.loads(result["content"])
assert bundle["manifest"]["sha256"] == {k:digest(v) for k,v in bundle["files"].items()}
print(bundle["manifest"])'
```

Confirm permission to copy the material with the JSON boolean `confirm: true`.
Choose one saved `set_id` or 1–100 `evidence_ids`. Explicit IDs are deduplicated
in first-seen order. Each page rechecks availability. An expired set, missing
or expired citation on that page, empty page or oversized response fails the
export. Use `limit` (1–100, default 100) and pass `next_offset` as `offset` until
null. Reduce the limit if the compact UTF-8 JSON response exceeds `max_bytes`
(512–2,097,152, default maximum). Transport framing and pretty printing cost extra.
The `partial` flag records incomplete upstream results independently of pagination.
Keep copies private and honor source deletion, revocation and expiry obligations.
The index cannot recall exported copies.

The response includes the string `content`, its UTF-8 SHA-256 and a `citation_map`
keyed by evidence ID. Each entry contains the zero-based page index, original
text digest, source version, video ID, extraction timestamp, exact start and end
in seconds, and a YouTube link rounded down to whole seconds.

| format | content |
| --- | --- |
| json (default) | Full evidence records in a JSON array |
| jsonl | One full JSON object per line, including a final LF |
| bundle | JSON containing a versioned manifest and two UTF-8 strings under `files`, `evidence.jsonl` and `citations.json` |
| csv | Quoted fields with a protective apostrophe on potential formulas, CRLF line endings (RFC 4180). Import as text and use JSON for exact text recovery. |
| markdown | Timestamp links and indented literal blocks for CommonMark readers. Times print as decimals, e.g. `142.0–152.0 s`. |
| html | Escaped text (`&`, `<`, `>`, `"` and `'`) with a restrictive content security policy, no external assets and only generated timestamp links. Times print as in markdown. |
| graphml | Directed edges from version nodes to passage nodes. The `record` attribute contains JSON; passage records use sorted keys and `\uXXXX` escapes for non-ASCII. XML text escapes only `&`, `<` and `>`. |

The byte format of every export is stable and identical between the Rust runtime and the
Python package, so the same records produce the same `sha256` from either. The format
follows v0.13: CSV rows end in CRLF; markdown and HTML print floating-point seconds with
at least one decimal (`142.0`, Python `repr`); GraphML leaves quotes unescaped in element
text. A change to any export byte is a breaking change and must be called out in the
release notes. `tests/test_rust_parity.py` compares all seven formats byte for byte.

Hashes cover exact bytes before transport encoding. The same ordered page and
stored records reproduce the same bundle. Reimporting into a fresh database can
change extraction times. Preserve a trusted digest separately to detect changes.
Hashes cannot authenticate a transcript, speaker or claim.

## Audit a structured report

Replace `SOURCE_ID` with the fixture receipt's 64-character source ID.

```json
{
  "claims": [
    {
      "text": "The fictional hearing mentions revenue.",
      "citations": [{
        "evidence_id": "SOURCE_ID:1",
        "source_id": "SOURCE_ID",
        "start": 12,
        "end": 18,
        "timestamp_url": "https://www.youtube.com/watch?v=abcdefghijk&t=12s",
        "quote": "Revenue doubled",
        "context_after": "forecast remains uncertain"
      }]
    },
    {"text": "An assertion without a citation."}
  ]
}
```

Pass this object to `yt-investigator audit-citations -`. Each of 1–100 claims
requires text. Supply up to 10 citations per claim and 100 total. Only the
canonical evidence ID is required per citation. Optional fields are compared
exactly against one active index snapshot. Quotes must be contiguous, case-sensitive
substrings of one cue. `context_before` and `context_after` check excerpts of
the immediately adjacent ordinals in the same version, including simultaneous
cues. Missing neighbors fail requested checks.

Results refer to claims by zero-based index. Top-level keys are returned in fixed
order (`claims`, `counts`, `verification_status`, `claim_support`), and `counts`
preserves first-seen claim status order (matching Python's `Counter` order,
byte-identical across Rust and Python). Malformed `evidence_id` values fail with
the expected `source_id:ordinal` format (`64 hex characters, a colon, then the
passage number`). An empty citation list is `uncited`.
For mixed citations the first applicable status wins in this order.

1. `unavailable` means the citation is unknown, deleted or expired.
2. `mismatch` lists the fields that disagree with the source record.
3. `unverifiable` means a citation resolved without a supplied quote.
4. `quote_matched` means the literal quotation and requested checks matched.

Inspect individual citations even when the claim has several references.
**Neither `audit_citations` nor `review_finding` evaluates semantic claim
support:** `audit_citations` only verifies that a citation ID exists and that
any supplied literal quote, timestamps or adjacent context match the stored
text; `review_finding` only appends an attributed verdict. Neither tool can
detect a finding marked `"supported"` that cites unrelated passages, determine
whether surrounding context changes a quote's meaning, or establish factual
truth. All results retain `verification_status="unverified"` and
`claim_support="not_assessed"`.
