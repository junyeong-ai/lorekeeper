# lk-graph

Deterministic graph analysis and Markdown mutations; no HTTP, LLM, or async runtime.
Follow the root AGENTS.md for shared mutation/journal rules. Live graph mutations
read current Markdown. Prepared SQLite relationship queries belong to `lk-vault`
and CLI discovery, not a second graph authority.

## Addresses, scopes, and scan views (`scan.rs`)

- `GraphConfig` rejects unknown fields and escaping paths. Page addresses retain
  case and punctuation; optional `.md` omission is a resolver key, not a rename.
  A slug is diagnostic/address information, not an inferred semantic alias.
- Filesystem aliases use actual same-file resolution in `build_at`, never slug
  similarity. Escaping/traversal is an error, not an unresolved harmless link.
- Keep three views distinct: scanned existence, configured link sources, and
  analysis pages. Excluded pages can still resolve and be repointed. Scope prefixes
  are folded consistently; do not let an analysis filter hide broken source links.
- Vault scans (`VaultViews::resolve`, `scan_vault_controlled`) read pages with
  `ReadControl::page_text`: under a page-keeping control, a page that keeps its stamp is not
  opened again within the run. A scan states what exists and what links where; whoever
  publishes from it guards the current bytes of the pages it derives from. A reconciliation
  scan may also reuse parsed links and frontmatter at an exact file revision while it lists
  current membership and resolves owners anew.
- A page removed beneath or after its scan invalidates it (`VaultError::PageRemoved`): a write
  derived without that page would miss what it holds once it is back. A page that is there and
  cannot be read retains its address and an explicit `PageReadError`, never an empty-success
  interpretation. Require readable inputs for each claim: topology
  uses analysis pages, checked links use their source scope, and orphan exemptions
  use incoming links from all scanned nonreserved pages. Lint includes that full
  orphan observation. Filename-only normalization previews need no content verdict.
- Hidden directories are skipped except the exact verified evidence archive path:
  an archive is resolvable only through its existing hash validator. It is NOT a
  knowledge node, citation source, connectivity participant, or repoint target.
- `is_resolvable` is broader than `is_knowledge`. Reserved entry/schema guides are valid link
  destinations but not knowledge/source nodes. Declared task boards likewise exist
  as destinations while excluded from graph analysis/source and broken-link scans.
- Standalone broken-link checks inspect the full scanned source universe except
  reserved meta pages/task boards, not only the configured analysis subset.

## Derived navigation and diagnostics

- Markdown remains canonical; SQLite discovery belongs to lk-vault. This crate
  computes live topology and structural checks, without Markdown catalog/map exports
  or a catalog-currency check. Only entry/schema guides are reserved meta pages;
  ordinary `log.md`, `map.md` or `catalog/` addresses are not implicitly generated.
- Citation capture drift carries the shared typed diagnostic through vault/CLI adapters.
  Compare existing complete captures on refusal; counts cover every difference while
  examples are bounded. Preserve absent, unreadable and unresolved states distinctly.
  Diagnostic address digests are not page revisions or evidence authority. Verification
  can keep the citation projection if every graph input revision, resolved existence and
  destination agrees and no page declares retained RSS bindings. Otherwise derive from the
  current scan and validate retained evidence, preserving the same complete diagnostics.
  No raw page/account data, extra scans, automatic retry or reduced currentness scope.
- Community clustering is topology, not taxonomy or semantic equivalence. Preserve
  original destinations; suggestions guide judgment rather than establish relations.
- Exit codes distinguish clean (0), structural violations (1), and execution errors
  (2, taking priority). Error JSON has unavailable checks as null, not reassuring
  zeroes. Destructure check counts exhaustively so new checks cannot disappear.
- Adamic–Adar proposals require configured shared-neighbor evidence within the same
  community and deterministic ordering. Their score is not a meaning judgment.
  Evidence changes, not age decay, drive reevaluation.
- `graph.rs::page_neighbors` returns direct incoming/outgoing links. CLI discovery
  applies declared direction/type/scope before pagination; facets describe the
  pre-filter scope. Direct links do not establish causation.

## Incremental semantic maintenance (`audit.rs`)

