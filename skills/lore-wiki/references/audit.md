# Audit

Report findings and proposed repairs. Do not edit, merge or retire anything during the audit: a merge deletes a page,
so a person decides. Repairs are a separate, authorized step through [curation](curation.md).

## 1. Structure

`lore graph --json lint`. An entry in `errors` means no clean verdict. `violations` need repair; `observations` can be
normal.

- `broken`: `lore wiki links SOURCE --target TARGET` returns the line.
- `non_concept_pages` in the concepts collection: name resolution cannot see them, so an extraction creates a duplicate
  beside one.

## 2. Missing links and citations

- Between concepts: `lore graph --json suggest-links --limit 20`. Read the sources, and propose a link only when you can
  state a useful, supported relationship. A shared topic or article is not one.
- From a page to a concept: a citation is a claim of evidence, so never add one because a name appears. Look at pages
  that declare a concept and do not cite it (`[PROMOTES: <id>]`, a pattern id in frontmatter), and at open evidence-gap
  reviews: search the whole vault for the claim, in every spelling the concept answers to, with
  `lore wiki search "<terms>" --include-sources --knowledge-status all --limit 100 --json`, and follow `next_offset` to
  the end.
- A citation that looks wrong: compare the source with the concept's whole scope first, as
  [recovery](../../lore-process/references/recovery.md#retract-a-mistaken-citation) describes. A rejected alternative is
  still evidence.

## 3. Contradictions

Start with `lore wiki reviews`, then `unresolved_conflicts` from the lint, then claims no concept carries (search as in
step 2). For each, report whether the disagreement stands, later evidence settled it, or it never was one. When both
sides only report an outside fact and the vault holds no primary source, say what would settle it and pick no side. A
disagreement worth keeping belongs in a review: a note inside a synthesis disappears with the next rewrite.

## 4. Gaps

As questions for a person: durable subjects in daily pages without a concept, sources that add claims their concept does
not cover, and syntheses thin against their evidence. Mentions and citation counts alone are not a gap.

## 5. Names

- `duplicate_concepts`: two pages answer to one name. Read both. The same subject: propose `lore graph merge`. Different
  subjects: propose renaming one (`Go (programming language)`) or dropping the alias that reaches across.
- Names the lint cannot connect: acronyms, plurals, shorthand for a full id. Page through
  `lore wiki browse --type concept --knowledge-status all --limit 50 --json` for names related to the audit. Review the
  whole vocabulary only on request, in batches, and report the range you covered.
- Propose, never apply: without its source text a short form such as `rag` can mean something else. Model versions and
  members of one namespace (`gpt-4`, `gpt-5`) are distinct concepts.

Age or a single citation does not justify retiring a concept.
