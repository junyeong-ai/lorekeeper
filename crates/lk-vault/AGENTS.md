# lk-vault

Vault page I/O, templates, evidence stores and read/navigation views. Markdown is
canonical; SQLite navigation is derived.

## Pages, sections and templates

- `writer.rs`: sync writes delegate to `lk_core::fs::write_atomic`; async writes
  use `spawn_blocking` around the same durable primitive. Never write final paths
  directly or introduce a second atomic implementation.
- `lk_core::frontmatter::parse_page`: parse frontmatter only at standalone first-line/closing `---`
  delimiters (BOM/CRLF supported). `VaultPage.original` retains exact input for
  optimistic guards; never reconstruct it from parsed fields.
- `VaultStore::read_frontmatter` projects metadata without validating the body. Use it
  for name/address inventories; publication still reads and guards the complete page.
- `section.rs`: section reads/replacements use root-level CommonMark H2 boundaries,
  excluding frontmatter, nested blocks, code and HTML. Only exact ATX headings are
  owned anchors; duplicates refuse reads/replacement. Preserve surrounding bytes.
  Read with `resolve_section` across locales, preferring nonblank when both exist;
  legitimate blank remains present. Write current locale headings only.
  Semantic bodies use `replace_section_checked`, including cached and grounding prose;
  checked replacement preserves all page boundaries or refuses the write. Newly
  generated bodies publish through `replace_generated_sections`, which also refuses one
  when a link or footnote in it resolves through a definition elsewhere on the page all of
  them are placed in.
- Frontmatter setters stay within the real block: `set_frontmatter_field` changes
  a top-level key; `set_llm_input` changes a child of block-style `llm_inputs`;
  `record_llm_input` may establish that mapping. Missing placement returns `None`,
  never appends markers to body. Callers serialize values and handle failure.
  `record_generated_sections` records under `llm_inputs.generated_sections` the digest of
  each section body a Lore writer just wrote; `generated_sections` reads it. A body is
  Lore's only while its digest matches, so the record never vouches for an author's edit; a
  writer that cannot record leaves its body unrecorded, which readers treat as authored.
- Read `continuation_span` before changing setters: deeper indentation belongs to
  an entry; siblings end it; blank lines don't belong/end; comments belong to the
  following entry except inside per-line-tracked block scalars (including `- |`).
  Infer child indentation from the first real child, not a comment.
- `template.rs`/`templates/`: daily children extend `_daily_base` and override only
  source-specific blocks. Partials aren't page defaults. Concept entries already
  include bullets: emit `{{ c }}`, not `- {{ c }}`. LLM-derived YAML strings use JSON
  serialization. Only NotFound means no user override; parse/I/O errors propagate.
  Keep the exhaustive daily-template render contract test when adding a child.
  Scalar titles/authors use `markdown_text`; source bodies use `markdown_fragment`,
  source links `markdown_link`. Fragment rendering owns heading containment,
  reference/footnote isolation and code closure without changing event identity.
  EOF-terminated raw HTML displays as literal `html` code; balanced HTML stays markup.
  Templates own generated separators; rendering never collapses whitespace across
  injected source, semantic bodies or frontmatter.
  Render recipes bind actual loaded template sources and observed missing lookups,
  including cached and dynamic dependencies. Never substitute a later loader read
  for a missing input observed during rendering. Conflicting observations refuse.

## Publication and paths (`mutation.rs`, `address.rs`, `review.rs`)

