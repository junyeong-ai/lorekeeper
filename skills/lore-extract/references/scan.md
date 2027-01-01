# Scan and audit

## Scan

1. Record `git -C REPO rev-parse --short HEAD`, or null without Git.
2. List each population as Git matches it:

   ```bash
   git -C REPO ls-files --cached --others --exclude-standard -- ':(glob)PATTERN'
   ```

   Do not declare a pattern that matches nothing. Give an ignored file its exact path and a note that its freshness is
   unmeasured.
3. With an earlier manifest, find what changed since its baseline, uncommitted work included:

   ```bash
   git -C REPO diff --name-only BASELINE -- ':(glob)PATTERN'
   git -C REPO ls-files --others --exclude-standard -- ':(glob)PATTERN'
   ```

4. Choose knowledge sources: decisions, learnings, guides, instruction files and what they import, module documentation. Do not
   list build files, gates or Git history as sources: they change constantly, and the project would never read as current.
5. Read the code a document describes before you record its claims as current. A configured lint or test is not proof that it
   runs or covers those files. For a claim that something is absent, say what you searched.
6. Write the manifest. A scan extracts nothing.

## Audit

1. `lore extract status --json` counts how far each repository moved since its scan. Scan a project again before you run it when
   it moved. `unmeasured` is neither behind nor current.
2. `lore extract verify --project PROJECT --json` judges each page: a new scan makes a project read as current while a page still
   says what its source said before. Read changed sources again. For an unmeasured entry review the source; do not fill in a commit.
3. Read pages for unsupported or missing concept links and local detail in general prose. A `strip_patterns` hit is a candidate:
   leave source paths and ids alone.
4. Decide whether each source without an entry is worth extracting, and record the reason for a skip in `coverage_note`.

Pages a configured source collects, such as `nodex` or an inbox, belong to that source: never replace them from here.
