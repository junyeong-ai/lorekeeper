---
paths:
  - "crates/lk-cli/src/commands/work.rs"
  - "crates/lk-cli/src/commands/work/discovery.rs"
  - "crates/lk-cli/src/commands/work/discovery/**"
  - "crates/lk-cli/src/commands/work/resources.rs"
  - "crates/lk-cli/src/commands/work/selection.rs"
  - "crates/lk-cli/src/commands/work/selection/**"
  - "crates/lk-cli/src/commands/work/publication.rs"
  - "crates/lk-cli/src/commands/queue/rejections.rs"
  - "crates/lk-cli/src/commands/execution/preparation.rs"
  - "crates/lk-cli/src/commands/run/native/preparation.rs"
---

## Progressive extraction and work cost

- Each discovery query rosters its identity matches and at most
  `execution.work.max_query_candidates` other pages through the `Ranked` capture recipe
  (crates/lk-vault/AGENTS.md owns roster membership). That roster is the inventory
  progressive extraction screens. `work cost`, ready `work context` and every
  extraction finalizer request disclose per query how many pages matched and how many
  are rostered; unrostered matches are unexamined, not judged.
  `full-context` extraction keeps the complete match set.
- Progressive extraction separates complete source observations, candidate-card screening
  and admitted full-body evidence. A screening decision belongs to one candidate. Its
  key binds the screening contract (reply schema, instruction and the screening profile's
  model identity: engine, model, effort and the Codex `profile`), the exact source the
  screener reads and the exact row shown: public path, matched queries by value and the
  card without locators.
  Packing, order, byte limits, target and configuration revisions and other candidates
  never enter a key, so an unchanged card under an unchanged source keeps its decision
  while the roster around it changes. A packet is only transport for undecided rows in
  owner order; screeners judge each card independently of the others.
- `work/selection.rs` owns `.lorekeeper/queue/screening/<digest(task_id, cache_hash)>/`:
  immutable `packets/` (`screening-packet-v1`: request and decisions), `ledger.json`
  (`screening-ledger-v1`: key to packet row, including keys that left the roster),
  immutable `rosters/` (`screening-roster-v1`), `capture.json` (`screening-capture-v1`)
  and `rejections.json` (`screening-rejections-v1`); keys hash `screening-contract-v1`.
  Issuing a packet writes nothing. Recording its decisions journals the packet and ledger
  in one plan guarded by the ledger bytes it read and the pending task identity, never by
  candidate pages; sealing journals the roster. Stored state decodes only from canonical
  bytes; corrupt, ambiguous or foreign state remains fatal, except a damaged `rejections.json`,
  which holds only its task (cli-native-holds.md).
  The retired packet-selection store `.lorekeeper/queue/selection/` is never read or
  imported; maintenance removes it (see `cli-task-maintenance.md`).
- The journal that persists a screened extraction's evidence Work seals the completely
  decided roster it admitted and records it in `capture.json`: its rows with their cards
  and each query's reach, naming that seal, whose exact rows its keys must reproduce. Every
  later preparation, result assembly included, screens and binds those rows rather than a
  new capture while they stand: the same screening contract, queries,
  `max_query_candidates` and screened source, and every admitted owner still the page at its
  address (`resources::is_present_owner`). Otherwise a new capture is screened, keeping each
  decision whose key it repeats, and the next evidence journal records it. Only a completely
  decided roster is sealed, so a recorded row its ledger no longer decides is damaged state,
  fatal like any corrupt screening state. A candidate's
  later rank, a rewrite of its card or a page created after the capture changes nothing the
  task decided, so a task that takes many runs settles on what a quick one would have. A task
  that never persisted evidence Work, such as a whole-input result drafted in one call, binds
  the current capture. A capture 0.180.5 recorded names no seal (no `roster_revision`), so
  nothing verifies its rows: retention reads its identity, and it never stands.
