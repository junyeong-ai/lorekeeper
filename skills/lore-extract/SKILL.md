---
name: lore-extract
description: Extracts a repository's decisions and reusable knowledge into a Lorekeeper vault through a
  persistent scan, run and audit manifest. Use when a whole repository's knowledge should enter the vault
  or its extraction needs refreshing; use lore-wiki capture for an insight from current work.
metadata:
  version: 0.203.1
---

# Repository knowledge extraction

| Mode | Read |
|---|---|
| `scan` | [Scan and audit](references/scan.md), [Manifest](references/manifest.md) |
| `run` | [Run](references/run.md), [Manifest](references/manifest.md) |
| `audit` | [Scan and audit](references/scan.md) |

- Take paths from `lore config vault-root` and `lore config schema-path`. Read that schema file before drafting: it
  owns formats, headings, links, locale, Concept convergence and Knowledge reviews.
- The operator opens the session for a `run` with `lore --config /absolute/config.yaml workflow -- claude` (or `codex`),
  where `LORE_WORKFLOW_ID` is set, or a scheduled job edits the same concepts. You cannot take that lease from inside:
  ask whether to restart the session or to stop scheduled writers.
- Publish only through `lore wiki curate`. Keep existing page addresses and `created`. A rerun or a source that
  disappeared never deletes vault knowledge.
- Carry the repository, revision, scope and exceptions into each claim. A declared rule, code you read and a check you ran
  are different observations. When the code contradicts a document, do not publish the document's claim as fact; a
  disagreement that matters becomes a knowledge review.

| Level | Meaning |
|---|---|
| T1 | Holds across stacks, under stated conditions |
| T2 | Holds for a named technology |
| T3 | A reusable method or pattern, with its rationale and limits |
| T4 | Local detail: record a skip with its reason |

Do not generalize to earn a higher level. Strip project identifiers from prose only, never from source paths, document ids
or technology names.

A `run` is complete when every selected source has a published entry or a recorded skip and its checks pass. Work
through every source without pausing to report or to ask whether to continue. Stop only when nothing can proceed without
the operator, and report what remains and what it needs.
