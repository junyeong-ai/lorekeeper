# lk-graph

- Never change what enters a stored identity (`input_revision`, `currency_revision`, decision keys) under
  its current version name; add a version. Otherwise recorded assessments and paid decisions all go stale,
  or stale ones read as current.
- A recording may discard another subject's stored state only when that address is absent or re-read as no
  subject, under a guard on those bytes. Anything unreadable keeps it: a transient read error must not cost
  a paid assessment.
- An empty exact selection means the whole corpus. Return `AuditPlan::empty_selection` when a selection
  emptied, or the caller audits everything.
- `merge --force` never bypasses unreadable metadata or pinned evidence.
- Code that repoints links repoints RSS declarations with them (`repoint_rss_evidence`), or bindings keep
  naming a concept that moved.