- A roster is completely decided when no row is unknown; anything less blocks completion,
  and card-only rejection is not a full-body assessment. `inspect` and `defer` both admit
  the full body (`ScreeningDecision::admits_reading`): a card the screener could not settle
  is settled by reading it, so no roster waits on an act no run performs. Every recorded
  decision is final for its key, so a sealed roster's decisions cannot change under the
  result bound to them; fresh validated state must not become a missing-request failure or
  repeat paid screening. Continue undecided rows even when earlier cards defer.
- `rejections.json` keeps the latest semantic hold (rejected reference coverage or
  reasons), matched by request revision, and the latest operational hold (failed
  invocation), matched by the request's contract-independent input revision so it
  outlives contract changes; it also records the exact request revision, so only a repeat
  of that request after the host answered exhausts it (cli-native-holds.md). Either hold
  records no decisions, defers only that task at
  that packet and spends no call on the unchanged request until it is released (the semantic
  hold when its re-judgment comes due); undecided candidates remain
  incomplete and independent targets continue. A hold no longer applies once the
  undecided rows change. `work select-retry --task-id ID` clears only the current
  packet's operational hold, guarded by the ledger it read; `--dry-run` writes nothing.
  Standalone `select-record` answers the current request for undecided rows by its exact
  request revision.
- Extraction evidence Work binds only what it reads: the source, the selected owners,
  their scoped reviews and an observed source's observations. Its context states
  `extraction_scope.policy` and `selected`; recipes, the roster and unread candidates
  stay outside it. Candidate churn that leaves the selected set unchanged neither
  refuses recorded inspections nor replans the Work, and reading that evidence captures
  no discovery. Selected owners are context pages, read through the preparation's context
  reading (cli-semantic-work.md). Reuse still binds the owner's exact file at assembly and
  application. Rust binds the task's completely decided roster (its recorded capture
  while that stands) where a result is assembled, before a finalizer call and again after
  it, and writes the result's `discovery` and `selection` itself. A roster that cannot be
  formed (screening capacity, a blocked or incomplete source), is not completely decided,
  or admits different evidence at either point is changed scope, never a retagged result;
  other roster churn rebinds.
- A result binds one sealed roster: the exact rows of a completely decided roster.
  `work select` seals it before a manual session reads evidence and result completion
  seals it with the result; `work context` is ready only for a sealed current roster.
  Publication verifies every sealed row through the ledger and guards the source, the
  selected owners, their scoped reviews and the stored roster, ledger and packets. It
  captures no discovery: a candidate that was not selected stays bound to the card it
  was judged from. Reused owners must be selected and read in full. Application refuses
  a result under the retired `progressive-evidence-v1` policy (lk-queue still decodes it)
  with a typed request to regenerate. Retention keeps a task's whole screening store
  while the task is pending or has a staged result and removes it together otherwise.
- Source work never finishes extraction independently: canonical extraction publication
  journals its exact supporting-consumption receipt with the knowledge edits. Retention
  validates that receipt and preserves live queue/reuse references before removing
  expired source work.
- `work cost` reports the roster's candidates, the packets its undecided candidates
  still need and compact JSON bytes without persisting anything or reading candidate
  bodies through a host. Optional positive `max_screening_batches` bounds those remaining
  packets and defers a larger demand before new screening calls; a completely decided
  roster remains usable. No clipping, implicit recipe rewrite, token/price claim or
  completion from capacity admission. Unknown packet costs await source observations.
  One candidate that cannot fit a packet alone is a typed byte-capacity failure that
  defers only its target; malformed inputs and corrupt stored state remain integrity
  failures.
- A staged proposal's rejection scope is what deterministic application reads. For a
  result bound to a sealed roster that is the source, the selected owners and the stored
  roster and ledger; a typed refusal keeps the source and that stored state, so the
  proposal stays held until one of them changes. Results without `selection` keep the
  recorded-recipe scope.
