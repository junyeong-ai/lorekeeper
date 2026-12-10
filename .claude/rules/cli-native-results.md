---
paths:
  - "crates/lk-cli/src/commands/work.rs"
  - "crates/lk-cli/src/commands/work/state.rs"
  - "crates/lk-cli/src/commands/work/state/**"
  - "crates/lk-cli/src/commands/work/native.rs"
  - "crates/lk-cli/src/commands/work/section.rs"
  - "crates/lk-cli/src/commands/work/generation.rs"
  - "crates/lk-cli/src/commands/work/generation/**"
  - "crates/lk-cli/src/commands/work/audit.rs"
  - "crates/lk-cli/src/commands/work/preparation.rs"
  - "crates/lk-cli/src/commands/execution/observation.rs"
  - "crates/lk-cli/src/commands/execution/observation/**"
  - "crates/lk-cli/src/commands/execution/finalization.rs"
  - "crates/lk-cli/src/commands/execution/result.rs"
  - "crates/lk-cli/src/commands/execution/audit.rs"
---

## Native inference roles (`execution/observation.rs`, `execution/finalization.rs`)

- Native extraction/audit discovery and audit candidate screening return typed semantic
  values through read-only structured hosts. Rust supplies subject/packet identities,
  revalidates current inputs and journals the recipes/decisions. Workers never publish
  their own receipts. Preserve revision-pinned subject reads: title-only selection is
  insufficient. Keep recipes registered during a host read, defer changed packet scope,
  and count only newly recorded recipes/packets as retained progress.
  The host adapter owns file-reading tools: Claude uses Read and Codex uses shell reads
  in its read-only sandbox. Role requests specify scope without prohibiting that read
  path. These readers never invoke Lore commands or publish their own results.
  Discovery replies cover every assigned subject with complete queries or an explicit
  needs-action (`execution::preparation::discovery_outcomes`): a reply set its subject
  references cannot attribute holds every assigned subject as an invalid response, while a
  subject whose own reply breaks that contract is held alone and its peers record. A held
  audit subject leaves the run's plans, as does one a writer changed or removed while its
  discovery ran, so audit replanning goes on with the rest. Audit
  screening returns complete decisions or needs-action. Prepare a
  fitting prefix from exact input bytes and minimum complete-reply bytes, retaining
  all remaining subjects. This wire feasibility bound supplies no lexical queries.
  Unanswered ends (cli-native-holds.md) and invalid remote responses from read-only hosts
  retain input-bound operational attempts; local transport I/O/kind, cleanup,
  unknown errors and tool-enabled replies the run cannot attribute, while their request still
  needs one (cli-native-runs.md), stay fatal. Five closed
  preparation owners are extraction discovery, audit discovery, audit screening, whole
  sections and audit assessments; the last holds a tool-enabled whole or bounded
  assessment's unanswered end after completed process-group cleanup, and a
  reply attributed to its subject that breaks the assessment contract as an invalid
  response, which no later answer releases (cli-native-holds.md). Their
  latest per-parent attempts stay separate from semantic actions and paid decisions. A
  failed invocation holds its unchanged input across instruction-contract changes; a
  needs-action answered the request it was asked, so it holds only under that contract, as
  a screening's semantic hold does, and a changed contract asks again. A discovery's contract
  is its instruction under its response allowance and its reply schema, never the subjects
  sharing its batch (`execution::preparation::discovery_contract`). Only semantic
  needs-action earns action progress; repeated invocation failures end the run as
  cli-native-holds.md states. Queue pruning retains pending task/cache attempts;
  maintenance removes audit attempts only for absent subjects under workflow coordination.
  `work retry-preparation` requires its stage, task/path selector and exact reported input
  revision. It removes only that retained attempt under current task/subject guards;
  dry runs write/recover nothing. Clearing metadata never invokes a host, grants
  refinement or replaces the full ordinary admission before a later call.
