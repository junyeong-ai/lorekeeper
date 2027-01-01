---
name: lore-day
description: Manages the Lorekeeper task board and daily knowledge brief. Records requested task changes,
  reminders and completion notes, and reports what was learned and which sources are stale. Use for this
  board or its brief, not unrelated questions or external task services.
metadata:
  version: 0.203.0
---

# Lorekeeper working day

Turn requests into board transitions. Never edit `tasks.md` directly.

## Read first

`lore agenda --json` gives the board and the vault's date. Take days and times from it, not from the machine
clock.

- `null` in `unrecorded`, `schedule`, `reminders` or `done_today` means the record could not be read, not that it is
  empty.
- `unwritable` with a value blocks every write: report its reason before any change. `null` is normal.
- `unplaced` lines are tasks the board could not read, each with its `why`. The day is incomplete: name them.
- `unrecorded` changes: before a requested change run `lore task sync` and read the agenda again. For a question only
  report them.

Report committed, woken and due work first. Give proposals one line with their count and oldest age. For
`carried_too_long` give the count and offer to split, defer or drop.

## Brief

`lore brief --date yesterday --json` for the morning (the default is today). `learned` are new concepts and `revisited`
known ones; `named_by` lists the pages that met them. Check `lore health --json` and name stale and refused sources: a
thin brief can mean that collection failed. For a follow-up use `/lore-wiki query`.

## Change the board

| Request | Command |
|---|---|
| Add work | `lore task add <text> --state today`, with `--link <url> --label <label>` for its origin |
| Commit, defer | `lore task move <id> today\|next\|someday` |
| Wait for a day | `lore task wait <id> --until <date>` |
| Complete | `lore task done <id> --note "<outcome>"` |
| Decline | `lore task drop <id>` |
| Remind | `lore task remind add "<text>" --at <time> [--task <id>]` |
| Wrap up | Read `done_today`, close what the user names, report what remains |

- Use an outcome the user gave. Otherwise ask once, and close without a note if there is none. Never invent an outcome,
  deadline or priority: notes are archived and become knowledge.
- Only the scheduled `remind` job delivers a reminder. When the user has no Lorekeeper schedule, say that it will not
  arrive.
- When a command fails, report the exact error and read the agenda again before you repeat it. Never delete its journal.

## Proposals

Each one is the user's decision.

- Accept by moving its id; retyping it loses the origin. Decline by dropping it. "Not now" is a date, not a drop.
- A dropped proposal never returns. Before you drop a group, name its members and get that decision.
- Work that is live again after it was closed: add it with the same URL.

Never run `lore task remind due`: it consumes the reminders it prints. Do not collect sources, drain the queue or run
`lore task propose` during a board request.