- Cooperating writers acquire `MutationSession`, recover pending work, then derive
  and publish one guarded `MutationPlan`. Preflight every expected file; persist
  full before/after steps before edits. Recovery accepts expected states only and
  preserves conflicts. Lock order is mutation session before narrower queue locks.
  A session's `with_precondition` check runs under the lock before each plan is
  journaled; `PublicationRefused` publishes nothing. A holder writing outside the
  journal runs the same check with `validate` immediately before that write.
  Every guard names what it pins (`MutationPlan::require(path, bytes, Pin)`): `Pin::Editable`
  a file a writer may change (a page, a queue file, Lore state rewritten in place), whose
  difference in preflight is a writer's `MutationConflict`, while journal replay meets the
  same difference as an I/O fault that keeps the pending journal for reconciliation (a
  native run pauses, never treating it as drift); `Pin::Retained` a capture its store never
  rewrites while the plan depends on it (an archive, an RSS manifest or payload, a retained
  input, a screening packet or sealed roster, an audit screening state or packet, a Work's
  manifest, observations, seal and publication receipts), whose difference or absence in
  preflight or recovery is the integrity failure `RetainedCaptureChanged`. A read of an RSS
  manifest or payload reports one that is gone, not a regular file, or whose bytes fail the
  identity naming it as the same failure (`rss_original::read_capture_controlled`), so a
  reader tells lost evidence from an unreadable page by type; comparing a capture with
  metadata a caller supplies stays the caller's error. A capture that
  collects bytes for later guards keeps each entry's pin with it (`Pinned`), so whoever
  guards them cannot choose another; the file a plan itself writes stays editable, while an
  exact retry that keeps a retained artifact's bytes (an observation, a seal, a final result)
  pins it retained.
- `MutationClaim` acquires the same writer boundary without reading or recovering
  journals. Installation uses it for settlement inspection and replacement; it is
  not a publication session and must be released before schema publication.
  `into_session` recovers under the same held claim without an unlock gap.
  Its Unix borrowed `AsFd` permits explicit foreground inheritance; retain that
  descriptor until the protected command exits. It grants no recovery or publication.
  Only `VaultError::MutationBusy` denotes contention; other lock I/O stays fatal.
- Preflight rejects conflicting publication addresses resolving to one file entry,
  including absent case/Unicode aliases and missing descendants under directory aliases.
  Missing names use disposable directory-only probes beneath their existing parent;
  cleanup must finish before journaling. No string folding establishes identity.
  Pure repeated read guards
  and explicit spelling renames remain valid; hard links are distinct entries.
  After a retained guard is evaluated, later owned steps must preserve it.
- Persist plan once; progress receipts bind its revision. Remove/sync plan before
  clearing progress to avoid replaying earlier steps over later same-file state.
  Checkpoint each file transition; pure read assertions advance only in memory and
  are rechecked from the last durable checkpoint during recovery.
  Journal private data and durable directory creation use shared primitives.
- Reads use `page_path`, writes `writable_page_path`. Ancestors must resolve inside
  the vault; internal directory aliases are supported, leaf symlinks refused for
  publication. Hard-link entries are distinct owners, not case-only aliases.
  These checks do not freeze external editors/symlink replacement.
- `IngestLog` propagates real I/O errors, treats NotFound as empty, warns/skips
  malformed history lines. `find_last_collection` counts successful empty/Skipped
  observations, not Failed. Retention must preserve that latest collected line.
  Persist the adapter's typed observation separately from publication status; absent
  legacy observations remain unknown. Preserve the latest attempt as current state too.

## Reviews and authored evidence (`review.rs`)

- `knowledge.rs` validates guarded metadata/review curation as one plan, archives prior
  authored states and validates evidence against proposed final pages. Preview validates
  publication addresses without changing pages or journals; it removes namespace probes.
  Category changes use configured IDs; omitted values keep state, null clears category,
  and an explicit empty tags list clears tags. Tags describe the concept, not all its sources.
  Retired concepts keep addresses and evidence; normal discovery excludes them. Curation
  never owns synthesis/related/source sections or completion markers.
- New reviews publish through `plan_review_publications`: one curation plan for a batch, each
  at its chosen address (a title names one through `review_address`) or, while that is taken,
  the first vacant of its title's address and that address numbered from 2, in the same
  directory, never onto an entry another of the batch or a step of the journal it publishes in
  (`around`) reaches, judged as preflight judges addresses (`PlannedEntries`: one entry under any
  spelling, a file/directory overlap), and at its collection address, through real directories
  below the collection only, as the review inventory reads it. A page or planned entry at or
  below one number takes only that number and one above the directory refuses the review, so
  the numbering needs no bound; a title's stem leaves room for the widest number inside the
  filename bound. Its cited evidence is pinned as it reads at planning, and it links no concept,
  which would make it that concept's citation. A review whose page, directory or links cannot
  publish, or that cites nothing, is `ReviewRefused`; curation's own evidence checks keep their errors. A curation that
  only adds pages outside the concepts collection reads no concept vocabulary. `evaluate_review_publication` reports such a
  page before it exists, so a caller judges it exactly as a capture reads it once published.
