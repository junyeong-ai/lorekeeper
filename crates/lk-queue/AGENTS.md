# lk-queue

- Never drop or rewrite a queue line you cannot classify. Malformed, `invalid-request` and
  `invalid-target` rows keep their exact bytes and stay reported, since each may be pending or paid work.
- Conflicting results for one task all stay for review. Quarantine a permanently malformed one with its
  bytes; retry after an I/O failure.
- `cache_identity` fields and `generation_policy` names are stored on pages. Adding a field enqueues every
  page of that kind again, at full cost.
