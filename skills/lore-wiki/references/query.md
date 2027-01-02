# Query

Search and read live. Run `lore wiki prepare` and pass its id as `--snapshot ID` only for `context`, `citations` and
`neighbors`, which need one, or to read many pages as they stood at one moment: it reads the whole vault first, which
takes longer than several searches.

During other work, when the user did not ask for the wiki, one question and one rewording are enough. Name the page that
shaped your answer; when none fits, go on without it.

## Find pages

- `lore wiki search "<terms or a question>" --json` ranks pages. Its `hits` hold every term, and `matched` says whether
  a page is named by the terms (`identity`, `name-variant`, `name`), opens with them (`summary`) or only mentions them
  (`text`).
- When no hit is named by the query or opens with it, `nearest` adds up to five pages that share part of its wording.
  Their order is a guess, and a question the vault cannot answer gets them too: read one before relying on it. If none
  fits, ask once more in the words such a page would use.
- Matching is lexical within each language: search the Korean and the English term separately. For `hits`, use a Korean
  noun without its particle (`브레이커`, not `브레이커를`).
- For a claim no document or concept carries, add `--include-sources` to reach daily, personal and period-review pages.
  For a number, a code symbol or a link address, use `--body`; for a quoted phrase, `--phrase`.

## Read evidence

- `lore wiki read PATH --revision REVISION` with the hit's `file_revision` returns the page. A long one returns its
  outline alone: take the sections you need with `--section ID`. Read the sources behind a claim, not only the synthesis
  that states it.
- `lore wiki context PATH --snapshot ID --limit 10` shows a page's links, citations, relations and reviews at once.
  `lore wiki citations CONCEPT --snapshot ID` pages the complete evidence; its `revision` is not the one
  `wiki read` takes. `lore wiki links PAGE --snapshot ID --direction both` and `lore wiki provenance PAGE` follow links and declared
  relations. A link establishes no support, contradiction or cause.
- The original of a captured file: `lore wiki original DOCUMENT`. The article behind an RSS citation:
  `lore wiki original DAILY --evidence-concept CONCEPT` lists the events, and `--event EVENT_ID --revision REVISION`
  with it returns one. A summary's silence, or a page fetched again today, does not show what the original said.

## Judge what you found

- A hit lists the reviews that cover its page: read the open and changed ones before using a claim they cover.
  `wiki read` does not list them; `lore wiki context` does.
- In an answer with `--snapshot`, `synthesis.status: pending` means the sources moved since the synthesis: read them
  instead. Live search does not compare them (`not-captured`).
- `--source-status` and `source_record` separate active from archived or superseded sources. Retired concepts appear
  only with `--knowledge-status all`.

## Answer

- Link each material claim to its source by vault-relative path: `[Retry policy](wiki/documents/retry-policy.md)`.
- When evidence is missing, say which queries and scope you searched. An empty result is not proof that the vault has
  nothing.
- Suggest missing links between concepts; never apply them.
- File an answer only when it is a reusable answer to a new question, as an exploration through
  [curation](curation.md) that cites direct sources. Update an existing exploration on the same question instead of
  adding one. The answer and the documents it summarizes are one chain of evidence, not two.