- Reviews are authored explorations: effective state is invalid on errors, held when RSS
  evidence it cites is bound to an original that is gone or altered (`EvidenceHold`, typed
  from `RetainedCaptureChanged`, never from error text), needs reassessment on changed
  evidence, otherwise authored status. Open isn't invalid.
  Evidence pins the current assessment, not a union of all historical revisions.
  An audit's own resolution, still exactly as it wrote it, stays resolved when its
  evidence changes because the audit judges its subject afresh. Held evidence still
  holds the review.
- Automation's reviews are known only by a `publication_digest` the page still matches:
  a synthesis's also records `judged_input_digest`, an audit's never does
  (`ReviewPublisher`). Automation resolves only an audit's own open review, archiving its
  prior revision as any review rewrite does (`plan_review_resolution`).
  Associate subjects/evidence by verified page owners while preserving declared
  addresses. Symlink aliases share a review scope; hard-link entries remain distinct.
  Recover typed subjects from the same metadata even when other review fields are
  invalid; discovery and audit share that scope without accepting the assessment.
  Review metadata is a mapping with named fields, never a positional array.
  A review cannot pin a concept its body links when that evidence's verified owner is a
  declared concept in the concepts collection: the link makes the review that concept's
  synthesis input, so each synthesis would invalidate the pin. Evidence archive copies
  and concept-typed pages elsewhere are never synthesized from citations.
- RSS review evidence is an event selector with its immutable payload revision, as
  synthesis cites it. It is current while its origin page binds the event to a subject
  (`RssEvidenceCapture`), changed once no subject binding remains, and its retained payload
  in the original store is its archive. Curation guards the origin page with the manifests
  and payload that proved the binding, and archives nothing; a loaded citation lists those
  files with their pins (`RssCitationInput::pins`: the origin editable, the manifests and
  payload retained) for a capture that guards them later; a removed origin's retained
  payload stands in only for a pin the review already recorded, because the payload proves
  the event, not its binding. Loading a citation whose origin page is gone or no longer
  binds the concept to that event is `VaultError::RssOriginChanged`, an edit of an editable
  page; a manifest or payload that is gone or altered is `VaultError::RetainedCaptureChanged`.
  The citation's payload (by its revision) and the origin's declared manifest are verified
  before its bindings, so an
  unbound or removed origin never masks a lost capture. A retained payload counts only
  as the selected event's canonical bytes. Evidence identity is the path with its selected event; one
  review cites an origin either as a page or by its events, never both, because review
  reports name evidence by path. Audit supplies the payload as the review's archived input.
- A review may declare `kind` (`conflict`, `evidence-gap`); undeclared reviews stay valid.
  An open review naming a concept is in its synthesis scope; a synthesis that leaves its
  question open references it, and the CLI renders the callout (with the defining claims
  for an evidence gap) and records the reference and the review's revision on the concept. A typed review may record
  `judged_citation_digest`, the subject's 32-digit citation digest it was judged against;
  an untyped review or another form is invalid.
- Before reassessment archive the review itself; read changed evidence and record a
  dated judgment, preserving archive paths/revisions. Explicitly replace current
  evidence after review. Never retag stale prose, delete history or count a review
  archive as independent corroboration.
- `.lorekeeper/evidence/<revision>.md` keeps the first exact source snapshot for an
  authored revision, verifies hash on read and never overwrites. Missing current
  source is not an integrity failure if its recorded archive verifies. URL or
  citation counts don't establish independence.

## Read surfaces

- `context.rs`: return explicit links, graph evidence, source-declared relations and
  scoped reviews from one prepared SQLite transaction. Preserve each authority and
  distinguish unavailable capture from an available empty set. Pagination bounds
  each group independently; a shared offset never establishes a semantic relation.
