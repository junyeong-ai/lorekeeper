---
paths:
  - "crates/lk-cli/src/commands/work.rs"
  - "crates/lk-cli/src/commands/work/**"
---

## Resumable semantic Work (`commands/work.rs`)

- `commands/work.rs` binds retained input and audit dependencies to resumable derived
  work. Oversized requests use a fresh configured agent per inspection/reduction and a
  bounded finalizer. Unplanned whole-input summarize/refine/themes use one tool-free
  section request, including scoped reviews and generation rules, when that complete
  request fits `max_input_bytes` (`section::whole_request_bytes`); one that does not plans
  its Work and is answered through the bounded route, as an oversized extraction is, when
  that route's finalizer floor fits. Neither fitting defers such a single-part section
  without saving a plan, so its whole route serves it again once that fits. Other small requests retain
  ordinary batching.
- Bounded section finalizers use the same structured tool-result host as extraction
  and synthesis for necessary targeted source/review reads. Keep inspection workers
  and whole-input section calls tool-free. `source_read` only exposes this exact
  Work's planned resources; it neither replaces fresh guards nor creates observations.
  Event refinement observations retain separate event claims, not a thematic digest.
- A capture types drift (`resources::SourceChanged`): an editable page
  (`SemanticAuthority::is_editable`) it expected that reads differently or is gone. A
  retained input, RSS event payload or archive that reads differently from its pin is an
  integrity failure, never drift; the capture keeps it as `Pin::Retained` in `Prepared.pages`,
  so every guard built from the capture (queue publication, Work recording, rejection scopes)
  fails a change that lands after it as `RetainedCaptureChanged`. An RSS citation keeps every
  file its proof read there by `lk_vault::RssCitationInput::pins`, the manifests that proved
  the binding included, though only its origin and payload are resources. A page is expected when the
  capture pins its revision or when earlier evidence placed it (a selected extraction
  owner, the target its audit candidate describes); an RSS citation whose origin page was
  removed, or edited to drop that event's binding, is the same drift
  (`lk_vault::VaultError::RssOriginChanged`). A missing retained
  capture (an RSS payload or manifest, an archive, a retained input) is lost evidence, an
  unreadable present page is a fault, and a page nothing expected keeps its read error.
  Drift is a semantic context change (`is_semantic_context_changed`), never a fault.
- Complete-envelope capacity defers only that target without clipping or rewriting paid
  Work. `execution.work` limits serialized request/result bytes and agent calls per
  native batch. Scheduled invocations share that call allowance across batches. Exhaustion retains unfinished work and
  fails explicitly, without clipping evidence.
  Fresh planning capacity reports a minimum byte requirement; completed request capacity
  reports measured bytes. Keep both local to their admitted target. Finalizer floors come
  from the request generator. Every extraction and synthesis finalizer route carries the
  task's generation contracts, response schema and reply instruction
  (`native::finalizer_floor`), so queue planning defers a task whose floor reaches
  `max_input_bytes` before its discovery, screening or source observation
  (`work::finalizer_floor_reason`). A planned bounded Work measures its smallest root or
  frontier request, each built as its route builds it, roster disclosure included, around the
  smallest completion that route carries (`Work::completion_floors`: the route's own transport
  around one observation without content, every field it sends present;
  `native::bounded_floor`, and for a section `work::section_floor`, whose root request carries
  its scoped reviews and refined events), and is deferred
  before any inspection or reduction when that reaches its bound. An audit subject only its
  Work's bounded route can assess measures its smallest assessment request the same way
  (`audit::floor`; cli-native-runs.md). A sealed result, a fitting whole-input request or a prepared
  finalization is never deferred this way. Stored corruption, invalid evidence and I/O
  remain strict; shared preparation preserves independent work.
