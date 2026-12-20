# Add and capture

## A file, folder or URL

Collect existing sources natively, so that the original, its identity and the page follow one contract. Do not also
write the page yourself: the article would exist twice.

- URL: `lore fetch URL` stores the readable article in the `manual` inbox with its address. It refuses a page without
  an article body: ask for the article's own URL or a saved HTML file.
- Local file: copy it into the configured `manual` inbox with its relative attachments. Never overwrite a file there or
  move the original. Read the configured `inbox_dir`; ask when several sources have one.
- Folder: only top-level files of the inbox become documents. Report nested files instead of flattening them.
- DOCX, XLSX, PDF and images need the decoder: `lore input check`, then `lore input inspect FILE`. Report a file it
  cannot read. Do not transcribe it yourself.

Then run `lore ingest SOURCE --dry-run`, `lore ingest SOURCE` and `/lore-process`. Report capture, publication and
synthesis separately: each can finish without the next.

## Pasted text or a finding from this session

Write the page yourself only for text the user supplied or an insight from the current work.

1. Keep what was observed, under which conditions, and what stays uncertain. Separate a tried result from a proposal,
   and do not turn one workaround into a rule. Skip a finding that helps only this project and suggest its own docs.
   Name the source of pasted text, or say that it is unknown.
2. Resolve names before drafting, as § Concept convergence of the schema file describes: `lore resolve FORM... --json`
   with every form the material writes, then `lore wiki search` on distinguishing terms. Read an owner's scope before
   reusing it. Use `proposed_path` for an absent name.
3. Draft one complete document page without `llm_inputs`. `document_type` is a format from the schema's vocabulary; what
   the insight is goes in `tags`. Set `source_file` or `source_url` only for a real file or link.
4. Link the concepts it substantially supports, relative to the document's own directory. Those links are the citations
   `lore graph backlinks-sync` counts. No concept is better than a passing mention.
5. Give a new concept a one- or two-sentence synthesis and a category from `lore config categories`, or none. For an
   existing concept add only an equivalent alias: the queue integrates the new evidence.
6. Publish the document, new concepts and alias changes as one [curation](curation.md) plan.

## Imported document identity

Gives stable identity to pages copied earlier from a repository that is now a `nodex` source.

```sh
lore wiki document-identity plan --source ID --manifest PATH
lore wiki document-identity check --manifest PATH
lore wiki document-identity apply --manifest PATH --dry-run
lore wiki document-identity apply --manifest PATH
```

The source needs `repository_id` and a sufficient `max_documents`. For copies of older versions add
`--history-ref FULL_COMMIT_ID` to `plan`. A blocked page has a changed body, a missing source or another owner: leave it
blocked and never edit the manifest to approve it. `--allow-blocked` applies the verified rest.
