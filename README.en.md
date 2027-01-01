# Lorekeeper

[![Rust](https://img.shields.io/badge/rust-1.101.0%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
[![DeepWiki](https://img.shields.io/badge/DeepWiki-junyeong--ai%2Florekeeper-blue?style=flat-square)](https://deepwiki.com/junyeong-ai/lorekeeper)

> **[한국어](README.md)** | **English**

**Turn scattered work records into reusable knowledge with traceable sources.**

A Rust CLI that collects mail, chat, documents and notes into a connected Markdown wiki.
Claude Code or Codex writes the summaries and concepts; Lore checks the evidence before it publishes them.

[Quick start](#quick-start) · [Use the knowledge](#use-the-knowledge) · [Sources](#sources) · [Execution](#execution-settings) · [Operations](#operations) · [Troubleshooting](#when-something-goes-wrong)

```mermaid
flowchart LR
    S["<b>Sources</b><br/>mail · chat<br/>documents · feeds"] -->|Collect| Q["<b>Work queue</b><br/>record pages and<br/>pending work"]
    Q --> A["<b>Agent</b><br/>summaries<br/>concepts · synthesis"]
    A --> V["<b>Lore checks</b><br/>input and evidence<br/>unchanged?"]
    V -->|Yes| W[("<b>Wiki</b><br/>search · questions<br/>Obsidian")]
    V -.->|Changed: again| Q
    A -.->|No answer:<br/>hold, then retry| A
```

- **Evidence you can follow.** For every concept you can look up the pages it cites.
- **Finished work is not repeated.** Each agent result is saved as it returns, so an interrupted run continues where it stopped.
- **Files are the source of truth.** Knowledge is plain Markdown; SQLite is a search index that can be rebuilt.

> Passing the checks means that the structure and the evidence links are sound. It does not mean that every claim is true.

## Quick start

Start with one note. No external service needs to be connected.

| You need | Requirement |
|---|---|
| Operating system | macOS (Apple Silicon) or Linux (x86_64, ARM64) |
| Agent CLI, logged in | Claude Code `>=2.1.303,<3` or Codex `>=0.163.0,<1` |
| Obsidian | Optional |

Lore also installs on Windows, but `lore run`, `lore workflow` and `lore self snapshot` are not available there, and an update means running the install script again.

### 1. Install

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/lorekeeper/main/scripts/install.sh | bash
```

If it is already installed, use `lore self update`. For Windows and custom paths see [installation](skills/lore-ingest/references/installation.md).

### 2. Configure

```bash
LORE_CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/lorekeeper"
cp -n "$LORE_CONFIG_DIR/config.starter.yaml" "$LORE_CONFIG_DIR/config.yaml"
${EDITOR:-vi} "$LORE_CONFIG_DIR/config.yaml"
```

| Set | To |
|---|---|
| `vault.root` | The folder for your wiki |
| `vault.timezone`, `vault.locale` | For example `America/New_York`, and `ko` or `en` |
| `identity` | Your name and email |
| `execution.profiles.primary.engine` | `claude-code` or `codex` |

```bash
lore validate                                # check the configuration
lore schema                                  # create the vault and its page rules (wiki/AGENTS.md)
mkdir -p "$(lore config vault-root)/inbox"
```

A `config.yaml` in the current folder is read first. Choose another file with `--config` or `LORE_CONFIG`.

### 3. Run

Put one Markdown note in `inbox/`, then run:

```bash
lore ingest --dry-run   # see what would be read
lore run daily          # collect → summarize and extract concepts → publish → check
```

### 4. Check

```bash
lore status                          # overall state and the next command to run
lore wiki search "your note's topic" # find what was created
```

```text
<vault>/
├── inbox/               files to process; moved to inbox/archived/ once published
├── daily/               daily records per source
└── wiki/
    ├── documents/       one page per document
    ├── concepts/        concept pages
    └── explorations/    answers to questions, and reviews
```

To read the vault in Obsidian, open Settings → Files and links, turn off **Use [[Wikilinks]]** and set **New link format** to **Relative path to file**.

## Use the knowledge

Call a skill as `/lore-wiki` in Claude Code and as `$lore-wiki` in Codex.

| Goal | Skill |
|---|---|
| Answer a question from evidence | `lore-wiki query What led to the retry policy?` |
| Add a file or URL | `lore-wiki add <file or URL>` |
| Save what you learned in the current work | `lore-wiki capture` |
| Find missing links and contradictions | `lore-wiki audit` |
| Extract knowledge from a repository's documents and code | `lore-extract scan`, then `run` |
| Today's tasks and knowledge brief | `lore-day` |
| Configure sources · collect and schedule · process pending work | `lore-setup` · `lore-ingest` · `lore-process` |

When past decisions could help a task, such as a design, the agent looks in the wiki first without being asked.

**Do work that writes to the vault in a session opened with `lore workflow -- claude` (or `codex`).** It keeps scheduled jobs from editing the same pages at the same time.

You can also search from the terminal.

```bash
lore wiki search "retry"                           # find pages
lore wiki search "how often do we retry?"          # find pages near a question
lore wiki search "max_retries" --body              # find an exact string in page text
lore wiki read wiki/concepts/retry-policy.md       # read a page
```

## Sources

| Type | Collects | Authentication or preparation |
|---|---|---|
| `gmail` | Selected mail | Google OAuth (Desktop app client) |
| `google-calendar` | Events and linked meeting notes | Same as above |
| `google-drive` | Documents in selected folders | Same as above |
| `slack-channel` | Channel messages and threads | Slack token |
| `slack-search` | Messages matching a search | Slack user token |
| `jira` | Issues selected by JQL | Atlassian OAuth or a token |
| `confluence` | Pages selected by CQL | Atlassian OAuth or a token |
| `rss` | Feeds and article text | None |
| `nodex` | Decisions and learnings in a repository | `nodex.toml`, nodex `>=0.69` |
| `manual` | Files you put in `inbox/` | None |
| `tasks` | Completed tasks | None |

To add a source:

1. Copy its block from the installed `config.example.yaml` ([repository copy](config.example.yaml)) and set `enabled: true`.
2. Authenticate with `lore init credentials`.
3. Check access with `lore ingest --dry-run SOURCE_ID`.

| `concept_policy` | Concept extraction |
|---|---|
| `disabled` (default) | None |
| `existing-only` | Links only to concepts that already exist |
| `supported-new` | Also creates a concept the source supports |

- **Credentials** are stored in `<vault>/.lorekeeper/credentials.json` by default. Keep `.lorekeeper/` out of Git and shared folders.
- **DOCX, XLSX and PDF** need a decoder: run `lore input install DIRECTORY` and merge the configuration it prints. It needs Python 3.11 or later, and macOS 15 or later on a Mac. Images and scanned PDFs also need `ocr` from the [example configuration](config.example.yaml) or `lore input install-vision` (Apple Silicon).

## Execution settings

| Way | Who runs it | Used for |
|---|---|---|
| Skills | The Claude Code or Codex session you open | Questions, capture, extraction |
| `lore run`, scheduled jobs | Lore, which starts the `claude` or `codex` CLI | Collection, processing, audits |

Both use the allowance of the CLI account you are logged in to. **The limits below cap the number of calls, not tokens or cost.**

| Setting | Default | Meaning |
|---|---|---|
| `execution.profiles` | — | Which CLI, model and effort to use |
| `execution.operations`, `execution.stages` | Default profile | A different profile per operation or stage |
| `execution.work.max_calls` | 64 | Calls in one batch. All batches of a scheduled run share it |
| `execution.work.max_parallel` | 1 | Calls at the same time |
| `execution.automation` | Off | Daily call limit and run time of scheduled jobs, and the hours in which audits may start |
| `graph.audit` | Concepts only | What automatic audits cover |

- The profile comes from `--profile`, then `execution.operations`, then `execution.default_profile`. A failure never switches to another CLI.
- Large inputs are read in parts and combined. See [bounded work](skills/lore-process/references/bounded-work.md).
- Changing the configuration while work is unfinished can make that work start over and be called again. The top of the [example configuration](config.example.yaml) lists the values you can change at any time.

## Operations

| Goal | Command |
|---|---|
| Overall state and the next command to run | `lore status` |
| Everything from collection to publication | `lore run daily` |
| Collection only | `lore ingest` |
| Pending work | `lore run process` |
| Knowledge audit | `lore run knowledge` |
| Check the queue and publication | `lore queue check` |
| Check links and reviews that need another look | `lore graph lint`, `lore wiki reviews --check` |
| Last collection per source | `lore health` |

### Scheduled runs

1. Print launchd or cron job definitions with `lore schedule`.
2. For launchd, create the `~/Library/Logs/lorekeeper` folder first.
3. Register them as described in [schedules](skills/lore-ingest/references/scheduling.md).

With `execution.automation`, all scheduled jobs share one daily call limit (a day is a UTC day), and a job that meets a problem a person must repair pauses until you resume it.

### When something goes wrong

```mermaid
flowchart TD
    F["A problem during a run"] --> K{"What kind?"}
    K -->|"A call ended without an answer,<br/>or the agent could not decide"| H["Only that request is held<br/>the rest continues"]
    H --> R["Retried automatically"]
    K -->|"A page changed during the run"| D["Planned again<br/>from the new content"]
    D -->|"Three times in a row<br/>without progress"| P
    K -->|"Damaged record · unreadable page<br/>invalid configuration"| P["That scheduled job is paused"]
    P --> X["Fix the cause, then resume it"]
```

| You see | Do this |
|---|---|
| A held request | Wait. It is retried when the CLI answers again, or after 1, 2, 4 and 7 days. To retry now see [holds and retries](skills/lore-process/references/bounded-work.md#native-holds-and-retries) |
| `paused` | Find the cause in `lore status --json`, fix it, then run `lore run OPERATION --scheduled --resume` |
| Waiting work that does not shrink | Raise `execution.work.max_parallel` to handle several items at a time. If that does not help, the [run report](skills/lore-process/references/run-report.md#a-backlog-that-does-not-shrink) says which limit was met |
| `repeated input drift` | Find and stop the program that keeps editing the vault, then resume |
| A `lore graph lint` violation, or a review that needs reassessment | Fix the page it names. Other work continues |

If the cause is unclear, ask the `lore-process` skill to diagnose it. An update does not clear a pause.

### Update and back up

| Task | Command | Note |
|---|---|---|
| Update | `lore self update` | Refuses while work is queued. On macOS, [register scheduled jobs again](skills/lore-ingest/references/scheduling.md#schedules) afterwards |
| Check the installation | `lore self status` | Compares the deployed skills and templates with the binary |
| Check the decoder | `lore input check` | If versions differ, install it again in a new folder |
| Back up | `lore self snapshot -- BACKUP_COMMAND` | Close your editors. Keep the whole vault, hidden folders included, together with `config.yaml` |

A backup contains your credentials, so keep it somewhere safe. `.lorekeeper/` is not a cache: do not delete it.

## Learn more

| Looking for | Go to |
|---|---|
| Commands and options | `lore --help`, `lore COMMAND --help` |
| Every setting | [config.example.yaml](config.example.yaml) |
| Installation, backup, restore | [Installation](skills/lore-ingest/references/installation.md) |
| Searching and checking evidence | [Query](skills/lore-wiki/references/query.md) |
| Recovering the queue, withdrawing a wrong citation | [Recovery](skills/lore-process/references/recovery.md) |
| Auditing and maintaining knowledge | [Maintenance](skills/lore-wiki/references/maintenance.md) |
| Code structure and contribution rules | [AGENTS.md](AGENTS.md) |

Building from source needs Rust **1.101.0** or later.

```bash
cargo build --release --locked
./scripts/check.sh      # the CI checks this machine can run
```

Inspired by the [LLM Wiki concept](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f). License: [MIT](LICENSE)