- A node's answer is sized for its consumer (`state/compaction.rs`). A compaction request
  asks a node once more for its exact input, stating what an earlier complete answer measured
  and how many bytes shorter, in that measurement's unit, the next one must be. A request that
  holds that answer as its draft is a condensation request: its worker reads the draft in
  place of the input it does not repeat (`presentation::worker_request`, as `work read` gives
  it; a native worker reads the draft as the reply body that answered), under its own
  instruction and without refinement, since a worker condenses its own text far more reliably
  than it regenerates a shorter one. The instruction states the share of the draft to cut:
  the excess against the draft's content as the worker reads it, since its identity and the
  inherited questions Rust keeps are measured with it but never shortened; refine-events
  keeps each event apart. Rust validates the condensed answer against the exact input
  like any answer. A draft is presented while that request fits the input bound both as
  `work read` gives it and as a native worker reads it (`Work::presents_draft`); otherwise
  the request states the measurement alone. An evidence reply the run refused for its size
  (cli-native-results.md) asks one: an observation it held that would record but for its size
  (`validate_output`) is stored with the compaction, in the Work's
  `inspection-compactions.json`, as the draft it presents. A refusal that kept none (no such
  observation, or a capacity rejection an earlier release recorded) asks through the capacity
  rejection itself, and an answer to that request refused for its size becomes the draft on
  the same terms. A condensation refused for its size whose answer is a shorter observation
  than the draft it condensed (compared as drafts, since refusals measure what their
  consumers take) makes that answer the next draft, so a node is asked to condense at most
  `MAX_CONDENSATIONS` (3) times, each from its latest answer, and only while they shrink; a
  refusal that did not shrink or reached that bound holds, as does one under a replacement.
  A condensation's contract binds that bound (`execution::observation::contract_revision`), so
  a refusal held under another bound is judged again once; a replacement's binds none. The Work's result bound stays its
  limit. A
  root observation its bounded queue finalizer could not take, whose request exceeded the
  input bound by some excess, asks one that queue planning stores: the recorded observation
  stays the node's record and is that compaction's draft, never stored again. That finalizer
  embeds the whole observation, inherited questions included, so its replacement must fit the
  recorded root's whole bytes less the excess (`max_observation_bytes`), checked whole when it
  is decoded and whenever an observation of that input is recorded, answered or not, so the
  replaced observation cannot answer the node again; what the worker authors stays within the
  result bound, while the questions the root inherits can take the whole past it. A record
  guards the stored bytes that bound it, as an action, refusal or attempt guards the stored
  compaction its held request read. Planning defers instead
  when that leaves no room beyond every question the root inherits from its children; in the
  same mutation it retires the attempt the replaced observation had settled and supersedes
  the finalizer holds bound to that completion. Only the root's observation can be replaced.
  The replaced observation no longer answers the node, nor settles the compaction request's
  own attempts for a probe; an answer citing more resources may exceed again, each repeat
  within less. An action, refusal,
  failed invocation or hold recorded for a derived compaction request stores that request
  too, so the held request stays the one asked. The compaction instructs the worker and
  bounds its answer, never its input: neither the input revision nor the input bound counts
  it. It follows its exact node input, so a changed input asks
  afresh, and a node holding an answer is asked nothing: that answer, a writer's or a
  replacement's, ends the compaction that asked it, and the node is judged by its canonical
  input; `work
  retry` leaves a stored one, so an operator's retry is another compacted request. Audit Work
  keeps a root its assessment cannot take as a typed capacity hold: its admission judges
  subjects before any writer step.
- Resume current explicit Work plans even when the remaining batch fits whole input;
  validate their exact manifest before using recorded observations. An audit subject's
  single-part plan holding nothing beyond its manifest is the exception (cli-native-runs.md). A Work directory of the
  preparation's reading (under any partition policy or its legacy revision, and at
  publication the chosen Work's own) that holds artifacts but no manifest lost it: that is `RetainedWorkInvalid`, never a new plan or the whole-input route, while a
  directory retention judges empty (nothing but an empty `nodes/`,
  `state::is_empty_work_directory`) holds no Work.
