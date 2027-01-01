---
name: lore-setup
description: Sets up Lorekeeper or edits its config.yaml without disturbing existing selections. Use when
  adding or changing a Slack, Jira, Confluence, Gmail, Google Drive, Google Calendar, RSS, inbox or
  repository source, or its execution profiles, automation, task board, synthesis or audit settings.
metadata:
  version: 0.203.0
---

# Lorekeeper setup

`config.example.yaml` in the installed config directory is the catalog: every key, its default and its
limits. It matches the installed binary, so copy from it, not from another version.

## Write the configuration

1. Existing file: merge the requested block. Never overwrite the file or change a selection the request did not
   name. New file: start from `config.starter.yaml` at `${XDG_CONFIG_HOME:-$HOME/.config}/lorekeeper/config.yaml`.
   A `config.yaml` in the current directory wins over that one for every command run there.
2. Copy only the requested source blocks and set `enabled: true`. `lore validate` passes without it and skips the
   source. Fill in the real vault path, timezone, locale and identity: the sample identity validates, and then no
   message, mail or meeting is recognized as the user's own.
3. Leave `personal:` out unless requested. Its presence alone turns on work logs and reviews.
4. Run `lore validate` and do what it asks. `lore schema` replaces `wiki/AGENTS.md`, so save additions made by hand
   first.

Discover IDs with the CLI the user has (`slack-cli`, `atlassian-cli`, `gws`) and confirm them with the user. That CLI's
login is separate from Lorekeeper's, so a lookup that works there proves nothing here.

- Keep to the filters and IDs the comments beside each parameter recommend. A filter on read state or a start date makes
  the same day answer differently later.
- DOCX, XLSX and PDF: `lore input install DIRECTORY` prints the block to merge (Python 3.11 or later). Images and
  scanned PDFs also need the `ocr` block with its language data, or `lore input install-vision` on Apple Silicon.

## Credentials

`lore init credentials` in the user's own terminal stores them. Never write a token into `config.yaml` or the
conversation. Vaults that share an account share one credential file (`credentials.file`): a copied OAuth refresh token
stops working after the other copy's first refresh. Give another application its own OAuth app.

## Report what is proven

`lore validate` contacts no provider. `lore ingest --dry-run SOURCE` proves access: run it when access was asked for, and
otherwise say that it is untested. An empty result can be right, so do not widen a query until something returns.

For complete onboarding continue with `lore run daily`, then ask the vault a question one of the sources should answer. For
automation follow [scheduling](../lore-ingest/references/scheduling.md), and tell the user which schedules call a paid agent.
Jobs already registered keep their old flags and times until they are replaced, so after such an edit offer that too.
