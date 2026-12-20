# Redo, retract and recover

A refetch is not a replay: a source fetched again can return edited, missing or expired content. Never rebuild an
original from generated prose, or write a request or revision by hand to publish an old result.

## Redo an answer

- From the same retained input, under the current rules:
  `lore queue regenerate --task-id ID --dry-run`, then without `--dry-run`.
- A concept, from the pages that cite it now:
  `lore graph resynthesize CONCEPT.md --dry-run`, then without `--dry-run`.

Both queue a task: process it and finish the drain. Never clear a marker by hand and collect again instead: that
loses the retained input.

## Retract a mistaken citation

An extraction never removes a citation, even when it omits it. Finish pending work on the origin page first. Read the
source and the concept's whole synthesis: a source can establish when a method does not apply, so the lack of a
positive example does not make its citation mistaken.

```sh
lore graph retract-citation ORIGIN.md CONCEPT.md --revision ORIGIN_REVISION --concept-revision CONCEPT_REVISION --dry-run
```

For one RSS article add `--event EVENT_ID --event-revision PAYLOAD_REVISION`. Use the revisions you judged. Record the
reason in a knowledge review, or a later drain restores the citation, then finish the drain.

## Lost requests and damaged records

- A result whose request is gone cannot be published. When the request is in `queue/processed/`, run
  `lore queue regenerate --task-id ID`. Otherwise restore its exact line from a backup, or collect the preserved
  original as a new task.
- `kept_damaged` in a prune report names a record that no longer decodes. Repair or remove that file only, not the
  healthy records beside it.
- A queue line that does not parse needs repair before any of these commands can judge the queue.
