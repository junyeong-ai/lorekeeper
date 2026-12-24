---
name: lore-ingest
description: Runs Lorekeeper collection and operations for configured sources or manual
  inboxes, including period synthesis, schedules, installation updates, backups and
  maintenance. Collection queues semantic work; lore-process completes it. Use when the
  operator explicitly invokes it to collect or backfill sources, register or change
  schedules, or update, repair, back up or move an installation.
metadata:
  version: 0.194.0
---

# Lorekeeper collection and operations

`lore COMMAND --help` documents every flag.

| Task | Use |
|---|---|
| Collect | `lore ingest`, `lore ingest SOURCE`, with `--dry-run` first when unsure |
| Collect and process in one job | `lore run daily` |
| Save an article into the manual inbox | `lore fetch URL` |
| Period reviews | `lore synthesis weekly\|monthly\|quarterly\|annual --previous`; `lore synthesis pending --status --json` when one is missing; `lore performance` |
| State of everything | `lore status --json` names the command that owns each subsystem; `lore health --strict`, `lore doctor`, `lore validate` |
| Schedules | [Scheduling](references/scheduling.md) |
| Install, update, back up, move, remove | [Installation](references/installation.md) |
| Clean up | `lore maintenance --dry-run`, then `lore maintenance` |
| A run report, a held request, a paused job | `/lore-process` |

The configuration is `--config` or `LORE_CONFIG`, then `./config.yaml`, then
`${XDG_CONFIG_HOME:-$HOME/.config}/lorekeeper/config.yaml`. A `config.yaml` in the current directory
therefore wins: check the path `lore validate` prints before you collect.

## Collection

- Collection only queues semantic work. Report pages as collected, not integrated, until `/lore-process`
  has published.
- Collecting a past day again (`lore ingest --date DAY`, `--recover`) replaces its page with what the
  provider returns now, which can be less: deleted messages, edits, a filter that has moved on. Only RSS
  keeps its own event log. Run `--dry-run`, compare event counts and copy the page first.
- A section filled in by hand has no completion marker, so collecting that day again empties it.
- A manual document is identified by its file's location. A renamed or copied inbox file becomes a second
  document.
- A dry run still signs in and can rotate the OAuth token. Never run one against a copied credential store.
- `lore doctor` reports credentials found in pages. Rotate them at the issuer: editing the page leaves the
  credential valid.
