# Retry, retained input and citation correction

## Contents

- [Retry and queue retirement](#retry-and-queue-retirement)
- [Publication and coordination](#publication-and-coordination)
- [Citation correction](#citation-correction)
- [Current-evidence resynthesis](#current-evidence-resynthesis)
- [Superseded staged results](#superseded-staged-results)
- [Exact retained-input regeneration](#exact-retained-input-regeneration)
- [Lost requests](#lost-requests)

## Retry and queue retirement

Only `lore queue prune` (also run by `lore maintenance --prune-queue`) retires queue
files after classification. It removes stale
and missing-target tasks, archives a run whose remaining tasks are done, and
preserves unfinished or blocked work. A hold record that does not read as its store
writes it is kept and named in `kept_damaged`, holding only its task; repair or remove
that file, never the healthy records pruned beside it.

Preview with `lore queue prune --dry-run --json`. Queue retirement and related
receipt cleanup are validated before one recoverable publication; a failed preview
does not authorize manual deletion. Processed history preserves references through its strict task envelope without
interpreting the old input as a current request. This does not make it runnable.
Never fill a missing policy, rehash history or rewrite its original bytes.

On failure, retain the queue file and report the task ID and error. Apply may have
published other valid results before returning nonzero: inspect status, remaining
results and quarantine before retrying. Reclassify the retained file and skip
completed tasks. For current tasks, capture fresh target and context guards before
reading and generating again. Never attach new revisions to an old draft.

Retry safety comes from classification and guarded publication, not an assumption
that repeated model calls produce identical text. Workers do not edit pages or
request lines. Apply publishes bodies and completion markers together; backlink
reconciliation owns the sources-section body and `source_count`.

## Publication and coordination

Ingest publishes each page/request batch through a recoverable journal and replaces
queue files atomically; the entire ingest is not one transaction. Readers do not
consume an append-in-progress queue file, but an interrupted journal can still
require recovery before processing. Atomic replacement does not freeze target
pages: preserve workflow coordination and exact revision guards during a worker wave.

## Citation correction

Omitting an RSS article from a new extraction is not retraction: a reviewed event pair
can be removed with
`graph retract-citation ORIGIN CONCEPT --revision ORIGIN_FILE_REVISION
--concept-revision CONCEPT_FILE_REVISION --event EVENT_ID
--event-revision PAYLOAD_REVISION` after the same pending-work and evidence checks.
Pair-only retraction preserves authored prose links: a partial retraction changes only
the declaration, and the last pair removes only the generated list item. Any surviving
prose link remains page-level evidence. Whole-citation retraction keeps its strict
refusal of prose or other occurrences.

For an established mistaken citation, finish work touching its origin first. Read
the source and the concept's complete synthesis, including its conditions and
boundary cases. A source can establish when a method does not apply; absence of
a positive example does not make that citation mistaken. Judge the evidence
against that scope, not just the concept's title or opening definition. Then preview `lore graph retract-citation
<origin.md> <concept.md> --revision <origin file_revision>
--concept-revision <concept file_revision> --dry-run`, using both revisions from
the reads that informed the decision.
Omit `--dry-run` to publish the reviewed correction. This archives prior evidence
and removes only standalone links in the existing related-concepts list. It never
rewrites concept bodies. Record consequential reasoning in a knowledge review and
run Finalize; an empty extraction cannot retract accumulated citations.

## Current-evidence resynthesis

For a deliberate concept rewrite from its **current citations**, including when its
original task has expired, preview `lore graph resynthesize <exact-concept-path.md> --dry-run`
and run it without `--dry-run`. This preserves the authored bodies and queues one typed
synthesis request; an already-current matching request is reused. Drain and Finalize
normally. Empty or unreadable evidence is refused. This is a new current-evidence
request, not replay of an unavailable historical input.


## Superseded staged results

If a staged result's original pending task is now stale, preserve the exact task,
proposal, rejection receipt and supporting Work in a verified backup before cleanup.
Preview `lore queue apply --dry-run --json` while that pending identity still exists.
A matching `dropped` group permits normal guarded apply to retire the proposal and
receipt; prune the stale request afterward. These commands inspect all staged work
or pending tasks, so verify the complete preview. Dropped groups can have no identity;
associate them through their exact proposal paths and revisions. Prune keeps a request
that a staged result still answers, so apply retires the proposal and receipt before a
later prune removes the request. A result staged after its request was retired is an
`orphaned` group: apply moves it to `results/orphaned/` with a reason file and keeps
publishing independent results; inspect it there before discarding or regenerating.
Retirement is not synthesis completion.

## Exact retained-input regeneration

Use `lore queue regenerate --task-id <retained-task-id> --dry-run` to preview, then
omit `--dry-run` to request that one task again under the current generation policy.
The task must exist exactly once in pending or processed queue files. Its complete
original typed input, input hash, current page input marker, target kind and headings
must still agree; synthesis source revisions must remain current, and the concept's
current citations must still be the requested set, which needs the vault's
configuration rather than `--root`. A task a staged result still answers is refused
until `lore queue apply` publishes or retires that result. Missing retained input is a refusal, not
permission to remotely re-fetch an expired source or reconstruct raw events from
refined prose.

The command preserves authored bodies, clears only completion/provenance for that
section, and publishes a replacement through the mutation journal. A selected pending
request moves to processed history with its exact bytes; sibling pending lines remain
unchanged. Retirement, completion invalidation and replacement share that journal.
The new task records `regenerated_from`. Malformed retained queue lines require repair
before regeneration. Process the replacement normally; never manually clear a marker
and re-ingest as a substitute for this operation.
Equivalent pending work must finish and be pruned before another historical request;
selecting that pending task itself remains an explicit replacement. Processed history
permits later regeneration.

New tasks carry `input.generation_policy`, a per-kind semantic policy identifier.
Only apply writes `llm_inputs.<key>_policy_done` from the matched task. Missing policy
is legacy/unknown; it does not make existing answers stale or trigger a global rewrite.
Unknown requested policy versions require a compatible processor. Policy provenance
is separate from the unchanged data cache hash. Explicit regeneration records a
policy request for this input so an old legacy task cannot satisfy the new request.

## Lost requests

A staged extraction without its retained request cannot establish the original input
or read scope and is refused, regardless of source size; a current source page cannot
stand in for it. Restore the exact request from pending/processed history or a backup
and validate it before generating a new result, or collect the preserved original into
a new valid task. Never reconstruct raw evidence from generated prose or fabricate a
request/context revision to publish an old result. Rejected orphan results and their
reasons remain in `results/orphaned/`. Unparseable pending lines require repair before
the absence of a matching task can be established.