- `search.rs`: exact identity, whole-name spacing candidates and contiguous visible
  phrases precede scattered terms, then weakest field/source count/exact path. Retrieval
  folding never changes identity. `--phrase` and block-bounded `--spacing` are explicit;
  raw body matching rejects them. Tags and authored knowledge lifecycle filter separately
  from source lifecycle. Review subjects are scoped assessments, not citations. Summary means opening statement, not whole synthesis.
  Default scope concepts/documents/explorations; source scope adds managed pages,
  never task boards. Concept vocabulary honors declared non-concept types, retaining
  untyped legacy concepts. Build that vocabulary from headers; full discovery still
  reads and validates complete bodies. A capture lists the knowledge collections once
  (`search::CollectionFiles`) and builds its vocabulary from that listing's concept
  collection before traversing the same files. A run's supervising `ReadControl` may supply
  a body an earlier read returned while the file keeps its device, inode, size, mtime and
  ctime, never one changed within the settling window before that read (`read.rs`). A native
  run shares those bytes with its supervised refresh child for one owned workflow turn.
  The store starts empty on acquisition and is discarded at release, including between
  campaign batches. An independent standalone command starts empty. A write that leaves
  all five fields unchanged (a filesystem without reliable timestamps, a store through a
  shared mapping whose page was already dirty) can stay invisible to an eligible read
  until the next turn or standalone command reads the file afresh:
  `kept_page` for discovery traversals, `page_text` for vault scans, the review inventory,
  work selection and backlink planning, `kept_file_bytes` for other files selection reads,
  such as pending queue files. A whole read is held only for a file the control keeps: its stamp, taken before the
  read, is settled and its length fits the budget. Otherwise
  `kept_page_text`/`kept_file_bytes` read nothing, so the vocabulary reads
  only that page's header and queue files are decoded incrementally. The vocabulary reads
  each page it keeps whole, so the traversal does not open it again; a body that is not
  UTF-8 still never fails the vocabulary, which then reads only its header. A locally
  retained text keeps the page a traversal parsed from it, including the match projection
  (`read::PageText`). A later traversal in that process reuses the parsed page at the
  same address and collection. A supervised refresh's search traversals receive bytes
  and parse the page for each use. Page texts and other files keep separate byte
  budgets that refuse admission rather than evicting, so large queue files never displace
  pages; capture matching batches bound the pages held in flight by count and bytes. Matched
  rereads, recorded evidence and publication guards always read current bytes. Vocabulary
  metrics count the bytes it consumed: the header/probe without buffered read-ahead, or the
  whole page it read for reuse. Resolve aliases across scope before metadata filtering;
  ambiguity doesn't expand. Declared names match phrases, other queries every term.
  Search and brief enumerate the shared verified Markdown owners per collection:
  contained leaf aliases remain readable, duplicate aliases share an owner, and hard links
  stay distinct. A nested directory alias is redundant only if its canonical directory was
  fully scanned directly in that same collection; otherwise refuse incomplete results.
  Review inventory uses the same owners. Scanned addresses do not enumerate recursively
  spellable directory-alias paths; publication still verifies each requested address.
- Matching/excerpts share CommonMark visible-text projection: formatting/soft breaks
  preserve phrases; blocks/list items/table cells separate; link destinations and
  markup are excluded. Raw HTML contributes parsed text with the same block boundaries;
  scripts, styles, head metadata, templates and embedded-content fallback containers
  (`noscript`, `iframe`, `noembed`, `noframes`) do not contribute text. Form choices
  and legends remain separate text blocks; this projection does not evaluate CSS.
- Excerpt locations use the selected visible block's original parser range from one
  complete document parse. Section slices lose global references; equal text does not
  identify an occurrence. HTML DOM text without a source map has no inferred locator.
- Full text, summary rank and opening previews share that complete parse. HTML openings
  require an independent H2 boundary and complete Markdown blocks before later raw HTML.
  A generated DOM boundary marker verifies closed preambles; it never maps HTML text to
  source positions. Unproven openings are unavailable; whole visible HTML stays searchable.
  ASCII-alphanumeric term edges require boundaries, CJK allows attached particles.
- Semantic retrieval excludes only exact generator-owned compact Sources sections on
  concept pages. Custom Sources, legacy citation lists and other page roles retain
  their text. Live matching, indexed text, openings, excerpts and discovery cards share
  this projection; original bytes and document section locators remain authoritative.
- Live, indexed and card discovery evaluate their queries through one `BatchMatcher`
  (`search/batch.rs`): patterns compile once per batch and each projected field is scanned
  once for every term. Its ranks, order, query revisions and input hashes equal single-query
  `search::match_query`, the reference its differential tests compare. The forms a match needs
  beyond the projection (names, whitespace-compacted lines, stems) are built inside one page's
  match and dropped with it; a page the control retains keeps only the folded summary and text.
