---
paths:
  - "crates/lk-cli/src/commands/run.rs"
  - "crates/lk-cli/src/commands/run/**"
  - "crates/lk-cli/src/commands/execution.rs"
  - "crates/lk-cli/src/commands/execution/**"
  - "crates/lk-cli/src/commands/work.rs"
  - "crates/lk-cli/src/commands/work/**"
  - "crates/lk-cli/src/commands/queue.rs"
  - "crates/lk-cli/src/commands/queue/**"
  - "crates/lk-cli/src/commands/synthesis.rs"
  - "crates/lk-cli/src/commands/synthesis/**"
  - "crates/lk-cli/src/commands/workflow.rs"
  - "crates/lk-cli/src/commands/workflow/**"
  - "crates/lk-cli/src/commands/publication.rs"
  - "crates/lk-cli/src/commands/drift.rs"
  - "crates/lk-cli/src/commands/audit.rs"
  - "crates/lk-cli/src/commands/audit/**"
---

# Semantic work: runs, Work, queue, audits

Test names state the behaviour as sentences, and doc comments state it beside the code. Search both
before changing a behaviour: `rg -o 'fn [a-z0-9_]*hold[a-z0-9_]*' crates/lk-cli`. This file holds only
what neither shows.

## What a failure becomes

| State | Use it for | Ends when |
|---|---|---|
| Deferred | a target whose inputs moved, that a bound refuses, or whose host is unavailable | the next run plans it again |
| Operational hold | one exact request whose host failed, answered unusably or declined it | an unanswered failure: its host answers again, or the profile its stage routes to now answers a request that host held; an exhausted, unusable or declined one: its re-judgment date; either: a changed input or the retry command |
| Semantic hold | one exact request a model judged (needs-action, refusal, blocker) | its re-judgment date, a changed request or the retry command, never another answer of the host |
| Damaged record | a hold record that does not decode | an operator repairs it; it holds only its target and never reads as "no hold" |
| Drift halt | guarded inputs that changed under the job | the batch ends without a pause; repeated unproductive drift pauses |
| Fault | a lost or altered capture, seal, manifest or accounting record, an unreadable present page, local I/O | the scheduled operation pauses for an operator |

Two losses hold only what rests on them and pause nothing: an RSS original holds the concepts, reviews and
requests bound to it (`EvidenceHold`), and an unreadable queue target holds its task.

- A pause stops every later scheduled run, so it is only for state an operator must repair. One target's
  problem never stops its peers.
- Any other retained input, archive or sealed result that differs from its pin is a fault, never drift:
  nothing can produce those bytes again.
- A new store of semantic holds keeps the judgment in the record that holds the request, admits the
  request once its re-judgment is due, and refuses a different answer only before then.

## Paid results

- What enters a request, node, contract or screening-key hash decides which stored paid results stay
  valid. Adding, reordering or reformatting a field there buys every one of them again. Keep
  presentation and telemetry out of all of them, and packing, order, byte limits and other candidates
  out of screening keys. A Work's identity does bind its input and result byte limits.
- A field added to a Work's purpose enters the reuse key of every inspection. One that only finds or lists
  the resources around the evidence belongs in `without_inventory`, or each change of it pays for every
  unchanged reading again.
- Stored screening records are read back byte for byte and compared with `SCOPE_LIMIT` (`work/selection.rs`).
  Omit a new field when it is absent and never reword that text: every recorded decision would stop
  reading, and no test fails.
- Stored Work, seals, receipts and processed queue history are read under the format and policy that
  wrote them. Never retag, rehash, rewrite, re-plan under a newer default or repair them in place; what
  no longer reads is refused or kept, not converted.
- Published authority and its result are immutable, and publication closes the Work's observations.
- Every launched call settles and its reply is recorded before the run yields, ends or reports a peer's
  failure. Only cancellation, a changed configuration and changed inputs discard a reply.
- Never overwrite a staged result the request does not own, or an earlier quarantined file or reason.
  Results that two configurations staged for one task wait for the operator.
- Pruning keeps what a staged result, pending request, damaged record or unknown reference may still
  need, and never rewrites a queue file holding a line it cannot parse.
- Reserve calls in the usage ledger before spawning. Never refund an ambiguous launch, reset usage on a
  config change or read corrupt accounting as zero.
- An exact selection that empties plans nothing. Falling back to the corpus would pay for every subject.

## Captures and guards

- A guard carries the bytes the decision was made from. Never read again at publication to make it pass.
- No capture, prepared request or candidate list survives a host call, a writer wait or a lease boundary.
- Projections, context snapshots and kept page texts serve selection and model reading.
  Publication and destructive retirement guard live bytes.
- An edit owns the guard of its own target. A second, unchanged guard on that path makes an interrupted
  journal refuse its own recovery, which only a crash shows.
- Do not rescan the vault at the journal to catch a page that starts citing a concept during
  publication: the next reconciliation supersedes that state.
- Two planned addresses that one filesystem entry answers refuse before any write, previews included
  (`MutationPlan::validate_addresses`): the second would replace the first.
- The scan alone decides whether an address holds a subject; a path lookup answers for another spelling
  where names fold (macOS).
- No Work-ID shortcut or persistent index for holds: they bind exact requests.

## Model boundary

- Models return semantic values. Rust supplies identities, digests, addresses and metadata, and
  publishes. Reject a model-supplied identity; do not adopt or repair it.
- Decode replies and stored records from their original bytes with unique fields at every level. Going
  through `serde_json::Value` first hides a duplicate key.
- Never fall back to prose or Markdown for a missing structured answer, or read a retry, split, query or
  quota out of message text.
- Never clip evidence or a reply to fit a bound. Defer the target or ask for a shorter answer.
- Text the source never held is a limit the answer states, not a needs-action: no later run can supply
  it, so the hold would never end.
- Unattended reports keep a host's status tokens, types, sizes and the bounded, masked `StderrTail`, never
  its transcript: it repeats source text.

## Locks

Claim `workflow-admission` (`workflow-publication` to publish a collection, and for the daily run's work on
it), `workflow`, the vault mutation claim, then the queue claim, in that order.
Hold no writer claim across a host call, collection or a workflow wait: every other writer waits for it.
