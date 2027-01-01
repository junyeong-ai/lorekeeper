# Run reports and paused jobs

For the `--json` report of `lore run daily`, `lore run process` and `lore run knowledge`.

## What happened

- `ok: false` means incomplete, not that nothing was published. `halted` means the job stopped early.
- `halt_kind: inputs-changed`: someone edited or removed a page while the job read it. Its work is kept, and the next
  run plans again.
- `halt_kind: fault`: something needs repair, and the scheduled operation pauses until it is resumed.
- `stages` names each step and its detail. A skipped `synthesis review refused` stage loses nothing: the synthesis was
  staged without the review it proposed.
- `host_failure.refusal` says why the agent CLI was turned away. Restore that connection, login, access or model; its
  requests then resume by themselves.
- `host_failure.stderr_tail` is the agent CLI's own error. Read it first when a host failed. The failed request is
  held, and its reason names the command that asks again.
- `queue_deferred` lists up to 100 waiting targets with every reason, and `queue_deferred_count` counts them all.
  `queue_application.applied` counts what was published.
- An audit finding (`audit[].disposition: follow-up`) records a problem; it did not correct the page.
- Byte counts are not tokens or cost. `semantic_duration_ms` adds parallel calls, so it can exceed elapsed time. One
  call can make several model requests, so `execution.work.max_calls` caps neither tokens nor billing.

## A paused scheduled job

1. `lore status` names the paused operation and stage, and `lore status --json` the recorded detail.
2. Repair that cause first. A pause can mean damaged evidence, and resuming without a repair pauses again or works past
   the damage. `repeated input drift` means three runs in a row met edits before any progress: find what keeps writing.
3. Resume with `lore run OPERATION --scheduled --resume`. This clears the pause, not holds or the day's usage. It needs
   the vault's workflow, which a `lore workflow` session holds until it ends: from inside one, give the operator the
   command to run afterwards.

A manual `lore run` without `--scheduled` ignores the daily allowance and any pause. Use it only when the operator wants
that.

## A backlog that does not shrink

Rule out a pause and holds first, then read the `automation` object of the last scheduled runs (inside `runs[]` for
`process` and `knowledge`):

- `stop: run-limit`: the run spent `execution.work.max_calls`. `day-limit` and `run-duration`: it met
  `max_calls_per_day` or `max_run_seconds` of `execution.automation`. Raise the one it met.
- `stop: wait-duration`, or `workflow_wait_ms` near `duration_ms`: another job or session held the vault. Find the one
  that holds it longest.
- `semantic_duration_ms` no longer than `duration_ms`: calls went out one at a time. Raise
  `execution.work.max_parallel`.

## Several batches

`lore run process --profile NAME --batches N --json` runs up to N batches, and stops earlier at a failure, at changed
inputs or when a batch makes no progress. The campaign succeeds only when its last batch settles the queue.