- Screened audit discovery keeps immutable candidate states and bounded decision packets
  (extraction screening keys decisions per candidate instead; see cli-extraction.md).
  Global planning uses complete compact inventories; selected boundaries capture cards
  and exact bytes. A decision binds the subject's address and authored revision, and
  the candidate's verified owner, public address, authored revision, matched query
  semantics and scoped reviews. The packet also lists the recipe's other queries as
  context; they, subject evidence, direct links and subject reviews stay outside every
  key, so a new citation or an added query keeps recorded decisions; re-recorded queries for an
  unchanged subject keep the screening state. Unknown candidates
  prevent assessment; a deferred candidate is admitted for reading like an inspected one. Excluding discovery context never excludes mandatory
  evidence or direct links; excluded candidate bytes remain publication guards.
  Evidence-associated card reviews bind identity and input guards without becoming
  assessment subject reviews.
  Every recipe screens: a recipe with no recorded screening state is the default plan,
  whose candidates are all undecided.
  Callers guard current processing actions separately from capacity-only admission.
  Retention roots are current discovery, latest assessment and retained Work states;
  states directly retain their packet rows. Reassessment tokens guard concurrency,
  not predecessor retention. Prune expired unreferenced artifacts by typed creation
  time under workflow/mutation claims, guarding the captured audit and Work roots.

- Audit candidates explicitly distinguish concepts from declared source documents
  under the configured wiki documents collection, including nested addresses.
  Concept evidence retains the shared backlink authority and existing input identity.
  A document's own page is its subject input, never a fabricated self-citation;
  direct concept/document links are context read at their current revision, not
  inferred evidence or a transitive audit. Scoped reviews retain explicit evidence for either kind.
  Receipts describe completed reads, never factual confidence or original/provider
  evidence that was not actually read. Aggregate and per-kind counts retain this scope.
- An assessment has two identities. Its read identity (`input_revision`,
  `concept-audit-v3`/`document-audit-v2`) binds every page it reads at its revision,
  context included, and the discovery state; recording, manual or native, refuses when it
  changed, so a verdict is never stored for a scope other than the one it read. Its
  currency key (`currency_revision`, `concept-audit-currency-v1`/`document-audit-currency-v1`)
  binds what the audit owns: the subject, its citations, its scoped reviews, each direct
  link with the verified owner it resolves to, its discovery queries and the read-scope
  constants. The receipt store keeps the key per subject (`currency`); a receipt is current
  only while its recorded key matches, so an edit to a linked or matched page leaves it
  current while a retargeted alias makes it due, and a receipt without a key is due.
- An audit's read scope is bounded by fixed policy constants, not the execution profile.
  Each query's discovery roster holds its identity matches and the first
  `AUDIT_CANDIDATES_PER_QUERY` other owners in search order (the synthesis roster's
  traversal with its own bound; card capture uses the same `Ranked` recipe); only that
  roster is screened. `RankedRoster` forms it by verified owner as that recipe does: a
  rostered owner keeps every query any of its spellings matched, and planning, packet
  capture and screening publication read the same owner rows. The subject, its citations, its direct links and the first
  `AUDIT_CONTEXT_PAGES` selected owners in roster order that are not already a citation
  or direct link are read in full; other selected owners are `context_cards` (address and
  title), never read and never evidence. `AuditCandidate.scope` states these counts and,
  for a subject with discovery, its `screening` bounds; recording stores it per subject in
  the receipt store's `scopes`. Searching
  uncited pages for contradictions or missing citations is outside this receipt.
- `graph.audit.subjects` names the kinds automatic plans, pending order and corpus
  coverage include; concepts by default. Coverage is `reviewed_current` of `total`
  over those kinds. Other kinds are counted in `excluded_by_kind` without deriving
  their inputs. They keep their receipts and recorded discovery and stay auditable as
  exact selections; a named subject of an excluded kind never enters corpus counts.
  `graph.audit.min_sources` narrows required corpus coverage to concepts with at least
  that many distinct citing pages from the backlink authority; documents and exact
  selections are always required. Unrequired concepts are counted in
  `below_min_sources`, outside `total`, and planned after every required subject: the
  class rotation takes the other class's required subject before its own unrequired one.
  `coverage` derives inputs only for receipt holders and equals an automatic plan's.
  `coverage_with_readiness` derives a fresh corpus capture for the readiness check and
  stops at coverage counts before batch ordering and input measurement.
- Check unreadable potential subjects of an included kind before filtering on parsed
  `type`; an unknown format cannot shrink corpus coverage. Exact selections require
  their own subjects and reached subject context, without newly requiring unrelated
  concept bodies.
