# Bounded knowledge maintenance

## Contents

- [Structural preflight and repair](#structural-preflight-and-repair)
- [Related-document discovery](#related-document-discovery)
- [Candidate screening](#candidate-screening)
- [Assessment](#assessment)
- [Native assessment](#native-assessment)
- [Native processing state](#native-processing-state)
- [Operating budget and measurement](#operating-budget-and-measurement)

This operation is a complete run of one batch, not a request to audit the entire vault.
Coordinate the workflow lease and follow the shared page and publication contracts in
SKILL.md; read the curation reference before repairs.

The batch is complete when every selected subject has a recorded assessment or a
reported reason it could not be recorded, and the finishing checks have run. Continue
through every selected subject: do not stop to summarize progress, offer to continue,
list decisions that block nothing, or because the session has grown long. Stop only
when nothing can proceed without the operator: the lease, a merge or retirement nobody
authorized, or a failure whose cause you cannot establish. Then report the batch as
the Assessment section's last paragraph describes.

## Structural preflight and repair

`lore run knowledge` reconciles the vault and stops before semantic execution when
structural lint fails. Inspect `lore graph --json lint` and its exact affected pages.
Use the audit and curation procedures for evidence-based name, alias or category
corrections; guarded merge and normalization commands handle their respective repairs.
For an exact broken concept address with a verified destination, use the
[address repair procedure](curation.md#repair-a-broken-concept-address) to preserve prose
and completion values rather than regenerate a semantic result.
A duplicate name does not establish that two subjects are equivalent. Standalone
audit and curation remain available while native maintenance is blocked. Preserve
revision guards, reconcile the supported repair, then rerun `lore run knowledge`.
Do not bypass the preflight or record an assessment to hide an unresolved violation.

## Related-document discovery

For standalone `discover`, prepare search scope only for the exact selected subjects,
then return. For standalone maintenance, do this before reading the expanded audit
inputs when `candidate.discovery` is null. Native maintenance performs discovery and
candidate screening itself.

Read the selected subject's declared names, scope and outline with revision-checked
`wiki read`. Choose distinguishing queries for its claims and conditions, including
the source's names and declared aliases where useful. A query is a retrieval choice,
not a semantic verdict. Do not add synonyms or equivalence as facts merely to find pages.

Stage JSON under `.lorekeeper/drafts/`, then run `lore wiki audit-discover --file FILE`:

```json
{
  "path": "wiki/documents/retention-policy.md",
  "file_revision": "FROM_CURRENT_SUBJECT_READ",
  "queries": [{"query": "production order retention", "phrase": false, "spacing": false}]
}
```

Use 1..16 explicit nonblank queries. Discovery matches knowledge pages, including retired
pages. A recipe rosters, per query, every identity match and the first 10 other
pages in search order; only those are screened, and of the selected pages the first 4
that the subject does not already cite or link are read in full, the rest shown as
`context_cards`. `wiki audit-plan --path SUBJECT` reports that roster and its `scope`.
Every recipe requires candidate screening before full audit reads; a recipe with no
recorded screening state has every candidate undecided.
Changing the stored queries reopens an assessment; pages joining, leaving or changing
among the matches do not, because they are candidates the subject's next audit screens. A
changed subject needs fresh query selection. Unrelated corpus changes do not alone
invalidate an assessment. This records the searched scope, not exhaustive semantic
consistency: differently phrased claims outside the selected queries can remain undiscovered.

Discovery does not create citations or semantic graph links. Compare candidates under
their actual scope/time/attribution and record supported relationships or durable reviews
through the normal publication contracts. A `discover` session never records completed
assessments or performs repairs.

## Candidate screening

Run `lore wiki audit-candidates SUBJECT` for the next bounded packet. Copy its top-level
`request_revision` to the submission's `packet_revision`, and `request.subject` to `path`.

For standalone `screen`, read the subject's revision-pinned scope through `wiki read`
and judge every assigned card independently. A card is a discovery preview, not evidence of a
completed source read. Use `inspect` for potentially applicable or uncertain scope,
`not-selected` for inapplicable scope, or `defer` for an explicit unresolved prerequisite.
Mandatory evidence and direct links remain required regardless of these decisions.

Standalone screening submits `lore wiki audit-select --file FILE` with the exact assigned keys and revisions:

```json
{
  "action": "record",
  "path": "wiki/documents/retention-policy.md",
  "purpose_revision": "FROM_REQUEST",
  "packet_revision": "FROM_ASSIGNED_PACKET",
  "decisions": [{
    "candidate_key": "FROM_ASSIGNED_CARD",
    "decision": "inspect",
    "reason": "The candidate addresses the same order-retention condition."
  }]
}
```

Include exactly one reasoned decision per assigned card, preserving order. Keep each
reason within `max_reason_json_bytes`, including JSON quotes and escapes. Standalone
maintenance may request subsequent packets until no unknown candidates remain.
When `refresh` is returned without a request, submit that exact metadata-only object;
it refreshes the current inventory without another semantic decision.

Unchanged decisions survive pagination and newly discovered candidates. A decision binds
the subject's authored revision and its own candidate: that page's authored revision,
matched queries and scoped reviews. New citations to the subject, edits of pages it
links, its reviews and the recipe's other queries keep recorded decisions; re-recording
changed queries for an unchanged subject asks only about candidates whose own matched
queries changed. A changed subject, candidate or query meaning requires fresh decisions. Unknown
candidates prevent completed assessment; a deferred candidate is admitted for reading like an
inspected one, within the same limit on discovery pages read in full, so a defer never holds
its subject. Native runs never reassess a defer; use
`audit-candidates SUBJECT --reassess` only for an explicitly authorized reassessment and
copy its `reassess: true` into the submission.
Configured scope or byte-capacity holds retain the whole inventory and all prior decisions.
The final audit reads every admitted body; screening creates no citation or completed audit.

## Assessment

1. Run `lore wiki audit-plan --ready` once. When the operator supplies exact batch addresses,
   use repeated `--path` for those addresses instead of choosing a new batch.
   Keep its candidate addresses as this run's scope.
   `graph.audit.batch_size` bounds subject count (1..100). Selection rotates changed
   and first-time subjects and orders each class by the candidate's typed `priority`:
   the most severe unsettled scoped review, a receipt that recorded a follow-up,
   distinct citing pages, then discovery already recorded for the current revision.
   Equal priorities keep pending order, including oversized subjects. A priority ranks
   work, not truth, and lower-risk subjects can wait. Do not expand the batch to reduce
   the whole backlog to zero. An empty candidate list reports current coverage;
   it is not a guarantee that all statements are true.
   Candidates identify `kind: concept` or `kind: document`; document subjects are
   declared source documents under the configured wiki documents collection, including
   nested addresses. Automatic plans include the kinds in `graph.audit.subjects`,
   concepts by default. Aggregate counts and `counts_by_kind` cover those kinds, so
   coverage is `reviewed_current` of `total`; `excluded_by_kind` only counts the others.
   With `graph.audit.min_sources`, `total` covers only concepts cited by at least that
   many distinct pages; `below_min_sources` counts the rest, planned after them.
   `held` counts concepts whose evidence cannot be derived while an RSS original a
   citing page binds them to is gone or altered; they are in no other count until it is
   restored.
   An excluded document stays auditable through its exact `--path`, where it needs no
   corresponding concept to be selectable.
   A subject with unfinished semantic work in its actual subject, evidence, context or
   review pages is not ready, and newly discovered context can also block a selected
   assessment; `audit-record` rechecks these inputs under the publication locks.
   Complete authored pages need no synthetic completion markers. Do not clear an
   owned input or bypass a blocker to record a receipt; report it for later processing.
   `--ready` adds `readiness` to the ordinary plan. Automatic selection skips blocked
   subjects; explicit `--path` retains every requested candidate, and only
   `readiness.ready` identifies ready subjects. Deferred details include exact input
   revisions and reasons, at most 100 entries with an exact `deferred_count` for the
   checked scope. `scope: encountered` describes automatic selection, not the whole
   corpus; `scope: selection` describes explicit subjects. An automatic plan that skipped a
   subject because a page its inputs read changed while the plan read it lists it in
   `input_changed`, which is omitted when empty. Each entry names the subject's `kind`,
   `path`, `file_revision` and `input_revision` as planned, and the changed `input` page.
   Such a subject is not part of this batch; a later plan reads it again. This read-only preview
   does not reserve turns, acquire a workflow, authenticate, run structural preflight
   or certify discovery/evidence reading; publication rechecks readiness. Omit `--ready` when only the original assessment-coverage plan is needed.
   Check `input.status` before reading: `oversized` retains the exact candidates
   because their complete page, scoped review/evidence and selected RSS payload bytes exceed
   `graph.audit.max_input_bytes`. Report the measured bytes and configured bound;
   do not truncate evidence or replace selected subjects. Use `lore work plan --path
   SUBJECT` and the [bounded-work protocol](../../lore-process/references/bounded-work.md).
   The whole-input bound remains visible; it is
   distinct from `execution.work` request/result bounds. An execution profile changes
   the agent, not these bounds.
2. Read each complete selected subject according to its `kind`.
   For a concept, the candidate's `evidence` is the complete graph-derived set.
   Read that actual evidence. For independent
   discovery, `wiki citations CONCEPT --snapshot ID` paginates that set; do not
   substitute ordinary outgoing Sources links or stop after its first page.
   Use `wiki read` outlines and revision-checked sections. For an RSS event citation,
   read the exact selected event through `wiki original ORIGIN --evidence-concept
   CONCEPT`, including its event ID and payload revision. An uncited concept has an
   evidence gap, not an invitation to infer a source from its filename or keywords.
   For a document, read the complete source page, including its declared ownership,
   status, scope and attribution. The document is the subject, not evidence for
   itself: an empty `evidence` list is expected. Read its explicit `related_pages`
   as context, never as automatically supporting evidence or proof of causation.
   `context_cards` name further applicable discovery pages beyond the bounded read
   scope by address and title only; they are not read and support nothing. The
   candidate's `scope` states what an assessment of it checks.
   Context links do not authorize a transitive audit or establish that provider
   originals, preserved attachments or external destinations were read.
   Read the candidate's `reviews` too: each dependency exposes the current review,
   recorded citations, current evidence and available verified archives. Use those
   exact paths and file revisions. Resolve a stale open review still exactly as an
   audit published it in the assessment's `resolutions`. A missing or invalid scoped
   review, or another stale scoped review, needs a dated reassessment before recording
   completion. Omitting it from the submitted `reviews` cannot bypass it. Scope includes
   declared subjects, the subject's `knowledge_review` and reviews retained in its prior receipt.
3. Examine subject, definitions, conditions, effective time and observation vs claim.
   For concepts, verify declared aliases denote the same subject using AGENTS.md's
   Concept convergence rules for existing mappings. Absence from the current citations
   is not a reason to remove an alias; preserve uncertainty unless read evidence
   establishes a wrong or ambiguous identity. Read direct related context and
   check whether their stated relationship helps answer a concrete future question.
   Similar words, co-citation, one source or a high degree do not decide these issues.
4. Apply supported repairs through `wiki curate` for concept metadata and authored
   reviews, and the typed synthesis queue for concept synthesis/related prose. Use the curation and lore-process
   references; never overwrite owned sections or completion markers. Preserve prior
   judgments and evidence. A continuing finding needs a current open review in scope.
   Reuse one that still records it. The assessment may resolve a stale audit-owned
   review and publish its replacement together. A useful subject with missing
   support deserves recovery or an open evidence-gap review, rather than automatic
   retirement.
   Do not rewrite an imported source to make competing claims agree or manufacture
   a concept to hold a document-only finding. A scoped review may assess document
   paths directly and explicitly pin the actual sources supporting its judgment.
   Cite and pin vault pages or verified originals. Queue history under
   `.lorekeeper/queue/processed/` and stored Work expire under maintenance retention,
   so a judgment resting on them later loses its evidence.
5. Resolve tasks created by this batch through lore-process. Run `lore wiki refresh`
   once after those repairs, before the final audit plan or assessment recording.
   This explicitly prepares complete lexical discovery; recording checks corpus-wide
   pending order, while `--path` plans evaluate only selected discovery recipes and
   report `coverage_scope: selection`. Automatic plans report corpus coverage.
   Use `wiki audit-plan --path SUBJECT` (repeat `--path` for surviving original
   addresses) to obtain their
   final fingerprints without expanding the batch. For concept subjects after a
   verified merge, confirm
   the old address was retired by that exact merge and its evidence reached the
   survivor. Record the reviewed final survivor as the replacement subject for that
   original batch slot, using its current fingerprints. Reading this survivor does
   not authorize auditing unrelated additional subjects. The native merge records
   the retirement in the same journal; a direct deletion cannot complete a slot.
   A document slot requires a current assessed document at its same exact address;
   concept merge receipts cannot substitute for it.
   Do not substitute a new fingerprint
   without rereading changes. Record a completed assessment only
   when the exact final subject, evidence and related context have been read.
   If repairs changed the subject and `discovery` is null, select queries again against
   its final revision and read the expanded final scope before recording completion.

Submit JSON via `lore wiki audit-record --file RESULTS.json`:

```json
{
  "assessments": [{
    "path": "wiki/concepts/subject.md",
    "file_revision": "FROM_CURRENT_AUDIT_CANDIDATE",
    "input_revision": "FROM_CURRENT_AUDIT_CANDIDATE",
    "disposition": "follow-up",
    "reason": "The source states a proposal; the concept describes an observed outcome.",
    "reviews": ["wiki/explorations/subject-review.md"],
    "review_refs": ["wiki/explorations/subject-review.md"]
  }]
}
```

`input_revision` is the candidate's read identity: it binds every page the assessment
read (subject, evidence, related context) and the discovery state, so recording refuses
if any of them changed after you read it; reread the changed pages and use the new
fingerprints. The candidate's `currency_revision` only decides when the subject is due
again and is not submitted.

Use `reviewed` after checking supported scope and completing repairs, or `follow-up`
for a documented unresolved finding. Follow-up rests on a current durable open review
listing the selected concept or document in `review.subjects`; being supporting
evidence alone does not make a page the assessed subject. Keep its evidence, resolution conditions and any
contrary observations concrete. Open is a valid judgment; unreadable evidence or a
failed step must be reported, never recorded as a successful read.

`review_refs` names, once each, the open scoped reviews whose question the subject as
read still leaves open: a follow-up rests on them or on a review it publishes, and
`reviewed` names none. An audit owns a review it published naming only the assessed
subject, while its content still matches that publication (`unedited_publisher` is
`audit`). A shared or edited review stays its author's to close. Each audit-owned open
review the assessment does not name, including one that needs reassessment because its
evidence changed, takes an entry in `resolutions`,
`{"review": "PATH", "resolution": "WHY ITS QUESTION NO LONGER APPLIES"}`, and the
recording resolves it in its journal; the output lists it under `resolved`. An audit's
own resolved review stays settled when its evidence later changes. Held evidence
still holds the review.

A follow-up whose finding no open review records can publish that review with it:
add `"reviews": [{"path": "wiki/explorations/NAME.md", "content": "COMPLETE PAGE"}]`,
a new open review whose `review.subjects` are all subjects this file records as
`follow-up`, citing only non-concept pages each of those assessments read (a subject
document, its citations, related pages or its scoped reviews' evidence) or, for a concept
citing nothing, that concept's own page, and linking no concept. It publishes in the recording's journal, at `path` or the next vacant address
for its title, so the subject's inputs do not change before the assessment records; the
output lists its address under `reviews`.

Receipts in `.lorekeeper/knowledge-audit.json` track the latest completed inputs and
pending order, not truth or confidence. What the audit owns reopens work: a changed
subject, evidence, scoped reviews and their evidence, the pages the subject links (and
the page each link resolves to), or its discovery queries. An edit to a linked or matched
page is context and does not. A receipt recorded before this rule holds no such key and is
due. Changed and first-time work rotate,
each ordered by typed risk; unchanged inputs are skipped without an age-based reread. Unchanged open findings
remain discoverable through their reviews without being rewritten every week.

Finish by reconciling backlinks and completing any queued repairs through the
lore-process publication protocol; read that skill only when repairs need queue
processing. Then run `lore wiki refresh`, `lore graph lint`, `lore wiki reviews` and
`lore queue check`. Unrelated `needs-reassessment` records remain backlog without
expanding this batch. Resolve an audit's own unedited stale review in the assessment
as in step 2. Other selected reviews needing reassessment still require dated repair.
A follow-up must rest on a current open review or publish one with the assessment.
Leave a subject whose review requirements cannot be met unrecorded and report it.
An unchanged open finding with a current scoped review remains a valid follow-up
assessment. Invalid records or a blocked repair are failures; preserve their tasks
and report them.
Report batch coverage, repairs, unresolved findings and remaining backlog separately.
No lint or receipt count certifies that the entire corpus is semantically consistent.

## Native assessment

For `native-audit-results-v1`, return exactly one `results` entry per supplied
`subject_ref`, copied verbatim. Use `complete` with `reviewed` or `follow-up` and a
nonblank reason; a judgment this request cannot make (evidence it could not read) or a
finding its review cannot cite (below) uses `needs-action`, null disposition and a
concrete reason.

Whole-input subjects supply complete guarded resources; completed observations replace
setup reads. Compare definitions, conditions, effective time, modality and attribution.
Citations support concepts; a document is its own subject without self-citation.
Related context and reviews are not independent corroboration. Judge aliases and
relationships by actual scope, never wording, co-citation, source count or degree.
Preserve questions, processing blockers, prior evidence and judgments; read coverage
is not semantic verification.

Use `reviewed` once support holds, after any repair you completed. `follow-up`
rests on a current durable open review naming this subject, its evidence, uncertainty
and resolution conditions. Missing
support calls for recovery or an evidence-gap review, never invented support, falsehood
claims or automatic retirement; a defect left unrepaired (a misattributed claim, omitted
condition or alias of another scope) is a `follow-up` whose `conflict` review, as below,
records it for correction, never this request: a concept's synthesis is redone for it,
while a document's generated sections stay for its owner to correct.

`open_reviews` lists the open reviews naming this subject. `review_refs` names, once
each, those whose question the subject as read still leaves open: a `follow-up` rests
on them or on the review it proposes, and `reviewed` names none. One marked
`audit_published` is an audit's own: each you do not name takes a `resolutions` entry
whose `resolution` says why its question no longer applies to the subject as read, and
Rust resolves it. One marked `evidence_changed` cannot be named: resolve it, and
propose a review for its finding if that remains. Any other open review the subject
satisfies stays open for its owner to close and does not hold the assessment.
`needs-action` names and resolves nothing.

A `follow-up` whose material conflict or evidence gap no open review naming this subject
records proposes that review in `review`; Rust publishes it, so never write it with a
tool. `body` is its Markdown judgment, linking no concept; `evidence` is a nonempty
subset of the subject's `review_evidence`, or the result is `needs-action`;
`distinct_from` states how it differs from each open review of its kind naming this
subject. Otherwise `review` is null.

Read guarded evidence when observations may omit details a judgment needs. Supported
repairs follow curation.md; reread guarded inputs after one. Source collection,
restarting paid inspections, unrelated work and batch expansion are outside scope.
Return judgments only: no repeated intake, reconstructed guards or `audit-record`.

## Native processing state

Native discovery, screening and assessment failures hold their exact inputs without
marking an audit complete; clear one with `lore work retry-preparation --stage
audit-discovery|audit-screening|audit-assessment --path PATH --input-revision HASH` as
[bounded work](../../lore-process/references/bounded-work.md#native-holds-and-retries)
describes. An unchanged whole-input `needs-action` stays held until its input or the
assessment rules change or it is asked again on the same schedule; a valid explicit
assessment clears it in the same publication journal. Durable open reviews are valid `follow-up` judgments, distinct from unfinished
processing.

## Operating budget and measurement

Use `lore run knowledge --profile NAME --batches N --json` for an explicitly bounded
initial campaign. Each batch releases its workflow lease. A selected audit that
actually completes can advance to the next explicitly budgeted batch despite unrelated
scoped queue rejections; the campaign remains incomplete/nonzero. Fatal or unknown
failures, input drift (`inputs-changed`, which never pauses), cancellation, and a batch
without verified audit progress stop the campaign with unfinished work retained. `batch-limit` means the execution
budget was reached; `settled` means no subjects remain pending in the current scope.
Neither outcome certifies truth or a read of every external original.

For an explicitly bounded queue-only drain, use
`lore run process --profile NAME --batches N --json` from the coordinating shell. It resumes verified retained progress
at exhausted call-budget checkpoints, with a fresh lease for each batch. It performs
no collection or audit assessment; see the process skill's
[batch campaign contract](../../lore-process/references/run-report.md#batch-campaigns)
for its stop and completion conditions. Do not treat its queue progress as corpus audit coverage.

Measure a small run before selecting a campaign size or schedule. `audit_progress`
reports before/after coverage counts; `semantic_calls` counts agent invocation attempts.
One invocation can make multiple model requests and tool calls, so `execution.work.max_calls`
does not cap provider requests, tokens or billing. `duration_ms` includes waiting and
cleanup; campaigns report total and per-batch time. The
[run report](../../lore-process/references/run-report.md#timing) explains the other
duration fields.

Compare actual completions, calls and elapsed time with first-time/changed backlog
and incoming work. `batch_size` bounds selected subjects, not successful completion
or cost: deferred inputs, bounded work and failures change throughput. Keep global
review health separate from whether the selected batch completed.