- Browse filters/facets/pagination have distinct counts: facets before metadata/date
  filters, total after, pagination last. Each facet pages distinct values in exact-value
  order, independently of hit pagination. Search previews at most 3 scoped reviews;
  captured context reads only the selected review rows, with complete inventory counts.
  Created-date sort is browse-only, exact-path
  ties, unknown dates last/excluded by bounds; authored date isn't collection time.
- `document.rs`: CommonMark outline/section IDs pin full file revision; duplicate
  headings stay distinct, selected sections include nested children. Character
  pagination uses Unicode scalars. Later reads must check the returned revision.
- `links.rs`/`indexed_links.rs`: explicit occurrences in source order including
  repeats, physical lines including frontmatter. Live target filters use lexical
  addresses/verified filesystem aliases, not names; missing links remain visible.
  Prepared links use captured lexical addresses only. Context ≤400 Unicode chars
  with truncation flag; do not clip destination/label into a different address.
- `neighbors.rs`: deduplicate captured one-hop pages before direction/type/lifecycle
  filters and pagination. Missing/self links remain occurrences, not neighboring pages.
  Query only the pinned SQLite capture; never infer filesystem aliases or semantic support.
- `provenance.rs`: resolve exact typed repository/provider namespace and document identities, never
  title/URL/alias guesses. Duplicate/missing owners stay ambiguous/unresolved;
  verified symlink spellings share an owner, hard links don't. Revision covers the
  collection/query, including added owners and malformed/legacy coverage counts.
  Captured queries count and order scalar row keys before decoding selected metadata,
  relation fields and issues. Exact totals still examine matching keys; a small
  output limit does not bound that SQL work.
  This read-only view creates no graph edge or semantic current-truth judgment.
- `brief.rs`: day membership comes from that day's pages, not concept.updated.
  Learned concepts carry opening lines, revisited names only; resolver metadata
  verifies real addresses without reading every concept body.

Discovery query fingerprints derive from the effective live/indexed matcher plans,
including resolved spellings and the knowledge-text policy. Card capture returns the same fingerprints and shares
preferred public-address selection. These local identities do not alter legacy
capture serialization or replace full candidate-byte publication guards.

A capture recipe states its roster (`discovery.rs` `DiscoveryRoster`). `Complete` keeps
every match; `Ranked` keeps each query's best matches in the shared search order plus
every identity match. The recipe's subject owner is never a candidate and takes no
place. Rank decides membership only: it enters no card, revision or key. A rostered
owner lists every query it matched, so its card depends only on that page and the
recipe. Per-query matched/rostered counts disclose what a ranked roster left unexamined.
Cards and guard bytes exist only for roster members; `discover_queries` stays complete.
A card's serialized form enters its candidate key and the screening records that retain it,
so a field added to a card or its review counts is omitted at its empty value: existing
cards keep their bytes and recorded decisions their keys.

## Navigation (`search_index.rs`, `navigation.rs`)

- `prepare_search` atomically commits a reconstructible FTS5 snapshot; failed reads
  preserve old snapshot. Explicit `--snapshot` pins captured corpus/config/paths/full
  revisions; default search is live. External edits aren't frozen during capture.
  Scope facets and bounded SQLite planner statistics are prepared in that transaction;
  read-only queries never optimize or refresh the capture. The database uses write-ahead
  logging: readers hold one transaction across verification and traversal, and a
  scheduled refresh must commit beside them rather than fail on their lock. Converting an
  older rollback-journal index still needs the database alone; that and any other busy
  index is `VaultError::is_search_index_busy`, which refresh reports like a changed capture
  (retry later, previous snapshot kept). Every read-only open goes through
  `search_index::open_read_only`: when SQLite cannot create the WAL sidecars
  (`READONLY_DIRECTORY`, or `CANTOPEN` on a read-only mount or Windows) and neither a
  `-wal` nor a `-journal` file exists, the main database holds every commit and is read
  `immutable=1`. A leftover log, a hot journal (`READONLY_ROLLBACK`/`READONLY_RECOVERY`)
  and any other failure keep their error. Immutable reading takes no locks, so it assumes
  no concurrent writer refreshes the same index through another, writable mount.
  Final graph verification may supply file revisions and verified page owners for
  overlapping search inputs. Enumerate the complete graph and search inventories again,
  check owners and revalidate every file; never reuse an earlier phase's revisions without
  that check. Refresh reads its capture, search inventory and verification through one
  page-keeping control. A supervised refresh consults the runner's turn store and rechecks
  the complete stamp after receiving a hit. A standalone refresh keeps its own reads.
  Exact graph bytes, membership and resolutions can
  prove a projection without re-deriving citations where no retained RSS binding is involved.
  Projection/schema changes bump snapshot version.
  Citation capture drift uses the shared typed error, rather than an I/O string.
  Preserve its bounded diagnostics through callbacks without changing the commit
  predicate; actual I/O and unknown failures retain their own error paths.
  Per-page graph capture membership distinguishes uncaptured concepts from captured empty
  evidence; missing evidence rows for captured concepts remain errors.
  Indexed name/tag/document identities and declared relations avoid full vocabulary/collection
  reads; selected scalar rows use SQL filters/LIMIT/OFFSET. FTS narrows candidates only;
  shared matcher decides hits.
  Body search scans captured full scope without visible-text FTS omissions.