- Native inspection/reduction and screening are structured inference roles
  (`execution/observation.rs`); bounded single-section finalization uses
  `execution/finalization.rs`. Rust selects applicable shared generation rules through
  typed task/target kinds. Extraction/synthesis use tool-enabled final-schema responses;
  bounded audits return structured judgments with supported repair tools. Native Rust assembles
  TaskResult/SynthesisResult/assessment metadata from the exact prepared scope, reserves envelope
  bytes and owns finish/staging. Models return semantic values, needs-action,
  extraction-only needs-discovery with explicit DiscoveryQuery values, synthesis-only
  needs-review with one review proposal, or an audit follow-up with the review it proposes.
- Section instructions follow the typed input form: whole-input requests read retained
  resources directly; bounded finalizers compose completed observations and their evidence
  mapping. Neither representation may claim the other is supplied. Both retain complete
  input bounds, scoped review requirements and native publication ownership. In both,
  content the retained source never held (a feed's truncated excerpt) is a limit the body
  states, not a needs-action: no later run could supply it, so such an action would hold
  the section forever.
  A native refine-events reply returns, in `events`, one entry for each listed event: the
  `index` the request lists it under and its refined `text`, or null when it lies outside the
  source's focus. Rust writes the body around those texts in the listed order
  (`execution/finalization.rs` `assemble`): each event's heading, the text whose index names
  it or the locale's off-focus sentence, and its `🔗` source links, so the reply carries no
  heading or link to preserve and a reply's order never moves a text to another event's
  sources. Indices that do not name each listed event exactly once, a null text on a source
  without a focus, or a text that does not stand alone between the heading and links around
  it (a `#` to `###` heading, a block or HTML element it leaves open or closes from
  elsewhere, a source link it disturbs), judged text by text since two texts can hide a
  heading between them, or an assembled body that is not a generated body (a link
  reference or footnote definition included), is an invalid body,
  held as a rejected reply; so
  is any complete section body, refined or not, beyond the body bytes its result allows,
  since a reply omitting a null field, or holding null where Rust writes a sentence, fits
  the reply limit with a longer body. What Rust writes around empty texts
  (`finalization::minimum_body_bytes`) and the result's identity take their exact bytes from
  the result bound, and the reply limit is what remains: a bound below them admits no reply,
  so both routes refuse it before any call or inspection (`section::max_response_bytes`, a
  typed `ResultCapacity`), until the bound or the events change.
  Synthesis has no such typed disposition: telling unsupported claims, evidence gaps and
  processing blockers apart stays with its instruction.
- Discovery recovery journals the extraction discovery recipe and its
  `extraction-discovery-recovery-v1` sidecar together under vault→queue claims. Preserve
  exact current Source Work; a recipe that changes what a Work reads (cli-semantic-work.md)
  replans it without retagging paid nodes. Recovery is incomplete; exact
  repeated requests/cycles defer before another host. Retention protects pending task
  identities and validates recovery sidecars before removing them. Never interpret old
  reason text as a recovery query. Do not couple output schema to tool prohibition,
  scrape events/prose or mutate saved Work to adopt a reply.
- Selected action receipts bind the actual batch request. Reconsider action-bearing
  tasks individually after request changes, then suppress unchanged singleton actions;
  never substitute a reconstructed singleton for the original batch's identity.
- Tool-free observation, screening and section roles carry the bounded request through
  stdin and decode bounded stdout. Rust records the selected observation or creates the
  guarded section result. In those roles Claude disables tools/customizations; Codex
  uses a read-only sandbox. Never fall back to parsing prose/Markdown when structured
  output is missing or invalid.
- Decode worker objects, Work manifests/finalizer inputs/results and queue rejection
  receipts from their original JSON with unique fields at every nesting level. Reject
  duplicate decoded keys before host status checks, semantic assembly or cleanup;
  converting to a generic value first
  erases that ambiguity. Malformed remote replies never become semantic values;
  tool-free roles may retain an exact operational failure. Corrupt stored state refuses.
- Evidence observers return only a typed observation body or processing-action reason.
  Rust binds native work/node/input and screening task/request identities from
  the supervised invocation; reject model-supplied identity fields without adopting or
  repairing them. Fixed schemas and exact reply allowances reserve stored identity
  bytes.
- Native screening assigns a short `candidate_ref` to each exact card. Validate
  complete, unique reference coverage before mapping decisions to candidate keys; reply
  order is irrelevant. The canonical request carries each row's key and owner; the
  native presentation leaves both to Rust. Reserve key expansion in the reply
  allowance. Reference-coverage or blank/oversized decision-reason rejection journals a
  semantic hold for that exact request revision; unanswered ends (cli-native-holds.md) and
  unusable tool-free replies journal an operational hold (cli-extraction.md owns
  `rejections.json`). Reasons obey compact UTF-8 JSON string bytes, including
  quotes/escapes, not character count. Cleanup errors and failed fresh scope validation
  stay fatal.
- A native audit's `follow-up` whose material conflict or evidence gap no open review of its
  subject records carries that review's proposal (`review`: the synthesis proposal's fields
  without a carried synthesis). Rust admits it as below (`review::admit_audit`), with the
  subject's read resources as evidence (the subject document, citations, RSS events it cites
  and related or scoped-review source pages, never a concept under any spelling
  (`lk_graph::audit::is_concept_evidence`, which recording applies too) but the page of a
  concept subject citing nothing, nor a review); each
  assessment request lists those resources' indices as the subject's `review_evidence`
  (`review::audit_review_evidence`, the same check), a bounded one only those its
  completion's evidence table shows, admission takes evidence only from the list its request
  showed (a concept citing nothing has no source to cite, so its review may also rest on the
  concept itself, pinning its revision: an edit makes the review need reassessment, and a source
  it gains makes its audit due again, `review::audit_review_subject`, as recording checks, both
  knowing the subject's page by its owner under any spelling), and
  Rust carries the review in the result's `AuditResults.reviews`: the recording
  publishes it in its own journal (crates/lk-graph/AGENTS.md), on the bounded route from the
  sealed result, so a review never lands without the judgment it completes. It is an ordinary review; only a concept's records
  `judged_citation_digest`. A proposal repeating an open scoped review leaves the judgment to
  that review; any other refusal, a repeat of a closed review or a result it would take past
  `max_result_bytes` included, holds the subject as an action naming the proposed review and
  the refusal, since no review records that finding; so does a proposal its recording would refuse
  (`commands::audit::review_refusal`). A proposal names the address its title gives it
  (`lk_vault::review_address`), so neither the judgment nor a sealed result depends on which
  addresses the vault holds; the recording publishes every review of its journal there or, while
  that is taken, at the next vacant number for its title (crates/lk-graph/AGENTS.md), so however
  many reviews share a title, none holds its subject for want of an address. A finish never
  seals a result its recording would refuse for its reviews: it plans their publication beside
  what it read and validates each where it would publish. A sealed result whose review a later
  recording refuses holds only its subject (`commands::audit::recording_hold`). Runs count
  published reviews in `retained_progress.audit_reviews`.
- A native synthesis finalizer may return `needs-review` with one review proposal
  (`work/review.rs`): its kind (`conflict`, `evidence-gap`), title, Markdown judgment and
  the inspected source pages it rests on, by roster index. It takes the coordinator's part
  the synthesis contract assigns, because a native finalization runs alone on its concept,
  yet it never writes the vault: Rust maps the indices to the Work's read source pages and
  their current revisions, refuses concept evidence and concept links in the body, and
  publishes an open review naming the concept in `subjects` through
  `lk_vault::plan_review_publications`, journaled with the Work's read guards. Admission plans that
  curation, judges concept links through the filesystem and bounds the file stem in bytes;
  a refusal, including a curation the vault refuses, never holds the synthesis, while I/O
  stays a fault: every `needs-review` reply carries `synthesis`, the complete synthesis value
  the finalizer would publish without the review (referencing only existing reviews), and on
  refusal Rust stages it for guarded queue application and drops only the proposal. That
  synthesis answers to the complete-reply contract: one it refuses (an invalid section body,
  an unknown owner reference) makes the whole reply that task's rejection or action, never a
  fault of the run. No refusal is stored or
  reconsidered; records of the superseded reconsideration (`action::REVIEW_REFUSAL`,
  `.lorekeeper/queue/review-refusals/`) hold nothing and are pruned with their tasks. A
  proposal citing an origin both as a page and by its RSS events keeps the events. An
  admitted review is published and the run replans; the review enters the concept's scope
  through `subjects`, so the next finalization completes against it. `needs-review` is only
  for an issue no open review in scope records. Only the causal loop is blocked: a review a
  synthesis publishes makes its concept owed a resynthesis, and that resynthesis may not
  propose another review of any kind while the only changed inputs are unedited synthesis
  publications naming the concept. An unedited publication records a `publication_digest`
  (`lk_vault::publication_digest`: its frontmatter, that digest aside, and body) that its
  current page still matches; an operator's edit, or a review recorded without that digest,
  makes it an ordinary input. The loop holds while an unedited publication naming the concept
  records `judged_citation_digest` equal to the task's citation digest and
  `judged_input_digest` equal to the digest of every input this synthesis read (its Work's
  resources and the open reviews naming the concept, by address and revision), unedited
  publications naming the concept aside. Alternating kinds therefore does not reopen the
  loop, while any other changed input (a revised linked concept, new discovery context, an
  edit to a publication) does; a review without `publication_digest` or
  `judged_input_digest`, such as one recording only the superseded `judged_review_digest`,
  never shows it. Any other synthesis may propose
  a review of a kind already open for its concept when `distinct_from` declares, for each
  open review of that kind naming the concept (its verified owner, among every review in the
  vault's review inventory), how its question differs; Rust refuses an incomplete list. A
  proposal repeating a scoped review exactly (kind, title, judgment and evidence, whatever its
  status, compared against every review the Work's scope depends on) is that review and is
  refused. A new review never takes an address that reaches a removed review whose absence the
  request guards, under any spelling its filesystem folds (case, NFC). A target publishes at most one review per run, spent when
  it publishes: a further admissible proposal in that run publishes and records nothing and
  defers only that target, while one admission refuses for any reason has its synthesis staged for guarded queue application. The published
  review records its `kind`, `judged_citation_digest`, `judged_input_digest` and
  `publication_digest`, with its concept as its subject, so automation's own unedited reviews
  are recognizable.
- A synthesis capture lists every open review whose subject owner is the concept in
  `open_reviews` (`work/open_review.rs`), once under its owner's address with its authored
  revision, each marked `citations_changed` when the request's citations differ from those
  it was judged against (always, without that record). A complete synthesis answers to them
  in `review_refs`: each review whose question it leaves open, once; an empty list answers
  that the citations now settle every one, so it is refused while any review was judged
  against these exact citations. A referenced evidence-gap review needs its unsupported
  defining claims in structured `gap_claims`; otherwise `gap_claims` is null. After the
  context revision check, publication refuses references and claims that do not match that
  scope, renders the callouts from the same capture beneath a nonblank synthesis, never in
  place of one (the evidence-gap callout with its claims, then one `[!question]` callout for
  the other reviews), and records every open review it read, with its kind, authored
  revision and whether it is referenced, in `llm_inputs.synthesis_reviews` as YAML-safe JSON
  text (llm inputs carry strings; records from 0.160.0 list only referenced reviews and read
  as such), `{}` when its scope held none, so reply and result bytes carry only references
  and claims. A concept rerender stamps the record in Rust with the synthesis it preserves,
  whatever the template. The synthesis follows that record: the run's backlink
  reconciliation reads each recorded concept's open reviews as a capture would (its review
  dependencies through one review inventory and only that concept's own audit records, then
  `open_reviews`) and requests its resynthesis through `graph resynthesize`, reusing a
  pending request, when a review opened or was retyped, or a referenced review was revised,
  removed, resolved or no longer names it. An unreferenced review is compared by presence
  and kind: its later edits or closing change nothing the synthesis says, so a review
  reassessed against the synthesis it pins cannot cycle with it. One citation graph serves
  every concept owing a request; a concept whose own audit records cannot be read is not
  judged, and a review read that fails other than by absence fails the sweep. A record Rust cannot read is
  reported for repair, keeps the synthesis and keeps completion nonzero. A page without a
  record (published before records existed) is never rewritten on the strength of a
  callout-shaped quote, which nothing establishes as Lore's, nor swept for reviews:
  reconciliation reports a gap callout on it, and an explicit `graph resynthesize` brings it
  under the record. An unreadable review is left to review health, and a removed one is not read
  by any capture, which guards its absence instead, so its resynthesis can be prepared;
  alias addresses are skipped for their owner; a concept that cannot take a request
  (`Unresynthesizable`: no current citations or synthesis heading) is reported and keeps
  its callout. Observers record a disagreement, and text the retained source never held as content (a
  truncated feed excerpt, a captured page without its article), as a finding or source
  question, never as an `unresolved` processing blocker, so bounded Work reaches this
  finalizer and no source observation blocks screening on what no later read can supply.
  An observation that does report blockers of its own (`unresolved` items no child handed
  it) is one judgment of its node input, judged in its Work's `inspection-reobservations.json`
  by the plan that records it: once its re-judgment is due, native task preparation asks that
  node again before screening against or finalizing the completion it holds back
  (`state::reobservation`), and the same file names the observation the new answer replaces,
  which stays the node's record until that answer settles it.
- Native extraction reuse replies select a task-local `owner_ref` from its complete
  admitted-owner roster, which presents references and paths, never revisions. Rust
  expands it to the unchanged canonical path/file-revision contract with the file revision
  current at assembly. Screened extraction admits only its explicit selected owners, possibly none;
  full-context extraction admits a resource with `SemanticAuthority::Context`.
  Review-only and unselected pages grant no reuse.
  Reserve per-occurrence expansion bytes, including repeated references, while retaining
  a fitting empty extraction. Fresh request equality precedes expansion.
  An unknown reference records a typed operational rejection for that exact task/input,
  with actual request identity and bounded reply evidence. It publishes no semantic
  result, earns no action progress and does not pause independent work. Unchanged input
  holds survive instruction changes. The same per-task receipt holds an unanswered end of a
  tool-enabled selected, bounded result or bounded section
  finalizer for its exact input and, for a bounded one, the completion its request read
  (cli-native-holds.md). Receipts are strict native-generation-rejection-v2 with a
  typed proposal or invocation cause; a proposal is refused for an unknown owner reference,
  by publication guards while its input is current, or because the reply attributed to the
  task breaks its result contract (`invalid-reply`: a missing or malformed field, an
  unknown state, an invalid recovery or review proposal, a result over `max_result_bytes`).
  A reply the run cannot attribute to a task (a wrong result count, output that is not the
  result JSON, output over the request's allowance) stays a fault while its request still needs
  that reply (cli-native-runs.md). A proposal cause keeps the
  reply itself while it fits 16 KiB and null beyond that bound; `reply_bytes` tells which, so
  a reply that was itself null reads back as that reply. A writer checks a receipt's bytes as
  every reader does before storing them. `work retry-generation` requires the exact current
  task/input; dry runs never recover or write, and clearing a receipt invokes no host.
  Pending tasks protect receipts during pruning; a corrupt receipt holds its task
  (cli-native-holds.md), and transport failures remain fatal.
- Native new questions contain only semantic text/evidence; Rust supplies IDs and
  retains inherited active questions unchanged unless an exact local question key is
  explicitly resolved. Native child question tuples separate active keys from closed
  resolution history without expanding canonical inputs. Bind action receipts to the
  exact delivered presentation as well as schema/instructions. Keep canonical Work
  requests, node input revisions and standalone record formats unchanged. New node
  records use `work-output-retained-questions-v1` only when needed: preserve exact
  question kinds, IDs, payloads and ordering, and digest the reconstructed full output.
  Older readers refuse the new record; keep legacy bytes, seals and paid observations
  untouched. Retained-question instructions apply only to reductions with active
  inherited questions. Bind node-role instructions to the native contract without
  changing canonical input revisions. Reserve the native retained-position envelope
  before the host call; reject actual assembled overflow.
- Fresh owner/currentness validation remains authoritative. Native range/text mapping is
  already verified; workers can copy assigned ranges without inventing finer offsets.
  Every observation concern still needs evidence. Actions record no observation,
  discharge no concerns and defer only their Work. Bind the receipt to the complete
  request and response/instruction contract; skip unchanged calls, revalidate before
  recording and preserve independent parallel results. A valid decoded evidence output
  above its allowance records a typed exact capacity rejection through the same fresh
  Work/node guards. It supplies no observation and preserves independent progress, and it
  is the node's compaction request (cli-semantic-work.md): a refused observation that would
  record but for its size is the draft the node is asked to condense, told what it measured;
  a shorter refused condensation is the next draft within the bound cli-semantic-work.md
  states, and any other refusal under a draft, or its action, holds, so an unchanged request
  is paid for again only when that hold's re-judgment comes due (cli-native-holds.md). Transport
  errors, malformed responses and corrupt state remain failures; never truncate the reply.
- Deferred audit subjects remain unassessed; verify receipts only for the other selected
  subjects and retain an incomplete overall result. Corrupt or unknown-scope state
  stops.
  Validate scoped review obligations before sealing a native assessment. A remaining
  needs-reassessment review or follow-up without a current open review becomes an
  exact subject action; independent subjects continue without pausing the operation.
  For existing sealed results, verify completion and staged-result integrity first,
  then derive the same zero-call hold without rewriting retained Work. Missing,
  invalid or unreadable dependencies remain fatal, even alongside a stale review.
- A section `needs-action` response records an exact request-bound action receipt;
  unchanged requests defer before invocation until the receipt's re-judgment comes due
  (cli-native-holds.md), while independent work continues. Changed
  requests can be reconsidered; valid sealed results restage before checking the
  receipt. A corrupt receipt holds its target (cli-native-holds.md). Retention validates stored receipt identity without
  requiring historical generation rules to match current ones. Interactive finalizers
  retain their explicit repair and guarded submission capabilities.
- Whole-section action receipts bind exact task/input, captured scope and complete
  request; unchanged actions defer before invocation. Scoped SectionResult values retain
  an optional context revision, revalidated against current reviews at apply. Omission
  preserves the legacy section wire contract. Pending identities protect actions during
  queue pruning.
- Prepared native selections/finalizers supply exact metadata, admitted evidence/root
  and complete shared contracts through supervised stdin, within the complete serialized
  JSON input bound. Ordinary interactive roles retain their argument prompt. Legacy
  prepared requests and standalone consumers may use private files with bounded
  continuation reads; one tool display is not a complete-read requirement. No transport
  authorizes changed scope or certifies a read. Tool-enabled native results are decoded
  only from Claude terminal structured_output or Codex explicit final-message output;
  complete semantic and assembled-result bounds stay separate. Fresh request/root
  comparison precedes sealing/staging. Native results use the shared generated-body
  validator (`lk_core::markdown::validate_generated_body`) before staging, and queue
  publication places its bodies through `lk_vault::replace_generated_sections`, which also
  refuses a link or footnote resolving through a definition elsewhere on the page they are
  all placed in; an extraction's grounding is judged on the established concept page it
  would seed (crates/lk-pipeline/AGENTS.md). Structurally invalid decoded bodies retain exact
  request-bound actions, which earn no action progress. A bounded section finalizer's result
  object that breaks its contract (a missing or unknown field, conflicting states) is that
  task's `invalid-reply` generation rejection, since its one reply answers the task; output
  that is no result object remains a failure while its request is open (cli-native-runs.md).
  Native workers do not run
  work finish/apply. Standalone record/result contracts, inherited prepared finish pins
  and saved Work remain unchanged. Exact request-bound action receipts suppress
  unchanged native calls; a corrupt receipt holds its task (cli-native-holds.md) and pending
  identities protect receipts from pruning.
