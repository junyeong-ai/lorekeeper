# Schedules

`lore schedule` prints job definitions; registering them is a separate step.

```bash
lore schedule --format launchd --bin /absolute/path/to/lore
```

- Generate them from the user's own login environment, not inside an agent sandbox: they record `PATH` and the
  account directories.
- cron: merge the lines with `crontab -e`. `crontab -` replaces every other job.
- launchd: page dates use the vault timezone, calendar triggers the host's.
- launchd never shortens a job's log. The maintenance job moves a log over 10 MiB to `.log.1`, over the copy before it.
- Before you change the configuration, `--namespace` or switch between cron and launchd, unload the old jobs. Nothing
  else removes them, and both sets would run. Uninstalling Lorekeeper does not unregister them either.
- After a change to a schedule, an account directory or the agent a profile runs, and after adding or removing
  `execution.automation` or `personal.tasks`, print the definitions again and replace the registered jobs. Nothing
  reports that they differ.
- Every start reads the rest of the configuration: a new daily call limit applies without registering again, and so does
  `execution.automation.knowledge_hours`, the hours in which scheduled audits may start. Edit between runs: a run in
  progress ends when the configuration changes, and the replies it waits for are lost.
- After every binary update, when no job is running, print the definitions again and replace the registered jobs. A
  release can change the command a job runs, and launchd can refuse to start a job registered before the update while
  the job's own log stays silent: `launchctl print` shows `OS_REASON_CODESIGNING`, or `spawn failed` with exit code 78.
- Confirm a registration with `launchctl print` and one real launch.

## A job that fails

- Run the same command with the job's own environment (the plist's `EnvironmentVariables` or the cron line's
  assignments). A terminal can succeed where the job fails.
- After a binary update, macOS can ask again for access to a protected folder, and approval given to a terminal does not
  count. The job waits on a prompt nobody sees.
- A pause, a hold or a report: `/lore-process`.
- Unreadable usage accounting: restore `.lorekeeper/automation-usage.json` from a backup. Removing it also erases every
  recorded pause, so read those first.

Never run `lore run --wait` or `lore workflow --wait` inside a `lore workflow` session: it waits for itself.
