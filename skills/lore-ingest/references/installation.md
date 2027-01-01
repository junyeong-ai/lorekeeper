# Installation

New installation: [README quick start](https://github.com/junyeong-ai/lorekeeper/blob/main/README.en.md#quick-start).
Windows x86_64:

```powershell
irm https://raw.githubusercontent.com/junyeong-ai/lorekeeper/main/scripts/install.ps1 | iex
```

Another location: run the install script with `--install-dir PATH` for the binary and `--data-dir PATH` for the
templates and skills.

Never reset an existing vault to make an installation check pass.

## Update and repair

`lore self status`, then `lore self update`, or `lore self deploy` to restore the deployed copies from the current binary.

- Both replace deployed skills, templates and `wiki/AGENTS.md`. Save edits the user made to them first.
- `lore self update` refuses while queue work is pending. Process it instead of passing `--force`, which the refusal
  suggests: pass that only when the user asked.
- After an update run `lore input check`. When dependency versions differ, run `lore input install DIRECTORY` (or
  `lore input install-vision DIRECTORY`) with a new directory and update `ingest.documents`.
- The install scripts, `cargo install` and replacing the binary by hand take no lock. First stop schedules and sessions
  for every vault that uses the installation, and let `lore queue check` pass for each. Then run `lore self deploy` and
  `lore self status`.
- Going back to an older release converts nothing, and it can refuse what the newer one wrote. Restore the backup taken
  before the update. Without one, clear the newer holds and finish pending tasks before you go back.

## Back up and restore

- Back up the whole vault with its hidden files: `.lorekeeper/` holds originals, receipts and unfinished work that
  Markdown cannot rebuild. Add the configuration and custom templates. The copy includes live tokens in
  `.lorekeeper/credentials.json` unless `credentials.file` names another path: protect it, or leave that file out.
- Stop schedules, sessions and editors, then run the backup under exclusion:

  ```bash
  lore self snapshot -- /path/to/backup-command /outside/the/vault/backup-destination
  ```

  Verify the copy: an exit of 0 does not prove that it restores.
- Restore to a separate location with the same release, and change `vault.root` and external paths in the copied
  configuration first: an unchanged absolute root writes into the original vault. Credential files need mode `0600`.
  Check `lore status`, `lore queue check` and `lore wiki reviews` before anything writes.
- A manual inbox is bound to its source id and absolute path, so a moved or restored vault refuses it. `lore health`
  names the source and the two ways out. Deleting the state does not reset the binding.
- Git holds Markdown history, not a backup. Keep `.lorekeeper/` and credentials out of commits.

## State and removal

- Never delete `.lorekeeper/`, or a `.lorekeeper-*.lock` file beside the installation, to free space or clear a refusal.
- `lore self uninstall` leaves the vault. Unregister schedules first. Pass `--purge-config` or `--yes` only when the
  user named it: the first deletes the whole config directory, a shared credential file in it included, and the second
  skips the confirmation.
