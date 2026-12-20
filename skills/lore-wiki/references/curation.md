# Curation

Publishes pages you wrote and authorized corrections of names, categories, tags, status and reviews.

## Curation criteria

- Keep a durable subject when it answers a useful future question. One source can support a scoped definition, and
  repeated pages are not independent confirmation.
- Recover primary evidence for a valuable subject with a missing definition. Otherwise narrow the unsupported claims or
  keep an open evidence-gap review. Missing support does not establish falsehood.
- A source-only episode can stay in its source document while its concept is retired from normal discovery, with its
  address, prose and judgments preserved.
- Alias only the same subject and scope. Product and method, family and version, and homonyms need distinct names. A
  spelling variant never authorizes a merge.

## Metadata and review corrections

`lore wiki curate --file PLAN.json --dry-run` validates the plan; without `--dry-run` it publishes everything or nothing.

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

- `evidence` holds the files you read, at the `file_revision` `lore wiki read` returned. It is required when the plan
  changes concepts or reviews. After a change, read and judge again: do not retag old reasoning to a new revision.
- `concepts`: every field but `path` and `revision` is optional. `aliases` and `tags` REPLACE the whole list, so repeat
  what you keep. Drop an alias only when read evidence shows that it names something else. Omitting `category` keeps it
  and `null` clears it.
- `knowledge_status` needs a review that lists the concept in its `review.subjects`.
- `reviews`: `revision: null` creates one, and a current revision replaces it and archives the prior judgment. Metadata
  follows AGENTS.md § Knowledge reviews. `subjects` are the pages judged; `evidence` pins direct sources
  (`lore wiki evidence`, or an RSS event as `lore wiki citations` reports it, not both for one origin page).
  `kind: evidence-gap` keeps unsupported defining claims marked in the synthesis; `kind: conflict` records a
  disagreement.
- Evidence this same plan changes is pinned at its new revision: write the page under `.lorekeeper/drafts/` and run
  `lore wiki fingerprint --file DRAFT.md`.
- `pages`: complete documents, explorations and concepts with their `type`, without `llm_inputs` or review metadata. A new
  filename is its own slug. An existing page is replaced only if it was authored directly.

A concept's synthesis and relations change only through the queue: `lore graph resynthesize CONCEPT.md --dry-run`, then
without `--dry-run`, then `/lore-process`.

## Repair a broken concept address

```bash
lore graph repair-link wiki/concepts/source.md --from wiki/concepts/missing.md --to wiki/concepts/owner.md --revision SOURCE_FILE_REVISION --to-revision OWNER_FILE_REVISION --dry-run
```

Read both pages and establish the destination first: never map an address by its name. `--from` is the complete
vault-relative address the old link resolves to, not its raw text. Omit `--dry-run` to publish. Prose and completion
values stay as they are, so do not regenerate a synthesis to fix a link. An RSS citation is corrected through
`lore graph retract-citation` instead.

## Merge equivalent concepts

A merge deletes one page. Compare both complete concepts and their sources first: shared words or source counts do not
establish one subject.

```bash
lore graph merge FROM INTO --dry-run
```

Addresses are relative to the concept collection, without `.md`. Publish with
`--from-revision HASH --into-revision HASH` from the reads you judged. `--force` discards authored prose in `FROM`: move
it into the survivor before you use it. A merge does not reactivate a retired concept. Finish with
`lore graph backlinks-sync` and `lore wiki refresh`.
