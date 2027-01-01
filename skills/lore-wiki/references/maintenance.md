# Maintenance

One batch of changed and never-reviewed subjects, not the whole vault.

The batch is complete when every selected subject has a recorded assessment, or a reported reason it could not be
recorded, and the closing checks have run. Work through every subject without pausing to report or to ask whether to
continue. Stop only when nothing can proceed without the operator: the lease, a merge or retirement nobody authorized,
or a failure whose cause you cannot establish.

`lore run knowledge --profile NAME --batches N --json` runs the same work unattended.

## Related-document discovery

Do this first for a subject whose `candidate.discovery` is null. For `discover`, stop after it.

Read the subject with `lore wiki read`, and choose up to 16 queries that distinguish its claims and conditions, not only
its title. Record them with `lore wiki audit-discover --file FILE`:

```json
{
  "path": "wiki/documents/retention-policy.md",
  "file_revision": "FROM_CURRENT_SUBJECT_READ",
  "queries": [{"query": "production order retention", "phrase": false, "spacing": false}]
}
```

## Candidate screening

`lore wiki audit-candidates SUBJECT` returns the next packet with its instructions. Read the subject's scope and judge
each card on its own. Record with `lore wiki audit-select --file FILE`, one decision per card:

```json
{
  "action": "record",
  "path": "<request.subject>",
  "purpose_revision": "<request purpose_revision>",
  "packet_revision": "<top-level request_revision>",
  "decisions": [{
    "candidate_key": "FROM_ASSIGNED_CARD",
    "decision": "inspect",
    "reason": "The candidate addresses the same order-retention condition."
  }]
}
```

When the packet holds a `refresh` object and no request, submit that object unchanged.

## Assessment

1. Run `lore wiki audit-plan --ready` once, or with `--path PAGE` for subjects the operator named. That is the batch: do
   not plan another to reach zero. Report subjects `readiness` defers. Never clear a marker or remove a blocker to record
   one.
2. Read each subject completely, with its evidence, related pages and reviews. `input` sums the whole batch: when its
   status is `oversized`, plan one subject at a time with `--path`, and a subject that is oversized alone is
   [bounded work](../../lore-process/references/bounded-work.md), never a partial read.
   - A concept rests on the candidate's `evidence`. For an RSS citation read the article, as
     [query](query.md#read-evidence) describes. A concept without citations has an evidence gap: do not guess a source
     from a filename.
   - A document is its own subject, so its empty `evidence` is normal.
3. Judge subject, definitions, conditions, effective time, and observation against claim. Check that each alias in the
   page file (`wiki read` leaves metadata out) names the same subject. Shared words, shared sources or many links decide
   nothing.
4. Repair what the evidence supports through [curation](curation.md) and, for synthesis or relations, the queue. A useful
   subject without support needs recovery or an evidence-gap review, not retirement. Never rewrite an imported source so
   that claims agree. Cite vault pages or verified originals, not queue files: those expire.
5. Process the tasks this batch created, then run `lore wiki refresh` once. Plan the same subjects again with `--path` for
   their final fingerprints. Read again whatever changed before you use them, and record the survivor for a subject you
   merged.

Record with `lore wiki audit-record --file RESULTS.json`, one subject per file, because the inputs of a file are summed
against the same limit:

```json
{
  "assessments": [{
    "path": "wiki/concepts/subject.md",
    "file_revision": "FROM_CURRENT_AUDIT_CANDIDATE",
    "input_revision": "FROM_CURRENT_AUDIT_CANDIDATE",
    "disposition": "follow-up",
    "reason": "The source states a proposal; the concept describes an observed outcome.",
    "review_refs": ["wiki/explorations/subject-review.md"]
  }]
}
```

- `reviewed`: the support holds, repairs included. `follow-up`: a finding stays open in a current review that lists the
  subject in `review.subjects`, not only as evidence. Never record a subject you did not read completely, or a failed read.
- `review_refs` names the candidate's open reviews whose question stays open. A `reviewed` subject names none.
- An open review an earlier audit published (`unedited_publisher: audit`) that you do not name needs an entry in the
  assessment's `resolutions`: `{"review": "PATH", "resolution": "WHY ITS QUESTION NO LONGER APPLIES"}`. So does any
  review with an `unedited_publisher` whose `state` is `needs-reassessment`. Any other review is its author's to close,
  and while its evidence has changed no subject it names can be recorded: report it.
- To publish the review a follow-up needs in the same step, add
  `"reviews": [{"path": "wiki/explorations/NAME.md", "content": "COMPLETE PAGE"}]` beside `assessments`. It cites only
  pages the assessment read and links no concept.

Finish with `lore graph backlinks-sync`, `lore wiki refresh`, `lore graph lint`, `lore wiki reviews` and
`lore queue check`. Old reviews of other subjects stay backlog.

## Native assessment

Return exactly one `results` entry per supplied `subject_ref`, copied verbatim, with a nonblank reason:

- `complete` with `reviewed`: support holds, after any repair you completed.
- `complete` with `follow-up`: a finding remains, on a current open review naming this subject or on the one you propose.
- `needs-action`: evidence the judgment cannot do without that neither this request nor its
  `source_read` gives, or a finding its review cannot cite. It names and resolves nothing.

Compare definitions, conditions, effective time, modality and attribution with the supplied evidence. Judge aliases and
relationships by actual scope, never wording, co-citation, source count or degree. A document is its own subject and needs
no citation of itself. Related context and reviews are not independent corroboration.

Missing support calls for recovery or an evidence-gap review, never invented support, falsehood claims or retirement. A
defect you leave unrepaired (a misattributed claim, an omitted condition, an alias of another scope) is a `follow-up` whose
`conflict` review records it for correction, never `needs-action`.

`open_reviews` lists the open reviews naming this subject:

- `review_refs` names, once each, those whose question the subject as read still leaves open. `reviewed` names none.
- One marked `audit_published` is an audit's own. Each you do not name takes a `resolutions` entry whose `resolution` says
  why its question no longer applies to the subject as read.
- One marked `evidence_changed` cannot be named: resolve it, and propose a review for its finding if that remains.
- Any other open review the subject satisfies stays open for its owner and does not hold the assessment.

When no open review naming this subject records a `follow-up`'s conflict or evidence gap, propose one in `review`, and never
write it with a tool. `body` is its Markdown judgment and links no concept. It lists every defect this reading found, each
with the correction the evidence supports: one left out waits for another complete reading. `evidence` is a nonempty subset of the subject's
`review_evidence`; without one the result is `needs-action`. `distinct_from` states how it differs from each open review of
its kind naming this subject.

Each subject carries the complete reading of its evidence, as `resources` in full or as the observations in `work`. A
question the sources leave open is a finding to judge, not a reading still to do.

Repair only what the evidence supports, through the lore-wiki curation reference, and read the changed inputs again. The
reads its plan takes, such as the revisions `lore wiki read` returns, are part of the repair. When you cannot open that
reference, repair nothing and record the defect as a `follow-up`. Collecting sources, restarting inspections and other
subjects are outside this request.
