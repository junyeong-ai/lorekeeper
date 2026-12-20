# Extraction discovery

An extraction compares its source with existing concepts before it names anything.
`lore work context --task-id ID` returns the next `status`.

| Status | Do |
|---|---|
| `needs-discovery` | Choose and record queries, below |
| `needs-source-observations` | `lore work source-plan --task-id ID`, then inspect and reduce it as [bounded work](bounded-work.md). Do not run `work finish` for it |
| `needs-admission` | The roster exceeds a configured limit. Read `lore work cost --task-id ID`. Narrow a query only when the query was wrong, not to fit the limit; otherwise report the task and leave it |
| `needs-screening` | Judge the cards, below |
| `ready` | Read the source and every selected page with its reviews, then draft |

## Queries

Read the target's outline and relevant sections with `lore wiki read PATH --revision REVISION`. Choose up to 16
lexical queries from the names and distinguishing terms the source writes, not from its title alone.

```json
{
  "target_revision": "<captured before reading>",
  "queries": [{"query": "source-written subject", "phrase": true, "spacing": false}]
}
```

Record them with `lore work discover --task-id ID --file FILE`. Each query examines the pages it names and its best
50 other matches (`execution.work.max_query_candidates`), so prefer specific queries. Later matches are unexamined:
never report them as absent or judged. For an extraction that will be empty record `"queries": []`; do not invent one.

## Screening

`lore work select --task-id ID` returns a packet of candidate cards. Read its complete `source` and judge each card
on its own, not against the others.

```json
{
  "task_id": "<request.task_id>",
  "request_revision": "<request.request_revision>",
  "decisions": [{
    "candidate_key": "<request.candidates[].candidate_key>",
    "decision": "inspect",
    "reason": "The card may describe the same scoped subject; read the body."
  }]
}
```

- `inspect`: the body is needed to judge identity, scope or a claim. `defer`: undecided, so the body is read too.
- `not-selected`: reasoned from the card alone. A thin preview does not establish irrelevance, and the decision is
  final.

Cover every candidate once, record with `lore work select-record --task-id ID --file FILE`, and run `lore work select`
again until it reports `ready`. An empty roster does not mean the source holds nothing to extract.
