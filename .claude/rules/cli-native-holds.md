---
paths:
  - "crates/lk-cli/src/commands/run.rs"
  - "crates/lk-cli/src/commands/run/**"
  - "crates/lk-cli/src/commands/execution.rs"
  - "crates/lk-cli/src/commands/execution/**"
  - "crates/lk-cli/src/commands/work/host.rs"
  - "crates/lk-cli/src/commands/work/preparation.rs"
  - "crates/lk-cli/src/commands/work/state/attempts.rs"
  - "crates/lk-cli/src/commands/work/audit.rs"
---

## Invocation failures, holds and probes (`work/host.rs`, `work/preparation.rs`)

- An invocation ends unanswered by a confirmed session timeout, a numeric nonzero exit or a
  signal Lore did not send (`execution::ChildResult::invocation_failure`): an upgrade
  replacing the host or the system reclaiming memory kills the call, not the operation.
  Unanswered ends and unusable remote responses from
  tool-free Inspect/Reduce hold only that node's exact input across instruction-contract
  changes. Attempts persist separately from observations and semantic actions through the
  mutation journal; they are not retained semantic progress. Timeout counts written before a
  timeout became an unanswered failure read as pending holds whose host and time were not
  kept, so any recorded answer releases them once, a probe scan reaches them, and an
  unanswered failure after that release exhausts them by the same any-host rule. An
  unanswered end or answerless exit of a tool-enabled finalizer, after
  completed process-group cleanup, holds only its exact request: each queue task's input (and
  a bounded one's completion) in its native generation receipt, each audit subject's context
  (and a bounded one's completion) as an audit-assessment preparation attempt, so a held
  frontier leaves its reductions, and the frontiers and root they reach, to fresh requests;
  a selected request's receipt holds only that route. Inputs the host changed before failing
  are not held; they are prepared afresh. Preserve valid wave peers. Every
  invocation that ends without an answer (an unanswered end, empty output, a missing
  terminal result or a successful Claude envelope without structured output,
  `execution::observation::is_answerless`, as distinct from a malformed or oversized
  answer), on any route and in serial or parallel waves, counts against its host
  configuration (role, observation or tool-result host, and execution profile) when the run
  records its step, and an answered call on that configuration, usable or not, clears its
  count. Below `HOST_FAILURE_LIMIT` (2) consecutive failures of one configuration the run
  replans without the held requests and continues its independent work; at the limit the run
  sends that configuration no further call, because a repeat points at a shared fault of
  that host: work routed to it is deferred for the rest of the run, unheld, while other
  configurations keep calling and returned results keep publishing. Only when no
  configuration that answered in the run remains untripped does its campaign stop
  (`host-fault`) instead of starting another batch, without pausing the scheduled operation
  or counting semantic progress. Process cleanup failure, local I/O,
  tool-enabled replies the run cannot attribute to a task or subject, while one still needs its
  answer (cli-native-runs.md), and unknown errors remain fatal.
- An unanswered failure cannot tell a host fault from a request the host cannot serve, so
  its hold (inspection attempt, generation receipt, screening operational hold or
  preparation attempt) records the host that served it, its execution profile, and when that
  host ended (`InvocationFailure.host`), and lasts only until that profile answers again
  (`work/host.rs`); another profile of the same engine, even with another executable, is
  another host. A step whose host returned a response, usable or not, stores its own
  completion time as its profile's and engine's latest answer in
  `.lorekeeper/queue/host-answers.json`, whichever operation ran it; a launch failure or an
  answerless exit is no answer, and a parallel wave's settlement order never reorders them.
  The ledger keys profiles by a fixed-length digest of their name and keeps the 256 most
  recently answering, so no configuration sharing the vault erases another's evidence and
  its size never depends on name length; a ledger beyond its read bound is refused before it
  is written, never left for later reads to reject.
- A hold recorded before its host was kept follows any answer of its engine. A pending hold
  whose host answered after its failure no longer holds: the request is admitted once more,
  the retry an operator makes after diagnosing the host. Failing again without an answer
  after that release exhausts the hold; a changed input or request is a fresh judgment.
  Neither an exhausted hold nor an unusable answer is released by an answer: each is asked
  again once its re-judgment comes due, a day after the failure that held it, then two, four
  and seven days after each repeat (`work::rejudgment`, counted in `HostEnd.rejudgments`), so
  a request held for its own sake costs at most one call per interval; the explicit retry
  command still asks at once. A hold recorded before its host was kept is due at once.
  Semantic holds are never released by an answer. When planning finds nothing admissible, a queue drain (or a knowledge
  audit, for its subjects) releases as a probe the oldest pending hold whose request is
  still current, whose host has not answered since and which this run has not invoked yet;
  if replanning still admits no call, that probe is withdrawn and the next oldest is tried,
  within the same run, until one admits a call or none remains. Probes also take turns
  beside ordinary work, so a recovered host is not starved by another profile's stream of
  new work: when a run of a drain gives its first turn to ordinary work while probe
  candidates wait, the ledger records that recovery is owed (`recovery_due`), and the next
  run of that drain releases a probe first, plans its target first and alone (never batched
  with another target) and sends it before other work; any release pays the debt. A released
  probe the drain does not send is withdrawn and the next oldest released in the same run, and
  the drain plans afresh, since its plan put the probe's target first and alone. Planning
  withdraws it when its target is no longer current work, waits on an unfinished dependency or
  falls outside the drain's admission scope. A probe whose hold settled before the run reached
  its host (a writer recorded or superseded its request, or its subject published the
  assessment its Work had already sealed, which needs no call) is withdrawn the same way
  wherever the drain checks it, since its recovery turn is still owed. Each hold names the
  request it keeps back (`host::HeldRequest`: a Work's node by Work and node, a Work's bounded
  finalizer by Work, a task's selected, screening, discovery or section request, an audit
  subject's stage), and while the probe is unsent every request its drain prepares is compared
  with it, and the hold confirmed pending, before the request's host is prepared and again under
  the claim that reserves its call (`passes_probe_turn`). Any other request, or the same request of a settled hold, is
  not sent and spends neither a call nor a cursor turn, and the drain plans again without that
  probe: a sibling node the Work readied while the held node is not ready, another Work's once
  a changed configuration planned the target anew, the Work's finalizer, an audit subject's
  discovery or screening that must come first, whatever external edit put it there, or its
  assessment once an inventory refresh left a held screening nothing to screen. So a recovery
  turn is never spent on a call that does not retry its hold. An audit batch admitted for a
  probe alone that its planning emptied plans again in the same run, since it never reached the
  ordinary subjects. So does one that ended with its probe unsent (its host cannot start in the
  run, or its hold settled without a call), which is withdrawn, unless a limit ended it. The
  drain sends the held request at the input it reads now, as an operator's retry would: an
  input that moved on within the same request
  (a task's changed context, a packet's other rows) is still its retry, while another Work's
  request is not. The probe goes to whichever profile the run
  routes its request's stage to, so a hold of a profile no configuration uses any more is still
  retried, and its outcome there counts as that of the host the hold failed on: the run probes no
  other hold of that host. Another drain's outcome never counts for it, and a drain with nothing
  to probe leaves the probe another drain inherited to its turn. A probe is sent exactly: when
  its hold is one of a Work's ready nodes, admission and request preparation take that node
  alone, so held siblings neither block the Work nor are sent beside it; they release by the
  ordinary answered-after-failure rule. Each side therefore waits at most one run, even at one call
  per run. While the probe's host has given no outcome in the run, waves send one call at a
  time; a probe an earlier run released counts as this run's probe, since that run may have
  stopped before sending it, while its hold still stands released: the same request, failed
  at the same time (neither settled nor renewed since), whose host has not answered since.
  It becomes its drain's released probe, so it goes first or is withdrawn like one released
  now; otherwise the ledger's probe is retired when the run takes its lease. A request
  settles when its result is recorded, whichever profile answered it: a settled node's
  retained attempt is no longer a pending hold, nor is any attempt of a published or
  consumed Work, which sends no further request (a frontier assessed in place of a held
  reduction), and a drain retires a released probe whose hold settled after the run reached its
  host.
  Publishing an audit discovery or assessment, or recording the screening decisions that
  answer the subject's next packet, removes that stage's retained attempt for the subject in
  the same mutation, whatever input or profile failed it and whether `wiki audit-discover`/
  `wiki audit-select`/`wiki audit-record` or a native run publishes it (the shared
  `commands::audit` recording owners retire it). A recorded extraction discovery, whether
  `work discover` or a native run records it, removes its task's attempt too. Screening decisions that leave the first
  undecided candidate as it was (an earlier packet's, a reassessment's) and an inventory
  refresh answer no packet a run sends and keep it. The attempt keeps no row of its packet, so
  deciding a reopened row that sorts before them retires it although its packet returns: that
  request is sent once more. A drain choosing its next
  probe skips candidates no longer pending. A changed observation of a Work (its output or refinement, not
  provenance alone) supersedes the finalizer hold bound to that Work (`host::plan_supersede`):
  a queue task's generation receipt, or an audit subject's bounded assessment attempt, which
  names its Work beside its subject. The same mutation removes it, since its request read a
  completion the Work moved past, so a probe never releases a request no route sends again;
  the hold another configuration's Work of the subject left, and a whole assessment's, stay,
  and the Work therefore names a standing finalizer hold's request. A probe that fails without
  an answer renews its failure time and stays pending, so an outage costs at most one
  unanswered call per host per run and
  exhausts nothing. The renewed failure counts its consecutive failed probes
  (`HostEnd.probe_failures`), and the hold is a probe candidate again only 5 minutes ×
  2^(n−1) after that failure, at most 24 hours (`work::host::probe_backoff`), so a request
  that always fails after its host served it stops spending a call every scheduled run; its
  hold reason names the next probe time. An answer of its host, or an explicit retry, still
  releases it at once. The backoff has no terminal cutoff by design: a run sends at most one
  probe and a hold at most one probe per 24 hours, and a multi-day outage must not exhaust
  holds that only await their host. Hold reasons name the state: pending holds are retried
  automatically once the host answers; exhausted and unusable ones name when they are asked
  again automatically, and the retry command that asks at once after diagnosis.
- A semantic hold (a needs-action, refusal or processing blocker a model gave its exact
  request) is one judgment of that request, asked again on the same schedule. The record that
  holds it keeps that judgment (`work::rejudgment::Judged`: when it was made and how many
  consecutive re-judgments held the request before), written by the plan that records the
  hold, as an operational hold keeps its `HostEnd`; no other file times it, so a published hold
  is timed and its time can fail only with it. Every store of semantic holds keeps one
  contract: admission admits a held request once its judgment is due; a renewal of the same
  request keeps a standing judgment and counts one more re-judgment once it came due; and a
  store that refuses a different answer to a held request refuses it only before then, so a
  due request's new answer replaces the earlier one. The judgments one inspection request meets
  in its Work (an observation rejection, an inspection or refinement action) judge that request
  on one schedule: the latest decides, and a new one renews it. A processing blocker's judgment
  is kept in its Work's `inspection-reobservations.json` by the plan recording the observation
  that reports it. A hold recorded without a judgment, before judgments were kept with holds,
  is due at once, which costs one call and never holds a request longer. A judgment that came
  due leaves a host failure of the same request to hold it, and a changed input or an explicit
  retry still acts at once. A hold that cannot be recorded is local I/O: the run stops once the
  other replies of the hold's step (a whole audit batch's assessments, an audit discovery
  batch's recipes) are settled as they would be without it.
- A target's hold record that does not read as its store writes it (an attempt, action,
  rejection or recovery receipt, or a Work's hold sidecar: an entry at its path that is not a
  regular file, bytes past its bound or not UTF-8, a record that does not decode, or one
  inconsistent with the request it is found under, damaged or in a retired layout;
  `work::host::DamagedHold`, judged by `host::read_record` wherever a record is read) holds
  only that target, named with the record's path, until an operator repairs or removes the
  record: every hold query answers it as held. Queue planning (`TaskPreparation`), extraction discovery and audit
  admission defer only its target; an audit subject meets its action before discovery or
  screening, and once past both its sealed assessment first, whose publication answers it.
  A frontier's hold leaves its Work to reduce, and screening of a held extraction goes on:
  both are retained progress the target resumes from once the record is repaired, while a
  call-free step (restaging a sealed result) still publishes and retires the record. Probe
  scans and supersession pass over it. Reading it as no hold would ask a request a model held, and
  failing the run would stop every other target. A renewal or retry command still refuses it. A publication answering its request
  removes it by its exact text (`host::retired_record`), since a hold keeps back calls, never
  a deterministic publication; an entry the journal, which guards text, cannot remove (a
  directory, a link, bytes that are not UTF-8) stays, holding what its path names, and the
  publication goes on. A publication whose own verification reads the record (a Work's
  sidecar its seal is checked against) cannot go on: apply holds that group staged and
  continues with the others. A store directory reached through a link is no record but the
  store's own damage, which stays a fault. Retention keeps every damaged record and reports it with its path
  (`host::DamagedRecords`), while it judges and prunes the healthy records and Works beside
  it: a Work with a damaged hold sidecar is kept whole, and while one Work's refinements
  cannot be read for such a record no Work is pruned, since what it references cannot be
  known; the observation index keeps the entries naming it. `queue prune` and maintenance finish
  every step, then name each kept record and exit nonzero. Damage is judged where planning
  and admission read the record: a reply whose hold meets damage that appeared after its
  admission stays a fault (cli-native-runs.md), as does local I/O.
- `work retry` clears only a current operational hold; `work hold` suspends an exact ready
  node without invoking a host or granting refinement. Both use fresh Work/input guards; dry
  runs publish/recover nothing and invoke no host.
- Whole-input audit holds bind per-subject semantic context and assessment rules, excluding
  batch peers/order. The rules a hold binds are the reply schema, the instructions, the
  lore-wiki sections the request supplies and the curation repair procedures its supplied
  section names (`execution::audit::{contracts, repair_procedures}`): an edit elsewhere in those
  two references, such as an operating note, leaves the hold standing, and guidance those
  procedures point to is outside the binding. A bounded assessment's hold also binds the
  completion its request reads (the reduced root's output or the frontier's proof), so
  observations recorded since, such as the reductions a held frontier leaves its Work to make,
  are a fresh judgment rather than held by it. A whole assessment's attempt holds a subject only while its selected Work has recorded
  no progress (`Work::has_recorded_progress`), the predicate that forces the bounded route:
  admission and the whole capture then leave the subject to the holds of its bounded
  requests, while a whole semantic action, a judgment of its context under the assessment
  rules, holds every route. Unfinished plan creation never clears a hold.
