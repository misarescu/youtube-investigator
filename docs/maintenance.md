# Local workspace maintenance

Use the CLI on the operator's host with `EVIDENCE_DB` set to the intended workspace.
Stop writers, workers and scheduled monitors. Keep a separate encrypted SQLite backup
before upgrading or removing data. Opening a database can initialize or migrate it,
even for a preview. Check the path first.

```sh
test -f "$EVIDENCE_DB" && yt-investigator maintenance '{}'
```

Every invocation uses SQLite's backup API to make a private temporary copy, closes it,
reopens it and checks SQLite integrity, foreign keys and the external-content FTS5
index against the passages. It checks for sources without passages, findings without
references, references to missing passage ordinals and jobs without subscribers.
Missing citations in saved search results can be intentional after removal.
A failed check stops cleanup. No repair, media access or provider call is attempted.

Choose a trusted, encrypted local `TMPDIR` outside import and archive roots with
space for the entire database. Full scans and copying can be expensive. The copy
is discarded on normal exit. An abrupt shutdown can leave sensitive temporary
files behind. The command accepts no paths and never restores or overwrites a file.
It tests a fresh snapshot and cannot certify a separately retained backup.

## Apply a batch

Review the preview's `backup` checks and `counts`. For permanent cleanup, supply
both JSON booleans explicitly. Preview again after each batch.

```sh
yt-investigator maintenance '{"dry_run":false,"confirm":true,"limit":25}'
yt-investigator maintenance '{"limit":25}'
```

- Each count covers up to `limit` eligible records per category (1–100, default 100).
  Repeat until counts are zero. Cascades, dependent task failures, cache invalidation
  and index work can affect more rows. Changes between preview and execution can
  affect eligibility.
- Expired saved results, provider cache entries, request leases, monitors and
  30-day-old investigations are removed. Live monitor and investigation leases
  defer their removal. Related history and run state cascade. Quota charges remain.
- Audit entries older than 30 days are removed. Only the consecutive prefix of
  feed events older than 30 days is pruned. The cursor floor advances in that same
  transaction. Rebuild the workspace snapshot when a consumer reports an expired cursor.
- Expired run and discovery leases are cleared. Interrupted monitor attempts retain
  their charges. Lost media jobs fail visibly and require explicit retry. Tasks return
  to the queue unless their deadline or attempt limit requires failure. Failed
  prerequisites also fail dependent tasks.
- Source expiry commits separately after the metadata batch. It uses the existing
  source removal operation, including dependent findings, reviews, passage indexing
  and shared cache invalidation. If interrupted, preview again to see what remains.
  Original files, exports and previous backups require separate retention controls.

## Recovery

Keep clients offline after a failed check. Preserve the affected database and journals
for diagnosis. Restore a known-good backup into a fresh isolated directory with a
matching executable and schema. Point `EVIDENCE_DB` at that copy, preview maintenance,
verify known citation IDs and search results, and review pending jobs. Reconcile
revocations and deletions since the backup, purge expired data, and verify again
before switching clients to the recovered workspace. Never serve an unreviewed restore.
