# Result files

Write the complete JSON, then rename it into `<vault>/.lorekeeper/queue/results/`. Copy `task_id` and `cache_hash` from
the request line, and `target` for an extraction only: an unknown or missing field refuses the file, and a file that
does not parse stops the whole apply.

Every result carries two guards, both captured before you read:

- `target_revision`: the page as you read it (`lore queue status --json`, or `subject.target_revision` of
  `lore work context`).
- `context_revision`: the sources and scoped reviews you read, from `lore work context --task-id ID`, for bounded work
  too. `source_context_revision`, the `context_revision` of `lore work status` and a result's `input_revision` name
  other scopes.

## Extraction

`results/{task_id}.json`, for `extract-concepts` tasks.

```json
{
  "task_id": "<task.task_id>",
  "cache_hash": "<task.cache_hash>",
  "concept_policy": "<task.input.concept_policy>",
  "target_revision": "<captured before reading>",
  "context_revision": "<captured before drafting>",
  "discovery": [{"query": "source-written subject", "phrase": true, "spacing": false}],
  "selection": {
    "policy": "independent-screening-v1",
    "inventory_revision": "<from the ready context>",
    "decisions_revision": "<from the ready context>"
  },
  "target": {"vault_path": "<task.target verbatim>", "kind": "daily-concepts", "anchor": "## Related Concepts"},
  "date": "<task.input.date>",
  "concepts": [
    {"name": "…", "category": "…", "aliases": ["…"], "admission": {"decision": "new"}, "synthesis": "…"},
    {"name": "…", "admission": {"decision": "reuse", "owner": {"path": "<exact concept path>", "revision": "<full file revision read>"}}}
  ]
}
```

Copy `selection` when the ready context gives one. For `discovery` copy only the `query` object of each entry
the context lists, without its counts. A nonempty extraction needs at least one query. A reused owner must be one you selected and read in full.

## Synthesis

`{task_id}.synthesis.json`, for `synthesize-concept` tasks.

```json
{
  "task_id": "<task.task_id>",
  "cache_hash": "<task.cache_hash>",
  "target_revision": "<captured before reading>",
  "context_revision": "<captured before drafting>",
  "synthesis": "Section body, without its heading",
  "related": "Section body, without its heading; empty is valid",
  "review_refs": ["wiki/explorations/<open review>.md"],
  "gap_claims": ["A defining claim the citations still do not support"]
}
```

Include `related` only when the task has `input.related_anchor`, `review_refs` only when the context lists
`open_reviews`, and `gap_claims` only when `review_refs` names an evidence-gap review.

## Section

`{task_id}.section.json`, for `summarize`, `identify-themes` and `refine-events` tasks.

```json
{
  "task_id": "<task.task_id>",
  "cache_hash": "<task.cache_hash>",
  "target_revision": "<captured before reading>",
  "context_revision": "<captured before drafting>",
  "body": "Section body without the target heading; empty is valid"
}
```

- `context_revision` is optional here, and leaving it out silently drops the guard on scoped reviews.
- A body holds no H1 or H2.
- `refine-events` returns the whole section: every `###` event heading unchanged and in order, each with
  its own body and its original `🔗` source link. Apply checks the headings, not the links.

## Markers

`lore queue apply` writes the completion marker with the body. A filled section without its marker is not
done, and a matching marker is done even when the section is empty.

| target.kind | input key | completion marker |
|---|---|---|
| `daily-summary`, `document-summary` | `summary` | `summary_done` |
| `daily-refine-events` | `refine_events` | `refine_events_done` |
| `daily-concepts`, `document-concepts` | `concepts` | `concepts_done` |
| `concept-synthesis` | `synthesis` | `synthesis_done` |
| `work-log-synthesis` | `topic_summary` | `topic_summary_done` |
| `weekly-synthesis-themes` | `themes` | `themes_done` |
| `weekly-review-narrative`, `monthly-review-narrative` | `narrative` | `narrative_done` |
| `quarterly-review-narrative`, `annual-review-narrative` | `narrative` | `narrative_done` |

## Parallel work

`lore queue packet --task-id ID --task-id ID` exports synthesis tasks with one `sources` table. Group work by each
entry's `source_indices`, so that one worker reads a shared source once. Another worker's read counts for the same exact
`file_revision` when you attribute it.

Give each target one owner. Workers stage nothing in the active directory and edit no shared page: they
return results and review proposals, and one coordinator resolves clashing names, stages, applies and
finishes the drain.
