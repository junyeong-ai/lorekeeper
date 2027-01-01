# Manifest

`<vault>/.lorekeeper/extracts/<project>/manifest.yaml`. An unknown key is ignored without a message, and one inside
`inputs` makes the file unreadable: copy the names exactly. Users edit this file: keep their overrides, `strip_patterns`
and `concept_mapping`.

```yaml
project:
  repo_path: <absolute-path>
  last_scan: <ISO-date>
  git_head_at_scan: <short-sha>   # null when the repository is not under Git

discovered_sources:
  - path: "docs/adr/*.md"         # repository-relative; * stays in one directory, ** recurses
    kind: adr                     # adr | learning | rule | guide | spec | module-doc | other
    count: <matched files>
    transferability_default: T1

domains:
  <domain-name>: [<tag>, <tag>]

strip_patterns:                   # project identifiers to remove from prose
  - "my-project-prd"

concept_mapping:                  # project tag to vault category id
  gcp: cloud-platform

extracted:
  - source: "docs/adr/some-adr.md"                   # a LIST of exact paths when several fold into one
    vault_page: "<wiki>/documents/proj-some-adr.md"  # null for a skip
    domain: cloud-platform
    extracted_at: <ISO-date>
    extracted_at_commit: <full-sha>                  # null unless verified, see below
    inputs:
      - path: "docs/adr/some-adr.md"
        capture: ".lorekeeper/source-snapshots/proj/<revision>/docs/adr/some-adr.md"
    transferability: T1
    coverage_note: "Why it was skipped, or why its commit is unverified"
```

- Bind every file you actually read in `inputs`, files an instruction document imports included: an unchanged
  `CLAUDE.md` that imports `AGENTS.md` hides a change there. Keep each file's bytes as a vault capture, and reuse a capture
  of the same revision.
- Set `extracted_at_commit` only to a commit `lore extract verify --project PROJECT --json` confirms. Otherwise set it to
  null with the reason in `coverage_note`. `current` covers only the inputs you declared.
- Never delete a capture because its page was superseded or a scan moved on: pages, archived reviews and queued work may still
  cite it, and no command manages that directory.
