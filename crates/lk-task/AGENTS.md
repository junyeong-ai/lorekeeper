# lk-task

- An unreadable or non-date history file in range fails the write: reading it as an empty day duplicates or
  erases completions. A day holds one completion per task, so amend it instead of appending a second.
- Completion history is never pruned, and `enabled: false` is a pause, not a removal.
- Write back verbatim every board line the parser cannot place: it may be a person's task.
- Hold `PlaneLock` from before the read through the write, and never across a network fetch.
- Never call `is_holdable` while holding the plane. On fcntl platforms, closing the probe drops the held
  lock.
