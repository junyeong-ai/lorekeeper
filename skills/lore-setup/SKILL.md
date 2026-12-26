---
name: lore-setup
description: Guides initial Lorekeeper setup or edits its configuration using workspace
  metadata. Discovers requested source IDs, preserves existing selections, and distinguishes
  config validation, native authentication, first processing and optional scheduling. Use when
  adding or changing a Slack, Jira, Confluence, Gmail, Google Drive, Google Calendar, RSS, inbox
  or repository source in config.yaml, or its execution profiles, automation, task board,
  synthesis or audit settings.
metadata:
  version: 0.199.0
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
   work is recognized as the user's own.
3. Leave `personal:` out unless requested. Its presence alone turns on work logs and reviews.
4. Run `lore validate`, then `lore schema` if it reports a missing or outdated page guide, or no vault for a new one. No
   other command starts a vault, so for one that moved correct `vault.root` instead. `lore schema` replaces
   `wiki/AGENTS.md`, so save additions made by hand first.

Discover IDs with the CLI the user has (`slack-cli`, `atlassian-cli`, `gws`) and confirm them with the user. That CLI's
login is separate from Lorekeeper's, so a lookup that works there proves nothing here.

- Slack: use the channel ID; a name stops matching after a rename. `slack-search` needs a user token (`xoxp`).
- Jira: filter by `updated`. A start or due date skips issues touched that day. Set `start_date_field` only to a custom
  field whose name you confirmed.
- Gmail: prefer sender and recipient filters. A read-state filter makes a past day depend on what was opened since.
- Google Drive: `folder_id` comes from the folder's URL.
- Repository with nodex: set a `repository_id` that stays with the repository. A document missing from the repository is no
  reason to delete its vault page.
- DOCX, XLSX, PDF and images: `lore input install DIRECTORY` prints the block to merge.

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
