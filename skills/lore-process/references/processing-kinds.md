# Generation rules by task kind

What good output is for each kind. Result files and their fields are in
[queue format](queue-format.md).

## Relevance focus (all kinds)

`input.focus`, when present, is the source's relevance criterion: exclude everything outside
it. `summarize` covers only matching content, `extract-concepts` extracts only from matching
items, and `refine-events` gives an off-focus event one sentence saying it is outside the
source's focus. Without a focus, nothing is filtered.

## Output language (all kinds)

Write prose in `input.locale`. Report a missing locale as a defect; do not infer one from
nearby pages. An established concept body keeps the language it is written in. Quoted text,
titles and names stay as the source writes them, whatever the page's language.

## Source references (all kinds)

- Preserve supplied source URLs and their attribution.
- Link internally only to vault addresses the request supplied or you resolved, relative to
  the page that will hold the output. A repository path, filename, document ID or uncollected
  reference stays plain text: naming it does not make it a vault page.
- Write links inline as `[label](destination)`. Define and use no link reference or footnote,
  and close every HTML element the body opens. Give any subheading at least `###`: `#` and `##`
  start another section of the page. Publication refuses a body that reaches into the rest of
  its page.

## `kind: summarize`

Aim for `input.max_sentences` substantive points, without preamble.

- Ground the summary in this task's input alone. Its cache tracks that input, so a claim
  borrowed from another document would survive changes to its actual evidence. State a declared
  status or successor, but not the successor's conclusions.
- Keep the source's modality and attribution: conditions, proposals, risks and examples are
  not observed incidents or implemented outcomes.
- A daily summary states what the day's events establish together and names the ones it draws
  on. A sentence true of a single event belongs to that event's body. Where one event is the
  whole day, say so in a sentence instead of repeating it.
- Adapt to `input.source_type` ([source types](source-types.md)). A task without one combines
  sources and takes no type's bias.

## `kind: refine-events`

Rewrite the raw body of each `### event heading` that matches `input.focus` (every heading when
there is no focus; an off-focus event takes the one-sentence body the relevance focus rule gives
it) into refined knowledge.

- Write 2-5 sentences, and more where the definitions, methods, conditions or limits needed to
  read a result would be lost. An article's opening paragraph is not its finding.
- Keep named tools, models and methods with the mechanism and conditions that define them:
  "evaluation" or "optimization" alone leaves later concept syntheses no evidence. Keep the
  finding for each relevant topic of a digest, not a list of names.
- Match each body to its own event. Identical titles do not make events interchangeable.
- A link-only event cannot establish the linked article's findings, and a truncated excerpt
  supports only what was retained. When only a title, link, feed metadata or an access-check
  page was retained, say so in one sentence: that completes the event and never holds the
  section.
- When retained sources disagree on a detail, attribute each version to its source.
- Drop aggregator metadata (points, comments), signatures, raw thread dumps and checklists.
  Distill meeting notes to decisions and action items.

## `kind: identify-themes`

Identify the top `input.max_themes` themes of the combined text. Write each as `### 1. Title`,
a blank line and its description.

## `kind: synthesize-concept`

Revise one concept page's synthesis and relations to match the pages that currently cite it.
`input.citations` lists each source's `path` and `revision`: exactly those are the evidence. The
page's current text, `current` in a native request, is what you revise, never a source. For an RSS
event citation the selected immutable article is the evidence, and the daily that cites it is an
interpretation: where the request does not supply the article, read it with
`lore wiki original ORIGIN --evidence-concept CONCEPT`, then `--event EVENT_ID --revision REVISION`,
continuing a long article with `--text-offset`.

The `synthesis` body, for `target.anchor`:

- State what the vault now knows. Lead with the definition, the boundary and the rules that decide
  use. Return the whole section: a reading the evidence has moved past goes.
- Keep each current sentence the evidence still supports word for word. Change what the evidence or
  an open review contradicts, and work what a source adds into the passage it belongs to. Every
  sentence you reword must be checked against the sources again, so reorganize only when the current
  order no longer serves the reader.
- Write in the language of the page's existing prose. A page without prose uses `input.locale`.
- Every claim traces to a cited page. Write nothing from background knowledge: a concept page is
  what the vault observed, not what is generally true.
- Remove an unsupported previous claim without calling it false, and without an editorial note in
  the page. That completes the synthesis and is never a needs-action.
- When the lost claim is a cause, a remedy, a decision or the concept's defining scope, it is a
  material evidence gap: record it as a review, below. An application example does not define the
  general concept, so do not narrow the concept to the one example still cited.
- Before restoring a citation, look in existing reviews for an earlier retraction or scope decision.
- If the citations only name the concept, state that evidence limit. Do not invent a definition or
  return an empty body.
- Compare claims under the same subject, environment, definitions and effective time. A newer page is
  not more authoritative for being newer, and repeated reports of one source are one lineage, not
  corroboration.
