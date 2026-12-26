//! The `lore` command line, as a library.
//!
//! The binary is a four-line shell over [`run`]. Everything the CLI *is* —
//! the argument tree, the dispatch — lives here so a test can walk the real
//! [`Cli`] rather than a hand-kept description of it, which would drift from
//! the surface it claims to describe.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod commands;

use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "lore",
    version,
    about = "Knowledge ingestion pipeline for Obsidian"
)]
pub struct Cli {
    /// Path to config file (default: ./config.yaml or ${XDG_CONFIG_HOME:-$HOME/.config}/lorekeeper/config.yaml)
    #[arg(long, global = true, env = "LORE_CONFIG")]
    config: Option<PathBuf>,

    /// Override template directory (default: embedded templates; this overrides them)
    #[arg(long, global = true, env = "LORE_TEMPLATE_DIR")]
    template_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

// Deferred, so a command builds only its own arguments. Build the whole tree before inspecting
// nested commands or arguments; names alone are available without it.
#[derive(clap::Subcommand)]
#[command(defer = true)]
pub enum Command {
    /// Execute a complete job using the configured Claude Code or Codex profile
    Run {
        #[command(flatten)]
        options: commands::run::RunOptions,
    },
    /// Hold a Unix workflow lease across a foreground command and its inherited children
    Workflow {
        /// Wait for another workflow; by default contention refuses without starting COMMAND
        #[arg(long)]
        wait: bool,
        /// Foreground command and literal arguments, after -- (no shell interpretation)
        #[arg(required = true, last = true, num_args = 1..)]
        command: Vec<std::ffi::OsString>,
    },
    /// Scaffold project files interactively
    Init {
        #[command(subcommand)]
        target: InitTarget,
    },
    /// Configure and inspect optional binary-document preprocessing
    Input {
        #[command(subcommand)]
        cmd: commands::input::InputCommand,
    },
    /// Run ingestion for one or all sources
    Ingest {
        /// Source ID (omit to run all enabled sources)
        source: Option<String>,
        /// Override date (YYYY-MM-DD, default: today)
        #[arg(long)]
        date: Option<String>,
        /// Recover bounded closed-day windows from ingest.recovery's explicit start date
        #[arg(long, conflicts_with_all = ["source", "date"])]
        recover: bool,
        /// Preview without writing to vault
        #[arg(long)]
        dry_run: bool,
        /// Wait for exclusive vault access instead of refusing a busy writer (ignored for dry-run)
        #[arg(long)]
        wait_for_vault: bool,
        /// Collect first, then claim a publication workflow; refuse or wait on contention (ignored for dry-run)
        #[arg(long, value_enum)]
        publication_workflow: Option<commands::ingest::PublicationWorkflow>,
    },
    /// Save an HTML article, Markdown or text document into a manual source's inbox
    Fetch {
        /// The HTTP URL to read
        url: String,
        /// Which `manual` source's inbox to write into. Needed only when several are enabled
        #[arg(long)]
        source: Option<String>,
    },
    /// Manage the task board: what is meant to be done, and what carried into today
    Task {
        #[command(subcommand)]
        cmd: commands::task::TaskCommand,
    },
    /// The day, read off the board — committed work, what woke, what is due
    Agenda {
        /// Read the day against this date instead of today (YYYY-MM-DD)
        #[arg(long)]
        date: Option<String>,
        /// Emit the day as JSON — the contract a skill or a script reads
        #[arg(long)]
        json: bool,
    },
    /// The day's knowledge — what the vault learned, and what it saw again
    Brief {
        /// Read the day against this date instead of today (YYYY-MM-DD)
        #[arg(long)]
        date: Option<String>,
        /// Emit the day as JSON — the contract a skill reads
        #[arg(long)]
        json: bool,
    },
    /// Generate synthesis reports
    Synthesis {
        /// Wait for the vault writer instead of failing when another writer is active
        #[arg(long, global = true)]
        wait_for_vault: bool,
        #[command(subcommand)]
        period: commands::synthesis::Period,
    },
    /// One line per subsystem: the installation, task board, source currency, extraction, the
    /// LLM queue, page contracts, the link graph and knowledge reviews — each naming the
    /// command that owns it
    Status {
        /// Emit the rows as JSON — the contract a skill reads
        #[arg(long)]
        json: bool,
    },
    /// Check pipeline health: warn if a source is overdue against ingest.schedule (48h when
    /// unscheduled), its collection is refused, or it has only ever failed
    Health {
        /// Treat first-install (all "never") as failure as well
        #[arg(long)]
        strict: bool,
        /// Emit the report as JSON — the contract a skill reads
        #[arg(long)]
        json: bool,
    },
    /// Audit materialized vault pages against their contracts — text cleanliness, and a section
    /// whose input was recorded and never answered (exits non-zero on any defect, or on a page
    /// it could not read)
    Doctor,
    /// How far each project's knowledge extraction has fallen behind its repository — the
    /// manifests `/lore-extract` writes declare when they were taken and against which commit.
    /// Exits non-zero when any project needs attention, the way `lore health` does for a
    /// source that stopped talking
    Extract {
        #[command(subcommand)]
        cmd: commands::extract::ExtractCommand,
    },
    /// Show personal performance category distribution
    Performance,
    /// Validate config file
    Validate,
    /// Inspect resolved configuration values
    Config {
        #[command(subcommand)]
        cmd: commands::config::ConfigCommand,
    },
    /// Print scheduled-task definitions (ingest, synthesis, maintenance)
    Schedule {
        /// Override the binary path used in the generated entries (default: "lore")
        #[arg(long, default_value = "lore")]
        bin: String,
        /// Output format. `launchd` is preferred on macOS: it runs a job missed during
        /// sleep once the machine wakes, whereas cron drops it.
        #[arg(long, value_enum, default_value_t = commands::schedule::Format::Cron)]
        format: commands::schedule::Format,
        /// launchd label prefix; use a distinct namespace for an isolated installation
        #[arg(long, default_value = "com.lorekeeper")]
        namespace: String,
        /// Absolute launchd log directory (default: ~/Library/Logs/lorekeeper,
        /// or `~/Library/Logs/<namespace>` for a custom namespace)
        #[arg(long)]
        log_dir: Option<std::path::PathBuf>,
    },
    /// Generate wiki/AGENTS.md — single source of truth for page formats
    Schema {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Wait cancellably for vault writer access; configuration changes refuse
        #[arg(long)]
        wait_for_vault: bool,
    },
    /// Prune the ingest log and drained queue files past the configured retention (default 90 days); streaming event logs are permanent, and each source's latest log entry is kept whatever its age
    Maintenance {
        /// Also retire completed queue runs and prune stale pending tasks
        #[arg(long)]
        prune_queue: bool,
        /// Wait for the workflow lease and vault writer instead of skipping work-store
        /// retention or failing while another workflow or writer holds them
        #[arg(long)]
        wait_for_vault: bool,
        /// Also start a new log for each scheduled job whose log in this directory passed 10 MiB,
        /// and keep the full one as `.log.1` in place of the one before it
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
        /// Report what would be pruned, and delete nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Link graph analysis for the vault
    Graph {
        /// Root directory of the vault (overrides config.yaml vault.root)
        #[arg(long, global = true)]
        root: Option<PathBuf>,
        /// Output in JSON format. `ok` matches this command's structural verdict,
        /// not a semantic review of source claims
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: commands::graph::GraphCommand,
    },
    /// Answer which concept page a name addresses — the question the ingest pipeline asks
    /// before it routes an extraction, so a caller can ask it before writing a page
    Resolve {
        /// Names to resolve from one registry read; quote each multiword name
        #[arg(required = true, num_args = 1..)]
        name: Vec<String>,
        /// Emit the answer as JSON
        #[arg(long)]
        json: bool,
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// SQLite knowledge discovery and wiki maintenance
    Wiki {
        #[command(subcommand)]
        cmd: commands::wiki::WikiCommand,
    },
    /// This installation's own lifecycle: what it is, whether it is coherent, and updating it
    #[command(name = "self")]
    Installation {
        #[command(subcommand)]
        cmd: commands::installation::SelfCommand,
    },
    /// Inspect the LLM work queue (`/lore-process` consumes this)
    Queue {
        #[command(subcommand)]
        command: commands::queue::QueueCommand,
    },
    /// Resumable bounded evidence inspections and reductions
    Work {
        #[command(subcommand)]
        command: commands::work::WorkCommand,
    },
}

#[derive(clap::Subcommand)]
pub enum InitTarget {
    /// Interactively write `<vault>/.lorekeeper/credentials.json`
    Credentials {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// Generate wiki/AGENTS.md (page format reference)
    Schema {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
    },
}

/// Parse the process arguments and run the selected command.
#[warn(clippy::large_futures)]
pub async fn run() -> miette::Result<()> {
    // Warnings carry incompleteness a run must disclose — a capped listing, an unresolved
    // dependency, a skipped item — so they print unless RUST_LOG asks for something else.
    // Diagnostics go to stderr: stdout is the JSON and bare-value contract.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing_subscriber::filter::LevelFilter::WARN.into())
                .from_env_lossy(),
        )
        .init();

    let cli = Cli::parse();
    let opts = commands::GlobalOptions {
        config: cli.config,
        template_dir: cli.template_dir,
    };
    let protection = commands::installation::Protection::prepare(&opts, &cli.command)?;

    // `lore graph` has its own exit-code convention (0=sound, 1=contradicted, 2=error) so
    // it returns ExitCode directly instead of going through miette.
    if let Command::Graph {
        root,
        json,
        command,
    } = cli.command
    {
        let code = Box::pin(commands::graph::run(&opts, command, json, root)).await;
        std::process::exit(code);
    }

    // Its exit code IS the answer — 0 owned, 1 absent, 2 ambiguous — so it bypasses miette
    // for the same reason `graph` does.
    if let Command::Resolve { name, json, root } = cli.command {
        let code = Box::pin(commands::resolve::run(&opts, name, json, root)).await;
        std::process::exit(code);
    }

    // A parent run classifies a failed child from this report, never from its exit code.
    let result = dispatch(cli.command, opts, &protection).await;
    if let Err(error) = &result {
        commands::drift::report_child_failure(error);
    }
    result
}

async fn dispatch(
    command: Command,
    opts: commands::GlobalOptions,
    protection: &commands::installation::Protection,
) -> miette::Result<()> {
    match command {
        Command::Run { options } => {
            Box::pin(commands::run::run(
                &opts,
                protection.installation(),
                options,
            ))
            .await
        }
        Command::Workflow { wait, command } => {
            Box::pin(commands::workflow::run(
                &opts,
                protection.installation(),
                wait,
                command,
            ))
            .await
        }
        Command::Init { target } => match target {
            InitTarget::Credentials { vault } => {
                Box::pin(commands::init::credentials(&opts, vault)).await
            }
            InitTarget::Schema { root } => Box::pin(commands::schema::run(&opts, root)).await,
        },
        Command::Input { cmd } => Box::pin(commands::input::run(&opts, cmd)).await,
        Command::Validate => Box::pin(commands::validate::run(&opts)).await,
        Command::Config { cmd } => Box::pin(commands::config::run(&opts, cmd)).await,
        Command::Schema {
            root,
            wait_for_vault,
        } => Box::pin(commands::schema::run_with_wait(&opts, root, wait_for_vault)).await,
        Command::Status { json } => Box::pin(commands::status::run(&opts, json)).await,
        Command::Ingest {
            source,
            date,
            recover,
            dry_run,
            wait_for_vault,
            publication_workflow,
        } => {
            if recover {
                Box::pin(commands::ingest::recovery::run(
                    &opts,
                    dry_run,
                    wait_for_vault,
                    publication_workflow,
                ))
                .await
            } else {
                Box::pin(commands::ingest::run(
                    &opts,
                    source,
                    date,
                    dry_run,
                    wait_for_vault,
                    publication_workflow,
                ))
                .await
            }
        }
        Command::Task { cmd } => Box::pin(commands::task::run(&opts, cmd)).await,
        Command::Fetch { url, source } => Box::pin(commands::fetch::run(&opts, &url, source)).await,
        Command::Brief { date, json } => Box::pin(commands::brief::run(&opts, date, json)).await,
        Command::Agenda { date, json } => Box::pin(commands::agenda::run(&opts, date, json)).await,
        Command::Synthesis {
            period,
            wait_for_vault,
        } => Box::pin(commands::synthesis::run(&opts, period, wait_for_vault)).await,
        Command::Health { strict, json } => {
            Box::pin(commands::health::run(&opts, strict, json)).await
        }
        Command::Doctor => Box::pin(commands::doctor::run(&opts)).await,
        Command::Extract { cmd } => Box::pin(commands::extract::run(&opts, cmd)).await,
        Command::Performance => Box::pin(commands::performance::run(&opts)).await,
        Command::Schedule {
            bin,
            format,
            namespace,
            log_dir,
        } => {
            Box::pin(commands::schedule::run(
                &opts,
                &bin,
                format,
                &namespace,
                log_dir.as_deref(),
            ))
            .await
        }
        Command::Maintenance {
            dry_run,
            wait_for_vault,
            prune_queue,
            log_dir,
        } => {
            Box::pin(commands::maintenance::run(
                &opts,
                dry_run,
                wait_for_vault,
                prune_queue,
                log_dir.as_deref(),
            ))
            .await
        }
        Command::Graph { .. } | Command::Resolve { .. } => unreachable!(),
        Command::Wiki { cmd } => Box::pin(commands::wiki::run(&opts, cmd)).await,
        Command::Installation { cmd } => Box::pin(commands::installation::run(&opts, cmd)).await,
        Command::Queue { command } => Box::pin(commands::queue::run(&opts, command)).await,
        Command::Work { command } => Box::pin(commands::work::run(&opts, command)).await,
    }
}
