# lk-cli

- Convert a library error whose variant decides handling with `commands::typed_error`. `into_diagnostic`
  and `miette!` keep only the message, so a later `downcast_ref` finds nothing and drift reads as a fault.
- Derive every page and queue path from `session.root()`, not the configured root: a retargeted alias would
  publish into another vault.
- Every writer gives its session the pin of the configuration it loaded, so it cannot publish under a
  policy that was replaced.
- Never retag saved Work to a new configuration revision. Its evidence was read under the old one.
- The workflow lease has no PID, TTL or environment bypass and never guesses reentrancy.
- Host permissions name the exact executable, with no wildcard prefix and no unrestricted Bash: the host
  runs unattended.

## Contract rules

Read the matching file before changing these areas. Claude Code loads them by path; other hosts do not.

| Area | Rules |
|---|---|
| Runs, hosts, saved Work, queue, audits, synthesis | [cli-semantic.md](../../.claude/rules/cli-semantic.md) |
| Ingestion, originals, pages, graph, tasks, maintenance | [cli-collection.md](../../.claude/rules/cli-collection.md) |
| Installation, schedules, claims, credentials | [cli-installation.md](../../.claude/rules/cli-installation.md) |
