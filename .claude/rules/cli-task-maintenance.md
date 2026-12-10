---
paths:
  - "crates/lk-cli/src/commands/task.rs"
  - "crates/lk-cli/src/commands/status.rs"
  - "crates/lk-cli/src/commands/maintenance.rs"
  - "crates/lk-cli/src/commands/maintenance/**"
---

## Task intent (`commands/task.rs`, delegated to lk-task)

- Reconcile→requested change→commit; publish exact board/history replacements in one
  mutation journal, then retire reminders best-effort. Acquire mutation claim before
  PlaneLock and recover before deriving task writes. Read-only agenda/brief neither
  mutate nor recover.
- Parse yesterday/today/tomorrow in the vault timezone with command-specific bounds;
  a close cannot target a future day. Board state, completion history, carried_too_long,
  schedules, and reminder status have separate meanings, not one generic “done.”
- JSON preserves unplaced tasks, unwritable diagnostics, timezone and completion
  information. Unavailable stores are null, not empty; incomplete parsing cannot
  prove a task absent. `status` delegates each subsystem's state to its owner.
- Maintenance reads store lifetime declarations. Keep newest collected source
  currency even when old, and preserve raw stream logs. Never prune another live
  worker's tmp directory or treat a disabled source as removed. Intent snapshots and
  judgments no configured source answers for retire through the mutation journal, guarded
  by the exact bytes read, so the session's configuration/root precondition checks the
  selection they were derived under immediately before anything is written. Other
  deletions outside the journal run that precondition immediately before each deletion
  (per draft, since a draft is removed whole; once per pass for the disposable projection
  cache and the retired selection store); a source restored or a retention changed
  meanwhile refuses instead of applying the superseded policy. Processed queue history is
  deleted only as regular files in a real `queue/processed` directory, never through a link.
  Bounded-work retention captures pending requests, staged results and transitive
  reuse references under workflow→mutation→queue claims. Unrelated valid pending
  work does not block expired published work; unknown references refuse cleanup.
  Validate the historical completion dependency closure from captured observations
  before retirement. Root, frontier and consumed-source proofs retain their distinct
  coverage; expired valid Work does not require current source-page freshness.
  The observation index is then reconciled with the surviving Work under the same
  claims (cli-semantic-work.md); a dry run reports without writing. A damaged hold record
  (cli-native-holds.md) keeps only itself, or its Work, and every later retention step runs;
  maintenance then names each such record, and any queue work a repair must release, and
  exits nonzero.
- Maintenance removes the retired packet-selection store `.lorekeeper/queue/selection/`
  under workflow→mutation→queue claims. It inventories the whole store without opening
  a file and refuses before deleting anything when the store or any entry is a link or
  is neither a regular file nor a directory. `--dry-run` reports the
  same file, directory and byte counts and removes nothing; a rerun after the store is
  gone reports nothing. This removal is not journaled because the store is discarded,
  unread state with no partial-state meaning: an interrupted run leaves a smaller store
  the next run finishes. It is not a precedent for canonical or derived data, and it
  never touches `.lorekeeper/queue/screening/`.
- Interactive sessions stage drafts under `.lorekeeper/drafts/`. Under the workflow
  lease, maintenance removes a draft once every file in it is older than retention;
  a draft holding a link or special file stays for a person to inspect, and a file
  written during removal keeps its draft. Removal is not journaled because no command
  reads a draft except by the path a session gives it; `--dry-run` reports the counts.