- Exact selected planning evaluates only selected discovery recipes;
  `coverage_scope` distinguishes selection counts from complete corpus accounting.
  Assessment recording and batch verification derive only their own subjects, so another
  subject that cannot be derived never refuses them, while reads they share (vault existence,
  the review inventory, lexical discovery over the knowledge inventory, the RSS originals of
  pages citing their subjects) still can; corpus
  coverage is aggregated by `coverage`. A page the scan could not read keeps what is recorded
  for it. Recording discards the retained state (assessment, discovery, screening, scope,
  currency, pending order) of an address its scan holds no subject at only as that entry is
  now: an absent entry, or a regular file read afresh as no subject (under a guard on those
  bytes), loses it; anything else (a page that reads as a subject, an unreadable page, a link
  or other entry, an address that no longer resolves) keeps it and guards nothing, so it never
  refuses an unrelated recording. Recording keeps pending first-discovery order without deriving: recorded subjects
  leave it, and subjects of the automatic kinds without a receipt join it in path order where
  first seen, while one whose assessed inputs changed joins it when native admission journals
  the plan that derived it. Reuse prepared lexical discovery only after verifying its
  complete live knowledge inventory and exact file bytes. Missing or stale captures
  use the same complete live matcher without preparing or mutating navigation.
- Rotate changed and first-time work. Inside each class `AuditPriority` plans by typed
  risk, compared in this order: the most severe unsettled scoped review (missing,
  invalid, needs-reassessment, open), a receipt that recorded a follow-up, distinct
  citing pages from the backlink authority, then discovery recorded for the exact
  subject revision. Pending first-discovery order only breaks ties. Text, titles and
  name patterns never enter the order, and a priority ranks work, not truth.
  A bounded batch never grows into a full-corpus audit; lower-risk subjects can wait
  indefinitely, so plans report coverage instead of promising it.
  Native admission journals pending order before external discovery or assessment,
  under the writer claim with exact selected-input and readiness guards; that order
  breaks only equal priorities, so a riskier subject can still precede one whose
  discovery is already paid. It creates
  no assessment receipt and does not advance a class turn; planning stays read-only.
  Native admission can defer unavailable subjects through a readiness callback;
  preserve complete coverage counts and pending order, and do not consume a class
  turn or create a receipt merely because a subject is deferred.
  Evaluate admission readiness only along the planned prefix needed to fill
  the batch. Read-only availability plans retain their complete checked scope.
  Input measurement reads each dependency again: one a writer edited or removed since
  derivation, an RSS origin included, is `AuditInputChanged`, and admission leaves that
  subject for a later plan. An exact selection's measurement names the subject that read
  it (`AuditSubjectInputChanged`) so its caller defers only that subject. An immutable
  capture a scoped review cites (a Markdown archive or a retained RSS payload) that is
  missing or differs is an integrity error in measurement and in guards, never drift.
  Recording, admission, discovery and screening publish with `?`, so a guard conflict stays
  `GraphError::Vault(MutationConflict)`, and an assessment whose subject or inputs changed
  since it was read, or a discovery recording whose subject changed since its request, is
  `AuditSubjectInputChanged`.
  Whole-input library planning defers individually oversized inputs without consuming
  a class turn, allowing later fitting work. Partitioned CLI/native planning admits
  them in planned order and preserves the measured oversized status. Recording requires exact
  completed-work proof for each exempted subject in the same guarded publication plan;
  ordinary subjects retain their combined whole-input bound. Final verification reads
  canonical assessments against current semantic dependencies, independent of disposable
  Work or current admission limits. Changed assessments remain pending while current peers
  retain completion; unreadable or invalid state remains an error.
  Exact selections retain their complete requested scope. An address at which the scan holds
  no subject is `AuditSubjectRemoved` wherever a selection, discovery, screening or assessment
  names it; batch resolution and verification answer every slot from one derivation, a removed
  one as none (`AuditVerification::removed`). A selected subject whose reread differs from the scan is
  `AuditSubjectInputChanged`. An empty selection names the corpus, so a caller whose
  selection emptied plans `AuditPlan::empty_selection`.
  Selected readiness planning preserves that coverage accounting while measuring only
  ready candidates; it never persists a subset-local pending order or expands the batch.
