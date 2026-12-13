---
paths:
  - "crates/lk-cli/src/commands/run.rs"
  - "crates/lk-cli/src/commands/run/**"
  - "crates/lk-cli/src/commands/execution.rs"
  - "crates/lk-cli/src/commands/execution/**"
  - "crates/lk-cli/src/commands/drift.rs"
  - "crates/lk-core/src/execution.rs"
  - "crates/lk-core/src/process.rs"
---

## Native campaigns and scheduled automation

- Knowledge --batches is an explicit initial-campaign budget. Each batch uses a fresh
  workflow lease, while configuration revision and cancellation supervision remain
  pinned across the campaign, including the first acquired vault's physical identity.
  Process --batches is a separate queue-only campaign: continue only after typed
  call-budget exhaustion with newly retained observations, screening, staged requests,
  discovery/action receipts or verified publication. Cached refusals and
  already-complete work add no progress. Defaults
  remain one batch and the configured per-batch calls for manual runs. Scheduled
  process/knowledge campaigns continue within their single cumulative automation budget.
- Campaign success requires a settled final batch and every earlier batch to have completed
  or reached a resumable checkpoint. A call-allowance skip (`call-allowance-spent`) or a
  completion check that successfully read outstanding work can leave a checkpoint. Queue
  completion distinguishes current tasks and readable staged results from unreadable or invalid
  state. Audit completion distinguishes readable subjects still due for assessment from input
  holds, and final coverage counts unreviewed or changed subjects. A readable review that needs
  reassessment is outstanding work. These stages retain their `failed` report state for
  outstanding work. A failed check, unreadable state or a halt keeps the campaign nonzero,
  including when a later batch settles. A single-batch invocation succeeds and reports `ok`
  only when its batch is complete.
