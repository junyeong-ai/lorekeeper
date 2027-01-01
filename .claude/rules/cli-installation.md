---
paths:
  - "crates/lk-cli/src/commands/installation.rs"
  - "crates/lk-cli/src/commands/installation/**"
  - "crates/lk-cli/src/commands/input.rs"
  - "crates/lk-cli/src/commands/init.rs"
  - "crates/lk-cli/src/commands/schedule.rs"
  - "crates/lk-cli/src/commands/workflow.rs"
  - "crates/lk-cli/src/commands/workflow/**"
  - "crates/lk-cli/src/commands/private_directory.rs"
---

# Installation, schedules and credentials

- Uninstall never removes a user vault. Validate the whole removal plan before asking for confirmation,
  and check config and vault identity again after it. Purging a config directory authorizes only that
  directory.
- `--force` never bypasses an active claim.
- Claim existing coordinators before creating missing ones, containing scopes before their descendants,
  and the selected binary before unrelated resources. Pass descriptors on in canonical path order.
- An inherited descriptor proves a claim, an environment variable does not. Never unlock an inherited
  claim.
- Installation never recovers a pending journal; it drops the mutation and queue claims before the new
  binary publishes the schema.
- `schedule` renders job definitions. It never registers a job, creates a log directory, captures a
  credential, or prints a proxy endpoint that carries one.
- Create private workspaces without group or other access at `mkdir`, and write credentials atomically
  with mode 0600 into the one shared store.
- The Paddle layout and MLX recognition environments must not share an environment: their dependencies
  conflict.