- Context pages (selected owners, discovery matches, audit related pages) follow one
  `ContextReading` per preparation (`work/resources.rs`). An audit Work reads only the
  candidate's bounded `related_pages` as resources. Its `context_cards` stay outside the
  Work, its context and its inspections: only the assessment request shows them
  (`work/audit.rs`), by address and title with authority text that they were not read,
  within their own byte allowance and the room the complete request leaves, counting the
  rest as omitted, so cards never displace evidence or defer a subject. New Work reads
  context pages as `lk_core::concept::semantic_text`: parsed frontmatter without `BOOKKEEPING_FIELDS`, so a
  citation or task-state update leaves the Work current whatever its YAML spelling; an
  authored change does not, and an unparseable page keeps its exact bytes. Work planned
  before 0.144.0 read exact bytes. `expected()` decides once which Work a preparation
  continues and in which reading: a stored semantic Work, then a stored exact-bytes Work
  while every page it read keeps those bytes, otherwise a new semantic plan. A reading over
  the input bound has no stored Work and leaves the choice to the other. Named Work, drafted
  queue results and audit publication are checked against that one choice, made before page
  snapshots leave the preparation, so Work that can run can publish; convert a fresh capture
  with `read_as` before comparing it (roster admission). A stored Work continues through the
  Work protocol whatever its part count. 0.144.0's line projection is not reconstructed: its
  Work replans, and a hold bound only to an input revision follows the semantic reading.
- A synthesis request reads its context-only pages (direct links and ranked discovery
  matches no subject, citation or review evidence also reads), and a screened extraction
  its selected owners, through its context snapshot
  (`work/snapshot.rs`, `.lorekeeper/queue/context/`): the exact page bytes its Work first
  read, recorded in the journal that persists its Work and guarded wherever the request is
  staged or published. A snapshotted page is read as it is now except a section whose
  current body the page records as Lore's own write (`llm_inputs.generated_sections`,
  `lk_vault::record_generated_sections`: each heading with the digest of the body written
  under it), which keeps its recorded bytes in the current line ending, gaining a line break
  only where it would otherwise run into the current text around it, so a page only Lore
  rewrote composes to its recorded bytes. Concept synthesis publication records the
  synthesis and related sections it writes, and backlinks reconciliation the sources section
  it rewrites; a concept rerender writes the record of exactly the bodies it splices back
  that still match it: its template never receives the record, and whatever a template
  emits under that field is cleared. Nothing else records, section results included: a document render rebuilds its `llm_inputs`, so its
  summary and related concepts are read as they are now, as is a body edited after Lore
  wrote it and every other section. A neighbor's resynthesis therefore does not replan the
  request, which would otherwise rarely finish while its neighbors keep changing, while an
  authored correction (frontmatter, authored prose or an edit to a body Lore wrote) is read
  at once and recorded. A request that never persisted Work has no snapshot and reads its
  pages as they are now; a published synthesis is not refreshed when a neighbor later
  changes. Membership still binds: a page that joins the context is read as it is now, one
  that leaves is dropped at the next record. Live bytes stay in `Prepared.pages`, so
  publication still guards every page as it is. A reused extraction owner is published
  against two pins: its live file revision, which Rust takes at assembly from the capture
  whose reading matched the Work, and the result's context revision, which publication
  compares with the owner as read now, so an authored change to the owner's identity or
  scope after planning needs a fresh judgment. Audit related pages read current bytes:
  audit currency has its own contract.