- Scheduled process/knowledge runs may yield an owned workflow after new retained
  progress when admission is contended and the current turn has held it for
  `execution.automation.yield_after_seconds`; each acquisition starts a new turn, so
  handoff preparation cannot consume every turn. Settle every launched peer before checking
  contention; never yield from inside a paid recording wave (the audit screening loop checks
  once before each wave's preparation). Check for a waiter through the
  [workflow admission probe](cli-installation.md#workflow-admission). A yielded
  checkpoint is incomplete, not a failure or budget reset. Preserve genuine failed
  stages in the campaign outcome. Discard captures and the turn read store when the lease
  ends. Revalidate pinned configuration, root and current inputs after reacquisition.
  Intermediate checkpoints skip global
  completion tails but verify any recorded selected audit receipts. Uncontended runs
  keep their existing checks. Cached holds cannot cause zero-progress handoff loops.
  Original-subject replan allowances also survive checkpoints and proven merges;
  inherited budget groups never resolve subjects or authorize captured-input reuse.
  Subjects the invocation deferred or found removed survive checkpoints as well
  (`AuditDeferrals`): admission and every selected plan of a later batch keep them out.
  Every deferral a later plan must keep out is retained there and counted through one
  helper (`Runner::defer_audit_subject`: planning drift skips, measurement drift, admission
  drift, readiness holds in either route and in an exact plan, screening limits, a second
  screening reopening, a subject whose host tripped, a held discovery or screening input,
  a discovery capacity refusal, a subject changed during its discovery, a bounded result or
  input capacity refusal), and an exact replan leaves a retained subject out of its
  selection before
  deriving it, so a further change to that subject cannot stop its peers' plan.
- A newly retained semantic audit action or other verified progress can advance the
  next knowledge batch while the overall result stays incomplete. Operational
  rejections and cached refusals earn no progress and cannot sustain continuation.

- Scheduled runs share `execution.automation`'s UTC-day invocation allowance in the
  physical vault. Its required daily cap may be null for unlimited daily usage;
  per-run calls, duration, pauses and durable accounting still apply. Cap changes
  never reset usage or pauses. When the cached ledger date differs from the current
  UTC date, refresh it under the owned workflow before deciding call allowance. A new
  UTC day clears its predecessor's daily limit and preserves the invocation's other limits.
  Batch completion refreshes the report from the ledger even when the drift counter
  needs no write. If rollover reopens a daily-limited batch and semantic work is still
  outstanding, the campaign can take another batch within its remaining invocation limits.
  Under an acquired workflow lease, synchronously reserve
  complete waves in the atomic operational usage ledger
  (`.lorekeeper/automation-usage.json`) before spawning; a prepared but unlocked
  lease grants no ownership. Decide the reservation's duration before the ledger write.
  A deadline that passes during a successful write leaves the reservation admitted.
  Never refund ambiguous launches, reset usage on config changes, recover corrupt
  accounting as zero, or detach its writer. This ledger is
  independent of canonical mutation journals; page, Work and cursor writes still use
  `MutationSession`. Execution duration starts with the first owned workflow and
  excludes later controller workflow acquisition waits. Those waits have a separate
  configured bound; source collection, ingest publication and short writer waits do
  not use that allowance. Neither allowance renews across batches. Exhausted call or
  duration allowances stop planning and are rechecked after host preflight before
  building each invocation. An allowance refusal skips the stage with
  `skip_reason: call-allowance-spent`. Within a UTC day, completion reports the first
  allowance stop if work remains outstanding. Knowledge checks fresh coverage and
  readiness without selecting a batch or measuring its inputs when planning was skipped.
  Coverage uses the same typed input readiness as planning. An unreadable input is a failed
  dependency check. Readable work still due can leave a checkpoint.
  Final coverage can be present without an admission coverage snapshot. Returned paid
  replies remain recordable. A spent run recovers journals, applies staged queue results,
  reconciles and runs strict completion checks without spending calls or advancing the
  scheduling cursor. Staged audit assessments and sealed Work awaiting staging wait for
  the next run with planning allowance. The planner publishes or restages them under the
  usual guards. A pause
  is for state the operator must repair (accounting, publication integrity, shared
  configuration). A host environment a scheduled run's preflight finds unable to start
  (executable, account directory) is a current condition: the run records a failed
  `host environment` stage per run, excludes only those profiles (`execution::preflight_hosts`, their turns deferred as
  host-unavailable without holds) and the next run checks again. A host that cannot start
  at its first call in a scheduled run (no executable, a `ChildStartFailure`, a failed or
  unsupported `--version`) is excluded the same way (`unstartable_host`), as is one that
  passed its version check and then cannot start a semantic call (`unstarted_call`, serial
  or in a wave: that step is unsent, peers that returned still record, and the run
  replans); cancellation, and any attended run, keep that error fatal. That stage never
  halts; an unresolvable profile is configuration and still halts, as `host configuration`.
  Fatal scheduled failures pause that operation: the `automation-usage-v2` ledger records
  the first faulted stage and at most 1024 bytes of its detail, while the job report
  keeps the full detail. A failure caused by input drift is not fatal. One typed
  predicate (`drift::is_input_drift`) decides it: `SourceChanged`, a publication rejection
  whose kind is an input change (`RejectionKind::is_input_change`, exhaustive; a lost Work
  manifest, a missing, incomplete or disagreeing seal, a missing or different sealed final
  result, an observation a frontier seal names, or one beneath a reduction it names, that is gone and a
  lost sealed roster are `RetainedWorkInvalid`, while an observation recorded again after
  its seal is `EvidenceScopeChanged`; a result invalid in itself is `InvalidProposal`), a `TaskNotCurrent` whose status means its inputs moved on
  (`TaskStatus::is_input_change`; one left unreadable or invalid during its call is drift, while an unresolvable
  target is a fault at once), the audit drift variants of
  `GraphError`, an assessment recording that meets audit inputs left unfinished after planning
  (`queue::readiness::UnfinishedAuditInputs`), `VaultError::{MutationConflict, PageRemoved,
  RssOriginChanged}`. Such a failure records
  its failed stage and ends the batch with unfinished work retained (`halt_kind:
  inputs-changed`, campaign stop `inputs-changed`) without pausing; the next run plans
  from the current vault. A later fault in the same job still pauses it: after a drift
  halt the final read-only checks run in process and classify what they find (lint, review
  health and the queue check as a normal run does), so an unreadable page, a lint error, an
  invalid review, an interrupted mutation journal or queue data that names no target (an
  unparseable line, or a target that resolves to no page) replaces the drift as the pause
  cause. Queue holds and typed apply failures follow [cli-queue.md](cli-queue.md).
  Drift that recurs
  is bounded: the ledger counts per operation, in the defaulted `drift_runs` field,
  consecutive scheduled invocations that a drift halt ended before semantic progress in any
  of their batches (retained progress, a recorded assessment or a committed section-proposal
  recovery; `automation::BatchEnding`), and the `automation::REPEATED_DRIFT_LIMIT`th (3)
  such invocation pauses the operation as `repeated input drift` with the last drift's
  detail. Progress in any batch of an invocation resets the count, as does an ending with
  neither a halt nor a drift deferral; a fault pause clears it. An invocation that ended
  without a halt but deferred or superseded work whose inputs changed
  (`Runner::defer_for_drift`), a cancelled one and one that never held the lease leave it
  as it is. A drift halt ends the invocation and a batch that continues it has progressed,
  so each batch's conclusion is its invocation's. Each batch applies its conclusion when it
  checkpoints: a productive batch's reset stands, and a later batch of the same invocation
  that is cancelled records nothing, so it neither undoes that reset nor adds a strike. Integrity faults
  (an immutable capture missing or changed, corrupt state, an unreadable present page),
  host failures and configuration or root drift remain faults. Keep errors typed down to
  `Runner::failure` (`commands::typed_error`); a message is never classified. A child the
  run starts under the lease classifies its own failure with the same predicate
  (`drift::FailureKind::of`) and writes `drift::ChildFailure` (`kind`, `detail`) into the
  report the runner names in `LORE_CHILD_FAILURE_REPORT`. The runner creates that file
  exclusively and owner-only and reads it back through the descriptor it kept, never by
  its name; the child opens the named file without creating it or following a link, and
  every process Lore starts goes without the variable (`lk_core::process::command`), so
  only the one child the runner names can answer. A failed child halts the job as that
  kind, and as a fault when its report is missing, replaced or unreadable, never from its
  exit code or text. The descriptor proves which file the runner created, not who wrote it:
  a process running as the same user can rewrite that file in place, as it can a vault page,
  a journal or a lock file, so same-user processes are inside this trust boundary. The path
  is random, created exclusively and absent from every host's environment, and a forged
  `inputs-changed` report still counts toward `repeated input drift`, which bounds how long
  it can hide a fault.
  Native selected-result staging stages independent valid replies from the same host
  step before an integrity rejection pauses the job.
  Explicit `--resume` clears the pause without clearing usage or semantic holds.
  Before workflow waiting, a read-only ledger preflight may refuse a proven operation
  pause under a validated physical-root pin. It neither reserves calls nor clears pauses;
  absence is not admission. Resume and authoritative admission still require the lease.
  Invocation failures, host accounting, holds and probes follow cli-native-holds.md and
  leave the scheduled pause for fatal stages unchanged.
