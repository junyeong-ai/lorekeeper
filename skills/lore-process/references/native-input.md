# Prepared native results

Contents: selected tasks; revision ownership; completed Work; complete observation
coverage; semantic response.

Use only when the native controller supplies `native-selected-results-v4`,
`native-finalize-results-v5` or `native-finalize-frontier-v5`. The complete request arrives through supervised stdin.
It is neither semantic completion nor permission to process unrelated work.

Its task metadata, exact context, evidence and shared contracts replace ordinary
config/schema setup, queue enumeration and repeated context or reference reads. Targeted
semantic resolution, missing required evidence and explicit repair remain available;
changed scope requires recapture. Other native selections read metadata before retained
bodies.

## Selected tasks

Read every supplied resource and applicable contract. `tasks` contains exact queue
metadata, captured subject/context revisions, admitted resources and target owner.
The retained source appears once as evidence; `task.input.text` is replaced by its
explicit resource reference. `contract_indices` select shared `contracts`.
These values replace ordinary configuration, queue enumeration, repeated `work context`
and reference-file intake. A candidate is not automatically the same concept or
independent corroboration.

Each task or completed Work supplies its own `owners` roster. Reuse admission is
`{decision: reuse, owner_ref: "o0"}` with an exact reference from that roster; new
admission is `{decision: new}`. Compare the owner’s meaning and scope before reuse.
Rust supplies its canonical path and file revision. Never copy or reconstruct those
guards into a native reply. An empty roster permits no reuse. References have meaning
only within the exact supplied task or Work.

A progressive extraction task or completed Work also supplies `discovery`: each
recorded query with its `matched_candidates` and `rostered_candidates`. Screening
examined only the rostered pages. Where a query matched more pages than it rostered,
the rest were never examined, so neither `owners` nor the roster is the complete
related knowledge; `needs-discovery` with narrower queries reaches them.