- A newly persisted Work reuses, through the attributed reuse path and its page guards,
  the observation of each unrefined inspection whose content revision (partition policy,
  semantic purpose and exact assigned evidence) another stored Work recorded fresh under the
  same result allowance, which every request states and the address omits.
  The semantic purpose is the Work context without its subject and without the inventory
  of its other resources (selected owners, scoped review set, audit screening state): an
  inspection reads only its assigned ranges, so a changed roster around identical evidence
  keeps the observation. `.lorekeeper/cache/observations/` maps a content revision to that
  origin; only fresh unrefined inspection records enter it, inside their own journal, and an
  origin asked under another result allowance yields its entry to the next one. A
  missing origin is a miss. The index is disposable: maintenance rebuilds it from stored
  Work and drops entries whose origin is gone. Existing Works, reductions and refined
  nodes are never seeded. The partition policy stays in the address because the inspect
  input names it (`input.policy`): the same range under two policies is a different
  request, so plans under different policies share no observation. A Work planned under
  byte-filled parts (`semantic-ranges-v2`) continues under its stored plan while its reads
  are unchanged (`tests/fixtures/audit-work-0.163.1`); once they change it replans as
  `semantic-ranges-v3` and pays its inspections again.
- `work source` pages one planned resource from the Work's stored plan: `--resource`
  selects it by roster index, and its default is the unique retained task input. Only that
  resource is read, from its current bytes (the task's retained input, or the page read
  exactly, semantically or through the request's context snapshot), and it is served only
  when its text digest is the plan's; any other change refuses as changed context. The
  Work's scope is not rebuilt, so a page read is no completion or currency proof:
  publication guards the owned inputs. A queue
  Work's native finalizer can therefore reread a cited page or selected owner that a lossy
  observation summarized, instead of only refusing; audit requests carry no `source_read`. Literal seeks identify text
  positions, never events. Bound complete page JSON (`max_page_bytes`: at most 16 KiB, which
  a tool-using host shows whole, rather than the Work input bound) and scalar counts, report
  continuation, and never record coverage/completion or recover
  journals. Native `source_read` metadata supplies this capability without source bodies.
- Fresh source inspection uses the shared scalar workload policy (`semantic-ranges-v3`
  plans with `max_part_characters`) as well as complete JSON byte admission. Apply it to
  Work partitioning, whole-input task batches and raw screening context. A v3 part holds
  whole pages, and a page no part holds whole is split across parts of its own. Pages fill
  parts in groups that close after a page selected by its address digest with probability
  proportional to its size (content-defined, as `lk_core::semantic` states), so an edit to
  one page changes only the parts of its group, and of the next group when the edit
  changes whether that page closes its own; inspections elsewhere keep their part
  identity and reuse their observations. Parts hold the input bound less the context's
  reserve, its size rounded up to a power of two (at least 4 KiB) while that stays under half
  the bound and leaves room for the smallest part, otherwise its exact size, so a context
  that changes within its size class (a selected owner, a review count, source observations)
  keeps every part identity; a Work verifies only that each request fits its bound. Exact
  retained byte-only `semantic-ranges-v1`, byte-filled `semantic-ranges-v2` and exactly
  reserved v3 plans keep their policy and reserve (`work::planned` tries each, and a
  partition whose parts the input cannot fit holds no Work); persist the selected manifest,
  never rebuild it with a newer default.
- On `semantic-ranges-v1` Work, a saved inspection/reduction action stays held for
  automatic admission across native-contract changes only when its original canonical
  input revision still hashes the complete current request. Verify the whole request
  rather than trusting its supplied revision field; keep the original receipt bytes.
  This hold never authorizes refinement: refinement still requires the exact current
  request and native contract. Actions on `semantic-ranges-v2` and `semantic-ranges-v3`
  Work match the exact contract.
- Only freshly received unambiguous authored-text or evidence-reference violations can
  create native observation-rejection holds. Validate stored state, current identity
  and question inheritance first; canonical node ranges own evidence membership, not
  the displayed citation roster. Use one fresh evaluation to choose recording or
  rejection. Guard exact requests, contracts and captured responses; stored corruption
  and unknown failures remain strict. Preserve old paid bytes and exact v1 receipt
  snapshots when adding v2 evidence entries. Bound append-only history. An unchanged hold
  costs no call until its re-judgment comes due (cli-native-holds.md); the rejection that
  renews it supersedes its request's earlier entry, current or historical.
- Saved section finalizers capture fresh scoped reviews separately from source-only
  Work; guard the complete final request after the host and its context again at apply.
  Do not incorporate reviews into old Work identities or rewrite paid nodes to acquire
  that scope.
- Scoped section completion and restaging share the same fresh review-context check.
  Native recovery withdraws only a singleton, current, otherwise valid section proposal
  with an exact fresh semantic-context rejection. Journal its proposal, rejection and
  prior completion bytes before withdrawal, under vault then queue claims. Prefix task
  and scope guards for replay. Admit one withdrawal per task/input/current context;
  unchanged retries remain held. Published completions, legacy plans, unscoped results,
  conflicting or invalid proposals and semantic actions never gain recovery authority.
  Retain recovery receipts with pending, staged and processed queue references.
- New work fixes reduction topology from the exact envelope plus each child's authored
  result allowance; every child and its evidence mapping participates. A reduction can
  retain unchanged inherited questions in a self-contained versioned node snapshot. Its
  authored result and position metadata obey the result bound; the snapshot obeys the
  input bound. Full reconstructed questions participate in every parent and finalizer
  input. Actual complete-input overflow defers that Work before invocation, never clips
  or replans it. Persist the policy and preserve missing-policy binary plans, node IDs
  and seals without rewriting them on resume.
- Explicit inspection refinement for queue and audit Work requires a current exact processing action. Keep
  the canonical plan, prior positive outputs and original action bytes unchanged.
  Capture its bounded sidecar and original-action revision with the expanded tree; guard
  that snapshot or absence through recording, completion and historical retention. New
  records bind refinement provenance and compose with retained-question snapshots. Use
  the existing byte-budgeted reduction owner, preserve complete original coverage, and
  retain legacy audit v1 and queue v2 sidecars without converting paid bytes;
  earlier readers refuse unsupported formats. Refuse refined cross-Work reuse without its complete
  closure. Never infer splits from action prose; an unchanged hold is sent again only when
  its re-judgment comes due.
- New-policy original Inspect alone may return `needs-smaller-inspection`. Retain its
  exact request/contract/captured response and one strictly smaller expansion atomically
  using v3 sidecars; keep old original-action files unchanged. Children, Reduce and condensation
  requests cannot request automatic refinement. Expansion input capacity retains the typed hold; unknown
  errors stay strict. A refined outcome is durable action progress, not a paid observation,
  and must preserve the same call/parallel budget, cancellation and fresh guard boundaries.
- Native queue extraction, synthesis and section tasks and native audits may finalize a
  disjoint current frontier covering every planned inspection when all observations, evidence
  and rules fit the existing input limit and no processing blocker remains, so a consumer whose
  input bound holds those observations never needs them reduced into one result-bounded root.
  Its distinct frontier seal never marks a missing root complete or rewrites paid nodes.
  Missing/stale/oversized/blocked coverage retains normal reduction. Source observation Work is
  excluded: screening and extraction evidence read their source through its one root.
  Root/frontier model views share one complete resource guard table and exact cited
  indices. Preserve every guard value and observation; the canonical completion and
  its input revision stay in Rust, separate from the projected host request.
  A queue frontier-finalizer hold, a processing action or a generation receipt bound to that
  frontier's completion, also retains normal Reduce admission; do not block its whole Work
  by identity. Keep the next node's own exact hold and capacity checks.
  A queue Work whose ready requests are all reductions takes its frontier finalization in
  their place once that finalization is admissible as its finalization step prepares it
  (`work::is_frontier_admissible`), after its inspections or after any reduction: the wave
  switches its targets to that finalization as a complete root switches to its own, without
  planning the queue again. A Work whose node a released probe holds sends that node instead.
  An audit assesses its frontier in place of its root (`work::audit_frontier_step`), in its
  own step and outside evidence waves; a ready reduction a released probe holds is sent instead,
  unless the Work already sealed an assessment. Any hold on that exact assessment request, a semantic
  action or an operational hold (an unusable reply, a host failure), leaves the Work to reduce
  as planned, as for a queue frontier: a reduction may settle what it needed, and the root it
  reaches is a fresh request. A completion that is gone when a reply returns (a writer
  recorded the root, or changed an observation the frontier held) is changed scope, never a
  fault, for either kind.
  Distinguish discovery recovery: its current hold still defers the whole target.
  Carry the same captured expanded tree through frontier coverage, sealing, publication
  and historical retention, including every explicit refinement child.
- Replacing an active finalization action journals its exact old bytes in the validated
  history sidecar; a new judgment of the same request, asked again once due
  (cli-native-holds.md), replaces its earlier one there instead. Preserve historical matching
  and reference-aware retention together.
  Revalidate the exact full request and completion proof after host execution and at
  apply. Corrected observations require a newly generated result; preserve old
  proposals. Every sealing path validates the captured prior seal/final pair and
  publication receipt or absence, including same-kind updates. Published authority and
  result are immutable; exact retries preserve original bytes. Unpublished replacement
  journals the prior final bytes and publication absence in the same mutation.
- Publication or source consumption closes observation writes. The shared record owner
  validates that exact completion proof before refusing changes, including reuse
  destinations and late native results. Equal content, origin and refinement may retry
  without rewriting the captured node bytes; preserve its raw snapshot guard. Unpublished
  amendments remain valid. Guard closure receipt bytes or absence through apply/recovery;
  structural completion alone never closes a Work. A published frontier is closed even
  when its unused root reduction is unfinished. Historical inconsistent state refuses
  rather than being repaired or given a new identity.
- Completion requires exact sealed typed results and source/work guards in the canonical
  publication journal. The seal names its result by revision, so bounded queue
  publication also requires the Work's retained `final.json` to hold the published value
  and guards those bytes `Retained`; a missing or different final result is
  `RetainedWorkInvalid`. Keep the queue target's guard in its publication edit: a separate
  unchanged guard for the same target would reject the journal's own recovery.
- Load canonical final/staged results through direct-file and vault-address checks before
  reading, including existing destinations during finalization. Never overwrite a staged
  result unrelated to the requested result or a captured unpublished audit completion.
  Validate unique JSON fields before completion hashing, restaging, authority replacement
  or retention, using the same captured raw bytes for mutation guards.
- Prepare ready native nodes and their progress from one captured evaluation. Refresh
  the Work's own scope after the host returns before recording. Audit and full-context
  extraction Work read their discovery context, so an added match replans them (a
  screened audit once its screening reopens) and refuse a result of the earlier reads,
  while an audit's receipt stays current, because context is outside its currency key
  (crates/lk-graph/AGENTS.md); the replanned Work reuses every unchanged inspection;
  screened extraction evidence reads only its source and selected owners, so candidate
  churn does not. Never retain a candidate capture across host execution.
- Queue preparation checks the next exact evidence request's current processing action
  in that checkpoint, after reusable root/frontier completion. A later held node cannot
  suppress an earlier ready request. Keep the pre-host recheck for changed state; do not
  replace complete preparation with a Work-ID hold filter.
- Workload is a presentation projection of the same validated ranges and guards. Keep
  Unicode-scalar inspection counts and authority groups separate from request bytes;
  reducers count child observations. Paginate status workloads with ready IDs. Native
  telemetry uses the actual prepared request, never another discovery capture. Refinement
  previews count observation nodes before/after, including the retained parent; these are
  not token, billing, readability or completion estimates. Never add these projections to
  canonical plans, model inputs or request/contract hashes, or infer a split from them.