- Let length follow reusable understanding, not the number of citations. Group evidence by the
  question it answers, not by source or date. Keep conditions and exceptions. Leave case histories in
  their source documents and link them.

Reviews:

- One durable review per concept holds each material disagreement (`kind: conflict`) or evidence
  gap (`kind: evidence-gap`). AGENTS.md § Knowledge reviews governs its metadata. Look for an
  existing one first, in the request's `open_reviews` or, in a session, with `lore wiki reviews`.
  State the claims, their scope and time, the direct sources and what would settle the question.
  Cite direct evidence, never another review, a summary or a concept.
- Do not open one for a difference in wording or a scope the pages already explain.
- A native reply proposes the review as `needs-review`. A standalone session publishes it through
  `lore wiki curate` and captures the context again before drafting. A parallel worker returns the
  proposal to the coordinator and edits no shared page.
- `review_refs` lists each open review in scope whose question the synthesis leaves open. `gap_claims`
  lists the defining claims an evidence-gap review names that the citations still do not support, one
  line each. Publication renders the callouts from both, so never write a callout in `synthesis`.
- An open review marked `correction` is a defect an audit found in the current text, not a question.
  Correct the text, leave the review out of `review_refs` and say nothing about it in the prose: the
  next audit closes it. List it only when the citations cannot settle it.

The `related` body, for `input.related_anchor` (a task without one has no such section):

- **A relation is a claim the evidence supports, never a co-occurrence.** Write nothing rather than
  fill the section. Revise it like the synthesis.
- One line per relation: the link, what the relationship is and the source that supports it.

  ```
  - [Speculative Decoding](speculative-decoding.md) — accelerates decoding by verifying draft tokens; supported by [the evaluation](../documents/decoding-evaluation.md).
  ```

- Link only to pages that exist. Confirm one with `lore resolve NAME` instead of guessing a slug: a
  renamed or merged concept keeps its address. Destinations are relative to the concept page.

## `kind: extract-concepts`

Name the durable concepts this page establishes. Your output is judgment only: `lore queue apply`
writes the concept pages and the origin page's links.

What counts:

- Durable, reusable subjects: technologies, named methods, architectures, patterns, standards,
  organizations, and stable subjects that connect the user's records. The page should be a useful
  destination for later evidence or questions.
- Not transient specifics, generic words, dates or numbers, one-off phrasings, or names whose only
  value is a passing mention.
- Prefer an established broader concept when it faithfully covers the evidence. Do not generalise a
  local finding to make it appear reusable.
- `input.source_type` narrows the candidates ([source types](source-types.md)).
- An empty `concepts` is a valid answer for a page with nothing durable in it.

Names and owners:

- `name` is what the page is CALLED, `synthesis` is what it SAYS. A finding written as a name
  addresses the wrong subject, and later extractions will not find it.
- § Concept convergence of the vault's AGENTS.md says what a name and an alias are, and how a session
  finds a name's owner. Use an owner's canonical title as `name` and keep the source's equivalent
  spelling in `aliases`.
- `input.concept_policy` controls admission. `existing-only` permits only subjects a concept already
  owns: omit the rest instead of naming a broader substitute. `supported-new` also permits a new
  durable subject with direct support.
- A new concept needs a one- or two-sentence `synthesis` grounded in the source, and no owner for its
  name or aliases, other proposals of the same batch included.
- Reuse an owner only when its scope covers the evidence: a lexical match is a candidate, not proof.
  Reuse keeps the owner's accumulated prose, so your `synthesis` does not replace it.
- Leave an uncertain identity out and return the other concepts. Never mint an owner to get past an
  ambiguity.
- `category` is exactly one ID of `input.categories`. Omit it when none fits or the list is absent: an
  invented one is published, and only `lore graph lint` reports it later.

With `input.rss_original`, read each article you select. Where the request does not supply it, use
`lore wiki original DAILY --event EVENT_ID --revision REVISION` with the `revision` at the top of its
listing. Return `rss_evidence: [{"event_id": "...", "revision": "<payload revision>"}]` in that concept.
Every returned concept needs at least one article. Never select from titles alone, and do not copy the
page's `concept_evidence` as fresh judgment.

## Per-kind target formatting

### Work-log synthesis

The input text of a `work-log-synthesis` target holds personal events from several sources, each
prefixed with `[source_id]`. Instead of a plain summary, **group the events by topic/project** across
sources:

```
### Topic Name
- 📅 calendar event *(my-schedule)*
- 💬 slack discussion *(team-slack)*
- 📧 email follow-up *(email-digest)*
```

- Markers: 📅 calendar, 💬 slack, 📧 gmail, 📄 google-drive, 🎫 jira.
- Give each topic one or two sentences of context, with decisions, blockers and next steps. An event
  that spans topics may appear in each.
- Skip trivial notifications (calendar accepts, read receipts, approvals). Keep source links.

### Synthesis narratives

`weekly-*`, `monthly-*`, `quarterly-*` and `annual-*` pages hold several `## ` sections: only the one
matching `target.anchor` is replaced.
