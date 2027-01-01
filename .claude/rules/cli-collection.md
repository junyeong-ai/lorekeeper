---
paths:
  - "crates/lk-cli/src/commands/ingest.rs"
  - "crates/lk-cli/src/commands/ingest/**"
  - "crates/lk-cli/src/commands/fetch.rs"
  - "crates/lk-cli/src/commands/wiki.rs"
  - "crates/lk-cli/src/commands/graph.rs"
  - "crates/lk-cli/src/commands/graph/**"
  - "crates/lk-cli/src/commands/task.rs"
  - "crates/lk-cli/src/commands/agenda.rs"
  - "crates/lk-cli/src/commands/maintenance.rs"
  - "crates/lk-cli/src/commands/maintenance/**"
---

# Collection, originals, pages and retention

- Manual originals publish in this order: immutable bytes, complete manifest, page and request journal, then
  optional retirement. Retirement rechecks the consumed bytes, never removes an attachment or a referenced
  entry, and any capture failure holds the whole source's retirement. `archive_after_ingest: false` still
  preserves the original bytes.
- Startup cleanup of temporary files leaves anything a pending journal or capture can still recover.
- A dry run still persists a rotated OAuth refresh token: the old one may no longer work, so dropping the
  successor can lock the operator out.
- Replaying a past date never replaces the current candidate or appointment snapshot.
- `fetch` never overwrites an occupied or nonregular path.
- Filesystem aliases of one inbox entry share an owner; hard-linked addresses do not.
- Removing a generated RSS declaration never erases authored text that still cites the page.
- `wiki refresh` never retires an authored file or infers that Lore owns one from an old export name.
- SQL browse does not decode or sort the corpus's metadata or load the concept vocabulary.
- `graph repair-link` takes an explicit address mapping; it never infers one from names.
- Take the vault mutation claim before `PlaneLock`.
- Retraction (`graph/retract_citation.rs`) removes only a generated standalone citation, at exact source and
  concept revisions. It archives the old evidence first and refuses authored prose, ambiguity, overlapping
  pending work and unpublished results. Retracting one RSS event never loosens whole-link removal.
- Task stores that cannot be read are null, not empty, and an incomplete parse never proves a task absent.
- Maintenance never prunes another live worker's tmp directory, treats a disabled source as removed, or
  deletes through a link. An unknown reference refuses cleanup.
- Outside the mutation journal delete only expired processed history, drafts and disposable stores, and call
  `revalidate` immediately before each file, draft or store pass.