- Refresh prepares SQLite and publishes only the small configured `index.md` guide.
  `plan_navigation_entry` captures exact prior bytes/absence for the mutation journal;
  apply it only after successful snapshot preparation. Its opaque ownership marker
  must be the first body line. Unmarked files, authored frontmatter, malformed pages,
  nonregular entries and leaf symlinks refuse publication.
- Navigation never generates, discovers, retires or migrates other Markdown output.
  Only the configured guide and schema entry addresses are reserved from source
  searches. Similarly named authored files and directories remain ordinary content.

## Immutable originals (`manual_original.rs`, `rss_original.rs`, `rss_evidence.rs`)

- Manual originals are separate from review archives: stream-verify captured files,
  exclusive-publish objects/exact hard-linked members, manifest last. Same bytes
  reuse; occupied/corrupt objects fail, no suffix overwrite fallback. Refuse store
  symlinks. Inventory isn't a promise of complete browser offline capture.
- Original reads verify manifest/selected member, never mutable `source_file`.
  Legacy missing originals report unavailable. Bound roster/revision pagination;
  raw UTF-8 preview ≤64KiB, binary validated path. Verify large members without
  retaining their full bytes in memory. Current acquisition settings do not restrict
  historical manifests. Only listed digest-verified
  members are graph-resolvable, not hidden knowledge nodes.
- RSS store is `.lorekeeper/evidence/rss/`: event JSON before complete manifest.
  Metadata inventory does not verify every unselected payload. Selected content is
  canonical/digest/identity checked and character-paginated; corrupt/missing/ambiguous
  or symlink evidence refuses. Legacy discovery remains `legacy_unbound`, not proof
  that a page historically derived from matching source/date/config.
- Derivation judges loss binding by binding (`rss_concept_evidence_controlled`): a binding
  whose historical manifest or selected payload is gone or altered makes its concept `lost`
  (`RssConceptEvidence`) and the page's other concepts derive as before, while a lost declared
  manifest is the page's error. Readers that publish or rewrite the page stay strict
  (`rss_concept_citations*`, `guard_rss_evidence`); `guard_rss_evidence_holding` guards every
  binding but those of concepts a derivation found lost. `RssEvidenceCapture`, exact event
  reads and evidence inventories answer a citation of such a concept with the lost capture,
  never as drift, and another concept's as before; a review is bound when any of its subjects
  proves the event (`find_rss_evidence_binding`), and held only when none does and one is lost.
  A loss never hides the page's own errors: every binding is judged in full.
- Selections require matching origin type/source/date, generated concept link and
  explicit membership. New pairs belong to provided manifest; carried pairs keep
  verifying historical originals. Inventory revision pins membership; event payload
  revision pins selected text. No title/position inference or automatic migration.
- Journal guards bind verified canonical originals and recheck preserved dependencies
  during recovery, not a fresh unverified baseline. Review evidence may carry an
  event selector under the review contract above. SQLite link previews show ≤20 selected pairs plus explicit
  total/truncation; full inventory is separate, not an event fulltext index. A page whose
  bound original is gone or altered previews none, and the snapshot still prepares.
