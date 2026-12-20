# lk-vault

## Writing

- Publish pages through `MutationSession`. Write any other state file with `lk_core::fs::write_atomic`,
  never `std::fs::write`, which a crash can leave torn.
- Guards, recorded evidence and matched rereads read current bytes (`read_to_string`), never `page_text` or
  `kept_*`. A kept text can publish from bytes that changed under an unchanged stamp, and every ordinary
  test still passes.
- Evidence, manual and RSS originals are write-once: members or payloads first, manifest last. On an
  occupied or corrupt object fail; never overwrite, suffix or repair it, or read the mutable source in its
  place.
- A path that rewrites a review first archives its prior revision in the same plan. An earlier judgment may
  have pinned it.
- In `finish`, remove and sync the plan before clearing progress. A crash between the two would otherwise
  replay early steps over later state.

## Sections and templates

- Read an owned section with `resolve_section`, not `section_body` with the current locale's heading. After
  a locale switch the answered body would not be found, and an empty one would replace it.
- Write a semantic body with `replace_section_checked`, and one just generated with
  `replace_generated_sections`. Plain `replace_section` compiles and passes tests but lets a body swallow
  the next section.
- In templates, LLM or source values in YAML go through JSON serialization, titles through `markdown_text`,
  bodies through `markdown_fragment` and URLs through `markdown_link`. Raw output lets source text inject
  headings, links or broken YAML.

## Addresses

- The filesystem decides whether two addresses are one entry (the resolvers in `address.rs`): symlink
  spellings share an owner, hard links stay distinct, and no comparison of page addresses folds case or
  Unicode. A lowercased or NFC comparison passes on macOS and merges distinct files on Linux.

## Search index and stored screening

- Open the index for reading only through `search_index::open_read_only`. A direct open fails on read-only
  mounts.
- Bump `VERSION` in `search_index.rs` when a projection or table changes. The tests check the mechanism,
  not that you bumped it.
- Changing the visible-text projection needs a new `KNOWLEDGE_TEXT_POLICY`, and changing card capture a new
  `DISCOVERY_CAPTURE_POLICY`. `query_revision` binds both names, so an unchanged name reuses paid screening
  decisions for different text.
- A card's serialized bytes enter its candidate key and stored screening records. Omit any new card or
  review-count field at its empty value, or every recorded decision is invalidated.