- Scope reviews by their declared subjects, the subject's `knowledge_review` pointer,
  and prior receipt review paths. Omitting result review paths cannot bypass a missing,
  invalid or stale scoped review. Valid open findings remain durable follow-up through
  the reviews it names.
  Bind authored review/evidence revisions and guard exact read bytes when recording.
  Read/count verified prior evidence only when current evidence differs or is missing;
  an identical archive or bookkeeping-only change does not reopen semantic work.
  Resolve review subject aliases through the shared verified page owner; retain authored
  addresses and keep hard-link entries distinct from symlink aliases.
  A fresh review inventory may be borrowed within one capture; evaluate only scoped
  reviews and retain fresh byte guards. Controlled reads propagate cancellation,
  including cached lookups, instead of classifying it as invalid or missing input.
- A recording may publish new reviews beside its assessments (`AuditResults.reviews`): each is
  a valid open review, every subject it names is a follow-up the same recording records
  (`validate_review_publications`), it rests only on pages each of those assessments read
  (`AuditCandidate::read_pages`, the set input readiness checks, under any spelling of their
  files) that are not concepts, a concept subject citing nothing also on its own page, which
  the review then pins, or on RSS events their subjects cite (`check_review_evidence`), and it
  publishes in the same journal at its address or, while that is taken, the first vacant
  address its title numbers that no step of the journal reaches (`plan_review_publications`),
  where these checks judge it. One whose page, directory or links cannot publish, or that cites
  nothing, refuses the recording as `ReviewRefused`; curation's own evidence checks keep their
  errors.
  The assessment's read identity, and the scope its completed Work guard compares, stay what it read;
  validation, the stored reviews and the currency key read each such review as a capture reads
  it once published (`published_review_dependencies`), so the receipt is current against it.
- An assessment names the open scoped reviews it rests on (`review_refs`) and resolves each of
  the audits' own it does not, an open review still exactly as an audit published it
  (`lk_vault::ReviewPublisher::Audit`), including one whose evidence changed since
  (`check_review_settlement`). Its recording resolves them in the same journal in place of the
  capture's pins of them (`lk_vault::plan_review_resolution`), and reads them resolved for the
  currency key, so the resolution leaves the subject current. Any other open review is its
  author's to close.
- Audit completion follows native merge receipts from the same workflow to a currently
  assessed survivor. Merge receipts join the page mutation journal and retain only
  the latest merging workflow. A correlation ID never authorizes a lease bypass.
  Only concept slots can follow those merges; a document requires a current assessed
  document at its exact selected address.

## Concept names and diagnostics (`concept_lint.rs`)

Names are declared title and aliases (file-stem fallback when title is missing),
not an additional implicit filename alias. Duplicate declared names report ambiguity;
they never authorize an automatic merge. A malformed frontmatter page retains its
file address for address-only diagnostics, not invented parsed metadata/body.

An empty category configuration disables that check; missing/null/empty category is
uncategorized, while a present invalidly typed value remains diagnosable. Conflict
callouts are fence-aware informational content. Durable open/resolved judgments
belong to exploration reviews, not a machine-persisted callout inferred by location.

## Repointing and merging (`normalize.rs`, `merge.rs`)

- Choose normalization candidates in analysis scope, but rewrite affected links
  throughout the vault. A merge must find all supported address spellings, retain
  labels/anchors, and fold declared title/aliases without copying prose blindly.
- Merge endpoints are exact collection-relative addresses, preserving nesting,
  case and punctuation. Publication requires both full file revisions from the
  caller's reads; a preview exposes revisions but does not establish equivalence.
- Related prose is authored content too: refuse merging it unless explicitly forced.
  Force does not bypass unreadable metadata or immutable evidence protection.
  A dry run previews without writes and requires readable whole-vault incoming-link
  inputs; unknown links cannot become an empty rewrite list. Backlink reconciliation
  follows publication.
- Repoint validated RSS event bindings with their typed addresses/original guards;
  changing visible links alone must not leave stale provenance declarations.

## Backlinks and synthesis requests (`backlinks.rs`)

- Reconciliation and concept lints accept declared concepts and untyped legacy pages
  in the concepts collection; explicit other types are excluded. Exact evidence capture
  and resynthesis require declared concepts. Use the shared frontmatter role predicates.
  Preserve legacy bookkeeping/adoption, but report/skip an unchanged legacy target when
  it needs new typed synthesis; never infer its type or record an unanswerable promise.
