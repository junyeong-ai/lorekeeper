---
paths:
  - "crates/lk-cli/src/commands/run.rs"
  - "crates/lk-cli/src/commands/run/**"
  - "crates/lk-cli/src/commands/execution.rs"
  - "crates/lk-cli/src/commands/execution/**"
---

## Native runs (`commands/run.rs`, `execution.rs`)

- Audit captures require current candidate decisions. Synthesis loads its inputs through
  `lk_graph::audit::load_synthesis_inputs_controlled`, which reads only each concept's own
  assessment and discovery recipe and never the selection store: a defect there holds that
  target with its reason, and any other audit record stays the audit's error; audit readiness cannot block its
  prerequisite queue tasks. Existing Work compares fresh subject/input
  identity before ready-only audit capture so valid scope drift remains a typed replan.
  Request planning and Work preparation defer a subject whose capture drifted since its
  replan (`audit inputs changed`) for the rest of the run, counted in `audit_deferred`, and
  continue with the rest of the batch. The rest are planned, measured and routed again
  whenever request planning or bounded Work preparation leaves a subject out, so a
  discarded subject's bytes never decide the whole or bounded route of its peers. A stored
  Work forces the bounded route only once it recorded anything beyond its plan
  (`Work::has_recorded_progress`: an observation, attempt, action, seal or result); a
  manifest alone, as preparation writes before the route was decided again or `work plan`
  leaves, does not, and the whole capture and audit publication judge it the same way, so a
  whole judgment of that subject records while a Work holding records proves its completion.
  The screening loop plans the batch once and, after recording a packet, reads only that
  subject again from the scan the recording checked against; a deferral changes the batch
  and plans it again, and before admission the loop plans once more if it refreshed only
  screened subjects since its last plan, since the others were read before its calls. A
  subject whose candidates or inputs changed after it was read (a writer during another
  subject's packet; `AuditScreeningChanged`, `AuditInputChanged`) is read again once from a
  fresh scan when its packet is prepared; a second change in the run defers it, as does a
  change found while its packet's decisions are recorded. A subject removed from the vault
  during its own packet
  (`GraphError::AuditSubjectRemoved`) is deferred and leaves the batch, whose peers are
  planned again; an unreadable subject stays fatal. Drift never halts the loop.
  Every selected replan keeps only due subjects: an exact plan keeps current ones, but a
  subject a writer assessed since admission (a manual `wiki audit-record` during another
  subject's call) is settled and no route sends it again; one whose input changed while
  the selection was measured (`AuditSubjectInputChanged`) is deferred for the run and its
  peers are planned again. A selected subject a writer removed (`AuditSubjectRemoved`,
  from planning, an inventory refresh or a recording) leaves the run's selection and counts
  as deferred; a selection that empties plans nothing, never the corpus. Readiness that
  finds an input page removed defers only that subject. The run plans again until every
  remaining subject has current discovery, so a recipe an edit invalidated is discovered
  before either audit route.
  Deferral counts track encountered subject paths independently of bounded details: the
  count is what the invocation met and left unassessed (`Runner::count_audit_deferral`).
  Every deferral counts: a planning skip for input drift (which lk-graph returns as
  `AuditPlan::input_changed`), a removal, a replan allowance exhausted, a readiness hold
  in either audit route, and a held or action-bound assessment or held inspection in either
  route, counted in the run that held it. Such a hold is counted without being retained, so a
  probe can still release a pending hold in the same run. An admission adds what it checked
  to the count (a probe's admission checks its focus alone), and final verification removes
  a subject a later batch assessed.
  Selected replans replace those subjects while retaining other observed holds;
  final coverage checks add current readiness observations without clearing earlier holds.
  Final completion validates canonical assessments and readiness from the same captured
  candidates, not prepublication Work identities or a second plan. It derives only the batch's
  subjects, and the vault's coverage is aggregated apart from the same scan
  (`lk_graph::audit::coverage`), so a failure in what only the coverage reads (the
  readability of the subjects it counts, receipt holders' inputs and the backlink authority)
  fails `audit final coverage`, never the batch's completion. Metadata-only edits
  preserve current assessments; changed semantic
  inputs or unfinished dependencies defer their subjects without pausing the operation.

- Bounded native finalizers receive RSS article selectors separately from semantic
  observations. Match the retained manifest revision and every event's authority,
  address and revision to the current Work before supplying resource-indexed
  bindings. Count these bytes in admission. Neither a binding nor roster membership
  establishes support; unbound legacy inputs never gain original authority.

- `commands/run.rs` owns daily/process/knowledge sequencing; `execution.rs` owns
  host-specific invocation and supervised Unix process groups. The session deadline and
  cancellation bound a child only until it exits; its answer is then complete, and cleanup
  is bounded on its own: its pipes get `CLEANUP_GRACE`, then the group is killed so a
  descendant releases them, then one more grace. Stdout still open after that fails only
  where stdout carries the answer. Once the answer is settled, a failed group signal never
  discards it; a stopped child gets `KILL_REAP_DEADLINE` to exit after SIGKILL and is
  otherwise reported as a cleanup failure rather than holding the lease. The shared WorkflowLease
  covers semantic reads through final publication. Native daily acquisition precedes a
  separate publication-only lease; `--wait` selects waiting rather than refusal at that
  boundary. Release it before the parent semantic lease. Never hold a writer claim
  across collection or workflow waiting.
- Independent recovery stages continue after source failure, while dependent period
  stages stop on failure. Cancellation stops further stages. Preserve observed
  cancellation through cleanup errors and report those errors; send group SIGKILL once
  before reaping a forced foreground child.
- Knowledge --batches is an explicit initial-campaign budget. Each batch uses a fresh
  workflow lease, while configuration revision and cancellation supervision remain
  pinned across the campaign, including the first acquired vault's physical identity.
  Process --batches is a separate queue-only campaign: continue only after typed
  call-budget exhaustion with newly retained observations, screening, staged requests,
  discovery/action receipts or verified publication. Cached refusals and
  already-complete work add no progress. Each checkpoint retains its incomplete outcome;
  a settled process campaign requires the final batch's full checks to pass. Defaults
  remain one batch and the configured per-batch calls for manual runs. Scheduled
  process/knowledge campaigns continue within their single cumulative automation budget.
- Scheduled process/knowledge runs may yield an owned workflow after new retained
  progress when admission is contended and the current turn has held it for
  `execution.automation.yield_after_seconds`; each acquisition starts a new turn, so
  handoff preparation cannot consume every turn. Settle every launched peer before checking
  contention; never yield from inside a paid recording wave. Probe admission only,
  leaving the owned workflow lock intact until the checkpoint returns. A yielded
  checkpoint is incomplete, not a failure or budget reset. Preserve genuine failed
  stages in the campaign outcome. Discard captures and revalidate pinned configuration,
  root and current inputs after reacquisition. Intermediate checkpoints skip global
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
- Daily and process classify review health through the shared typed reports.
  Reassessment keeps strict completion nonzero without halting independent queue
  progress, period settlement or automation, and so does a held review (RSS evidence it
  cites is bound to an original that is gone or altered), whose scoped subjects wait for
  the original; invalid reviews and failed reads remain fatal.
  Daily settles closed periods stage by stage after each drain, whatever work the drain held
  or could not afford, since each intent judges its own inputs; only a halt, a cancellation
  or a yield ends that sweep (`Runner::resume_periods`). A settled quarter or year, retained
  or not, is reopened while one of its child periods is unsettled, quarters before years, so
  no review is published from a period no longer settled; a retained one is then synthesized
  again from its children.
  Backlink reconciliation and graph lint run inside the run through the shared graph
  owners and the run's read control; reconciliation also requests the resynthesis of a
  concept whose recorded open reviews changed since its synthesis (cli-native-results.md). A concept page reconciliation skips and a lint
  violation name their pages: they keep completion nonzero without halting or pausing.
  So does a concept whose evidence is held (an RSS original its binding on a citing page
  names is gone or altered, `lk_vault::EvidenceHold`): reconciliation and audit planning (`audit evidence
  holds`) name it, it keeps its recorded state and stays out of plans and coverage counts
  (`held`), and only its own work waits for the original's restoration. A subject held after
  it was planned waits alone: its batch slot resolves `held` (`audit::BatchSubject`), so it is
  deferred with its holds while the batch's other judgments record and verify, and an exact
  plan that selected it defers it as input drift. Holds are judged where a derivation or a queue
  classification meets the damage; damage that appears after it, under a publication's own
  guard or a pending journal's replay, stays that guard's integrity fault.
  Failed reads, publication conflicts and checks that could not complete stay fatal.
  Navigation refresh stays a child process so cancellation can stop its capture; its
  capture-changed exit (`wiki refresh`, 75: the vault changed during its capture, the search
  index was held, or the entry guide was edited before its replacement) records the stage
  failed and continues without halting or pausing for a later run to refresh; any other
  failure reports its kind and error through the child report like every child the run
  starts.
  Their stage records carry the counts and the first skipped pages; `lore graph lint`
  and `lore graph backlinks-sync --dry-run` report the rest.
  Queue retirement runs inside the run under its own writer claim, after the first
  reconciliation and before planning, through the shared prune owner, so planning reads
  only work still owed. It retires pending rows only, leaving sidecar retention to
  maintenance; a retirement that cannot complete keeps completion nonzero without
  halting or pausing, and unclassifiable rows stay for the final queue check.
  Queue settlement alone cannot satisfy review completion. Daily checks review health
  before period settlement and again after publication; a review awaiting reassessment
  keeps completion nonzero while periods proceed.
- Stop on fatal or unknown state, cancellation, no verified progress, or an empty plan.
  An input pipe closed by the child may retain a natural numeric nonzero exit or a signal
  Lore did not send only after complete stdout draining, reaping and group cleanup. Closed input with exit zero
  or an unsettled deadline remains an I/O failure; it never becomes success or an automatic retry.
  Verified selected audits can advance subsequent budgeted batches despite unrelated
  queue rejections; the campaign remains incomplete/nonzero. Batch-limit success does
  not establish full-corpus coverage. Existing receipts resume verified work.
- Scheduled runs discard host invocations' stderr and uncaptured stdout
  (`ChildOutput::Discard`): a host transcript repeats its request, source text included,
  and the typed report is the unattended record. Lore stage commands always forward
  theirs, so a job log keeps their progress, errors and panics; attended runs forward
  host output too. Every spawn passes its `ChildOutput`; the supervisor holds no policy.
- Report elapsed job time and agent-invocation time separately, including failures and
  cancellation. Invocation counts and wall time are not tokens or billed cost. Native
  work telemetry retains at most 1024 evidence/screening/finalizer steps and counts
  omissions. Measure existing operations only; unknown/inapplicable fields are null.
  Queue-planning `finalization_admissions` records typed outcomes from that same
  captured preparation, separately bounded with an omitted count. These checks are
  neither host calls nor retained progress; keep `work_steps` and campaign decisions
  unchanged. Do not recapture inputs just to explain admission.
  For a knowledge frontier's native input capacity, partition the same compact request into
  disjoint value bytes and remaining metadata/envelope; count canonical completion
  bytes separately. A section frontier reports its prepared request's bytes and bound, as
  its root does. This diagnostic never changes the native request or receipt key.
  Compact request/decoded-result bytes exclude prompts and host envelopes; tool-enabled
  native result request/response bytes are measured. Revalidation and recording share
  one measured operation.
  Parallel invocation durations are summed and can exceed elapsed job time. Failed
  structured hosts retain only fixed diagnostic fields, JSON types/sizes and recognized
  status tokens. Keep version preflight, invocation and response phases distinct;
  streamed or discarded stdout has unknown size/shape. Never infer quota, retry policy
  or semantic output from this diagnostic, or copy raw error payloads. Queue-planning
  metrics count local checkpoints and shared synthesis captures, separately from later
  revalidation and host work. `mutation_access` measures in-process writer acquisition,
  including waiting, config validation and recovery; queue-planning duration excludes
  it. Child-command waits are not in that metric.
- Scheduled runs share `execution.automation`'s UTC-day invocation allowance in the
  physical vault. Its required daily cap may be null for unlimited daily usage;
  per-run calls, duration, pauses and durable accounting still apply. Cap changes
  never reset usage or pauses. Under an acquired workflow lease, synchronously reserve
  complete waves in the atomic operational usage ledger
  (`.lorekeeper/automation-usage.json`) before spawning; a prepared but unlocked
  lease grants no ownership. Never refund ambiguous launches, reset usage on config
  changes, recover corrupt accounting as zero, or detach its writer. This ledger is
  independent of canonical mutation journals; page, Work and cursor writes still use
  `MutationSession`. Execution duration starts with the first owned workflow and
  excludes later controller workflow acquisition waits. Those waits have a separate
  configured bound; source collection, ingest publication and short writer waits do
  not use that allowance. Neither allowance renews across batches. Duration limits stop
  new calls, while returned paid results remain recordable. A pause is for state the
  operator must repair (accounting, publication integrity, shared configuration). A host
  environment a scheduled run's preflight finds unable to start (executable, account
  directory) is a current condition: the run records a failed `host environment` stage per
  run, excludes only those profiles (`execution::preflight_hosts`, their turns deferred as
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
  cause. A row whose target is known keeps back only that target and what reads it, whatever
  the repair it waits on: one whose page or cited evidence cannot be read (`Unreadable`), and
  one whose retained request is invalid or selects an immutable payload that is gone or
  altered (`InvalidRequest`). Planning passes over it, and the queue check reports it held
  (`queue completion` failed, `ok: false`) without pausing, so its repair is the only step it
  waits on. Readiness treats a page whose input markers are not strings, or whose
  `llm_inputs` record is not a mapping, as an unfinished input (`Unfinished::Unreadable`),
  so neither a period nor an audit reads it as settled and only the subjects reading it wait. Drift that recurs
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
  `queue apply --json` carries the same `kind` in `fatal`, and its report halts as input
  drift only when that fatal is its one blocker (`Report::failure_kind`). An integrity
  rejection (`RejectionCause::Integrity`) holds only its group: the apply that found it
  still publishes the independent valid groups it reaches, and the report it returns
  cannot continue, so the job pauses as a fault once that apply finishes; native
  selected-result staging likewise stages the other replies of that host step before the
  failure pauses the job.
  Explicit `--resume` clears the pause without clearing usage or semantic holds.
  Before workflow waiting, a read-only ledger preflight may refuse a proven operation
  pause under a validated physical-root pin. It neither reserves calls nor clears pauses;
  absence is not admission. Resume and authoritative admission still require the lease.
  Invocation failures, host accounting, holds and probes follow cli-native-holds.md and
  leave the scheduled pause for fatal stages unchanged. Navigation refresh commits beside
  readers holding their snapshot because the search index uses write-ahead logging, and a
  refresh that still finds the index busy exits 75 like a changed capture, so the run defers
  instead of pausing.
- Native writer waiting is cancellable, retries only typed contention and validates the
  same-read config pin before recovery. A pre-host cursor wait discards prepared
  requests and replans before invocation; post-host recording reloads fresh inputs.
  The controller derives Work state for native preparation only under its own writer
  claim, so a cooperating writer's pending journal is awaited and recovered first; a wait
  there discards queue planning captures and replans, and the claim ends before any host
  call. Standalone read-only Work queries still refuse pending journals.
  Native discovery reads also check the supervised signal flag between enumeration,
  header lines and body chunks. Cancellation discards incomplete captures; it does not
  interrupt an active kernel I/O call or abandon a journal transition.
  Carry that same cancellation control through selected review/evidence reads and
  fresh publication guards. Ephemeral prepared captures may retain the control outside
  semantic identity; automation duration and call budgets are not cancellation flags.
- Mixed queue read waves record screening and evidence replies inside one post-host
  mutation session. Screening decisions bind candidate keys and record without reading
  candidate pages; evidence Work reloads only the resources and reviews it reads and
  consults no candidate roster. Evaluate ledgers and Work state after owned writes.
  Revalidate the configuration and physical root before each role records; drift
  refuses remaining replies. Any screening recording error releases that session before
  reacquiring/recovering and freshly recording remaining paid evidence peers. Charge
  the shared reload duration once.
- Finalization shares one fresh capture for status and preparation in the same local
  checkpoint. Preparation includes that capture; verification measures sealed-result
  checks separately. Never reuse this capture after a host call or writer wait.
  Screened extraction binds its candidate roster (the capture it recorded beside its
  evidence while that stands) in that checkpoint and again after the host returns. A roster that cannot be formed (screening capacity, a blocked or
  incomplete source), is not completely decided, or admits different evidence replans
  before the call and is a typed `semantic-context-changed` refusal after it; other
  roster churn rebinds (cli-extraction.md).
- Native consumers own selected semantic reads and guarded publication; the controller
  owns final global reconciliation/checks. Keep this boundary explicit in the host
  instruction and shared skills; standalone skills still perform their own final checks.
- The audit is semantic work: under `llm.provider: noop` the schedule generates no
  knowledge job, and a knowledge run skips its audit stage while still reconciling and
  checking (`Config::invokes_semantic_hosts`), in one batch: no later one would audit.
- Knowledge jobs give ready audit subjects a turn before global queue draining. Scope
  readiness to the actual subject/evidence/context/review pages, verified physical
  owners, typed unfinished work and staged results. Unknown task/result targets cannot
  be assumed unrelated. Reserve pending first-discovery order under vault→queue claims
  before external audit discovery or assessment, preserving it across failed or
  budget-limited runs without recording completion or consuming deferred class turns;
  it orders only equal risk priorities.
  During automatic admission, check exact current Work holds only along the available
  planned prefix needed to fill the configured batch. Preserve held order and paid
  bytes; all-held is deferred, while corrupt or unreadable state is fatal. A subject whose
  pages a writer edited or removed after admission derived it is typed drift
  (`work::SourceChanged`, also for the screening packet the check prepares) and is deferred
  for the run; every caller of the processing-hold check maps it so. No Work-ID
  shortcut, persistent hold index or capture reuse across a host/wait boundary. Recheck
  readiness under those claims before recording, and verify selected receipts after
  final reconciliation even when unrelated backlog leaves the overall job incomplete.
  Authored pages require no invented done markers. Recheck discovered dependencies
  within the originally selected batch. Known blockers defer only their subjects;
  recompute the ready input union and final host selection. Preserve pending order and
  report the latest checked scope without claiming completion. `wiki audit-plan --ready`
  uses the same readiness owner without reserving work; automatic plans skip blockers,
  while exact selections retain them with bounded diagnostics and a complete count for
  that checked scope.
  An empty audit settles only after fresh corpus readiness succeeds. Unfinished recorded
  inputs remain deferred without invalidating current semantic receipts.
- Grant each private temporary result directory (reply schema and result file) to the
  selected host with `--add-dir`; keep it alive through the foreground consumer and
  remove it afterward.
- A tool-enabled native audit finalizer may legitimately repair its inputs; it proposes the
  review its follow-up needs instead of writing it (cli-native-results.md). A typed
  semantic-context refusal still rejects the old submission;
  recapture the remaining selected subjects, refresh missing discovery and prepare
  current Work under the same run budget. Allow one such replan per subject per run;
  repeated drift defers that subject while independent subjects continue, and a subject a
  writer removed outside the workflow (`AuditSubjectRemoved` while recapturing) is
  deferred and leaves the batch. Keep all
  predecessor Work and paid outputs unchanged. Configuration/root drift and corrupt
  state remain fatal. A tool-free observation whose Work's inputs changed while its host
  ran (context, citations or evidence scope, or a task no longer current) is discarded
  unrecorded and its Work replans as it would before a host call, spending its queue
  target's one replan per run: an external edit during an inspection never halts or
  pauses the run, and repeated drift defers that target. A read wave whose preparation
  finds a Work's inputs changed before any call spends the same allowance for each target
  reading that Work, so repeated edits defer those targets while their peers proceed.
  Replies to one Work share its fresh validation, which spends the allowance once, not once
  per reply. A bounded audit reply whose
  Work's inputs changed replans its subject through the bounded route (`audit_wave_replans`), spending that subject's slot once; the route
  takes that replan before its call budget can end the batch, and the replan it takes charges
  every wave replan still pending before its own discovery or screening can end the batch, so
  a checkpoint never drops one.
  Queue finalizers follow the same rule per target: a fresh guard that finds changed
  inputs before or after the host discards that step without relabeling its answer,
  allows one replan per target per run and then defers the target. A publication guard
  that refuses a selected result whose captured input is still current holds that exact
  input in its generation receipt instead.
- A writer can settle a request while its host is checked, its claim awaited or its call made.
  So every request, whatever its stage, route or drain, is judged by how each part of it stands
  (`Standing`; `PendingRequest` names the parts): open, answered by that writer, or changed. One
  judgment serves three points:
  - Under the claim that reserves its call (`reserve_turn` and the waves' reservations), a request
    is sent only while every part is open. Otherwise nothing is reserved, and the parts still
    open are prepared again: a whole audit drops the subjects a writer assessed and sends the
    rest. Every settled part leaves its drain or spends its replan, so no request is prepared and
    refused without end.
  - Before its reply is recorded or its failure held, an answered part keeps that answer
    (`already-complete`), which the reply neither replaces nor holds, a changed part is changed
    input, and only an open part records or holds.
  - A reply the run cannot read as the request's answer (a wrong result count, an unknown
    reference, output that is not the result JSON or exceeds its allowance) is a fault only while
    some part is open. With none open the reply is discarded unread (`settle_unread_reply`).
- An evidence request stands as `Work::request_standing`, and is changed while a hold stands on it;
  a hold placed during a call that then fails stands as it is. A bounded finalizer whose completion
  that writer sealed is answered and adopted as preparation adopts a seal, while observations
  recorded beneath the completion, a blocked seal, a recipe that asks its extraction for other
  queries or for the screening it lacks (`discovery::is_request_replaced`, as for a selected
  extraction) and a task no longer current change it. A whole section or selected task whose
  Work was planned is prepared again as that Work. A queue screening request is open while every
  candidate awaits its decision (`selection::is_awaiting_decisions`); an audit packet is answered
  by its own record, whatever a later reply decides, and changed by any other that decided one of
  its rows, which defers its subject, by a new subject revision, or, while unrecorded, by a
  subject or candidate file that no longer holds the bytes its request was built from (a
  bookkeeping edit included), which replans it before its call. Reservation and a refused
  recording judge it from those records, the subject page and those candidate files alone (`selection::recorded_packet_status`), so the vault is not derived again
  for each call: a change that reaches a card only through derivation (a candidate's reviews or
  matches) is found when its decisions are recorded, which defers the subject. A failure hold still guards the packet against the subject's derived inputs
  (`guard_packet`). A discovery is answered by a recorded one. An audit subject
  whose current input was assessed, by its Work or any other way, is answered on either route and
  leaves its batch (`audit subject settled`) without spending its replan: no Work of it is loaded
  for another request, nor published (`load_unsettled`).
- A new completion of a Work replaces the staged copy of the result its previous seal named, in
  the same mutation, so a Work never stages two results its apply would refuse as conflicting.
  Results two configurations' Works stage for one task stay for the operator to reconcile.
- Whole-input audit judgments carry unique complete subject references, which attribute
  each reply (`execution::audit::decode_batch`): a reply set they cannot attribute (a wrong
  count, a missing, unknown, repeated or omitted reference) is a fault while any of its subjects
  still needs its assessment, and a reply
  attributed to its subject that breaks the assessment contract (a blank reason,
  conflicting or unknown states) holds only that subject's exact input as an invalid
  response in its assessment preparation attempt, and its peers record. A bounded
  assessment's one reply answers its subject, so a broken one is held the same way
  (`ResultFinish::UnusableAssessment`). No later answer releases that hold; `work
  retry-preparation` or a changed input does. Rust supplies
  assessment metadata and records current inputs through the shared audit owner.
  Replan original slots through this workflow's guarded concept merges; documents
  retain exact addresses. The fresh scan alone decides whether an address holds a subject,
  since a path lookup answers for another spelling where names fold. One scan and derivation
  answer every slot of a batch. A slot whose subject a writer removed, renamed or retyped
  outside the workflow (none from batch resolution, `AuditVerification::removed`) leaves the
  batch, also while the host ran: its peers' judgments are checked
  and recorded, a failed invocation holds only the exact inputs still open
  (`assessment_standings`), and the batch goes on with the rest (`settle_slots`). A synthesis
  whose concept the scan does not hold is deferred alone, while its peers are planned. A capture
  that finds a page changed after resolution makes that judgment stale like any changed input. A publication
  guard that refuses the batch's recording is input drift: the batch ends without a pause,
  and the next run records the peers. A subject
  whose capture, current input bound or request planning drifted is deferred like any late
  drift, as is one a selected replan (`audit_plan`) deferred or removed while refreshing its
  discovery: it is never planned again in the run; their peers
  are resolved and captured again. Isolate known blocked peers from publication readiness.
  A candidate edited while a whole assessment ran reopens its subject's screening: the
  judgment is stale like any changed input (spending the subject's replan), is never held
  on a failed invocation, and the subject is screened again before its next capture; a
  second reopening in the same assessment defers it. Holds on whole and bounded assessments
  follow cli-native-holds.md. Keep one bounded latest receipt per subject; canonical
  assessment removes it in the same journal.
  Retention under a workflow lease removes only expired receipts for proven-absent
  subjects, with absence and captured-byte guards; existing subjects stay held.
  Check fixed assessment identity/review-path capacity before discovery or inspection,
  and again before persisting a scope expanded by discovery/repair. Admission also plans
  an undiscovered subject's Work: discovery only adds selected owners to what it reads and
  queries to its context, so a Work over its input bound before discovery stays over it
  after. A subject only its Work's bounded route can assess (more than one part, recorded
  progress, a whole request over the bound, or a complete input that alone exceeds
  `graph.audit.max_input_bytes`) whose smallest assessment request, built
  around the smallest completion that route carries (`audit::floor`), reaches the bound can
  never be assessed: admission refuses it once its discovery and screening settled its Work,
  and preparing the bounded route refuses it again before persisting the Work
  (`state::FinalizerFloor`), unless the Work holds a sealed assessment, which sends no request.
  A subject whose whole request fits while that floor does not (`work::AuditRoute::Whole`) can
  only be assessed whole: a batch that a peer, or the audit's combined input bound, would send
  the bounded route keeps that subject alone, and its peers wait for a later batch, so the same
  batch is never planned and deferred again; they are planned in the same run once that subject
  is deferred for it. Discovery and screening
  are not judged by an earlier Work: screening can read a review's evidence page as context
  instead of exact bytes and shrink the Work. A typed capacity refusal defers that subject
  without a paid call or a durable semantic action.
