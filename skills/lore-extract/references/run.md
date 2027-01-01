# Run

Needs a manifest: scan first when there is none. Apply `--domain` and `--transferability` to the source list.

For each source:

1. Skip it when `lore extract verify --project PROJECT --json` reports its entry as current. `--full` reads every source.
2. Read it completely and settle its level. Record a T4 skip with `vault_page: null`, the reason, and the same
   `extracted_at_commit` and `inputs` as a page: without them the next run judges it again.
3. Draft one complete document page under the vault's `.lorekeeper/drafts/`, not in the repository. Use `id: {project}-{slug}`, only
   the `##` sections the schema defines, and the repository's remote as `source_url`; leave it out for a local-only repository.
   Combine sources that make one point.
4. Resolve names as § Concept convergence describes. A new concept gets a one- or two-sentence synthesis and an empty
   related-concepts section. An existing one keeps its address and prose and gains at most an alias. Link concepts in the document's
   related-concepts section: a frontmatter list is never counted as a citation. Omit a category that does not fit.
5. Publish the document, its concepts and aliases as one [curation](../../lore-wiki/references/curation.md) plan.
6. Update the manifest now, not at the end: an interrupted run must not lose its record.

With `--include-git`, also read commit bodies (`git -C REPO log --no-merges`) for what the code cannot show: abandoned approaches,
measurements and reversals. Extract themes, never one page per commit, and cite `source_file: ["git:{sha}"]`.

Finish with `lore graph backlinks-sync`, `lore wiki refresh` and `lore graph lint`. Fix violations on pages this run wrote. Report the
synthesis `lore queue status --json` shows as pending, and leave unrelated queue work alone.