- This is the sole derivation of Sources, `source_count`, and synthesis input.
  Derive citations from actual eligible source body links with exact authored
  revisions. Update the three together; unreadable sources forbid publication.
  A page missing its Sources heading still records count and input; the heading is
  not invented, and lint reports it.
  `graph backlinks-sync` plans from its scan's texts: it scans through a page-keeping
  `ReadControl`, and the planner reads concept and source pages with `page_text`. The
  plan guards the current bytes of every page it derives from, so kept texts never
  decide what publishes. Reads shared with audit read afresh.
  Symlink spellings share one verified source owner; hard-link entries remain distinct.
  Concept target spellings share evidence by verified owner without changing link
  occurrences or declared RSS selections; hard-link targets remain distinct.
  Refuse differing alias-relative citation contexts rather than choosing or unioning them.
  Report discarded anchor sections rather than pretending their evidence remained.
- An RSS capture that is gone or altered (`RetainedCaptureChanged`) holds the concepts whose
  bindings name it on a page citing them (`EvidenceHold`): an event payload holds the concept
  selecting it, a historical manifest the concepts bound through it, and the page's declared
  manifest every concept the page binds, the page then contributing no RSS citations. Every
  other concept, one the page only links included, derives as before, and reconciliation
  guards the originals of the bindings it publishes from (`guard_rss_evidence_holding`), so a
  scoped derivation reaches the same holds as a full one. Other I/O on originals proves
  neither and stays an error. A held concept is not one without evidence: reconciliation leaves it as recorded
  (`held`) and does not guard the lost originals, resynthesis and exact audit selections
  refuse it (`EvidenceHeld`), a batch slot naming it resolves `BatchSubject::Held` (its
  verification lists it `held`) without failing its peers, corpus plans and coverage leave
  it out of every count while it keeps or first takes its pending position, synthesis inputs
  report it unavailable, and the citation projection does not capture it (its identity
  covers the holds). A review whose RSS evidence is bound to a lost original is `held`, not invalid: the
  subjects it scopes are held the same way (`EvidenceHeld`), its evidence is not judged
  against its report, and coverage holds a subject without a receipt through the held
  reviews declaring it, as its plan's scoped reviews would.
- Generated Sources is a bounded, stable discovery instruction; complete citations
  live in the rebuildable prepared SQLite view. Migrate only exact legacy generated
  lists recognized by `lk-core::concept_sources`; retain/report custom Sources
  prose. Compact/custom bodies have no prior complete set: added/removed deltas are
  null, never invented empty lists. Merge uses the same ownership classifier.
  `source_revision` remains exact: the one-time body migration reopens affected audit
  receipts, preserving judgments and evidence guards rather than relabeling them.
- Sources are managed non-concept content, excluding entry/schema guides and task boards. Do not
  revive a frontmatter `sources` array as authority. Validated RSS event dependencies
  contribute selected event digests; `source_count` still counts origin pages.
- Authored concepts with substantive prose but no input may be adopted. Headings
  and callout-only content do not qualify; defer/report multi-citation adoption
  when required instead of silently manufacturing a completed input.
  Classify actual Markdown blocks: ordinary quotations and literal code are authored
  content, while callouts require their explicit marker in that quote's scope.
- An empty citation set creates no new synthesis request. Preserve an answered
  input/done pair. Withdraw only an unanswered input whose evidence became empty;
  Skip or a missing anchor is not permission to erase an answer.
- Explicit resynthesis requires an exact readable concept, nonempty valid citations,
  and real owned anchors. CLI journals request and typed task under vault→queue
  lock order, reusing matching current work and preserving body. Dry run is inert;
  historical task regeneration is a separate retained-task contract.

## Citation retraction (`lk-cli/commands/graph/retract_citation.rs`)

A normal retraction removes an explicitly generated standalone concept citation,
with exact source/concept revisions. Refuse mixed authored prose, ambiguity, pending
overlapping tasks, or unpublished results. Archive old evidence and use the existing
transaction/journal; do not directly edit concept markers or run incidental backlink
writes. Preview does not recover journals.

For typed RSS pair retraction, `GeneratedOnly` removes only selected generated
occurrences/declarations. The last pair may remove a generated link; authored prose
still provides page-level evidence. Ordinary whole-link removal remains strict and
must not be weakened to accommodate a partial pair operation.