An unknown reference holds only that task’s exact input until it is asked again
([native holds](bounded-work.md#native-holds-and-retries)). So does a selected result that
publication guards refuse while its captured input is still current. A changed input instead discards the answer and prepares one fresh request.
An operator can inspect the reported input revision and retained rejection, then explicitly
clear it with `lore work retry-generation --task-id ID --input-revision REVISION`.
Native consumers return their assigned values and leave retry control to the operator.
`--dry-run` validates without writing; clearing the rejection invokes no agent and does
not clear semantic actions or an operation pause.

## Revision ownership

Native revisions are opaque identifiers with distinct domains. Compare only the same
named field from native output, such as `wiki fingerprint`'s `file_revision`.
A raw SHA-256 or another revision field is not interchangeable and does not establish
that an input changed. Rust validates captured revisions; do not reconstruct guards.

## Completed Work

`completed` supplies the exact complete root, evidence mapping, source questions and
processing concerns. Its `input_revision` is distinct from the publication
`context_revision`. It identifies the canonical Rust observation, not a hash to
reconstruct from this model-facing view. Rust retains the complete canonical evidence
mapping and all original revisions. Generate from those observations without restarting preceding
intake, discovery or full-source reading. Native Work preserves all source questions
and their provenance independently of the publication. Reflect task-relevant uncertainty
with attribution; questions about unrelated captured context need not appear in this
section or create a concept. Processing blockers do not become source questions or approval.

`inspected_resources` supplies the complete planned read roster with native resource
indices and full guards. `completed.evidence_resources` or
`frontier.evidence_resources` lists the exact cited subset by resource index into that
complete table. Cited guards reference this table instead of a second copy; use it with this Work's
observation findings, questions and resolutions. Captured context retains its own mappings. Neither roster membership nor absence from that citation mapping
decides semantic support, owner identity or permission to reuse a concept. When a
required identity judgment is absent from the observations, use the permitted targeted
read or return `needs-action`. The roster contains guards, not source bodies; native
revision fields remain opaque and domain-specific.

Use `source_read`'s command for a necessary targeted read of any inspected resource of
this Work, including facts omitted from a lossy observation: `--resource INDEX` selects
it by its index in the inspected roster, and without it the command reads the retained
task source (`default_resource`; null for a synthesis, which reads only by index).
Literal `--find` seeks a text position; `--offset` and `--limit` page in Unicode
scalars with an explicit `next_offset`. A page ends early where its complete JSON
would exceed `max_page_bytes`, so every page arrives whole; follow continuation until
the required claim and qualifications have been read. This does not restart paid inspections,
prove an event identity or approve a claim. Missing source facts remain unknown;
an owner outside the captured scope requires explicit typed discovery recovery.

`rss_evidence_bindings` selectors follow the request's instructions: copy only those
of articles supporting a reported concept; a binding establishes article identity, not
semantic support.

## Complete observation coverage

`native-finalize-frontier-v5` supplies `frontier` instead of `completed`. Its current
observations jointly cover every planned inspection exactly once, but no combined
root observation has been recorded. Read every supplied observation, its source
questions, resolutions and evidence mapping. Compare claims under their stated scope
and time; an inherited resolution does not resolve another open question. Generate
one semantic result from the whole set, or return `needs-action` for a required step.
Do not create a reduction output or restart paid reads. Rust checks complete disjoint
coverage, request bounds and fresh observation revisions, then seals this distinct
completion authority. The evidence mapping lists resources cited by these observations,
not all inspected resources; an omitted resource does not negate inspection coverage.
Coverage establishes which planned inputs were inspected, not the truth of their claims.
This does not mark the missing root node complete.

A capacity-held root can remain unrecorded while this separate frontier authority
finalizes current complete observations. Admission still requires a fitting full
request, no processing blockers and fresh scope/configuration/completion guards.
A changed finalizer contract can reconsider an earlier exact action; it does not
retry or adopt the oversized root reply. The same finalizer request/action remains
held until it is asked again ([native holds](bounded-work.md#native-holds-and-retries)).
If no current complete frontier can be admitted, the
Work stays incomplete and independent tasks may continue.

## Semantic response

Return one `results` entry for each selected task in supplied order, or one entry for
a completed Work. Each entry has exactly `status`, `value` and `reason`:

- Complete: `status: complete`, a semantic `value` object and `reason: null`.
- Required action: `status: needs-action`, `value: null` and a concrete nonblank reason.
- Extraction discovery: `status: needs-discovery`, `value: {queries: [...]}` and a
  concrete nonblank reason. Each explicit lexical query has `query`, `phrase` and
  `spacing`; supply 1–16 nonblank queries. Other task kinds cannot use this state.
  This is the complete replacement query list, not additions to the current recipe.
  Include current queries still needed for the extraction; omitted queries are not
  carried forward. Native validation checks the resulting scope afresh. Changing
  queries alone does not establish that the missing semantic evidence was obtained.
- Synthesis review: `status: needs-review`, `value: {kind, title, body, evidence,
  distinct_from, synthesis}` and a concrete nonblank reason, when the synthesis contract
  requires a durable review for a material disagreement or evidence gap that no scoped review
  in the request records. `kind` is `conflict` or `evidence-gap`; `body` is the review's
  Markdown judgment and links no concept page; `evidence` indexes the cited source pages or
  RSS event payloads it rests on. `distinct_from` lists, for each open review of the same
  kind naming the concept, `{review, difference}`: how this question differs. `synthesis` is
  the complete synthesis value you would return without the review, referencing only reviews
  that exist. Rust publishes an admitted proposal as an open review of the concept and
  replans. It refuses a proposal whose `distinct_from` omits an open review of its kind, and
  any review while the only inputs changed since a synthesis of this concept published an
  open review are reviews such syntheses published, unedited since: reference those reviews
  instead. A refused proposal has its `synthesis` staged for guarded queue application and is dropped; it never holds the
  task. A `synthesis` a complete reply could not publish (an invalid section body, for example)
  makes the whole reply unusable. A concept publishes at most one review per run.
- Synthesis value: `{synthesis, related, review_refs, gap_claims}`. `review_refs` lists, by
  path, each open review in `context.purpose.parameters.open_reviews` whose question the
  synthesis leaves open, `[]` when the citations now settle every one, and `null` without
  open reviews. `gap_claims` lists, one line each, the defining claims a listed
  evidence-gap review names that the citations still do not support, and is `null`
  otherwise. Rust renders the callouts from both and records the references.

An extraction value is `{concepts: [...]}` using the supplied concept schema: names,
aliases, categories, explicit new/reuse admission, grounding and RSS article selections
remain semantic judgments. A synthesis value is `{synthesis: "...", related: "..." | null, review_refs: [...] | null, gap_claims: [...] | null}`.
Use null or empty arrays for absent values required by the response schema. An empty
concept list is valid after required reads and admission judgments, including when no
concept meets the admission policy but source questions remain open. Do not invent a concept merely to carry those questions. Do not
hide uncertainty material to a concept you do publish. Do not add task IDs, hashes, dates, target, context, discovery,
selection or source-question fields. Rust assembles the existing full result envelope
from the original prepared scope, seals/stages it and publishes through guarded apply.
Do not write result files or invoke `work finish`/`queue apply` in this native role.
Standalone processing and `work finish` retain their existing full-result contracts.

Targeted name/alias resolution, missing decision-relevant reads and review/repair tools
remain available. Do not repeat setup or drain other tasks. When extraction needs a
new candidate search, return `needs-discovery` with your explicit queries. Rust
atomically records the recipe and a receipt bound to the actual request, then
replans through normal admission. It reuses Source Work only if its exact source
scope remains current; changed knowledge scope needs a fresh plan. Existing paid
observations remain retained. Recovery grants no observation, seal, publication or
semantic approval. Identical requests and exact request cycles defer without another
call until they are asked again ([native holds](bounded-work.md#native-holds-and-retries)).
Never infer queries from an earlier action reason or edit recovery receipts.
Changed scope or review publication requires fresh preparation and regeneration,
never new guards on old prose. A synthesis that needs a durable review returns
`needs-review` rather than holding. Return `needs-action` for other required steps.
An unchanged exact request/action defers before another call; independent work continues.
Actions bind the actual supplied request, including its selected tasks and shared response
allowance. A changed action request is reconsidered individually; a new unchanged action
then defers without another call.
Never edit native receipts or retag earlier replies.

The complete request remains subject to `max_input_bytes`. `max_response_bytes`
reserves native result metadata within `max_result_bytes`; complete assembled results
are checked again. An oversized request defers or enters the existing exact Work
protocol without clipping evidence/rules or rewriting paid plans. After the host,
Rust reconstructs the current full request and completion authority before recording, then apply validates
publication scope again. Codex's explicit final-response file and Claude's terminal
`structured_output` are the response authorities; tool logs and prose are not results.
