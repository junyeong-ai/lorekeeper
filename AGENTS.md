# Lorekeeper

Rust CLI (`lore`) for config-driven ingestion into an Obsidian knowledge vault. Markdown pages are
authoritative; SQLite navigation is a rebuildable query view.

## Who owns what

| Area | Owner |
|---|---|
| Config, names/addresses, links, citations, locale, atomic files | `crates/lk-core/` |
| Page/section I/O, templates, reviews, originals, mutation journal, navigation | `crates/lk-vault/` |
| Adapter identity/auth, fetch windows, normalization, per-item failures | `crates/lk-source/` |
| Render/cache, document identity, concept accumulation, rollups | `crates/lk-pipeline/` |
| Typed semantic requests/results, cache identity, queue persistence | `crates/lk-queue/` |
| Link graph, backlinks/evidence reconciliation, merge/retraction | `crates/lk-graph/` |
| Intent board/state transitions/completed-task observations | `crates/lk-task/` |
| Embedded artifacts, release verification and installation | `crates/lk-dist/` |
| Commands, apply/status/packet guards, workflow lease, scheduling | `crates/lk-cli/src/commands/` |

A rule lives with its owner; do not copy it here. Source descriptors in `lk-core::config` decide whether an
observation becomes a daily aggregate or a document; never special-case one source.

## Verify

- `scripts/check.sh` runs every CI gate this machine can answer and names the jobs only CI runs.
- Run Rust tests with `cargo nextest run`. Plain `cargo test` fails at random: another in-process test's child
  can hold a vault lock between fork and exec. Clear inherited proxy variables, since tests serve HTTP on
  loopback.
- macOS folds case and NFC/NFD where Linux does not: check paths, aliases and Unicode case-sensitively.
- A CLI, config or generated page-format change is at least MINOR; a correction to README, schema prose,
  embedded skills or pipeline text is PATCH. The changed contract decides, not the commit type.

## Invariants

- **Shared representations.** Paths go through `VaultPath`/`vault_path` constants, links through
  `lk_core::link`, names through `ConceptRegistry`, evidence through `Citation`/`citation_digest`. A concept
  slug is its collection-relative address without `.md`, not its name: keep nested addresses, and resolve
  declared titles and aliases before creating a page.
- **Portable vault.** Every page declares its format in `type`. Internal links are CommonMark
  `[label](relative/path.md)`, not wikilinks. Names are source-written and source text is never translated;
  new prose uses `vault.locale`, and concept synthesis keeps an established body's language.
- **Semantic values, not ad-hoc edits.** Workers stage typed results. The applier verifies identity, target
  revision, owned headings and evidence, then publishes bodies and completion markers together. An empty
  answer can be done; a filled body is not completion.
- **Explicit evidence.** Backlinks derive source links, count and synthesis input together. Keeping a citation
  does not approve it again. Correct a mistaken link with `graph retract-citation`, then reconcile backlinks
  and synthesize the affected concepts.
- **Originals are not interpretations.** Bound RSS originals are immutable captures; `legacy_unbound` logs
  prove nothing about derivation. A matching URL, date, config or omitted summary text is no proof either:
  never infer a selector or silently upgrade page-only evidence.
- **Writers use `MutationSession`.** Recover pending journals before deriving writes, and journal the complete
  guarded plan before mutating. Queries and previews never publish or recover. External editors are outside
  the lock.
- **Leases.** `lore workflow -- COMMAND` holds `workflow.lock` across evidence reading and publication. Short
  mutation and queue locks stay inside commands, never across an LLM session. Workflow leases and native jobs
  are Unix-only. Never unlink a lock file, held or released: two processes could then hold "the same" lock.
- **Observations.** Dates use the vault timezone, and future events do not materialize. An adapter decides
  ownership from its structured identity rules, not from mentions. Fetches that all failed are an error; an
  empty observation is success.
- **State outlives retention.** Maintenance keeps each source's latest collected log entry. Manual inputs retire
  only after every page and request is published. Exact regeneration uses the retained input, not a refetch.
- **Source text as identity.** `rg 'include_str!\(".*\.rs"' crates` lists the sources whose whole text, comments
  included, enters a stored recipe. Editing one makes retained inputs and results be processed again, so never
  touch only a comment there.
- **Credentials** found in source text are reported, never scrubbed: rotating them at the issuer is the repair.
- **Installers** take exclusive claims on what they change. Native jobs never commit a user's edits.

## Conventions

- `find_*` searches and may miss, `load_*` does I/O, `resolve_*` turns a name into a value or address, `lookup`
  queries a keyed cache, and `build_*` computes and can fail.
- `*Result` is a domain outcome; add `*Report` only when presentation adds structure. Type names spell words
  out (`GraphCommand`). Wire enum names are kebab-case.
- Machine consumers read JSON or bare values, never terminal tables. Pad columns by display width
  (`commands::pad`).

Config selection is `--config`/`LORE_CONFIG`, then `./config.yaml`, then
`${XDG_CONFIG_HOME:-$HOME/.config}/lorekeeper/config.yaml`; a relative `vault.root` is relative to that file.
