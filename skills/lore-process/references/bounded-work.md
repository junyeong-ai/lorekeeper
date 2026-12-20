# Bounded work

For a task or audit subject whose input is too large to read at once. Work is split into nodes: inspect
each part, reduce the observations, then write the result from them.

```sh
lore work plan --task-id TASK
lore work status WORK
lore work read WORK NODE
lore work record --file OBSERVATION.json
lore work result WORK
lore work finish WORK --file RESULT.json
```

`lore work plan --path EXACT_PAGE` plans an audit subject instead.

1. Take one `ready` node at a time from `status`, read it, record its observation, and repeat until
   `status` reports the Work complete. Reading every part at once defeats the split.
2. Read the complete `lore work result WORK`. Write the result from it, not from a second read of the
   sources; read a source again only for a fact the observations lack.
   `lore work source WORK --find 'literal text'` pages one (`--resource INDEX` for another resource).
3. Take `context_revision` from `lore work status WORK`, and the task's parameters from
   `context.purpose.parameters`. Follow [processing kinds](processing-kinds.md) and
   [queue format](queue-format.md), or the [assessment contract](../../lore-wiki/references/maintenance.md#assessment)
   for an audit.
4. `lore work finish` stages the result. Publish with `lore queue apply`, or with
   `lore wiki audit-record --file PATH` for an audit.

Keep drafts in a private directory under the vault's `.lorekeeper/drafts/` (`mkdir -p -m 700`), never in a
shared temporary directory: they hold source text.

## Observe a node

- `kind: inspect`: read every assigned range. Record what the source says with its own scope, time and
  attribution. Leave unknown what the part does not declare: another part may, and a filename or
  acquisition date is not an effective date.
- `kind: reduce`: read every child observation. Compare claims under the same conditions and time. Carry
  each open question unchanged, or resolve it with evidence and a reason. A resource missing from the
  children belongs to another subtree and blocks nothing.
- A request with a `compaction` and a `draft` asks for that answer again, shorter by `excess_bytes`:
  condense the draft, add nothing, and keep every finding with its evidence.
- Never drop a finding or concern to fit the byte limit. Report the limit and leave the node.

```json
{
  "work_id": "EXACT_WORK_ID",
  "node_id": "EXACT_NODE_ID",
  "input_revision": "FROM_THIS_REQUEST",
  "summary": "Source-scoped observations relevant to the task.",
  "findings": [{
    "statement": "The source describes a proposal, without an observed outcome.",
    "scope": "Source-declared environment, when known",
    "attribution": "Who states this, when known",
    "evidence": [{"resource": 0, "start": 0, "end": 20}]
  }],
  "source_questions": [],
  "unresolved": [],
  "resolutions": []
}
```

- `findings` may be empty. Evidence ranges are half-open Unicode character offsets, not bytes: copy an
  assigned range unless you established a finer one.
- `source_questions` are what the evidence leaves open after a full read. `unresolved` are blockers that
  kept you from reading it. Never file a blocker as a question: an unread input would publish as complete.
  Entries are `{"id", "question", "evidence"}` with ids prefixed by the node id; a resolution is
  `{"id", "reason", "evidence"}`.
- `continued` marks a split Markdown block, not missing text.

## Native holds and retries

A failed or refused native request is held, and its reason says when it is asked again and which command asks
now. Diagnose the cause first: the same request fails the same way and spends a call. Every command takes
`--dry-run`. `HASH` and `REVISION` are the values the run reported.

| Held input | Ask again with |
|---|---|
| Inspect or reduce node | `lore work retry WORK NODE` |
| Extraction screening packet | `lore work select-retry --task-id ID` |
| Extraction discovery or whole section | `lore work retry-preparation --stage extraction-discovery\|whole-section --task-id ID --input-revision HASH` |
| Audit discovery, screening or assessment | `lore work retry-preparation --stage audit-discovery\|audit-screening\|audit-assessment --path PATH --input-revision HASH` |
| Result or section finalizer | `lore work retry-generation --task-id ID --input-revision REVISION` |

When an inspection is held because its part is too dense, split it without changing the plan:
`lore work refine WORK NODE --max-part-characters 20000`. `lore work hold WORK NODE --reason "..."` suspends a
node you know will fail.
