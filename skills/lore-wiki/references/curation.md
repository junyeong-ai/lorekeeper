# Reviewed knowledge curation

## Contents

- [Curation criteria](#curation-criteria)
- [Metadata and review corrections](#metadata-and-review-corrections)
- [Repair a broken concept address](#repair-a-broken-concept-address)
- [Merge equivalent concepts](#merge-equivalent-concepts)

Use this operation to publish directly authored pages and for authorized repairs
identified by an audit. Read the relevant concept, complete supporting context and any
existing review under the workflow lease before drafting changes. Counts and lexical
similarity do not decide meaning.

## Curation criteria

- Keep a durable subject when it answers a useful future question. A single source
  can support a scoped definition; repeated pages do not prove independent confirmation.
- Recover primary evidence for a valuable subject with a missing definition. Otherwise
  narrow unsupported claims or retain an open evidence-gap review. Missing support
  does not establish falsehood.
- A source-only episode can remain in its source document with its concept retired
  from normal discovery. Preserve the concept address, prose and historical judgments.
- Alias only the same subject and scope. Product vs method, family vs version and a
  homonym need distinct names. Search spelling variants never authorize a merge.

## Metadata and review corrections

`lore wiki curate --file PLAN.json --dry-run` validates a proposed plan without changing
pages or recovering journals. Missing addresses use temporary directory-only probes
beneath their existing parent, removed before returning; this requires directory creation
permission there. Filesystem case/Unicode aliases refuse before publication, while distinct
hard-link entries remain distinct pages. Omit `--dry-run` to publish the reviewed plan atomically.
The command archives prior authored revisions and guards all evidence and targets.
A changed revision requires rereading and reassessment, not replacement of the guard.

The JSON contract is:

```json
{
  "evidence": [{"path": "wiki/documents/source.md", "revision": "FULL_FILE_REVISION"}],
  "concepts": [{
    "path": "wiki/concepts/subject.md",
    "revision": "FULL_FILE_REVISION",
    "title": "Source-grounded qualified name",
    "aliases": ["Equivalent source form"],
    "category": "CONFIGURED_CATEGORY_ID",
    "tags": ["specific-theme"],
    "knowledge_status": "retired",
    "knowledge_review": "wiki/explorations/subject-review.md"
  }],
  "reviews": [{
    "path": "wiki/explorations/subject-review.md",
    "revision": null,
    "content": "COMPLETE_AUTHORED_EXPLORATION_WITH_REVIEW_METADATA"
  }],
  "pages": [{
    "path": "wiki/documents/captured-insight.md",
    "revision": null,
    "content": "COMPLETE_DIRECTLY_AUTHORED_PAGE"
  }]
}
```

`evidence` guards the exact files read (`wiki read.file_revision`); it is required when
the plan changes concepts or reviews.
Concept fields other than path/revision are optional; aliases replace the complete
list, so retain existing forms unless read evidence establishes a wrong or ambiguous
identity. Absence from selected citations is not such evidence; record the uncertainty
without deleting the lookup key. Omit `category` to keep it, use a configured
category ID to replace it, or `null` to clear it. `tags` replaces the complete list;
`[]` clears it. Tags must be unique nonblank single lines. Assign only themes the
concept itself supports; do not copy every source tag onto every extracted concept.
Tags support filtering, while aliases assert equivalent subject identity.
Status changes require a durable review listing the concept in `review.subjects`;
appearance in `review.evidence` alone does not mean the review assesses that concept. `reviews` can create (`revision: null`, must be absent) or replace
(`revision`: current full file hash) complete authored reviews without `llm_inputs`.
An existing generated page or unrelated authored exploration cannot be converted by
this operation; its original ownership is checked before replacing content.
Review metadata follows AGENTS.md: explicit `subjects` scope the assessment without
adding citations; `evidence` pins authored source revisions from `wiki evidence`, or an
RSS event exactly as `wiki citations` reports it; cite an RSS origin page either as a
page or by its events, not both. Declare `kind: evidence-gap` when the
review records defining claims its subject's citations no longer support, so the
subject's synthesis keeps them marked, or `kind: conflict` for a disagreement. An
evidence gap citing nothing, which an audit publishes for a concept with no source, can be
edited or closed for the same subjects with those subjects in the plan's `evidence`;
curation never writes a new one.
Evidence must match the proposed final state when the same plan changes that page.
For such evidence, write the complete proposed Markdown to a temporary file and use
`lore wiki fingerprint --file DRAFT.md` to obtain its `source_revision`. This hashes
a draft without publishing it; it does not certify the draft or replace current-file
guards. Prefer unchanged primary source evidence and explicit subjects when that
accurately expresses the assessment.
Do not retag old reasoning to a new revision. Archive an existing review and reference
its prior archive in a dated reassessment; curation preserves its bytes automatically.

`pages` publishes complete directly authored documents, explorations and concepts — a
capture, an answer worth keeping, a new concept. Each declares the `type` of its collection
and carries no `llm_inputs` or `review` metadata; a knowledge review goes through `reviews`.
`revision: null` creates the page where its address is absent, and a new filename must be
its own slug. A current full file hash replaces a page only if it is already directly
authored. A new or replaced concept joins the name check, so a title or alias another
concept owns refuses the whole plan. Pages and alias updates in one plan publish together
or not at all. Backlinks still own every concept's sources section and `source_count`.

Curation changes metadata and an optional leading title, never synthesis/related/source
sections or queue completion markers. Use `graph resynthesize` and `/lore-process` for
semantic corrections: preview `lore graph resynthesize wiki/concepts/subject.md --dry-run`,
then omit `--dry-run` to queue current-evidence synthesis. Unlike retained-input
`queue regenerate`, this does not require the original extraction task.

## Repair a broken concept address

An exact broken concept address can be repaired without regenerating prose:

```bash
lore graph repair-link wiki/concepts/source.md --from wiki/concepts/missing.md --to wiki/concepts/owner.md --revision SOURCE_FILE_REVISION --to-revision OWNER_FILE_REVISION --dry-run
```

Read both pages through `wiki read` and explicitly establish the destination before
selecting this mapping. `--from` is the complete missing vault-relative address the
old link resolves to, not its raw relative href or a guessed name. The command
requires canonical declared concepts and refuses an occupied old address. It uses
the shared Markdown parser, retaining labels, anchors and titles while leaving code,
images, other prose, frontmatter and completion values unchanged. Preview first;
omit `--dry-run` for guarded publication under the workflow lease. It creates no
semantic result and does not retag saved Work or receipts. Verify exact file changes,
then run graph checks and normal reconciliation. This local repair alone establishes
neither current semantic assessments nor whole-vault health. Typed RSS evidence
uses its provenance-aware correction path instead.

## Merge equivalent concepts

Compare both complete concepts and their sources before proposing a merge; shared
words or source count are insufficient. Preview with
`lore graph merge <from> <into> --dry-run`, using exact addresses relative to the
concept collection without `.md` (including nested directories). Publish with
`--from-revision <hash> --into-revision <hash>` from the corresponding `wiki read`
results. Revisions must describe the content actually assessed; after drift, reread
and reassess rather than replacing the hashes alone. Salvage authored content into
the survivor before explicitly using `--force`.
Finish through lore-process's reconciliation and verification protocol, then refresh
retrieval snapshots. New citations do not automatically reactivate retired knowledge.
