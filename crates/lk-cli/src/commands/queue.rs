pub(super) mod application;
pub(super) mod check;
mod classification;
mod packet;
pub(super) mod readiness;
mod regenerate;
pub(super) mod rejections;
mod retention;
pub(super) mod synthesis;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lk_queue::{QueueFile, QueueTask};
use miette::IntoDiagnostic;

use super::{find_config, load_config_with_revision};

#[derive(clap::Subcommand)]
pub enum QueueCommand {
    /// Verify no current tasks, blocked inputs, staged results or interrupted mutations remain.
    Check {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Classify every pending queue task against its target page. `/lore-process`
    /// consults this instead of comparing hashes itself: it processes `current` tasks,
    /// skips `done` ones (this exact input is already answered on the page), drops
    /// `stale` ones (the page was re-rendered by a newer ingest), and reports
    /// `missing-target`. The guard is computed here in tested Rust, not in prose.
    Status {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
        /// List only tasks with this classification; the counts still cover the whole queue
        #[arg(long, value_enum)]
        status: Option<TaskStatus>,
        /// Output in JSON format. `ok` is always true: classifying a queue is not a verdict
        /// on it, and this exits 0 over any queue it can describe
        #[arg(long)]
        json: bool,
    },
    /// Apply staged semantic sections, concept extractions and syntheses.
    ///
    /// Validate pending task identity and the exact target revision before publishing
    /// sections and completion markers. Synthesis also validates cited source revisions.
    /// Superseded task inputs are dropped; changed target files require regenerated results.
    /// Publication requires the original retained task and captured read scope.
    Apply {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Report what would be written, and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Emit typed task outcomes and retained rejection scopes as JSON.
        #[arg(long)]
        json: bool,
        /// Wait cancellably for vault writer access (ignored for dry-run)
        #[arg(long)]
        wait_for_vault: bool,
    },
    /// Regenerate one retained task from its original input, without remote fetching.
    Regenerate {
        /// Exact task id retained once in the pending or processed queue
        #[arg(long)]
        task_id: String,
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Validate retained inputs and report the request without writing or recovering
        #[arg(long)]
        dry_run: bool,
    },
    /// Export a read-only evidence packet for selected current synthesis tasks.
    Packet {
        /// Current synthesis task id to include; repeat to share a deduplicated source table
        #[arg(long = "task-id", required = true)]
        task_ids: Vec<String>,
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Include exact source and target text in stdout (default: metadata only)
        #[arg(long)]
        include_content: bool,
    },
    /// Print the number of tasks that still need an LLM session — the count a drain would
    /// actually do work for — as a bare integer on stdout, and nothing else.
    ///
    /// `status` is written for a human and `--json` needs a JSON parser; a scheduled script
    /// deciding whether to spend an LLM session on the queue should not have to grep prose
    /// or take a dependency on `jq` to learn one number. A task already answered on its page
    /// is not work, so it is not counted — otherwise the script spends a session on a queue
    /// with nothing to do.
    Count {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Leave the pending queue holding only work that still needs an LLM session, using the
    /// same classification as `status`.
    ///
    /// `stale` and `missing-target` tasks are exactly what `/lore-process` would drop
    /// without editing anything, so removing them is that drop performed deterministically,
    /// without spending a session. A `done` task's answer is on the page, so it moves to
    /// `processed/` history even while its run still holds work: every reader of the pending
    /// queue then pays for current work, not for what was already answered. A run whose
    /// every task is `done` moves there whole. A file left holding nothing never edited a
    /// page, so it is deleted rather than archived. Rewrites are atomic; a file needing no
    /// change is left byte-identical.
    Prune {
        /// Vault root override (default: vault.root from config)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output in JSON format. `ok` is the verdict the exit code carries: false when work
        /// is left that no drain can do
        #[arg(long)]
        json: bool,
        /// Classify and report only; write and delete nothing
        #[arg(long)]
        dry_run: bool,
    },
}

/// Where a queued task stands against its target page. Two independent questions decide
/// it: is the page still the one this task was made for (declared format, input hash,
/// existence), and has
/// the work already been done (completion marker). Only a task that passes the first and
/// fails the second is work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    /// The page declares the expected format, its input equals the task's hash, and no completion
    /// marker matches it — process it.
    Current,
    /// On the expected page format, `llm_inputs.<key>_done` equals the task's hash: this exact input
    /// has been answered. Nothing is left to do, and nothing was lost.
    Done,
    /// The page was re-rendered with a different input after this task was queued —
    /// drop it; a newer task carries the current hash.
    Stale,
    /// The target has unreadable bytes, malformed frontmatter or an incompatible declared
    /// format. Nothing can be decided about the task, so it is neither work nor dead.
    ///
    /// Reported and RETAINED. A repair of the page brings it back, which is what separates
    /// this from `MissingTarget`; dropping it would discard work a one-line fix restores.
    /// Per task rather than per run, because the likeliest author of unparseable frontmatter is
    /// the drain itself stamping a marker — and one mangled page must not make `count`,
    /// `status` and `prune` all fail, which leaves the scheduled drain skipping every night
    /// with no janitor able to clear it. Semantic selection passes over it, and a native run
    /// reports it held without pausing, so a repair is the only step it waits on.
    Unreadable,
    /// There is nowhere to land: the target page is gone, OR it no longer carries the
    /// section this task names.
    ///
    /// A page's headings come from the render, and the anchor was recorded by the render
    /// that created the task — so an anchor the page does not carry means the heading
    /// vocabulary changed since (a `vault.locale` switch, a custom `--template-dir`), and
    /// every later render uses the new one. Waiting cannot fix it. Nothing is lost by
    /// dropping: the page carries no completion marker for this input, so the next ingest
    /// that re-renders it re-enqueues the work under the heading the page now has — the
    /// same self-healing an unparseable result file relies on.
    MissingTarget,
    /// The task's target address does not resolve to a vault path, or a link left at it names
    /// an entry that is gone, so no page can answer it and nothing proved one absent. Neither
    /// work nor dead: no session can do it, and dropping it would erase its retained input.
    /// Reported and retained until the queue line or the link is repaired; semantic selection
    /// and a native run's queue check refuse it, so a scheduled operation pauses for that
    /// repair.
    InvalidTarget,
    /// The task's retained request cannot be answered as recorded: its generation policy or
    /// retained input fails validation, its synthesis citations are missing, unparseable, not
    /// the set its cache identity names or invalid as addresses or selectors, or the immutable
    /// RSS payload a citation itself selects is gone or altered. No repair of a page answers
    /// it, so it is neither work nor dead: reported and retained until its queue line or the
    /// capture is repaired, or a regeneration replaces it. Its target is known, so it keeps back
    /// only itself: semantic selection passes over it, readiness treats its target as
    /// unfinished, and a native run reports it held without pausing.
    InvalidRequest,
}

/// A pending task that waits for a repair rather than for work (`Unreadable`,
/// `InvalidRequest`). Its target is known, so it keeps back only that target.
#[derive(Clone, Debug)]
pub(crate) struct HeldTask {
    task_id: String,
    target: String,
    status: TaskStatus,
    repair: &'static str,
}

impl HeldTask {
    fn build(task: &QueueTask, status: TaskStatus) -> Option<Self> {
        status.awaited_repair().map(|repair| Self {
            task_id: task.task_id.clone(),
            target: task.target.vault_path.clone(),
            status,
            repair,
        })
    }

    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    pub(crate) fn status(&self) -> TaskStatus {
        self.status
    }

    /// Why its target is held, as a native run reports it.
    pub(crate) fn reason(&self) -> String {
        format!(
            "task {} is {}; it awaits {}",
            self.task_id,
            self.status.as_str(),
            self.repair
        )
    }
}

/// A target that reads as not found: `MissingTarget` when nothing is there, `InvalidTarget`
/// when a link at the address or at one of its ancestors still names an entry whose
/// destination is gone.
fn missing_or_dangling(root: &Path, target: &Path) -> TaskStatus {
    if lk_vault::is_dangling(root, target) {
        TaskStatus::InvalidTarget
    } else {
        TaskStatus::MissingTarget
    }
}

/// Which queued artifact is being classified. They share every fact about the target page
/// and differ on one question.
///
/// A TASK is a REQUEST for work, so a section already answered for its input makes it
/// redundant. A RESULT is the ANSWER, in flight: it exists and has not been written to the
/// page yet. For concepts the completion marker is stamped by the very edit that writes
/// them, so asking a result whether the page is already answered would discard the value
/// that is about to answer it — permanently and silently, since the marker then keeps the
/// empty section looking cached and nothing re-enqueues.
///
/// Ignoring the marker is safe rather than merely necessary: re-applying a result
/// reproduces the page, because `accumulate_concepts` dedups citations by id and the
/// concept merge preserves everything an earlier application wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Artifact {
    Task,
    Result,
}

impl TaskStatus {
    /// Whether a task that has this status, after it was selected as current, means its
    /// inputs moved on, as those of one left unreadable or invalid do: an editor is writing its
    /// page, a page it cites left, or a capture it cites was lost. Each keeps back only its own
    /// target. An unresolvable target names nothing to keep back, so it is a fault at once.
    pub(in crate::commands) fn is_input_change(self) -> bool {
        match self {
            TaskStatus::Done
            | TaskStatus::Stale
            | TaskStatus::MissingTarget
            | TaskStatus::Unreadable
            | TaskStatus::InvalidRequest => true,
            TaskStatus::Current | TaskStatus::InvalidTarget => false,
        }
    }

    /// The repair a task with this status waits for while its target is known, so it keeps
    /// back only that target. Work, dead tasks and an unresolvable target await none.
    fn awaited_repair(self) -> Option<&'static str> {
        match self {
            TaskStatus::Unreadable => Some("the repair of its page or the evidence it cites"),
            TaskStatus::InvalidRequest => Some("the repair of its queue line or capture"),
            TaskStatus::Current
            | TaskStatus::Done
            | TaskStatus::Stale
            | TaskStatus::MissingTarget
            | TaskStatus::InvalidTarget => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Current => "current",
            TaskStatus::Done => "done",
            TaskStatus::Stale => "stale",
            TaskStatus::MissingTarget => "missing-target",
            TaskStatus::Unreadable => "unreadable",
            TaskStatus::InvalidTarget => "invalid-target",
            TaskStatus::InvalidRequest => "invalid-request",
        }
    }

    /// Whether this task still needs an LLM session. The one question `lore queue count`
    /// answers for a scheduled script deciding whether to spend one.
    fn is_work(self) -> bool {
        matches!(self, TaskStatus::Current)
    }
}

// Spelled by `TaskStatus::as_str`, the same name the JSON reports, without the variant
// rationale a derive would print as option help.
impl clap::ValueEnum for TaskStatus {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            Self::Current,
            Self::Done,
            Self::Stale,
            Self::MissingTarget,
            Self::Unreadable,
            Self::InvalidTarget,
            Self::InvalidRequest,
        ]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.as_str()))
    }
}

struct TaskReport {
    task_id: String,
    kind: String,
    created_at: jiff::Timestamp,
    vault_path: String,
    status: TaskStatus,
    target_revision: Option<String>,
    generation_policy: Option<String>,
}

pub async fn run(opts: &super::GlobalOptions, cmd: QueueCommand) -> miette::Result<()> {
    match cmd {
        QueueCommand::Check { root } => check::run(opts, root),
        QueueCommand::Regenerate {
            task_id,
            root,
            dry_run,
        } => regenerate::run(opts, root, task_id, dry_run),
        QueueCommand::Packet {
            task_ids,
            root,
            include_content,
        } => packet::run(opts, root, task_ids, include_content),
        QueueCommand::Status { root, status, json } => {
            let (vault_root, _) = resolve_vault_root(opts, root)?;
            print_status(&queue_status(&vault_root, status)?, json);
            Ok(())
        }
        QueueCommand::Count { root } => count(opts, root).await,
        QueueCommand::Apply {
            root,
            dry_run,
            json,
            wait_for_vault,
        } => apply(opts, root, dry_run, json, wait_for_vault).await,
        QueueCommand::Prune {
            root,
            json,
            dry_run,
        } => prune(opts, root, json, dry_run).await,
    }
}

/// The vault a queue command addresses and the configuration its writes revalidate; an
/// explicit root loads none.
fn resolve_vault_root(
    opts: &super::GlobalOptions,
    root: Option<PathBuf>,
) -> miette::Result<(PathBuf, super::ConfigurationPin)> {
    resolve_vault(opts, root).map(|(root, pin, _)| (root, pin))
}

/// The vault a queue command acts on, with the configuration that selected it; a `--root`
/// override selects no configuration.
fn resolve_vault(
    opts: &super::GlobalOptions,
    root: Option<PathBuf>,
) -> miette::Result<(
    PathBuf,
    super::ConfigurationPin,
    Option<lk_core::config::Config>,
)> {
    let (root, pin, config) = match root {
        Some(root) => (
            super::resolve_root_override(root)?,
            super::ConfigurationPin::Absent,
            None,
        ),
        None => {
            let (config, pin) = super::load_pinned_config(opts)?;
            (config.vault.root_path(), pin, Some(config))
        }
    };
    Ok((super::workflow::bind_root(root)?, pin, config))
}

/// A selected task that is no longer current pending work, with the status its target now
/// has (`None`: the task left the pending queue).
#[derive(Debug, Clone)]
pub(in crate::commands) struct TaskNotCurrent {
    pub status: Option<TaskStatus>,
    pub detail: String,
}

impl TaskNotCurrent {
    /// Whether the task's inputs moved on (answered, re-rendered, removed or left unreadable, or
    /// the task left the queue), rather than its target being unresolvable, which is a fault to
    /// repair.
    pub(in crate::commands) fn is_input_change(&self) -> bool {
        self.status.is_none_or(TaskStatus::is_input_change)
    }
}

impl std::fmt::Display for TaskNotCurrent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.detail.fmt(formatter)
    }
}

impl std::error::Error for TaskNotCurrent {}
impl miette::Diagnostic for TaskNotCurrent {}

/// A synthesis whose concept's own audit records cannot be read. Only that target waits for
/// their repair: planning defers it and apply leaves its result staged.
#[derive(Debug, Clone)]
pub(in crate::commands) struct SynthesisHeld {
    pub concept: String,
    pub reason: String,
}

impl std::fmt::Display for SynthesisHeld {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "synthesis of {} is held: {}",
            self.concept, self.reason
        )
    }
}

impl std::error::Error for SynthesisHeld {}
impl miette::Diagnostic for SynthesisHeld {}

/// A staged result whose task keeps back only its target until a repair: the target or the
/// evidence it cites cannot be read (`Unreadable`), or the retained request is invalid or names
/// a capture that is gone (`InvalidRequest`). Apply leaves the result staged, and the repair
/// brings it back to validation.
#[derive(Debug, Clone)]
pub(in crate::commands) struct ResultHeld {
    target: String,
    repair: &'static str,
    /// Whether a task identity is provable: a request that fails its own validation or an
    /// unreadable target proves none.
    identified: bool,
}

impl ResultHeld {
    pub(in crate::commands) fn of(task: &QueueTask, status: TaskStatus) -> Option<Self> {
        let repair = match status {
            TaskStatus::Unreadable => "its page or the evidence it cites",
            TaskStatus::InvalidRequest => "its queue line or the capture it names",
            _ => return None,
        };
        Some(Self {
            target: task.target.vault_path.clone(),
            repair,
            identified: status != TaskStatus::Unreadable
                && task.validate_retained_input().is_ok()
                && task.generation_policy().is_ok(),
        })
    }

    /// A target page that binds an RSS original which is gone or altered.
    pub(in crate::commands) fn lost_capture(task: &QueueTask) -> Self {
        Self {
            target: task.target.vault_path.clone(),
            repair: "the RSS original its page binds",
            identified: true,
        }
    }

    /// The held group's task identity, where it is provable.
    pub(in crate::commands) fn identity(
        &self,
        root: &Path,
        task: &QueueTask,
    ) -> miette::Result<Option<application::TaskIdentity>> {
        self.identified
            .then(|| application::TaskIdentity::capture(root, task))
            .transpose()
    }
}

/// Leaves an extraction group staged for the repair `held` names.
fn hold_extraction(
    report: &mut application::Report,
    root: &Path,
    task: &QueueTask,
    result: &lk_queue::TaskResult,
    snapshots: &[application::ProposalSnapshot],
    held: ResultHeld,
) -> miette::Result<()> {
    eprintln!(
        "  held {} ({}): {held}",
        result.task_id, result.target.vault_path
    );
    let identity = held.identity(root, task)?;
    application::hold_group(report, identity, snapshots, held.to_string())
}

impl std::fmt::Display for ResultHeld {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "result for {} is held until the repair of {}",
            self.target, self.repair
        )
    }
}

impl std::error::Error for ResultHeld {}
impl miette::Diagnostic for ResultHeld {}

pub(super) fn current_task(root: &Path, task_id: &str) -> miette::Result<QueueTask> {
    select_task(root, task_id, TaskSelection::Current)
}

pub(super) fn current_task_controlled(
    root: &Path,
    task_id: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<QueueTask> {
    select_task_controlled(root, task_id, TaskSelection::Current, read)
}

/// Called under vault then queue claims; retain the exact request during replay.
#[cfg(unix)]
pub(super) fn guard_current_task(
    root: &Path,
    task: &QueueTask,
    plan: &mut lk_vault::MutationPlan,
) -> miette::Result<()> {
    use miette::IntoDiagnostic;
    let current = current_task(root, &task.task_id)?;
    if serde_json::to_value(&current).into_diagnostic()?
        != serde_json::to_value(task).into_diagnostic()?
    {
        return Err(miette::miette!("current task changed before recovery"));
    }
    let mut found = false;
    for path in pending_queue_files(&root.join(".lorekeeper/queue"))? {
        let (raw, file) = lk_queue::read_tasks_snapshot(&path).into_diagnostic()?;
        if !file.is_rewritable() {
            return Err(miette::miette!(
                "unparseable queue prevents discovery recovery"
            ));
        }
        if let Some(entry) = file
            .tasks
            .iter()
            .find(|entry| entry.task_id == task.task_id)
        {
            if found {
                return Err(miette::miette!("ambiguous task during discovery recovery"));
            }
            if serde_json::to_value(entry).into_diagnostic()?
                != serde_json::to_value(task).into_diagnostic()?
            {
                return Err(miette::miette!(
                    "current task changed during recovery capture"
                ));
            }
            found = true;
            plan.require(
                path.strip_prefix(root).into_diagnostic()?,
                String::from_utf8(raw).into_diagnostic()?,
                lk_vault::Pin::Editable,
            );
        }
    }
    if !found {
        return Err(miette::miette!(
            "task disappeared before discovery recovery"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum TaskSelection {
    Current,
    /// Publication keeps per-result isolation: matching typed work remains usable
    /// beside unrelated unparseable lines. Extraction results may also be reapplied
    /// after their completion marker was published.
    CurrentOrDoneExtraction,
}

/// The pending tasks semantic selection can act on, and those it passes over because each
/// awaits a repair.
#[derive(Debug)]
pub(super) struct CurrentTasks {
    pub current: Vec<QueueTask>,
    pub held: Vec<HeldTask>,
}

pub(super) fn current_tasks_controlled(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<CurrentTasks> {
    read.check().into_diagnostic()?;
    let pending = read_pending_tasks_controlled(&root.join(".lorekeeper/queue"), read);
    read.check().into_diagnostic()?;
    let pending = pending?;
    if pending.unparseable != 0 {
        return Err(miette::miette!(
            "unparseable pending tasks prevent selecting semantic work"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut revisions = BTreeMap::new();
    let mut selected = CurrentTasks {
        current: Vec::new(),
        held: Vec::new(),
    };
    for task in pending.tasks.into_values() {
        read.check().into_diagnostic()?;
        if !seen.insert(task.task_id.clone()) {
            return Err(miette::miette!(
                "ambiguous pending task id: {}",
                task.task_id
            ));
        }
        let status = classify_with_reader_controlled(
            root,
            &task,
            &mut revisions,
            Artifact::Task,
            &mut |path| selection_text(root, path, read),
            read,
        )?
        .status;
        match status {
            TaskStatus::Current => selected.current.push(task),
            TaskStatus::InvalidTarget => {
                return Err(miette::miette!(
                    "pending task {} names a target that resolves to no page; repair or retire it",
                    task.task_id
                ));
            }
            TaskStatus::Unreadable | TaskStatus::InvalidRequest => {
                selected.held.extend(HeldTask::build(&task, status))
            }
            TaskStatus::Done | TaskStatus::Stale | TaskStatus::MissingTarget => {}
        }
    }
    read.check().into_diagnostic()?;
    Ok(selected)
}

#[cfg(any(unix, test))]
pub(super) fn tasks_completed_controlled(
    root: &Path,
    tasks: &[QueueTask],
    read: &lk_vault::ReadControl,
) -> miette::Result<bool> {
    read.check().into_diagnostic()?;
    let mut revisions = BTreeMap::new();
    for task in tasks {
        if classify_task_controlled(root, task, &mut revisions, read)? != TaskStatus::Done {
            return Ok(false);
        }
    }
    read.check().into_diagnostic()?;
    Ok(true)
}

pub(super) fn select_task(
    root: &Path,
    task_id: &str,
    selection: TaskSelection,
) -> miette::Result<QueueTask> {
    select_task_controlled(root, task_id, selection, &lk_vault::ReadControl::default())
}

pub(super) fn select_task_controlled(
    root: &Path,
    task_id: &str,
    selection: TaskSelection,
    control: &lk_vault::ReadControl,
) -> miette::Result<QueueTask> {
    control.check().into_diagnostic()?;
    PendingTasks::load_controlled(root, control)?
        .select_controlled(root, task_id, selection, control)
}

/// The pending queue as one read captured it. A preparation checkpoint selects each of
/// its tasks from one snapshot; rereading the queue per task costs its full size each time.
pub(super) struct PendingTasks {
    tasks: BTreeMap<(String, String), QueueTask>,
    unparseable: usize,
}

impl PendingTasks {
    pub(super) fn load_controlled(
        root: &Path,
        control: &lk_vault::ReadControl,
    ) -> miette::Result<Self> {
        read_pending_tasks_controlled(&root.join(".lorekeeper/queue"), control)
    }

    pub(super) fn current_controlled(
        &self,
        root: &Path,
        task_id: &str,
        control: &lk_vault::ReadControl,
    ) -> miette::Result<QueueTask> {
        self.select_controlled(root, task_id, TaskSelection::Current, control)
    }

    fn select_controlled(
        &self,
        root: &Path,
        task_id: &str,
        selection: TaskSelection,
        control: &lk_vault::ReadControl,
    ) -> miette::Result<QueueTask> {
        control.check().into_diagnostic()?;
        if self.unparseable != 0 && matches!(selection, TaskSelection::Current) {
            return Err(miette::miette!(
                "unparseable pending tasks prevent selecting semantic work"
            ));
        }
        let mut selected = self.tasks.values().filter(|task| task.task_id == task_id);
        let task = selected
            .next()
            .ok_or_else(|| {
                miette::Report::new(TaskNotCurrent {
                    status: None,
                    detail: format!("current task not found: {task_id}"),
                })
            })?
            .clone();
        if selected.next().is_some() {
            return Err(miette::miette!("ambiguous pending task id: {task_id}"));
        }
        let status = classify_with_reader_controlled(
            root,
            &task,
            &mut BTreeMap::new(),
            Artifact::Task,
            &mut |path| selection_text(root, path, control),
            control,
        )?
        .status;
        let mut allowed = status == TaskStatus::Current
            || (matches!(selection, TaskSelection::CurrentOrDoneExtraction)
                && status == TaskStatus::Done
                && task.kind == lk_queue::TaskKind::ExtractConcepts);
        if allowed && status == TaskStatus::Done {
            let target = resolve_target_path(&task.target.vault_path)
                .ok_or_else(|| miette::miette!("invalid extraction target"))?;
            allowed = classify_against_page_controlled(
                root,
                &target,
                task.target.kind,
                &task.cache_hash,
                &task.anchors(),
                Artifact::Result,
                control,
            )? == TaskStatus::Current;
        }
        if !allowed {
            return Err(miette::Report::new(TaskNotCurrent {
                status: Some(status),
                detail: format!("task {task_id} is {}, not current", status.as_str()),
            }));
        }
        task.validate_retained_input()
            .map_err(|e| miette::miette!("{e}"))?;
        task.generation_policy()
            .map_err(|e| miette::miette!("{e}"))?;
        control.check().into_diagnostic()?;
        Ok(task)
    }
}

/// Pending queue files, sorted by name (run-id order). `.jsonl` only — skips the
/// `processed/` subdir and any `.jsonl.tmp`.
fn pending_queue_files(queue_dir: &Path) -> miette::Result<Vec<PathBuf>> {
    pending_queue_files_controlled(queue_dir, &lk_vault::ReadControl::default())
}

fn pending_queue_files_controlled(
    queue_dir: &Path,
    control: &lk_vault::ReadControl,
) -> miette::Result<Vec<PathBuf>> {
    control.check().into_diagnostic()?;
    let entries = std::fs::read_dir(queue_dir);
    control.check().into_diagnostic()?;
    let entries = match entries {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(miette::miette!("read {}: {error}", queue_dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        control.check().into_diagnostic()?;
        let path = entry
            .map_err(|error| miette::miette!("read {}: {error}", queue_dir.display()))?
            .path();
        if path.extension().and_then(|suffix| suffix.to_str()) == Some("jsonl") {
            files.push(path);
        }
    }
    files.sort();
    control.check().into_diagnostic()?;
    Ok(files)
}

/// A page read only to select work. Preparation captures its inputs afresh and publication
/// guards read current bytes, so selection may take a page an earlier read under the same
/// control returned while the file keeps its stamp.
fn selection_text(
    root: &Path,
    path: &Path,
    read: &lk_vault::ReadControl,
) -> Result<String, lk_vault::VaultError> {
    Ok(read
        .page_text(&lk_vault::page_path(root, path)?)?
        .0
        .to_string())
}

fn read_tasks(file: &Path) -> miette::Result<QueueFile> {
    lk_queue::read_tasks(file).map_err(|e| miette::miette!("read {}: {e}", file.display()))
}

fn read_tasks_controlled(
    file: &Path,
    control: &lk_vault::ReadControl,
) -> miette::Result<QueueFile> {
    match control.kept_file_bytes(file) {
        Ok(Some(raw)) => lk_queue::decode_tasks(file, &raw)
            .map_err(|error| miette::miette!("read {}: {error}", file.display())),
        Ok(None) => read_tasks(file),
        Err(error) => Err(miette::miette!("read {}: {error}", file.display())),
    }
}

fn read_pending_tasks(queue: &Path) -> miette::Result<PendingTasks> {
    read_pending_tasks_controlled(queue, &lk_vault::ReadControl::default())
}

fn read_pending_tasks_controlled(
    queue: &Path,
    control: &lk_vault::ReadControl,
) -> miette::Result<PendingTasks> {
    control.check().into_diagnostic()?;
    let mut pending = PendingTasks {
        tasks: BTreeMap::new(),
        unparseable: 0,
    };
    for file in pending_queue_files_controlled(queue, control)? {
        control.check().into_diagnostic()?;
        let captured = read_tasks_controlled(&file, control);
        control.check().into_diagnostic()?;
        let read = match captured {
            Ok(read) => read,
            Err(_) if lk_queue::is_retired(&file) => continue,
            Err(error) => return Err(error),
        };
        pending.unparseable += read.unparseable;
        for task in read.tasks {
            control.check().into_diagnostic()?;
            let key = (task.task_id.clone(), task.cache_hash.clone());
            if pending.tasks.insert(key, task).is_some() {
                return Err(miette::miette!("duplicate task identity in pending queue"));
            }
        }
    }
    control.check().into_diagnostic()?;
    Ok(pending)
}

/// A deliberate evidence edit must not strand work or race an unpublished draft.
/// Called under the vault mutation claim followed by the queue writer claim.
pub(super) fn require_citation_origin_quiescent(root: &Path, origin: &Path) -> miette::Result<()> {
    let queue = root.join(".lorekeeper/queue");
    let pending = read_pending_tasks(&queue)?;
    if pending.unparseable != 0 {
        return Err(miette::miette!(
            "unparseable pending work prevents citation retraction"
        ));
    }
    let addresses_origin = |address: &str| -> miette::Result<bool> {
        let Some(path) = resolve_target_path(address) else {
            return Ok(false);
        };
        if path == origin {
            return Ok(true);
        }
        if lk_vault::page_path(root, &path).is_err() {
            return Ok(false);
        }
        lk_vault::same_existing_entry(root, &path, origin)
            .map_err(|error| miette::miette!("compare queued origin address: {error}"))
    };
    let touches = |task: &QueueTask| -> miette::Result<bool> {
        if addresses_origin(&task.target.vault_path)? {
            return Ok(true);
        }
        if let Some(citations) = task.input.get("citations").and_then(|v| v.as_array()) {
            for path in citations
                .iter()
                .filter_map(|citation| citation.get("path").and_then(|v| v.as_str()))
            {
                if addresses_origin(path)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    let mut revisions = BTreeMap::new();
    for task in pending.tasks.values() {
        if !touches(task)? {
            continue;
        }
        if matches!(
            classify_task(root, task, &mut revisions)?,
            TaskStatus::Current
                | TaskStatus::Unreadable
                | TaskStatus::MissingTarget
                | TaskStatus::InvalidTarget
                | TaskStatus::InvalidRequest
        ) {
            return Err(miette::miette!(
                "pending task {} touches citation origin; finish or repair it first",
                task.task_id
            ));
        }
    }
    let batch =
        lk_queue::read_results(&queue).map_err(|e| miette::miette!("read queue results: {e}"))?;
    if !batch.unreadable.is_empty() {
        return Err(miette::miette!(
            "unreadable staged results prevent citation retraction"
        ));
    }
    let mut staged: Vec<(String, String)> = batch
        .ready
        .into_iter()
        .map(|(_, result)| {
            if addresses_origin(&result.target.vault_path)? {
                return Err(miette::miette!(
                    "staged extraction {} targets citation origin",
                    result.task_id
                ));
            }
            Ok((result.task_id, result.cache_hash))
        })
        .collect::<miette::Result<_>>()?;
    let entries = match std::fs::read_dir(queue.join(lk_queue::RESULTS_SUBDIR)) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(miette::miette!("read staged results: {e}")),
    };
    for entry in entries.into_iter().flatten() {
        let path = entry
            .map_err(|e| miette::miette!("read staged result: {e}"))?
            .path();
        let name = path.to_string_lossy();
        let section = name.ends_with(lk_queue::SECTION_RESULT_SUFFIX);
        if !section && !name.ends_with(lk_queue::SYNTHESIS_RESULT_SUFFIX) {
            continue;
        }
        let raw =
            std::fs::read(&path).map_err(|e| miette::miette!("read {}: {e}", path.display()))?;
        let identity = if section {
            serde_json::from_slice::<lk_queue::SectionResult>(&raw)
                .map(|r| (r.task_id, r.cache_hash))
        } else {
            serde_json::from_slice::<lk_queue::SynthesisResult>(&raw)
                .map(|r| (r.task_id, r.cache_hash))
        }
        .map_err(|e| miette::miette!("unreadable staged result {}: {e}", path.display()))?;
        staged.push(identity);
    }
    for identity in staged {
        let task = pending.tasks.get(&identity).ok_or_else(|| {
            miette::miette!(
                "unmatched staged result {} prevents citation retraction",
                identity.0
            )
        })?;
        if touches(task)? {
            return Err(miette::miette!(
                "staged result {} touches citation origin; finish or repair it first",
                task.task_id
            ));
        }
    }
    Ok(())
}

pub(super) fn claim_writer(
    queue_dir: &Path,
    dry_run: bool,
) -> miette::Result<Option<std::fs::File>> {
    if dry_run {
        return Ok(None);
    }
    match lk_queue::claim_queue(queue_dir)
        .map_err(|error| miette::miette!("claim queue: {error}"))?
    {
        lk_queue::QueueClaim::Held(file) => Ok(Some(file)),
        lk_queue::QueueClaim::Busy => Err(miette::miette!(
            "another queue writer is materializing or pruning this queue; retry after it finishes"
        )),
        lk_queue::QueueClaim::Unavailable(error) => Err(miette::miette!(
            "cannot safely claim the queue writer lock: {error}"
        )),
    }
}

async fn apply(
    opts: &super::GlobalOptions,
    root: Option<PathBuf>,
    dry_run: bool,
    json: bool,
    wait_for_vault: bool,
) -> miette::Result<()> {
    let report = match open_application(opts, root, dry_run, wait_for_vault).await {
        Ok((root, mutation, config, config_revision)) => {
            apply_staged(
                opts,
                &config,
                &config_revision,
                &root,
                mutation.as_ref(),
                &lk_vault::ReadControl::default().with_page_reuse(&root),
            )
            .await
        }
        Err(error) => {
            let mut report = application::Report::new(dry_run);
            report.fail(error);
            report
        }
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| miette::miette!("{error}"))?
        );
    }
    if report.ok {
        Ok(())
    } else if let Some(fatal) = &report.fatal {
        Err(miette::miette!(
            "queue application stopped: {}",
            fatal.detail
        ))
    } else {
        Err(miette::miette!(
            "queue application is incomplete; rejected proposals and unfinished work are retained"
        ))
    }
}

/// The vault and configuration an application runs under, with the writer session a dry run
/// does without.
async fn open_application(
    opts: &super::GlobalOptions,
    root: Option<PathBuf>,
    dry_run: bool,
    wait_for_vault: bool,
) -> miette::Result<(
    PathBuf,
    Option<lk_vault::MutationSession>,
    lk_core::config::Config,
    String,
)> {
    let config_path = find_config(opts)?;
    let (config, config_revision) = load_config_with_revision(&config_path)?;
    let pin = super::ConfigurationPin::from_loaded(config_path, config_revision.clone());
    let vault_root = super::workflow::bind_root(root.unwrap_or_else(|| config.vault.root_path()))?;
    if dry_run {
        return Ok((vault_root, None, config, config_revision));
    }
    let session = super::publication::acquire_mutation(&vault_root, wait_for_vault, &pin).await?;
    Ok((
        session.root().to_path_buf(),
        Some(session),
        config,
        config_revision,
    ))
}

/// Applies every staged result under `mutation`, or previews it without one. Each result selects
/// its evidence from the whole vault through `read` and guards the current bytes of what it
/// selected, so pages no result changed are read once for all of them.
pub(super) async fn apply_staged(
    opts: &super::GlobalOptions,
    config: &lk_core::config::Config,
    config_revision: &str,
    vault_root: &Path,
    mutation: Option<&lk_vault::MutationSession>,
    read: &lk_vault::ReadControl,
) -> application::Report {
    let dry_run = mutation.is_none();
    let mut report = application::Report::new(dry_run);
    if let Err(error) = apply_into(
        opts,
        config,
        config_revision,
        vault_root,
        mutation,
        read,
        &mut report,
    )
    .await
    {
        report.fail(error);
    }
    eprintln!(
        "queue apply: {} applied, {} dropped, {} failed, {} orphaned, {} superseded, {} held{}",
        report.applied,
        report.dropped,
        report.rejected + usize::from(report.fatal.is_some()),
        report.orphaned,
        report.superseded,
        report.held,
        if dry_run { " (dry-run)" } else { "" }
    );
    report
}

async fn apply_into(
    opts: &super::GlobalOptions,
    config: &lk_core::config::Config,
    config_revision: &str,
    vault_root: &Path,
    mutation: Option<&lk_vault::MutationSession>,
    read: &lk_vault::ReadControl,
    report: &mut application::Report,
) -> miette::Result<()> {
    let dry_run = mutation.is_none();
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let _claim = claim_writer(&queue_dir, dry_run)?;
    rejections::require_store(vault_root)?;

    let pending = read_pending_tasks(&queue_dir)?;
    if pending.unparseable != 0 {
        return Err(miette::miette!(
            "repair unparseable queue lines before applying staged results"
        ));
    }
    let staged = rejections::load_proposals(vault_root)?;
    if !staged.unreadable.is_empty() {
        report.unreadable += staged.unreadable.len();
        report.quarantined += quarantine(vault_root, &corrupt_store(), &staged.unreadable, dry_run);
        report.fail(miette::miette!(
            "unreadable staged result payloads have unknown task identities"
        ));
        return Ok(());
    }

    let batch = lk_queue::read_results(&queue_dir)
        .map_err(|e| miette::miette!("read queue results: {e}"))?;

    if !batch.unreadable.is_empty() {
        report.unreadable += batch.unreadable.len();
        report.quarantined += quarantine(vault_root, &corrupt_store(), &batch.unreadable, dry_run);
        report.fail(miette::miette!(
            "unreadable extraction result payloads have unknown targets"
        ));
        return Ok(());
    }

    // A readable result whose exact identity matches no task in the fully parsed queue
    // answers a retired request: quarantine it before any format or publication check, so
    // it can neither be published nor stop independent groups.
    let mut orphaned = std::collections::BTreeSet::new();
    for (identity, proposals) in &staged.groups {
        if pending.tasks.contains_key(identity) {
            continue;
        }
        if let Err(error) = application::quarantine_group(
            vault_root,
            application::ResultStore::Orphaned,
            proposals,
            synthesis::ORPHANED,
            lk_vault::MutationPlan::default(),
            mutation,
        ) {
            report.fail(error);
            return Ok(());
        }
        for proposal in proposals {
            eprintln!("  ✗ {}: {}", proposal.proposal.path, synthesis::ORPHANED);
        }
        report.outcome(
            None,
            proposals,
            application::Outcome::Orphaned {
                reason: synthesis::ORPHANED.into(),
            },
        );
        orphaned.insert(identity.clone());
    }

    let synthesis_result = synthesis::apply(
        vault_root,
        &queue_dir,
        config,
        config_revision,
        mutation,
        &orphaned,
        read,
    )?;

    let synthesis_fatal = synthesis_result.report.fatal.is_some();
    report.append(synthesis_result.report);
    if synthesis_fatal {
        return Ok(());
    }
    let results = batch.ready;

    if results.is_empty() {
        eprintln!(
            "queue apply: {} staged sections applied, {} dropped, {} failed{}",
            synthesis_result.applied,
            synthesis_result.dropped,
            synthesis_result.failed,
            if dry_run { " (dry-run)" } else { "" }
        );
        return Ok(());
    }

    let ctx = std::sync::Arc::new(
        lk_pipeline::PipelineContext::build(
            opts.template_dir.as_deref(),
            std::sync::Arc::new(lk_queue::NoopLlmClient),
            config,
        )
        .map_err(|e| miette::miette!("{e}"))?,
    );
    let mut pipeline = lk_pipeline::Pipeline::new(vault_root, ctx);
    let (mut applied, mut dropped, mut failed) = (
        synthesis_result.applied,
        synthesis_result.dropped,
        synthesis_result.failed,
    );
    // Keyed by page, because ONE page can receive several results in a batch: two ingests
    // before a single drain enqueue the same target twice under the same input hash, and
    // both classify current. Every write lands after this loop, so a second fold that read
    // the page from disk would see a version predating the first — and its write would then
    // drop the citations the first added, the exact loss the accumulating render exists to
    // prevent. Within a batch, the pending version IS the page.
    // Each page carries the results that produced it, because whether they may be deleted is
    // decided by whether that page WROTE, and one page can hold several.
    let mut origin_revisions: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut origin_pages: BTreeMap<PathBuf, (String, Vec<PathBuf>)> = BTreeMap::new();
    let mut completed_tasks = std::collections::BTreeSet::new();
    let mut work_guards = Vec::new();
    let mut applied_groups = Vec::new();
    let mut proposals: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (path, result) in results {
        let identity = (result.task_id.clone(), result.cache_hash.clone());
        if orphaned.contains(&identity) {
            continue;
        }
        proposals.entry(identity).or_default().push((path, result));
    }
    let mut proposals = proposals.into_values().collect::<Vec<_>>();
    proposals.sort_by(|left, right| left[0].0.cmp(&right[0].0));

    // Only typed, trusted proposal refusals permit independent publication. Unknown
    // validation and IO failures retain the batch and stop at this boundary.
    for group in &proposals {
        let result = &group[0].1;
        let snapshots = application::capture_group(vault_root, group)?;
        let paths = group
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let fail = |reason: String| {
            eprintln!(
                "  ✗ {} ({}): {reason}",
                result.task_id, result.target.vault_path
            );
        };
        let drop_dead = |reason: &str| {
            eprintln!(
                "  dropped {} ({}): {reason}",
                result.task_id, result.target.vault_path
            );
        };

        let Some(task) = pending
            .tasks
            .get(&(result.task_id.clone(), result.cache_hash.clone()))
        else {
            if pending.unparseable > 0 {
                let reason = "no matching readable task; repair unparseable queue lines before deciding this result's fate";
                fail(reason.into());
                report.fail(miette::Report::msg(reason));
                return Ok(());
            }
            if let Err(error) = application::quarantine_group(
                vault_root,
                application::ResultStore::Orphaned,
                &snapshots,
                synthesis::ORPHANED,
                lk_vault::MutationPlan::default(),
                mutation,
            ) {
                report.fail(error);
                return Ok(());
            }
            fail(synthesis::ORPHANED.into());
            report.outcome(
                None,
                &snapshots,
                application::Outcome::Orphaned {
                    reason: synthesis::ORPHANED.into(),
                },
            );
            continue;
        };
        if task.validate_retained_input().is_err() || task.generation_policy().is_err() {
            let held = ResultHeld::of(task, TaskStatus::InvalidRequest).expect("a held status");
            hold_extraction(report, vault_root, task, result, &snapshots, held)?;
            continue;
        }
        if group.iter().any(|(_, proposal)| {
            task.kind != lk_queue::TaskKind::ExtractConcepts
                || task.target.vault_path != proposal.target.vault_path
                || task.target.kind != proposal.target.kind
                || task.target.anchor != proposal.target.anchor
                || task.input.get("date").and_then(|value| value.as_str())
                    != Some(proposal.date.to_string().as_str())
                || task.input.get("concept_policy")
                    != Some(
                        &serde_json::to_value(proposal.concept_policy)
                            .expect("concept policy serializes"),
                    )
        }) {
            let error = application::rejection(
                application::RejectionKind::InvalidProposalIdentity,
                "extraction result does not match its pending task",
            );
            let message = error.to_string();
            application::reject_group(
                report,
                vault_root,
                config,
                config_revision,
                task,
                &snapshots,
                error,
                mutation,
            )?;
            fail(message);
            failed += 1;
            continue;
        }
        let classification = classification::capture_result(vault_root, task)?;
        // Every proposal is now bound to the same retained target. Dead work can
        // retire together without choosing among answers that cannot be published.
        let Some(rel_path) = resolve_target_path(&task.target.vault_path) else {
            drop_dead("target path escapes the vault root");
            dropped += 1;
            application::retire_group(vault_root, task, &snapshots, classification, mutation)?;
            report.outcome(
                None,
                &snapshots,
                application::Outcome::Dropped {
                    reason: "target path escapes the vault root".into(),
                },
            );
            continue;
        };
        if classification.has_superseded_policy(task)? {
            drop_dead("superseded generation policy");
            dropped += 1;
            application::retire_group(vault_root, task, &snapshots, classification, mutation)?;
            report.outcome(
                None,
                &snapshots,
                application::Outcome::Dropped {
                    reason: "superseded generation policy".into(),
                },
            );
            continue;
        }
        match classification.status() {
            TaskStatus::Current => {}
            // A page nobody can read, or a request whose capture or queue line is invalid, is
            // the absence of a verdict, not a dead result. The extraction is the answer in flight
            // and only its target waits: the repair brings it back, while consuming it would
            // spend that answer on a page that could not receive it.
            status @ (TaskStatus::Unreadable | TaskStatus::InvalidRequest) => {
                let held = ResultHeld::of(task, status).expect("a held status");
                hold_extraction(report, vault_root, task, result, &snapshots, held)?;
                continue;
            }
            status @ (TaskStatus::Done
            | TaskStatus::Stale
            | TaskStatus::MissingTarget
            | TaskStatus::InvalidTarget) => {
                drop_dead(status.as_str());
                dropped += 1;
                application::retire_group(vault_root, task, &snapshots, classification, mutation)?;
                report.outcome(
                    None,
                    &snapshots,
                    application::Outcome::Dropped {
                        reason: status.as_str().into(),
                    },
                );
                continue;
            }
        }
        let content = match origin_pages.get(&rel_path) {
            Some((pending, _)) => pending.clone(),
            None if classification.task_status() == TaskStatus::Done => {
                classification.target_raw(task)?.to_owned()
            }
            None => match read_page(vault_root, &rel_path) {
                Ok(c) => c,
                Err(e) => {
                    return Err(miette::miette!("read {}: {e}", rel_path.display()));
                }
            },
        };
        let original_revision = origin_revisions
            .get(&rel_path)
            .cloned()
            .unwrap_or_else(|| synthesis::revision(&content));
        if group
            .iter()
            .all(|(_, proposal)| original_revision != proposal.target_revision)
            && classification.task_status() == TaskStatus::Done
        {
            drop_dead("already materialized");
            dropped += 1;
            application::retire_group(
                vault_root,
                task,
                &snapshots,
                classification.into_completed_task()?,
                mutation,
            )?;
            report.outcome(
                None,
                &snapshots,
                application::Outcome::Dropped {
                    reason: "already materialized".into(),
                },
            );
            continue;
        }
        let expected = serde_json::to_value(result).map_err(|error| miette::miette!("{error}"))?;
        let mut ambiguous = false;
        for (_, proposal) in group.iter().skip(1) {
            if serde_json::to_value(proposal).map_err(|error| miette::miette!("{error}"))?
                != expected
            {
                ambiguous = true;
                break;
            }
        }
        if ambiguous {
            let error = application::rejection(
                application::RejectionKind::ConflictingProposals,
                "conflicting extraction results for the same retained task and input; review and reconcile all retained proposals to one agreed value before retrying",
            );
            let message = error.to_string();
            application::reject_group(
                report,
                vault_root,
                config,
                config_revision,
                task,
                &snapshots,
                error,
                mutation,
            )?;
            fail(message);
            failed += 1;
            continue;
        }
        if original_revision != result.target_revision {
            let error = application::rejection(
                application::RejectionKind::TargetChanged,
                "target changed; read the current page and regenerate this result",
            );
            let message = error.to_string();
            application::reject_group(
                report,
                vault_root,
                config,
                config_revision,
                task,
                &snapshots,
                error,
                mutation,
            )?;
            fail(message);
            failed += 1;
            continue;
        }
        let guarded = super::work::prepare_queue_publication(
            vault_root,
            config,
            config_revision,
            &result.task_id,
            serde_json::to_value(result).map_err(|e| miette::miette!("{e}"))?,
            read,
        );
        let result_guards = match guarded {
            Ok(guards) => guards,
            Err(error) => {
                let message = error.to_string();
                application::reject_group(
                    report,
                    vault_root,
                    config,
                    config_revision,
                    task,
                    &snapshots,
                    error,
                    mutation,
                )?;
                fail(message);
                failed += 1;
                continue;
            }
        };
        let rss_manifest = task
            .input
            .get("rss_original")
            .map(|v| {
                serde_json::from_value::<lk_core::rss_original::RssOriginalManifest>(v.clone())
            })
            .transpose()
            .map_err(|e| miette::miette!("RSS manifest: {e}"))?;
        match pipeline
            .apply_concept_result_with_manifest(result, &content, rss_manifest.as_ref())
            .await
        {
            Ok(rewritten) => {
                let rewritten = stamp_policy(&rewritten, Some(task), result.target.kind)?;
                origin_revisions.insert(rel_path.clone(), original_revision);
                let page = origin_pages
                    .entry(rel_path)
                    .or_insert_with(|| (String::new(), Vec::new()));
                page.0 = rewritten;
                page.1.extend(paths.iter().cloned());
                completed_tasks.insert((result.task_id.clone(), result.cache_hash.clone()));
                work_guards.push(result_guards);
                applied_groups.push((
                    application::TaskIdentity::capture(vault_root, task)?,
                    task.clone(),
                    snapshots,
                ));
                applied += 1;
            }
            Err(lk_pipeline::PipelineError::Vault(
                lk_vault::VaultError::RetainedCaptureChanged(_),
            )) => {
                let held = ResultHeld::lost_capture(task);
                hold_extraction(report, vault_root, task, result, &snapshots, held)?;
            }
            Err(lk_pipeline::PipelineError::RejectedResult(detail)) => {
                let error =
                    application::rejection(application::RejectionKind::InvalidProposal, detail);
                let message = error.to_string();
                application::reject_group(
                    report,
                    vault_root,
                    config,
                    config_revision,
                    task,
                    &snapshots,
                    error,
                    mutation,
                )?;
                fail(message);
                failed += 1;
            }
            Err(error) => return Err(miette::miette!("{error}")),
        }
    }

    let concept_pages = pipeline
        .render_concept_pages()
        .await
        .map_err(|e| miette::miette!("{e}"))?;

    for (path, expected) in &origin_revisions {
        let current = read_page(vault_root, path)
            .map_err(|error| miette::miette!("read {}: {error}", path.display()))?;
        if synthesis::revision(&current) != *expected {
            return Err(miette::Report::new(
                crate::commands::work::SourceChanged::new(format!(
                    "target changed before publication: {}; regenerate its extraction result",
                    path.display()
                )),
            ));
        }
    }

    // One durable write set: concepts precede their origins, and recovery resumes it
    // before the next cooperating writer reads the vault. Results remain until commit.
    let mut publications = lk_vault::MutationPlan::default();
    let mut owned = BTreeMap::new();
    for page in &concept_pages {
        page.plan_publication(&mut publications, vault_root)
            .map_err(|e| miette::miette!("prepare {}: {e}", page.path))?;
        if let Some(Some(original)) = &page.expected_original {
            register_publication_owner(vault_root, &mut owned, page.path.as_ref(), original)?;
        }
        if page.expected_original.as_ref().and_then(Option::as_ref) == Some(&page.content) {
            publications.require(
                page.path.as_ref(),
                page.content.clone(),
                lk_vault::Pin::Editable,
            );
        }
    }
    let mut committed_results = Vec::new();
    for (rel_path, (content, results)) in &origin_pages {
        let current = read_page(vault_root, rel_path);
        match current {
            Ok(current) if synthesis::revision(&current) == origin_revisions[rel_path] => {
                // This content is derived from this exact page and parsed before staging;
                // keep its expected original bytes rather than capturing a newer version.
                lk_vault::guard_rss_evidence(&mut publications, vault_root, rel_path, content)
                    .map_err(|e| miette::miette!("RSS evidence: {e}"))?;
                register_publication_owner(vault_root, &mut owned, rel_path, &current)?;
                if current == *content {
                    publications.require(rel_path.clone(), current, lk_vault::Pin::Editable);
                } else {
                    publications.edit(rel_path.clone(), current, content.clone());
                }
                committed_results.extend(results.iter().cloned());
            }
            other => {
                let reason = match other {
                    Err(error) => error.to_string(),
                    _ => {
                        "target changed before publication; regenerate its extraction result".into()
                    }
                };
                return Err(miette::miette!(
                    "{}: {reason}; extraction publication refused",
                    rel_path.display()
                ));
            }
        }
    }
    let mut plan = lk_vault::MutationPlan::default();
    for guard in work_guards {
        guard.append_to(&mut plan, &owned)?;
    }
    plan.extend(publications);
    for (_, task, snapshots) in &applied_groups {
        rejections::remove_matching(vault_root, task, &mut plan)?;
        for snapshot in snapshots {
            plan.remove(&snapshot.proposal.path, snapshot.raw.clone());
        }
    }
    if dry_run {
        plan.validate_addresses(vault_root)
            .map_err(|error| miette::miette!("validate extraction addresses: {error}"))?;
        for page in &concept_pages {
            super::report_refusals(page, true);
        }
        eprintln!(
            "[dry-run] queue apply: {applied} applied, {dropped} dropped, {failed} failed, \
             {} concept page(s)",
            concept_pages.len()
        );
        for (identity, _, snapshots) in &applied_groups {
            report.outcome(
                Some(identity.clone()),
                snapshots,
                application::Outcome::Applied,
            );
        }
        return Ok(());
    }
    for identity in completed_tasks {
        super::work::retire_discovery(vault_root, &pending.tasks[&identity], &mut plan)?;
    }
    mutation
        .as_ref()
        .expect("non-dry-run owns the mutation session")
        .apply(plan)
        .map_err(crate::commands::typed_error)?;
    for page in &concept_pages {
        super::report_refusals(page, false);
    }
    for (identity, _, snapshots) in &applied_groups {
        report.outcome(
            Some(identity.clone()),
            snapshots,
            application::Outcome::Applied,
        );
    }

    eprintln!(
        "queue apply: {applied} applied, {dropped} dropped, {failed} failed, \
         {} concept page(s)",
        concept_pages.len()
    );
    let _ = committed_results;
    Ok(())
}

fn register_publication_owner(
    root: &Path,
    owned: &mut BTreeMap<PathBuf, String>,
    path: &Path,
    original: &str,
) -> miette::Result<()> {
    let root = lk_core::fs::canonicalize(root).map_err(|error| miette::miette!("{error}"))?;
    let absolute = lk_core::fs::canonicalize(
        &lk_vault::page_path(&root, path).map_err(|error| miette::miette!("{error}"))?,
    )
    .map_err(|error| miette::miette!("{error}"))?;
    let relative = absolute
        .strip_prefix(&root)
        .map_err(|error| miette::miette!("{error}"))?
        .to_path_buf();
    if owned.contains_key(&relative) {
        return Err(miette::miette!(
            "multiple publication addresses resolve to the same page: {}",
            relative.display()
        ));
    }
    owned.insert(relative, original.into());
    Ok(())
}

fn policy_request_status_in_page(
    page: &lk_vault::VaultPage,
    task: &QueueTask,
) -> Option<TaskStatus> {
    if page
        .frontmatter
        .get("type")
        .and_then(|value| value.as_str())
        != Some(task.target.kind.page_format())
    {
        return None;
    }
    let inputs = match llm_input_markers(page, task.target.kind) {
        Ok(inputs) => inputs?,
        Err(status) => return Some(status),
    };
    let key = task.target.kind.llm_inputs_key();
    if inputs
        .get(&format!("{key}_policy_requested_input"))
        .and_then(|v| v.as_str())
        != Some(&task.cache_hash)
    {
        return None;
    }
    let requested = inputs
        .get(&format!("{key}_policy_requested"))
        .and_then(|v| v.as_str())?;
    if task.generation_policy().ok().flatten() != Some(requested) {
        Some(TaskStatus::Stale)
    } else {
        None
    }
}

fn stamp_policy(
    content: &str,
    task: Option<&QueueTask>,
    kind: lk_queue::TargetKind,
) -> miette::Result<String> {
    let policy = task
        .map(QueueTask::generation_policy)
        .transpose()
        .map_err(|e| miette::miette!("{e}"))?
        .flatten()
        .unwrap_or("legacy");
    let content = lk_vault::set_llm_input(
        content,
        &format!("{}_policy_done", kind.llm_inputs_key()),
        &serde_json::to_string(policy).expect("policy serializes"),
    )
    .ok_or_else(|| miette::miette!("cannot stamp generation policy"))?;
    let mut content = content;
    for suffix in ["policy_requested", "policy_requested_input"] {
        if let Some(updated) =
            lk_vault::clear_llm_input(&content, &format!("{}_{}", kind.llm_inputs_key(), suffix))
        {
            content = updated;
        }
    }
    Ok(content)
}

/// Move each unreadable result into `corrupt_dir`, returning how many actually moved.
///
/// Every failure is reported with the OS error that caused it — `EACCES` and `EXDEV` need
/// different fixes — and none of them is fatal: a `?` here would strand every ready result
/// behind an unwritable directory, which is the same "one bad file blocks the batch" shape
/// this quarantine exists to remove, reached through I/O instead of through parsing. A file
/// that cannot be moved stays put and is retried.
/// A quarantine store under the vault root is absent or a real directory reached through
/// real directories; a link or file on that path would move results elsewhere, so preview
/// and apply refuse it alike.
/// Where unreadable staged results are kept, relative to the vault root.
fn corrupt_store() -> PathBuf {
    Path::new(".lorekeeper/queue")
        .join(lk_queue::RESULTS_SUBDIR)
        .join(lk_queue::CORRUPT_SUBDIR)
}

fn quarantine_store(root: &Path, store: &Path) -> miette::Result<()> {
    let mut path = root.to_path_buf();
    for component in store.components() {
        path.push(component);
        match lk_core::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(miette::miette!(
                    "cannot quarantine results: {} is not a directory",
                    path.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(miette::miette!("inspect {}: {error}", path.display())),
        }
    }
    Ok(())
}

/// A free name in `dir` for `source` and its reason file. A name counts as taken while any
/// entry, including a dangling link, holds it, so neither an earlier quarantined result nor
/// its reason is ever replaced.
fn quarantine_names(
    dir: &Path,
    source: &Path,
    taken: &mut std::collections::BTreeSet<PathBuf>,
) -> (PathBuf, PathBuf) {
    let name = source.file_name().unwrap_or(source.as_os_str());
    let stem = source.file_stem().unwrap_or(name).to_string_lossy();
    let ext = source
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let occupied = |path: &PathBuf, taken: &std::collections::BTreeSet<PathBuf>| {
        taken.contains(path) || lk_core::fs::symlink_metadata(path).is_ok()
    };
    let (destination, reason) = std::iter::once(dir.join(name))
        .chain((1u32..).map(|n| dir.join(format!("{stem}.{n}{ext}"))))
        .map(|destination| {
            let mut reason = destination.file_name().unwrap_or_default().to_os_string();
            reason.push(".reason.txt");
            let reason = destination.with_file_name(reason);
            (destination, reason)
        })
        .find(|(destination, reason)| !occupied(destination, taken) && !occupied(reason, taken))
        .expect("an unused suffix always exists");
    taken.insert(destination.clone());
    taken.insert(reason.clone());
    (destination, reason)
}

fn quarantine(root: &Path, store: &Path, unreadable: &[(PathBuf, String)], dry_run: bool) -> usize {
    if let Err(error) = quarantine_store(root, store) {
        eprintln!(
            "  ✗ {error}; {} unreadable file(s) stay put",
            unreadable.len()
        );
        return 0;
    }
    if dry_run {
        for (path, reason) in unreadable {
            eprintln!("  [dry-run] would quarantine {}: {reason}", path.display());
        }
        return 0;
    }
    let corrupt_dir = root.join(store);
    if let Err(e) = std::fs::create_dir_all(&corrupt_dir) {
        eprintln!(
            "  ✗ cannot create {}: {e}; {} unreadable file(s) stay put and will be retried",
            corrupt_dir.display(),
            unreadable.len()
        );
        return 0;
    }
    let mut moved = 0;
    let mut taken = std::collections::BTreeSet::new();
    for (path, reason) in unreadable {
        let (dest, reason_path) = quarantine_names(&corrupt_dir, path, &mut taken);
        if let Err(error) =
            lk_core::fs::write_atomic(&reason_path, format!("{reason}\n").as_bytes(), None)
        {
            eprintln!(
                "  ✗ cannot preserve quarantine reason for {}: {error}",
                path.display()
            );
            continue;
        }
        match std::fs::rename(path, &dest) {
            Ok(()) => {
                eprintln!(
                    "  quarantined {} → {}: {reason}",
                    path.display(),
                    dest.display()
                );
                moved += 1;
            }
            Err(e) => eprintln!(
                "  ✗ {} is unreadable ({reason}) and could not be moved to {}: {e}; it stays \
                 put and will be retried",
                path.display(),
                dest.display()
            ),
        }
    }
    moved
}

/// A path in `dir` for `source`'s file name that is not already taken, keeping its
/// extension: an archived record never overwrites an earlier one that shares its name.
fn free_path_avoiding(
    dir: &Path,
    source: &Path,
    reserved: &std::collections::BTreeSet<PathBuf>,
) -> PathBuf {
    let name = source.file_name().unwrap_or(source.as_os_str());
    let candidate = dir.join(name);
    if !lk_core::fs::exists(&candidate) && !reserved.contains(&candidate) {
        return candidate;
    }
    let stem = source.file_stem().unwrap_or(name).to_string_lossy();
    let ext = source
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1u32..)
        .map(|n| dir.join(format!("{stem}.{n}{ext}")))
        .find(|p| !lk_core::fs::exists(p) && !reserved.contains(p))
        .expect("an unused suffix always exists")
}

/// What a drain would find pending, in the three kinds that call for different repairs.
///
/// Read by `queue count`, by the front-door summary, and by `self update` — which refuses to
/// swap the binary while work is outstanding, because a task written by one build and answered
/// under another build's skills is the one genuinely lossy moment in an upgrade.
pub(crate) struct QueueLoad {
    pub work: usize,
    /// Tasks whose target is known that wait for a repair: an unreadable page or cited
    /// evidence, or a retained request that is invalid or names a capture that is gone.
    pub held: Vec<HeldTask>,
    /// The task names a target address outside the vault, so its queue line needs repair.
    pub invalid_target: usize,
    /// The queue LINE decoded no target at all, so the work it names is unknown.
    pub unparseable: usize,
}

impl QueueLoad {
    pub(crate) fn held_count(&self, status: TaskStatus) -> usize {
        self.held
            .iter()
            .filter(|task| task.status() == status)
            .count()
    }
}

pub(crate) fn queue_load(vault_root: &Path) -> miette::Result<QueueLoad> {
    queue_load_controlled(vault_root, &lk_vault::ReadControl::default())
}

pub(crate) fn queue_load_controlled(
    vault_root: &Path,
    control: &lk_vault::ReadControl,
) -> miette::Result<QueueLoad> {
    control.check().into_diagnostic()?;
    let mut revisions = BTreeMap::new();
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let mut load = QueueLoad {
        work: 0,
        held: Vec::new(),
        invalid_target: 0,
        unparseable: 0,
    };
    for file in pending_queue_files_controlled(&queue_dir, control)? {
        control.check().into_diagnostic()?;
        let captured = read_tasks_controlled(&file, control);
        control.check().into_diagnostic()?;
        let read = match captured {
            Ok(read) => read,
            Err(_) if lk_queue::is_retired(&file) => continue,
            Err(error) => return Err(error),
        };
        load.unparseable += read.unparseable;
        for task in read.tasks {
            // The selection control may keep inputs. Settlement supplies a fresh control.
            let classified = classify_with_reader_controlled(
                vault_root,
                &task,
                &mut revisions,
                Artifact::Task,
                &mut |path| selection_text(vault_root, path, control),
                control,
            )?;
            match classified.status {
                s if s.is_work() => load.work += 1,
                TaskStatus::InvalidTarget => load.invalid_target += 1,
                status => load.held.extend(HeldTask::build(&task, status)),
            }
        }
    }
    control.check().into_diagnostic()?;
    Ok(load)
}

async fn count(opts: &super::GlobalOptions, root: Option<PathBuf>) -> miette::Result<()> {
    let (vault_root, _) = resolve_vault_root(opts, root)?;
    let load = queue_load(&vault_root)?;
    let unreadable = load.held_count(TaskStatus::Unreadable);
    let invalid_request = load.held_count(TaskStatus::InvalidRequest);
    let QueueLoad {
        work: current,
        invalid_target,
        unparseable,
        ..
    } = load;
    // stdout stays the machine contract: how many tasks a drain can act on. A task nothing can
    // classify is not one of them — spending a session on it would help nothing — but reporting
    // only the number leaves a queue that is BLOCKED indistinguishable from one that is empty,
    // and the scheduled drain reads exactly this number to decide whether to run.
    // Named separately because the repairs differ: an unreadable task points at a page whose
    // frontmatter needs fixing, while an unparseable LINE decoded no target at all — there is
    // nothing to look the page up by, and only the queue file itself can be repaired.
    if unreadable > 0 {
        eprintln!(
            "warning: {unreadable} task(s) cannot read their target page or the evidence it \
             cites — `lore queue status` names them; repair it and the task runs."
        );
    }
    if invalid_request > 0 {
        eprintln!(
            "warning: {invalid_request} task(s) retain an invalid request (policy, input or \
             synthesis citations) or cite a capture that is gone — `lore queue status` names \
             them; repair their queue lines or the capture, or regenerate them."
        );
    }
    if invalid_target > 0 {
        eprintln!(
            "warning: {invalid_target} task(s) name a target address outside the vault — \
             `lore queue status` names them; repair or remove their queue lines."
        );
    }
    if unparseable > 0 {
        eprintln!(
            "warning: {unparseable} queue line(s) could not be parsed, so the work they name is \
             unknown — their file is left whole for repair by hand."
        );
    }
    println!("{current}");
    Ok(())
}

/// Every pending task, classified, with the listing narrowed to `selected` when given.
struct QueueStatus {
    classified: Vec<TaskStatus>,
    unparseable: usize,
    tasks: Vec<TaskReport>,
}

fn queue_status(vault_root: &Path, selected: Option<TaskStatus>) -> miette::Result<QueueStatus> {
    let mut revisions = BTreeMap::new();
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let mut classified = Vec::new();
    let mut unparseable = 0;
    let mut tasks = Vec::new();
    for file in pending_queue_files(&queue_dir)? {
        let read = read_tasks(&file)?;
        unparseable += read.unparseable;
        for task in read.tasks {
            let status = classify_task(vault_root, &task, &mut revisions)?;
            classified.push(status);
            if selected.is_some_and(|selected| selected != status) {
                continue;
            }
            let target_revision = resolve_target_path(&task.target.vault_path)
                .and_then(|path| read_page(vault_root, &path).ok())
                .map(|content| synthesis::revision(&content));
            tasks.push(TaskReport {
                generation_policy: task
                    .input
                    .get("generation_policy")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                target_revision,
                task_id: task.task_id,
                kind: task.kind.as_str().to_string(),
                created_at: task.created_at,
                vault_path: task.target.vault_path,
                status,
            });
        }
    }
    Ok(QueueStatus {
        classified,
        unparseable,
        tasks,
    })
}

fn print_status(report: &QueueStatus, json: bool) {
    let count = |status: TaskStatus| report.classified.iter().filter(|&&c| c == status).count();
    let (current, done, stale, missing, unreadable, invalid, invalid_request) = (
        count(TaskStatus::Current),
        count(TaskStatus::Done),
        count(TaskStatus::Stale),
        count(TaskStatus::MissingTarget),
        count(TaskStatus::Unreadable),
        count(TaskStatus::InvalidTarget),
        count(TaskStatus::InvalidRequest),
    );
    if json {
        let tasks: Vec<serde_json::Value> = report
            .tasks
            .iter()
            .map(|r| {
                serde_json::json!({
                    "task_id": r.task_id,
                    "kind": r.kind,
                    "created_at": r.created_at,
                    "vault_path": r.vault_path,
                    "status": r.status.as_str(),
                    "target_revision": r.target_revision,
                    "generation_policy": r.generation_policy,
                })
            })
            .collect();
        let envelope = serde_json::json!({
            // `status` is a classification, not a verdict — it exits 0 over any queue it can
            // describe, so `ok` is true whenever it got that far.
            "ok": true,
            "data": {
                "current": current,
                "done": done,
                "stale": stale,
                "missing_target": missing,
                "unreadable": unreadable,
                "invalid_target": invalid,
                "invalid_request": invalid_request,
                "unparseable_lines": report.unparseable,
                "tasks": tasks,
            }
        });
        println!("{}", serde_json::to_string_pretty(&envelope).unwrap());
    } else {
        for r in &report.tasks {
            eprintln!(
                "  [{}] {} ({}) → {}",
                r.status.as_str(),
                r.task_id,
                r.kind,
                r.vault_path
            );
        }
        eprintln!(
            "queue: {current} current, {done} done, {stale} stale, {missing} missing-target, \
             {unreadable} unreadable, {invalid} invalid-target, {invalid_request} invalid-request \
             across {} task(s){}",
            report.classified.len(),
            if report.unparseable > 0 {
                format!("; {} line(s) could not be parsed", report.unparseable)
            } else {
                String::new()
            }
        );
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PruneSummary {
    pruned_stale: usize,
    pruned_missing_target: usize,
    kept_current: usize,
    /// Tasks whose target page or the evidence it cites could not be read. Retained: a repair of
    /// the input that failed restores them.
    kept_unreadable: usize,
    /// Tasks whose target address does not resolve. Retained for repair of their queue line.
    kept_invalid_target: usize,
    /// Tasks whose retained request is invalid or names a capture that is gone. Retained for
    /// repair of their queue line or capture.
    kept_invalid_request: usize,
    /// Lines nobody could parse. Their file is left whole — see [`QueueFile::is_rewritable`].
    kept_unparseable: usize,
    /// Tasks held only because they share a file with such a line. Not classified: nothing here
    /// acted on them, and counting one under `kept_current` or `pruned_stale` would say prune
    /// decided something it did not.
    kept_blocked: usize,
    /// Stale, missing-target or done tasks a staged result still answers. Apply publishes or
    /// retires that result first; a later prune then retires the task.
    kept_staged: usize,
    /// Done tasks retired to processed history.
    retired_done: usize,
    /// Done tasks kept pending: the pages proving them answered changed during this prune, or
    /// processed history could not hold their row as written. A later prune retires the first.
    kept_answered: usize,
    /// Hold records that do not read as their store writes them, kept for an operator while
    /// every healthy record was judged (`work::host::DamagedRecords`).
    kept_damaged: crate::commands::work::host::DamagedRecords,
    files_rewritten: usize,
    files_deleted: usize,
    files_archived: usize,
}

/// Leave the pending queue holding only work that still needs an LLM session.
///
/// A dead task — `stale` or `missing-target` — is dropped: `/lore-process` would discard
/// it on contact without editing anything, so removing it here is that discard performed
/// without spending a session. Safe by construction, since a pending file's tasks all
/// targeted pages that existed when it was renamed into place (the flush invariant), so
/// `missing-target` means the page was deleted afterwards.
///
/// A `done` task is not dead — its answer is already on the page — so it is retired to
/// `processed/` history rather than dropped, guarded by the pages that proved it answered.
/// It leaves even while its run holds other work, so a queue read pays for current work
/// rather than for the whole answered history. A file whose every task is
/// `done` moves there as it stands, so prune and a drain agree on what a finished run looks
/// like; a run with work left writes its answered rows to a new history file.
///
/// A file with nothing retained held only dead tasks, so it never edited a page and there
/// is nothing to archive; it is deleted. Queue and sidecar retirement share one guarded
/// journal prepared before mutation; unchanged files remain byte-identical.
fn prune_queue(
    vault_root: &Path,
    pin: &super::ConfigurationPin,
    queue_dir: &Path,
    dry_run: bool,
) -> miette::Result<PruneSummary> {
    let session = (!dry_run)
        .then(|| crate::commands::publication::acquire_mutation_now(vault_root, pin))
        .transpose()
        .map_err(|error| miette::miette!("claim vault mutation: {error}"))?;
    prune_queue_with_session(
        vault_root,
        queue_dir,
        session.as_ref(),
        retention::Reach::Sidecars,
        &lk_vault::ReadControl::default(),
    )
}

fn prune_queue_with_session(
    vault_root: &Path,
    queue_dir: &Path,
    session: Option<&lk_vault::MutationSession>,
    reach: retention::Reach,
    control: &lk_vault::ReadControl,
) -> miette::Result<PruneSummary> {
    let queue_relative = queue_dir
        .strip_prefix(vault_root)
        .map_err(|error| miette::miette!("queue directory is outside its vault: {error}"))?;
    let vault_root = session.map_or(vault_root, lk_vault::MutationSession::root);
    lk_vault::page_path(vault_root, queue_relative)
        .map_err(|error| miette::miette!("validate queue storage: {error}"))?;
    let queue_dir = vault_root.join(queue_relative);
    let queue_dir = queue_dir.as_path();
    let dry_run = session.is_none();
    let _claim = claim_writer(queue_dir, dry_run)?;
    let prepared = retention::prepare(vault_root, queue_dir, reach, control)?;
    control.check().into_diagnostic()?;
    if let Some(session) = session {
        prepared.apply(session)
    } else {
        prepared.preview()
    }
}

async fn prune(
    opts: &super::GlobalOptions,
    root: Option<PathBuf>,
    json: bool,
    dry_run: bool,
) -> miette::Result<()> {
    if prune_reported(opts, root, json, dry_run)? {
        std::process::exit(1);
    }
    Ok(())
}

/// Prunes the queue and reports it; returns whether it kept anything only a repair can release.
pub(super) fn prune_reported(
    opts: &super::GlobalOptions,
    root: Option<PathBuf>,
    json: bool,
    dry_run: bool,
) -> miette::Result<bool> {
    let (vault_root, pin) = resolve_vault_root(opts, root)?;
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let summary = prune_queue(&vault_root, &pin, &queue_dir, dry_run)?;
    Ok(report_prune(summary, json, dry_run))
}

/// Prunes the queue inside `session` and reports it; returns whether it kept anything only a
/// repair can release.
pub(super) fn prune_with_session(
    session: &lk_vault::MutationSession,
    json: bool,
) -> miette::Result<bool> {
    let root = session.root();
    let summary = prune_queue_with_session(
        root,
        &root.join(".lorekeeper/queue"),
        Some(session),
        retention::Reach::Sidecars,
        &lk_vault::ReadControl::default(),
    )?;
    Ok(report_prune(summary, json, false))
}

/// Retire the pending rows a run no longer owes inside its own writer session, under its read
/// control. Unreadable and unparseable rows stay for the run's queue check to report; sidecar
/// retention stays with maintenance. Returns the stage detail.
pub(super) fn retire_in_session(
    session: &lk_vault::MutationSession,
    control: &lk_vault::ReadControl,
) -> miette::Result<String> {
    let root = session.root();
    let summary = prune_queue_with_session(
        root,
        &root.join(".lorekeeper/queue"),
        Some(session),
        retention::Reach::Rows,
        control,
    )?;
    Ok(format!(
        "{} stale, {} missing-target and {} answered task(s) retired; {} current kept",
        summary.pruned_stale,
        summary.pruned_missing_target,
        summary.retired_done,
        summary.kept_current
    ))
}

/// Prints `summary`; returns whether it kept anything only a repair can release.
fn report_prune(summary: PruneSummary, json: bool, dry_run: bool) -> bool {
    // A retained-because-unclassifiable task is a defect with a named repair — the target page's
    // frontmatter, or the queue line itself — and nothing else in a scheduled run reports it:
    // `queue count` deliberately omits it from the drain decision so a session is never spent on
    // work no session can do, which leaves the janitor as the only place it can surface.
    // Reporting one kind and not the other left the janitor green over a queue it had just
    // described as blocked.
    let blocked = summary.kept_unreadable > 0
        || summary.kept_invalid_target > 0
        || summary.kept_invalid_request > 0
        || summary.kept_unparseable > 0
        || !summary.kept_damaged.is_empty();

    if json {
        let envelope = serde_json::json!({
            // The verdict the exit code carries, not a constant: a consumer reading `ok` out of
            // a process that exited 1 was told the opposite of what the process said.
            "ok": !blocked,
            "data": {
                "dry_run": dry_run,
                "pruned_stale": summary.pruned_stale,
                "pruned_missing_target": summary.pruned_missing_target,
                "kept_current": summary.kept_current,
                "kept_unreadable": summary.kept_unreadable,
                "kept_invalid_target": summary.kept_invalid_target,
                "kept_invalid_request": summary.kept_invalid_request,
                "kept_unparseable": summary.kept_unparseable,
                "kept_blocked": summary.kept_blocked,
                "kept_staged": summary.kept_staged,
                "retired_done": summary.retired_done,
                "kept_answered": summary.kept_answered,
                "kept_damaged": summary
                    .kept_damaged
                    .iter()
                    .map(|damaged| serde_json::json!({
                        "path": damaged.path.to_string_lossy(),
                        "detail": damaged.detail,
                    }))
                    .collect::<Vec<_>>(),
                "files_rewritten": summary.files_rewritten,
                "files_deleted": summary.files_deleted,
                "files_archived": summary.files_archived,
            }
        });
        println!("{}", serde_json::to_string_pretty(&envelope).unwrap());
    } else {
        let label = if dry_run {
            "queue prune (dry-run)"
        } else {
            "queue prune"
        };
        eprintln!(
            "{label}: dropped {} stale + {} missing-target, kept {} current + {} unreadable \
             + {} invalid-target + {} invalid-request + {} unparseable + {} blocked + {} answered \
             by a staged result + {} answered awaiting proof + {} damaged hold record(s), {} done \
             retired; {} file(s) rewritten, {} archived, {} deleted",
            summary.pruned_stale,
            summary.pruned_missing_target,
            summary.kept_current,
            summary.kept_unreadable,
            summary.kept_invalid_target,
            summary.kept_invalid_request,
            summary.kept_unparseable,
            summary.kept_blocked,
            summary.kept_staged,
            summary.kept_answered,
            summary.kept_damaged.len(),
            summary.retired_done,
            summary.files_rewritten,
            summary.files_archived,
            summary.files_deleted
        );
    }

    if blocked {
        if summary.kept_unreadable > 0 {
            eprintln!(
                "{} task(s) kept because their target page or the evidence it cites cannot be \
                 read — repair it; `lore queue status` names them.",
                summary.kept_unreadable
            );
        }
        if summary.kept_invalid_request > 0 {
            eprintln!(
                "{} task(s) kept because their retained request is invalid or names a capture \
                 that is gone — repair their queue lines or the capture, or regenerate them; \
                 `lore queue status` names them.",
                summary.kept_invalid_request
            );
        }
        if summary.kept_invalid_target > 0 {
            eprintln!(
                "{} task(s) kept because their target address is outside the vault — repair or \
                 remove their queue lines; `lore queue status` names them.",
                summary.kept_invalid_target
            );
        }
        if summary.kept_unparseable > 0 {
            eprintln!(
                "{} queue line(s) could not be parsed, so their file is kept whole, holding {} \
                 task(s) with them — repair it by hand; nothing can tell what work they named.",
                summary.kept_unparseable, summary.kept_blocked
            );
        }
        for damaged in summary.kept_damaged.iter() {
            eprintln!("{damaged}");
        }
    }
    blocked
}

/// The (page, `llm_inputs` key) pairs a pending task can still fill.
///
/// The question a report about an unanswered section has to ask before calling the work lost.
/// `Current` is the only status that answers yes: a stale task was superseded, a done one has
/// already answered, a missing-target one has nowhere to land, and an unreadable target cannot
/// be judged at all. Classified by the same rule `queue status` uses, so the two can never
/// disagree about what is pending.
pub(super) struct WorkInFlight {
    pub keys: std::collections::HashSet<(PathBuf, &'static str)>,
    /// Why the answer may be incomplete: a queue file that could not be read, or a line nobody
    /// could parse. A caller that reports unanswered sections must say so rather than conclude
    /// nothing is pending — "no task can fill this" is the claim that licenses a destructive
    /// repair, and it cannot be made about a queue that was not fully read.
    pub unread: Vec<String>,
}
/// Find an already-current exact request while refusing an undecidable pending queue.
pub(super) fn current_synthesis_request(
    root: &Path,
    target: &str,
    hash: &str,
) -> miette::Result<Option<QueueTask>> {
    let mut revisions = BTreeMap::new();
    let mut found = None;
    for file in pending_queue_files(&root.join(".lorekeeper/queue"))? {
        let read = read_tasks(&file)?;
        if read.unparseable > 0 {
            return Err(miette::miette!(
                "pending queue has unparseable lines: {}",
                file.display()
            ));
        }
        for task in read.tasks {
            if task.target.kind == lk_queue::TargetKind::ConceptSynthesis
                && task.target.vault_path == target
                && task.cache_hash == hash
            {
                let state = classify_task(root, &task, &mut revisions)?;
                if matches!(state, TaskStatus::Unreadable | TaskStatus::InvalidRequest) {
                    return Err(miette::miette!(
                        "matching synthesis request is {}: {}",
                        state.as_str(),
                        task.task_id
                    ));
                }
                if state == TaskStatus::Current && task.generation_policy().ok().flatten().is_some()
                {
                    found.get_or_insert(task);
                }
            }
        }
    }
    Ok(found)
}

/// The `(vault_path, cache_hash)` of every pending task of `kind` for one of `targets` that
/// still classifies as WORK — one a drain will act on. Its pages are selection reads under
/// `read`.
///
/// The alive question is asked HERE, through the classifier `queue status` uses,
/// because a caller deciding whether to queue work again has to know whether what is on disk
/// can still be answered. A task can die with its input unchanged: `vault.locale` renames a
/// page's headings, the task's anchor is no longer on the page, and it classifies
/// `missing-target` while its `cache_hash` still matches. Reading the files directly would
/// see that task, suppress the re-queue, and leave the page's recorded input with nothing
/// able to answer it — and `queue count` counts only work, so the drain that would archive
/// the file is skipped too.
///
/// An unreadable file or unparseable line contributes nothing, which re-queues rather than
/// suppresses — the safe direction.
pub(super) fn pending_work_inputs(
    vault_root: &Path,
    kind: lk_queue::TargetKind,
    targets: &std::collections::HashSet<String>,
    read: &lk_vault::ReadControl,
) -> std::collections::HashSet<(String, String)> {
    if targets.is_empty() {
        return std::collections::HashSet::new();
    }
    let mut revisions = BTreeMap::new();
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let Ok(files) = pending_queue_files(&queue_dir) else {
        return std::collections::HashSet::new();
    };
    files
        .into_iter()
        .filter_map(|file| read_tasks(&file).ok())
        .flat_map(|queue| queue.tasks)
        .filter(|task| task.target.kind == kind && targets.contains(&task.target.vault_path))
        .filter(|task| {
            classify_with_reader_controlled(
                vault_root,
                task,
                &mut revisions,
                Artifact::Task,
                &mut |path| selection_text(vault_root, path, read),
                read,
            )
            .is_ok_and(|classification| classification.status.is_work())
        })
        .map(|task| (task.target.vault_path.clone(), task.cache_hash.clone()))
        .collect()
}

pub(super) fn work_in_flight(vault_root: &Path) -> WorkInFlight {
    let mut revisions = BTreeMap::new();
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let mut flight = WorkInFlight {
        keys: std::collections::HashSet::new(),
        unread: Vec::new(),
    };
    let files = match pending_queue_files(&queue_dir) {
        Ok(files) => files,
        Err(e) => {
            flight.unread.push(format!("{e}"));
            return flight;
        }
    };
    for file in files {
        let read = match read_tasks(&file) {
            Ok(read) => read,
            Err(e) => {
                flight.unread.push(format!("{e}"));
                continue;
            }
        };
        if read.unparseable > 0 {
            flight.unread.push(format!(
                "{}: {} unparseable line(s)",
                file.display(),
                read.unparseable
            ));
        }
        for task in read.tasks {
            let status = match classify_task(vault_root, &task, &mut revisions) {
                Ok(status) => status,
                Err(e) => {
                    flight.unread.push(format!("{e}"));
                    continue;
                }
            };
            if !status.is_work() {
                continue;
            }
            if let Some(rel) = resolve_target_path(&task.target.vault_path) {
                flight.keys.insert((rel, task.target.kind.llm_inputs_key()));
            }
        }
    }
    flight
}

/// Classify one task by comparing its `cache_hash` to the current input hash the
/// pipeline stamped into the target page's `llm_inputs.<key>` frontmatter. This is
/// the deterministic form of the stale-task guard `/lore-process` must honor.
fn classify_task(
    vault_root: &Path,
    task: &QueueTask,
    revisions: &mut BTreeMap<PathBuf, Result<String, TaskStatus>>,
) -> miette::Result<TaskStatus> {
    Ok(
        classify_with_reader(vault_root, task, revisions, Artifact::Task, &mut |path| {
            read_page(vault_root, path)
        })?
        .status,
    )
}

fn classify_task_controlled(
    root: &Path,
    task: &QueueTask,
    revisions: &mut BTreeMap<PathBuf, Result<String, TaskStatus>>,
    read: &lk_vault::ReadControl,
) -> miette::Result<TaskStatus> {
    Ok(classify_with_reader_controlled(
        root,
        task,
        revisions,
        Artifact::Task,
        &mut |path| read.read_to_string(&lk_vault::page_path(root, path)?),
        read,
    )?
    .status)
}

struct TaskClassification {
    status: TaskStatus,
    task_status: TaskStatus,
    dependencies: Vec<PathBuf>,
}

fn classify_with_reader(
    root: &Path,
    task: &QueueTask,
    revisions: &mut BTreeMap<PathBuf, Result<String, TaskStatus>>,
    artifact: Artifact,
    read: &mut impl FnMut(&Path) -> std::io::Result<String>,
) -> miette::Result<TaskClassification> {
    classify_with_reader_controlled(
        root,
        task,
        revisions,
        artifact,
        &mut |path| read(path).map_err(lk_vault::VaultError::from),
        &lk_vault::ReadControl::default(),
    )
}

/// The citations a synthesis request retains, each with the vault address it names, or none
/// when they are missing, unparseable, not the set its cache identity names, or one is invalid
/// as an address or an RSS selector. Every citation is judged before any page is read, so a
/// verdict on one page never hides an invalid request.
fn retained_citations(task: &QueueTask) -> Option<Vec<(PathBuf, lk_core::concept::Citation)>> {
    let citations = serde_json::from_value::<Vec<lk_core::concept::Citation>>(
        task.input.get("citations")?.clone(),
    )
    .ok()?;
    if lk_core::concept::citation_digest(&citations) != task.cache_hash {
        return None;
    }
    citations
        .into_iter()
        .map(|citation| {
            let path = resolve_target_path(&citation.path)?;
            let selects = citation
                .rss_event
                .as_ref()
                .is_none_or(|selector| selector.validate(&citation.revision).is_ok());
            selects.then_some((path, citation))
        })
        .collect()
}

/// Whether an extraction's RSS captures stand. The manifest and payloads its retained capture
/// names are immutable: one that is gone or altered leaves the request invalid, judged over all
/// of them so a capture that merely could not be read never hides one that is lost. The originals
/// its target page already binds are that page's evidence: one that is gone or altered leaves the
/// target unreadable, since publication rereads them. Any other failure of that evidence, such as
/// a binding whose link the extraction rewrites, is publication's to judge.
fn rss_capture_status(
    root: &Path,
    task: &QueueTask,
    target: &Path,
    raw: &str,
    control: &lk_vault::ReadControl,
) -> miette::Result<Option<TaskStatus>> {
    if let Some(value) = task.input.get("rss_original") {
        let manifest =
            serde_json::from_value::<lk_core::rss_original::RssOriginalManifest>(value.clone())
                .into_diagnostic()?;
        if let Some(status) = retained_capture_status(root, &manifest, control)? {
            return Ok(Some(status));
        }
    }
    match lk_vault::rss_concept_citations_controlled(root, target, raw, control) {
        Err(lk_vault::VaultError::Cancelled) => {
            Err(lk_vault::VaultError::Cancelled).into_diagnostic()
        }
        Err(lk_vault::VaultError::RetainedCaptureChanged(_)) => Ok(Some(TaskStatus::Unreadable)),
        _ => Ok(None),
    }
}

fn retained_capture_status(
    root: &Path,
    manifest: &lk_core::rss_original::RssOriginalManifest,
    control: &lk_vault::ReadControl,
) -> miette::Result<Option<TaskStatus>> {
    let mut undecided = false;
    let stored = manifest
        .reference()
        .map_err(lk_vault::VaultError::Original)
        .and_then(|reference| lk_vault::load_rss_manifest_controlled(root, &reference, control));
    match stored {
        Ok(_) => {}
        Err(lk_vault::VaultError::Cancelled) => {
            return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
        }
        Err(lk_vault::VaultError::RetainedCaptureChanged(_)) => {
            return Ok(Some(TaskStatus::InvalidRequest));
        }
        Err(_) => undecided = true,
    }
    for event in &manifest.events {
        let selection = lk_core::rss_evidence::RssEventSelection {
            event_id: event.event_id.clone(),
            revision: event.revision.clone(),
        };
        match lk_vault::load_rss_selected_payload_controlled(root, manifest, &selection, control) {
            Ok(_) => {}
            Err(lk_vault::VaultError::Cancelled) => {
                return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
            }
            Err(lk_vault::VaultError::RetainedCaptureChanged(_)) => {
                return Ok(Some(TaskStatus::InvalidRequest));
            }
            Err(_) => undecided = true,
        }
    }
    Ok(undecided.then_some(TaskStatus::Unreadable))
}

fn classify_with_reader_controlled(
    root: &Path,
    task: &QueueTask,
    revisions: &mut BTreeMap<PathBuf, Result<String, TaskStatus>>,
    artifact: Artifact,
    read: &mut impl FnMut(&Path) -> Result<String, lk_vault::VaultError>,
    control: &lk_vault::ReadControl,
) -> miette::Result<TaskClassification> {
    control.check().into_diagnostic()?;
    let mut dependencies = Vec::new();
    let mut target_status = None;
    let status = (|| -> miette::Result<TaskStatus> {
        let Some(target) = resolve_target_path(&task.target.vault_path) else {
            return Ok(TaskStatus::InvalidTarget);
        };
        // An invalid request is judged before its target is read, so its row and any answer
        // staged for it stay retained for its repair wherever the page went.
        if task.generation_policy().is_err() || task.validate_retained_input().is_err() {
            return Ok(TaskStatus::InvalidRequest);
        }
        dependencies.push(target.clone());
        let captured = read(&target);
        control.check().into_diagnostic()?;
        let raw = match captured {
            Ok(raw) => raw,
            // A link left at the target whose destination is gone still names an entry, so the
            // address resolves nowhere rather than being removed.
            Err(lk_vault::VaultError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(missing_or_dangling(root, &target));
            }
            Err(lk_vault::VaultError::Cancelled) => {
                return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
            }
            Err(_) => return Ok(TaskStatus::Unreadable),
        };
        let Ok(page) = lk_core::frontmatter::parse_page(&raw) else {
            return Ok(TaskStatus::Unreadable);
        };
        if let Some(status) = policy_request_status_in_page(&page, task) {
            return Ok(status);
        }
        if lk_vault::writable_page_path(root, &target).is_err() {
            return Ok(TaskStatus::Unreadable);
        }
        let task_status = classify_parsed_page(
            &page,
            task.target.kind,
            &task.cache_hash,
            &task.anchors(),
            Artifact::Task,
        )?;
        target_status = Some(task_status);
        let status = if artifact == Artifact::Task {
            task_status
        } else {
            classify_parsed_page(
                &page,
                task.target.kind,
                &task.cache_hash,
                &[task.target.anchor.as_str()],
                Artifact::Result,
            )?
        };
        if status == TaskStatus::Current
            && task.kind == lk_queue::TaskKind::ExtractConcepts
            && let Some(status) = rss_capture_status(root, task, &target, &raw, control)?
        {
            return Ok(status);
        }
        if status != TaskStatus::Current
            || task.target.kind != lk_queue::TargetKind::ConceptSynthesis
        {
            return Ok(status);
        }
        let Some(citations) = retained_citations(task) else {
            tracing::warn!(task_id = %task.task_id, "synthesis citations are invalid or do not match cache identity");
            return Ok(TaskStatus::InvalidRequest);
        };
        let mut rss = None;
        if citations
            .iter()
            .any(|(_, citation)| citation.rss_event.is_some())
        {
            let captured = lk_vault::RssEvidenceCapture::build(root, control);
            control.check().into_diagnostic()?;
            let capture = match captured {
                Ok(capture) => rss.insert(capture),
                Err(lk_vault::VaultError::Cancelled) => {
                    return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
                }
                Err(_) => return Ok(TaskStatus::Unreadable),
            };
            // The payloads the request's own citations select are immutable captures: one that is
            // gone or altered leaves the request invalid whatever its pages say now, so every one
            // is judged before any cited page is read, and a payload that merely could not be read
            // never hides another that is lost. A manifest only an origin page declares is that
            // page's to repair, so its failures below read as the page's.
            let mut undecided = false;
            for (_, citation) in citations
                .iter()
                .filter(|(_, citation)| citation.rss_event.is_some())
            {
                let verified = capture.verify_selected_payload(citation);
                control.check().into_diagnostic()?;
                match verified {
                    Ok(()) => {}
                    Err(lk_vault::VaultError::Cancelled) => {
                        return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
                    }
                    Err(lk_vault::VaultError::RetainedCaptureChanged(_)) => {
                        return Ok(TaskStatus::InvalidRequest);
                    }
                    Err(_) => undecided = true,
                }
            }
            if undecided {
                return Ok(TaskStatus::Unreadable);
            }
        }
        for (path, citation) in citations {
            control.check().into_diagnostic()?;
            dependencies.push(path.clone());
            if citation.rss_event.is_some() {
                let selected = rss
                    .as_mut()
                    .expect("selected RSS citation has a capture")
                    .has_citation_with_reader(&target, &citation, read);
                control.check().into_diagnostic()?;
                match selected {
                    Ok(true) => {}
                    Ok(false) => return Ok(TaskStatus::Stale),
                    Err(lk_vault::VaultError::Cancelled) => {
                        return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
                    }
                    // The citation's own payload, lost after it was judged above.
                    Err(lk_vault::VaultError::RetainedCaptureChanged(lost))
                        if lost
                            == Path::new(&lk_core::rss_original::event_payload_path(
                                &citation.revision,
                            )) =>
                    {
                        return Ok(TaskStatus::InvalidRequest);
                    }
                    Err(_) => return Ok(TaskStatus::Unreadable),
                }
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = revisions.entry(path.clone())
            {
                entry.insert(read_source_revision_with_reader_controlled(
                    &path, read, control,
                )?);
            }
            control.check().into_diagnostic()?;
            let revision = revisions.get(&path).expect("captured citation revision");
            match revision {
                Ok(revision) if *revision == citation.revision => {}
                Ok(_) => return Ok(TaskStatus::Stale),
                Err(status) => return Ok(*status),
            }
        }
        Ok(status)
    })()?;
    control.check().into_diagnostic()?;
    Ok(TaskClassification {
        status,
        task_status: if artifact == Artifact::Task {
            status
        } else {
            target_status.unwrap_or(status)
        },
        dependencies,
    })
}

fn read_page(root: &Path, relative: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(lk_vault::page_path(root, relative)?)
}

fn read_source_revision(root: &Path, path: &Path) -> Result<String, TaskStatus> {
    read_source_revision_with_reader(path, &mut |path| read_page(root, path))
}

fn read_source_revision_with_reader(
    path: &Path,
    read: &mut impl FnMut(&Path) -> std::io::Result<String>,
) -> Result<String, TaskStatus> {
    read_source_revision_with_reader_controlled(
        path,
        &mut |path| read(path).map_err(lk_vault::VaultError::from),
        &lk_vault::ReadControl::default(),
    )
    .expect("default source revision read cannot be cancelled")
}

fn read_source_revision_with_reader_controlled(
    path: &Path,
    read: &mut impl FnMut(&Path) -> Result<String, lk_vault::VaultError>,
    control: &lk_vault::ReadControl,
) -> miette::Result<Result<String, TaskStatus>> {
    control.check().into_diagnostic()?;
    let captured = read(path);
    control.check().into_diagnostic()?;
    let content = match captured {
        Ok(content) => content,
        Err(lk_vault::VaultError::Cancelled) => {
            return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "cannot read synthesis source");
            return Ok(Err(TaskStatus::Unreadable));
        }
    };
    let parsed = lk_core::frontmatter::parse_page(&content);
    control.check().into_diagnostic()?;
    Ok(parsed
        .map(|page| lk_core::concept::source_revision(&page))
        .map_err(|error| {
            tracing::warn!(path = %path.display(), error = %error, "cannot parse synthesis source");
            TaskStatus::Unreadable
        }))
}

/// Resolve a task or result `target.vault_path` to the vault-relative path it addresses,
/// or `None` when it escapes the root.
///
/// A result file is written by the drain session, so this is the boundary where untrusted
/// text becomes a filesystem path that is read and then WRITTEN. It goes through the same
/// lexical rule as every other vault address (`.`/`..` folded, absolute and escaping forms
/// refused) rather than being joined onto the root as-is.
fn resolve_target_path(vault_path: &str) -> Option<PathBuf> {
    lk_core::link::resolve_dest(Path::new(""), vault_path)
        .filter(|path| !path.as_os_str().is_empty())
}

fn classify_against_page(
    vault_root: &Path,
    rel_path: &Path,
    kind: lk_queue::TargetKind,
    cache_hash: &str,
    anchors: &[&str],
    artifact: Artifact,
) -> miette::Result<TaskStatus> {
    classify_against_page_controlled(
        vault_root,
        rel_path,
        kind,
        cache_hash,
        anchors,
        artifact,
        &lk_vault::ReadControl::default(),
    )
}

fn classify_against_page_controlled(
    vault_root: &Path,
    rel_path: &Path,
    kind: lk_queue::TargetKind,
    cache_hash: &str,
    anchors: &[&str],
    artifact: Artifact,
    control: &lk_vault::ReadControl,
) -> miette::Result<TaskStatus> {
    control.check().into_diagnostic()?;
    if lk_vault::writable_page_path(vault_root, rel_path).is_err() {
        return Ok(TaskStatus::Unreadable);
    }
    let captured = lk_vault::page_path(vault_root, rel_path)
        .map_err(lk_vault::VaultError::from)
        .and_then(|path| control.read_to_string(&path));
    control.check().into_diagnostic()?;
    let content = match captured {
        Ok(c) => c,
        Err(lk_vault::VaultError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(missing_or_dangling(vault_root, rel_path));
        }
        Err(lk_vault::VaultError::Cancelled) => {
            return Err(lk_vault::VaultError::Cancelled).into_diagnostic();
        }
        Err(_) => return Ok(TaskStatus::Unreadable),
    };
    let Ok(page) = lk_core::frontmatter::parse_page(&content) else {
        return Ok(TaskStatus::Unreadable);
    };
    control.check().into_diagnostic()?;
    classify_parsed_page(&page, kind, cache_hash, anchors, artifact)
}

pub(super) fn llm_input_markers(
    page: &lk_vault::VaultPage,
    kind: lk_queue::TargetKind,
) -> Result<Option<&serde_json::Map<String, serde_json::Value>>, TaskStatus> {
    let Some(value) = page
        .frontmatter
        .get(lk_core::frontmatter::field::LLM_INPUTS)
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let inputs = value.as_object().ok_or(TaskStatus::Unreadable)?;
    let key = kind.llm_inputs_key();
    for marker in [
        key.to_owned(),
        kind.completion_key(),
        format!("{key}_policy_done"),
        format!("{key}_policy_requested"),
        format!("{key}_policy_requested_input"),
    ] {
        if inputs
            .get(&marker)
            .is_some_and(|value| !value.is_null() && !value.is_string())
        {
            return Err(TaskStatus::Unreadable);
        }
    }
    Ok(Some(inputs))
}

/// Shared marker and section classification for task and result readers.
fn classify_parsed_page(
    page: &lk_vault::VaultPage,
    kind: lk_queue::TargetKind,
    cache_hash: &str,
    anchors: &[&str],
    artifact: Artifact,
) -> miette::Result<TaskStatus> {
    if page
        .frontmatter
        .get("type")
        .and_then(|value| value.as_str())
        != Some(kind.page_format())
    {
        return Ok(TaskStatus::Unreadable);
    }
    let llm_inputs = match llm_input_markers(page, kind) {
        Ok(inputs) => inputs,
        Err(status) => return Ok(status),
    };
    let field = |key: &str| {
        llm_inputs
            .and_then(|v| v.get(key))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    if field(kind.llm_inputs_key()).as_deref() != Some(cache_hash) {
        return Ok(TaskStatus::Stale);
    }
    if artifact == Artifact::Task && field(&kind.completion_key()).as_deref() == Some(cache_hash) {
        return Ok(TaskStatus::Done);
    }
    // Asked last, because it only decides the fate of work still to be written: EVERY
    // section the task names must exist on the page to receive it. An anchor the page does
    // not carry cannot come back — see `MissingTarget`. A `synthesize-concept` task names
    // two, and one marker answers for both, so a task classified `current` on the strength
    // of the heading it happens to check first would have the drain fill one section and
    // stamp the pair answered.
    Ok(
        if anchors.iter().all(|anchor| {
            anchor
                .strip_prefix("## ")
                .is_some_and(|heading| lk_vault::section_in_body(&page.body, heading).is_some())
        }) {
            TaskStatus::Current
        } else {
            TaskStatus::MissingTarget
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::ConfigurationPin;
    use lk_queue::{TargetKind, TaskKind, TaskTarget};
    use strum::IntoEnumIterator;
    use tempfile::TempDir;

    fn classify_task(vault_root: &Path, task: &QueueTask) -> miette::Result<TaskStatus> {
        super::classify_task(vault_root, task, &mut BTreeMap::new())
    }

    #[test]
    fn pruning_respects_the_materialization_writer_lock() {
        let dir = TempDir::new().unwrap();
        let queue = dir.path().join(".lorekeeper/queue");
        let claim = lk_queue::claim_queue(&queue).unwrap();
        assert!(matches!(claim, lk_queue::QueueClaim::Held(_)));
        let pending = queue.join("empty.jsonl");
        std::fs::write(&pending, "").unwrap();
        assert!(prune_queue(dir.path(), &ConfigurationPin::Absent, &queue, false).is_err());
        assert!(pending.exists());
        assert_eq!(
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue, true)
                .unwrap()
                .files_deleted,
            1
        );
        assert!(pending.exists());
        drop(claim);
        assert_eq!(
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue, false)
                .unwrap()
                .files_deleted,
            1
        );
        assert!(!pending.exists());
    }

    #[cfg(unix)]
    #[test]
    fn pruning_uses_the_claimed_root_after_its_alias_changes() {
        use std::os::unix::fs::symlink;

        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let relative = ".lorekeeper/queue/empty.jsonl";
        for root in [first.path(), second.path()] {
            let pending = root.join(relative);
            std::fs::create_dir_all(pending.parent().unwrap()).unwrap();
            std::fs::write(pending, "").unwrap();
        }
        let aliases = TempDir::new().unwrap();
        let alias = aliases.path().join("selected");
        symlink(first.path(), &alias).unwrap();
        let session = lk_vault::MutationSession::acquire(&alias).unwrap();
        std::fs::remove_file(&alias).unwrap();
        symlink(second.path(), &alias).unwrap();

        let report = prune_queue_with_session(
            &alias,
            &alias.join(".lorekeeper/queue"),
            Some(&session),
            retention::Reach::Sidecars,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(report.files_deleted, 1);
        assert!(!first.path().join(relative).exists());
        assert_eq!(std::fs::read(second.path().join(relative)).unwrap(), b"");
        assert!(!second.path().join(".lorekeeper/mutation").exists());
    }

    #[test]
    fn pruning_reuses_the_held_vault_session_and_preserves_queue_protection() {
        let directory = TempDir::new().unwrap();
        let root = directory.path();
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let queue = root.join(".lorekeeper/queue");
        let recipes = queue.join("discovery");
        std::fs::create_dir_all(&recipes).unwrap();
        let recipe = recipes.join(format!(
            "{}.json",
            lk_core::rss_original::digest(b"completed-extraction")
        ));
        let original = serde_json::json!({
            "task_id": "completed-extraction",
            "cache_hash": "input",
            "target_revision": "target",
            "queries": [{"query": "subject", "phrase": false, "spacing": false}]
        })
        .to_string();
        std::fs::write(&recipe, &original).unwrap();

        assert!(prune_queue(root, &ConfigurationPin::Absent, &queue, false).is_err());
        let claim = lk_queue::claim_queue(&queue).unwrap();
        assert!(matches!(claim, lk_queue::QueueClaim::Held(_)));
        let error = super::prune_with_session(&session, false).unwrap_err();
        assert!(error.to_string().contains("another queue writer"));
        assert_eq!(
            prune_queue(root, &ConfigurationPin::Absent, &queue, true).unwrap(),
            Default::default()
        );
        assert_eq!(std::fs::read_to_string(&recipe).unwrap(), original);
        drop(claim);

        super::prune_with_session(&session, false).unwrap();
        assert!(!recipe.exists());
        assert!(lk_vault::MutationSession::acquire(root).is_err());
        assert!(!root.join(".lorekeeper/mutation/pending.json").exists());
    }

    #[test]
    fn queue_discovery_distinguishes_missing_storage_from_invalid_storage() {
        let dir = TempDir::new().unwrap();
        let queue = dir.path().join(".lorekeeper/queue");
        let config = serde_json::from_value::<lk_core::config::Config>(serde_json::json!({
            "vault":{"root":dir.path()}, "identity":{"name":"Test","email":"test@example.com"}, "sources":{}
        })).unwrap();
        assert!(pending_queue_files(&queue).unwrap().is_empty());
        assert!(
            synthesis::apply(
                dir.path(),
                &queue,
                &config,
                "config-revision",
                None,
                &Default::default(),
                &lk_vault::ReadControl::default(),
            )
            .is_ok()
        );

        std::fs::create_dir_all(queue.parent().unwrap()).unwrap();
        std::fs::write(&queue, "not a directory").unwrap();
        assert!(pending_queue_files(&queue).is_err());
        assert!(queue_load(dir.path()).is_err());
        assert!(prune_queue(dir.path(), &ConfigurationPin::Absent, &queue, true).is_err());
        assert!(
            synthesis::apply(
                dir.path(),
                &queue,
                &config,
                "config-revision",
                None,
                &Default::default(),
                &lk_vault::ReadControl::default(),
            )
            .is_err()
        );
        assert!(!work_in_flight(dir.path()).unread.is_empty());
        assert_eq!(std::fs::read_to_string(&queue).unwrap(), "not a directory");
    }

    #[test]
    fn a_target_page_that_will_not_parse_strands_only_its_own_task() {
        // The likeliest author of unparseable frontmatter is the drain, editing a marker line
        // into it. Failing the classification instead makes `count`, `status` and `prune` all
        // error, so the scheduled drain skips every night and no janitor can clear it.
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper/queue");
        std::fs::create_dir_all(dir.path().join("daily/s")).unwrap();
        std::fs::write(
            dir.path().join("daily/s/2026-05-23.md"),
            format!(
                "---\ntype: daily\nllm_inputs:\n  summary: {}\ntitle: Notes: today\n---\n\n## 요약\n\nbody\n",
                summary_hash("live")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("daily/s/2026-05-24.md"),
            format!(
                "---\ntype: daily\nllm_inputs:\n  summary: {}\n---\n\n## 요약\n\nbody\n",
                summary_hash("live")
            ),
        )
        .unwrap();
        write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"),
                task("daily/s/2026-05-24.md", "live"),
            ],
        );

        let mut statuses: Vec<&str> = read_tasks(&queue_dir.join("run-1.jsonl"))
            .unwrap()
            .tasks
            .iter()
            .map(|t| classify_task(dir.path(), t).unwrap().as_str())
            .collect();
        statuses.sort_unstable();
        assert_eq!(statuses, vec!["current", "unreadable"]);

        // Retained, not pruned: repairing the page brings the task back.
        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.kept_unreadable, 1);
        assert_eq!(summary.kept_current, 1);
        assert_eq!(
            read_tasks(&queue_dir.join("run-1.jsonl"))
                .unwrap()
                .tasks
                .len(),
            2,
            "neither task is dropped"
        );
    }

    #[test]
    fn a_quarantine_that_cannot_run_leaves_the_files_and_reports_none_moved() {
        // Housekeeping failing must not do what the housekeeping exists to prevent. A
        // `corrupt` path that is a FILE makes `create_dir_all` fail, and the caller has to
        // learn that nothing moved so the summary does not claim otherwise.
        let dir = TempDir::new().unwrap();
        let corrupt = dir.path().join("corrupt");
        std::fs::write(&corrupt, "not a directory").unwrap();
        let stuck = dir.path().join("ext-1.json");
        std::fs::write(&stuck, "{trunc").unwrap();

        let unreadable = vec![(stuck.clone(), "parse error".to_string())];
        assert_eq!(
            quarantine(dir.path(), Path::new("corrupt"), &unreadable, false),
            0
        );
        assert!(stuck.exists(), "the file must stay put for the next run");

        assert_eq!(std::fs::read_to_string(&stuck).unwrap(), "{trunc");
        assert_eq!(
            std::fs::read_to_string(&corrupt).unwrap(),
            "not a directory"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_quarantine_refuses_a_linked_ancestor_in_preview_and_apply() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".lorekeeper/queue")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".lorekeeper/queue/results"))
            .unwrap();
        let stuck = outside.path().join("ext-1.json");
        std::fs::write(&stuck, "{trunc").unwrap();
        for dry_run in [true, false] {
            let unreadable = [(stuck.clone(), "parse error".to_string())];
            assert_eq!(
                quarantine(dir.path(), &corrupt_store(), &unreadable, dry_run),
                0
            );
            assert!(quarantine_store(dir.path(), &corrupt_store()).is_err());
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_partly_successful_quarantine_retains_exact_bytes_and_reason() {
        // A rename can fail for one file and not another; the summary must not round that
        // to all-or-nothing in either direction.
        let dir = TempDir::new().unwrap();
        let corrupt = dir.path().join("corrupt");
        let real = dir.path().join("ext-1.json");
        std::fs::write(&real, "{trunc").unwrap();
        let vanished = dir.path().join("ext-2.json"); // never created — its rename fails

        let moved = quarantine(
            dir.path(),
            Path::new("corrupt"),
            &[
                (real.clone(), "parse error".into()),
                (vanished, "parse error".into()),
            ],
            false,
        );
        assert_eq!(moved, 1);
        assert!(!real.exists(), "the one that could move did");

        assert_eq!(
            std::fs::read_to_string(corrupt.join("ext-1.json")).unwrap(),
            "{trunc"
        );
        assert_eq!(
            std::fs::read_to_string(corrupt.join("ext-1.json.reason.txt")).unwrap(),
            "parse error\n"
        );
    }

    #[test]
    fn a_dry_run_quarantine_moves_nothing_and_says_so() {
        let dir = TempDir::new().unwrap();
        let corrupt = dir.path().join("corrupt");
        let file = dir.path().join("ext-1.json");
        std::fs::write(&file, "{trunc").unwrap();

        assert_eq!(
            quarantine(
                dir.path(),
                Path::new("corrupt"),
                &[(file.clone(), "parse error".into())],
                true
            ),
            0
        );
        assert!(file.exists());
        assert!(!corrupt.exists(), "dry-run must not create the directory");

        assert_eq!(std::fs::read_to_string(file).unwrap(), "{trunc");
    }

    #[test]
    fn quarantine_never_overwrites_an_earlier_file_or_reason() {
        // Moving rather than deleting exists to keep the bytes for a human; an overwrite
        // would destroy exactly the evidence being preserved.
        let dir = TempDir::new().unwrap();
        let corrupt = dir.path().join("corrupt");
        std::fs::create_dir_all(&corrupt).unwrap();
        let source = dir.path().join("ext-1.json");
        let mut taken = std::collections::BTreeSet::new();

        let (first, reason) = quarantine_names(&corrupt, &source, &mut taken);
        assert_eq!(first, corrupt.join("ext-1.json"));
        assert_eq!(reason, corrupt.join("ext-1.json.reason.txt"));
        let (second, _) = quarantine_names(&corrupt, &source, &mut taken);
        assert_eq!(
            second,
            corrupt.join("ext-1.1.json"),
            "a reserved name is not reused"
        );

        std::fs::write(corrupt.join("ext-1.2.json.reason.txt"), "earlier").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("missing", corrupt.join("ext-1.3.json")).unwrap();
        let (next, next_reason) = quarantine_names(&corrupt, &source, &mut Default::default());
        assert_eq!(next, corrupt.join("ext-1.json"));
        assert_eq!(next_reason, corrupt.join("ext-1.json.reason.txt"));
        let mut held = std::collections::BTreeSet::from([first, second]);
        let (later, _) = quarantine_names(&corrupt, &source, &mut held);
        #[cfg(unix)]
        assert_eq!(
            later,
            corrupt.join("ext-1.4.json"),
            "an orphan reason or dangling link holds its name"
        );
    }

    #[test]
    fn a_target_path_never_addresses_anything_outside_the_vault() {
        // Result files are written by the drain session; this is the boundary where that
        // text becomes a path the command reads and then WRITES. The property is
        // containment: whatever a result asks for, the address either lands inside the
        // vault or is refused outright.
        for escaping in ["../outside.md", "daily/../../outside.md", "wiki/../../x.md"] {
            assert_eq!(resolve_target_path(escaping), None, "{escaping}");
        }
        // A leading `/` is the OKF vault-root-relative form, not a filesystem absolute —
        // it addresses a page inside the vault, so it resolves rather than escaping.
        assert_eq!(
            resolve_target_path("/etc/passwd"),
            Some(PathBuf::from("etc/passwd"))
        );
        // Ordinary addresses resolve, and `.`/`..` inside the vault fold normally.
        assert_eq!(
            resolve_target_path("daily/src/2026-05-23.md"),
            Some(PathBuf::from("daily/src/2026-05-23.md"))
        );
        assert_eq!(
            resolve_target_path("daily/src/../other/p.md"),
            Some(PathBuf::from("daily/other/p.md"))
        );
    }

    fn summary_input(text: &str) -> lk_queue::Identity {
        serde_json::json!({"text": text, "max_sentences": 3, "locale": "ko"})
            .as_object()
            .unwrap()
            .clone()
    }

    fn summary_hash(text: &str) -> String {
        lk_queue::cache_hash(&summary_input(text))
    }

    fn task(vault_path: &str, hash: &str) -> QueueTask {
        QueueTask {
            task_id: "sum-1".into(),
            kind: TaskKind::Summarize,
            created_at: "2026-05-23T10:00:00Z".parse().unwrap(),
            cache_hash: summary_hash(hash),
            input: summary_input(hash),
            target: TaskTarget {
                vault_path: vault_path.into(),
                kind: TargetKind::DailySummary,
                anchor: "## 요약".into(),
            },
        }
    }

    const RSS_ORIGIN: &str = "daily/rss.md";
    const RSS_CONCEPT: &str = "wiki/concepts/topic.md";

    /// A current synthesis request citing two events of one bound RSS original, and the origin
    /// page's bytes.
    fn rss_synthesis_task(root: &Path) -> (QueueTask, String) {
        let (origin, concept) = (RSS_ORIGIN, RSS_CONCEPT);
        let date = jiff::civil::date(2026, 10, 18);
        let events = (0..2)
            .map(|index| lk_core::event::Event {
                id: lk_core::event::EventId::new("rss", date, &format!("article {index}")),
                source_id: "rss".into(),
                source_type: lk_core::config::SourceType::Rss,
                timestamp: "2026-10-18T00:00:00Z".parse().unwrap(),
                date,
                title: format!("Article {index}"),
                body: format!("Evidence {index}."),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: serde_json::Value::Null,
            })
            .collect::<Vec<_>>();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(
            &events.iter().collect::<Vec<_>>(),
        )
        .unwrap();
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        drop(session);
        let bindings = serde_json::json!([{
            "schema": lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept": concept,
            "manifest": reference,
            "events": capture.manifest.events.iter().map(|event| serde_json::json!({
                "event_id": event.event_id,
                "revision": event.revision,
            })).collect::<Vec<_>>(),
        }]);
        let raw = format!(
            "---\ntype: daily\nsource: rss\ncreated: 2026-10-18\nsource_record: {{rss_original: {}}}\nconcept_evidence: {bindings}\n---\n## Related Concepts\n- [Topic](../wiki/concepts/topic.md)\n",
            serde_json::to_string(&reference).unwrap()
        );
        std::fs::create_dir_all(root.join("daily")).unwrap();
        std::fs::create_dir_all(root.join("wiki/concepts")).unwrap();
        std::fs::write(root.join(origin), &raw).unwrap();
        std::fs::write(root.join(concept), "---\ntype: concept\n---\n").unwrap();
        let citations = lk_vault::rss_concept_citations(root, Path::new(origin), &raw)
            .unwrap()
            .remove(concept)
            .unwrap();
        assert_eq!(citations.len(), 2);
        let task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "rss",
            TaskKind::SynthesizeConcept,
            lk_queue::ConceptSynthesisRequest {
                citations,
                locale: lk_core::i18n::Locale::En,
                related_anchor: Some("## Related Concepts".into()),
                target: TaskTarget {
                    vault_path: concept.into(),
                    kind: TargetKind::ConceptSynthesis,
                    anchor: "## Synthesis".into(),
                },
            },
        );
        std::fs::write(
            root.join(concept),
            format!("---\ntype: concept\nllm_inputs: {{synthesis: {}}}\n---\n## Synthesis\n\n## Related Concepts\n", task.cache_hash),
        )
        .unwrap();
        (task, raw)
    }

    /// Publication rereads the originals an extraction target already binds, so one that is lost
    /// leaves the target unreadable rather than current work, while a binding link the extraction
    /// rewrites leaves it current.
    #[test]
    fn an_extraction_whose_target_binds_a_lost_original_is_unreadable() {
        let directory = TempDir::new().unwrap();
        let root = directory.path();
        let (_, raw) = rss_synthesis_task(root);
        let task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "ext",
            TaskKind::ExtractConcepts,
            lk_queue::ExtractConceptsRequest {
                concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
                rss_original: None,
                text: "Report".into(),
                source_id: "notes".into(),
                source_type: lk_core::config::SourceType::Manual,
                date: jiff::civil::date(2026, 10, 18),
                focus: None,
                locale: lk_core::i18n::Locale::En,
                categories: vec![],
                target: TaskTarget {
                    vault_path: RSS_ORIGIN.into(),
                    kind: TargetKind::DailyConcepts,
                    anchor: "## Related Concepts".into(),
                },
            },
        );
        std::fs::write(
            root.join(RSS_ORIGIN),
            raw.replacen(
                "---\ntype: daily\n",
                &format!(
                    "---\ntype: daily\nllm_inputs: {{concepts: {}}}\n",
                    task.cache_hash
                ),
                1,
            ),
        )
        .unwrap();
        let classified = || classify_task(root, &task).unwrap();
        assert_eq!(classified(), TaskStatus::Current);
        let stamped = std::fs::read_to_string(root.join(RSS_ORIGIN)).unwrap();
        let link = "- [Topic](../wiki/concepts/topic.md)";
        std::fs::write(
            root.join(RSS_ORIGIN),
            stamped.replace(link, &link.replacen('-', "*", 1)),
        )
        .unwrap();
        assert_eq!(classified(), TaskStatus::Current);
        std::fs::write(root.join(RSS_ORIGIN), &stamped).unwrap();
        let events = root
            .join(lk_core::rss_original::RSS_ORIGINAL_STORE)
            .join("events");
        for entry in std::fs::read_dir(events).unwrap() {
            std::fs::write(entry.unwrap().path(), "corrupt").unwrap();
        }
        assert_eq!(classified(), TaskStatus::Unreadable);
    }

    #[test]
    fn rss_classification_reuses_each_authored_origin_and_propagates_cancellation() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let directory = TempDir::new().unwrap();
        let root = directory.path();
        let (origin, concept) = (RSS_ORIGIN, RSS_CONCEPT);
        let (task, raw) = rss_synthesis_task(root);
        let mut reads = BTreeMap::<PathBuf, usize>::new();
        let classified = classify_with_reader_controlled(
            root,
            &task,
            &mut BTreeMap::new(),
            Artifact::Task,
            &mut |path| {
                *reads.entry(path.to_path_buf()).or_default() += 1;
                read_page(root, path).map_err(Into::into)
            },
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(classified.status, TaskStatus::Current);
        assert_eq!(reads[Path::new(origin)], 1);
        assert_eq!(reads[Path::new(concept)], 1);

        let cancelled = Arc::new(AtomicBool::new(false));
        let control = lk_vault::ReadControl::new(cancelled.clone());
        let result = classify_with_reader_controlled(
            root,
            &task,
            &mut BTreeMap::new(),
            Artifact::Task,
            &mut |path| {
                let captured = read_page(root, path).map_err(Into::into);
                if path == Path::new(origin) {
                    cancelled.store(true, Ordering::Relaxed);
                }
                captured
            },
            &control,
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(root.join(origin)).unwrap(), raw);
    }

    /// A payload the request's own citation selects that is gone answers to no page repair,
    /// whatever its origin page says, while an origin page that will not parse, or the manifest
    /// only that page declares, is the page's to repair.
    #[test]
    fn a_lost_rss_capture_is_an_invalid_request_and_a_broken_origin_is_unreadable() {
        let directory = TempDir::new().unwrap();
        let root = directory.path();
        let (task, raw) = rss_synthesis_task(root);
        let classify = || classify_task(root, &task).unwrap();
        assert_eq!(classify(), TaskStatus::Current);

        let citations: Vec<lk_core::concept::Citation> =
            serde_json::from_value(task.input["citations"].clone()).unwrap();
        let payload = root.join(lk_core::rss_original::event_payload_path(
            &citations[0].revision,
        ));
        let bytes = std::fs::read(&payload).unwrap();
        std::fs::remove_file(&payload).unwrap();
        assert_eq!(classify(), TaskStatus::InvalidRequest);
        std::fs::remove_file(root.join(RSS_ORIGIN)).unwrap();
        assert_eq!(
            classify(),
            TaskStatus::InvalidRequest,
            "a lost origin does not hide the lost payload"
        );
        std::fs::write(root.join(RSS_ORIGIN), &raw).unwrap();
        std::fs::write(&payload, &bytes).unwrap();
        assert_eq!(classify(), TaskStatus::Current);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let second = root.join(lk_core::rss_original::event_payload_path(
                &citations[1].revision,
            ));
            let second_bytes = std::fs::read(&second).unwrap();
            std::fs::set_permissions(&payload, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&payload).is_err() {
                assert_eq!(classify(), TaskStatus::Unreadable);
            }
            std::fs::remove_file(&second).unwrap();
            assert_eq!(
                classify(),
                TaskStatus::InvalidRequest,
                "a payload that cannot be read does not hide one that is lost"
            );
            std::fs::set_permissions(&payload, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::write(&second, second_bytes).unwrap();
            assert_eq!(classify(), TaskStatus::Current);
        }

        let manifests = root
            .join(lk_core::rss_original::RSS_ORIGINAL_STORE)
            .join("manifests");
        let manifest = std::fs::read_dir(&manifests)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let manifest_bytes = std::fs::read(&manifest).unwrap();
        std::fs::remove_file(&manifest).unwrap();
        assert_eq!(classify(), TaskStatus::Unreadable);
        std::fs::write(&manifest, manifest_bytes).unwrap();

        std::fs::write(root.join(RSS_ORIGIN), format!("---\n: [\n{raw}")).unwrap();
        assert_eq!(classify(), TaskStatus::Unreadable);
    }

    #[test]
    fn controlled_queue_reads_never_report_cancelled_work_as_complete() {
        use std::sync::{Arc, atomic::AtomicBool};

        let directory = TempDir::new().unwrap();
        assert!(
            tasks_completed_controlled(directory.path(), &[], &lk_vault::ReadControl::default())
                .unwrap()
        );
        assert_eq!(queue_load(directory.path()).unwrap().work, 0);
        let read = lk_vault::ReadControl::new(Arc::new(AtomicBool::new(true)));
        assert!(tasks_completed_controlled(directory.path(), &[], &read).is_err());
        assert!(queue_load_controlled(directory.path(), &read).is_err());
    }

    #[test]
    fn classification_preserves_cancellation_observed_during_a_page_read() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let directory = TempDir::new().unwrap();
        let task = task("daily/source.md", "captured input");
        write_page(
            directory.path(),
            &task.target.vault_path,
            &format!("id: source\nllm_inputs:\n  summary: {}\n", task.cache_hash),
        );
        assert_eq!(
            classify_task(directory.path(), &task).unwrap(),
            TaskStatus::Current
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let control = lk_vault::ReadControl::new(cancelled.clone());
        let mut revisions = BTreeMap::new();
        let result = classify_with_reader_controlled(
            directory.path(),
            &task,
            &mut revisions,
            Artifact::Task,
            &mut |path| {
                let raw = read_page(directory.path(), path).map_err(Into::into);
                cancelled.store(true, Ordering::Relaxed);
                raw
            },
            &control,
        );
        assert!(result.is_err());
        assert!(revisions.is_empty());
        assert_eq!(
            classify_task(directory.path(), &task).unwrap(),
            TaskStatus::Current
        );
    }

    /// One marker answers for both sections a `synthesize-concept` task fills, so the task
    /// is work only while the page can receive BOTH. Checking the synthesis heading alone
    /// had the drain write it, find no relations heading, and stamp the pair answered —
    /// after which `backlinks-sync` re-queues nothing until the citation set moves.
    #[test]
    fn a_synthesis_task_is_not_work_while_the_relations_heading_is_missing() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("wiki/concepts")).unwrap();
        let hash = lk_core::concept::citation_digest(&[]);
        let page = |body: &str| {
            format!("---\ntype: concept\nllm_inputs:\n  synthesis: {hash}\n---\n{body}")
        };
        let synthesis_task = |vault_path: &str| QueueTask {
            task_id: "syn-1".into(),
            kind: TaskKind::SynthesizeConcept,
            created_at: "2026-05-23T10:00:00Z".parse().unwrap(),
            cache_hash: hash.clone(),
            input: [
                ("related_anchor".to_string(), "## 관련".into()),
                ("citations".to_string(), serde_json::json!([])),
                ("locale".to_string(), "ko".into()),
            ]
            .into_iter()
            .collect(),
            target: TaskTarget {
                vault_path: vault_path.into(),
                kind: TargetKind::ConceptSynthesis,
                anchor: "## 핵심".into(),
            },
        };

        // Both headings present: work.
        std::fs::write(
            dir.path().join("wiki/concepts/whole.md"),
            page("\n## 핵심\n\nbody\n\n## 관련\n\n"),
        )
        .unwrap();
        assert_eq!(
            classify_task(dir.path(), &synthesis_task("wiki/concepts/whole.md"))
                .unwrap()
                .as_str(),
            "current"
        );

        // The relations heading deleted between the sweep and the drain: not work.
        std::fs::write(
            dir.path().join("wiki/concepts/half.md"),
            page("\n## 핵심\n\nbody\n"),
        )
        .unwrap();
        assert_eq!(
            classify_task(dir.path(), &synthesis_task("wiki/concepts/half.md"))
                .unwrap()
                .as_str(),
            "missing-target"
        );
    }

    fn write_page(root: &Path, rel: &str, frontmatter: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!("---\ntype: daily\n{frontmatter}---\n\n## 요약\n\nbody\n"),
        )
        .unwrap();
    }

    #[test]
    fn matching_hash_is_current() {
        let dir = TempDir::new().unwrap();
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n",
                summary_hash("abc123")
            ),
        );
        let t = task("daily/s/2026-05-23.md", "abc123");
        assert_eq!(classify_task(dir.path(), &t).unwrap(), TaskStatus::Current);
    }

    #[test]
    fn publication_and_completion_require_the_targets_declared_page_format() {
        let dir = TempDir::new().unwrap();
        let path = Path::new("page.md");
        for kind in TargetKind::iter() {
            for declaration in [
                format!("type: {}\n", kind.page_format()),
                String::new(),
                "type: null\n".into(),
                "type: 42\n".into(),
                "type: unknown\n".into(),
            ] {
                let raw = format!(
                    "---\n{declaration}llm_inputs:\n  {}: captured\n---\n## Target\n",
                    kind.llm_inputs_key()
                );
                std::fs::write(dir.path().join(path), &raw).unwrap();
                let expected = if declaration == format!("type: {}\n", kind.page_format()) {
                    TaskStatus::Current
                } else {
                    TaskStatus::Unreadable
                };
                for artifact in [Artifact::Task, Artifact::Result] {
                    assert_eq!(
                        classify_against_page(
                            dir.path(),
                            path,
                            kind,
                            "captured",
                            &["## Target"],
                            artifact
                        )
                        .unwrap(),
                        expected,
                        "{kind:?}: {declaration:?}"
                    );
                }
                if expected == TaskStatus::Unreadable {
                    let answered =
                        lk_vault::set_llm_input(&raw, &kind.completion_key(), "captured").unwrap();
                    std::fs::write(dir.path().join(path), answered).unwrap();
                    assert_eq!(
                        classify_against_page(
                            dir.path(),
                            path,
                            kind,
                            "captured",
                            &["## Target"],
                            Artifact::Task
                        )
                        .unwrap(),
                        TaskStatus::Unreadable,
                        "matching completion cannot authorize wrong-format retirement"
                    );
                    assert_eq!(
                        classify_against_page(
                            dir.path(),
                            path,
                            kind,
                            "captured",
                            &["## Target"],
                            Artifact::Result
                        )
                        .unwrap(),
                        TaskStatus::Unreadable,
                        "historical completion cannot authorize another publication"
                    );
                }
            }
        }
    }

    #[test]
    fn incompatible_page_formats_remain_unreadable_with_current_or_done_markers() {
        for declaration in [
            "",
            "type: null\n",
            "type: 42\n",
            "type: [daily]\n",
            "type: document\n",
            "type: weekly-review\n",
        ] {
            for done in [false, true] {
                let dir = TempDir::new().unwrap();
                let path = "daily/s/day.md";
                let task = task(path, "live");
                let marker = if done {
                    format!("  summary_done: {}\n", task.cache_hash)
                } else {
                    String::new()
                };
                let raw = format!(
                    "---\n{declaration}llm_inputs:\n  summary: {}\n{marker}  summary_policy_requested: summary-v1\n  summary_policy_requested_input: {}\n---\n## 요약\n",
                    task.cache_hash, task.cache_hash
                );
                std::fs::create_dir_all(dir.path().join("daily/s")).unwrap();
                std::fs::write(dir.path().join(path), &raw).unwrap();
                assert_eq!(
                    classify_task(dir.path(), &task).unwrap(),
                    TaskStatus::Unreadable,
                    "{declaration}, done={done}"
                );
                let queue = dir.path().join(".lorekeeper/queue");
                let pending = write_queue_file(&queue, "run.jsonl", &[task]);
                let before = std::fs::read(&pending).unwrap();
                let report =
                    prune_queue(dir.path(), &ConfigurationPin::Absent, &queue, false).unwrap();
                assert_eq!(report.kept_unreadable, 1);
                assert_eq!(report.files_archived, 0);
                assert_eq!(report.files_deleted, 0);
                assert_eq!(std::fs::read(&pending).unwrap(), before);
                assert_eq!(std::fs::read_to_string(dir.path().join(path)).unwrap(), raw);
            }
        }
    }

    #[test]
    fn malformed_input_markers_are_unreadable_for_tasks_and_results() {
        let dir = TempDir::new().unwrap();
        let path = Path::new("page.md");
        for kind in TargetKind::iter() {
            let key = kind.llm_inputs_key();
            let mut inputs = vec![
                serde_json::json!("broken"),
                serde_json::json!([]),
                serde_json::json!(false),
                serde_json::json!(17),
            ];
            for marker in [
                key.to_owned(),
                kind.completion_key(),
                format!("{key}_policy_done"),
                format!("{key}_policy_requested"),
                format!("{key}_policy_requested_input"),
            ] {
                for invalid in [
                    serde_json::json!([]),
                    serde_json::json!({}),
                    serde_json::json!(42),
                ] {
                    let mut fields = serde_json::json!({});
                    fields[key] = "captured".into();
                    fields[kind.completion_key()] = "captured".into();
                    fields[marker.clone()] = invalid;
                    inputs.push(fields);
                }
            }
            for input in inputs {
                let raw = format!(
                    "---\ntype: {}\nllm_inputs: {input}\n---\n## Target\n",
                    kind.page_format()
                );
                std::fs::write(dir.path().join(path), raw).unwrap();
                for artifact in [Artifact::Task, Artifact::Result] {
                    assert_eq!(
                        classify_against_page(
                            dir.path(),
                            path,
                            kind,
                            "captured",
                            &["## Target"],
                            artifact
                        )
                        .unwrap(),
                        TaskStatus::Unreadable,
                        "{kind:?}: {input}"
                    );
                }
            }
        }
    }

    #[test]
    fn missing_null_and_unrelated_input_markers_preserve_classification() {
        for kind in TargetKind::iter() {
            let key = kind.llm_inputs_key();
            for (input, task_status) in [
                (serde_json::Value::Null, TaskStatus::Stale),
                (serde_json::json!({}), TaskStatus::Stale),
                (serde_json::json!({key: null}), TaskStatus::Stale),
                (serde_json::json!({key: "newer"}), TaskStatus::Stale),
                (
                    serde_json::json!({key: "captured", "custom": 42}),
                    TaskStatus::Current,
                ),
                (
                    serde_json::json!({key: "captured", kind.completion_key(): "captured"}),
                    TaskStatus::Done,
                ),
            ] {
                let raw = format!(
                    "---\ntype: {}\nllm_inputs: {input}\n---\n## Target\n",
                    kind.page_format()
                );
                let page = lk_core::frontmatter::parse_page(&raw).unwrap();
                for artifact in [Artifact::Task, Artifact::Result] {
                    let expected = if matches!(artifact, Artifact::Result)
                        && task_status == TaskStatus::Done
                    {
                        TaskStatus::Current
                    } else {
                        task_status
                    };
                    assert_eq!(
                        classify_parsed_page(&page, kind, "captured", &["## Target"], artifact)
                            .unwrap(),
                        expected,
                        "{kind:?}: {input}"
                    );
                }
                let mut page = page;
                page.frontmatter
                    .fields
                    .remove(lk_core::frontmatter::field::LLM_INPUTS);
                assert_eq!(
                    classify_parsed_page(&page, kind, "captured", &["## Target"], Artifact::Task)
                        .unwrap(),
                    TaskStatus::Stale
                );
            }
        }
    }

    #[test]
    fn an_empty_answer_on_the_declared_format_is_done() {
        let dir = TempDir::new().unwrap();
        let task = task("daily/s/day.md", "live");
        let page = format!(
            "---\ntype: daily\nllm_inputs:\n  summary: {}\n  summary_done: {}\n---\n## 요약\n",
            task.cache_hash, task.cache_hash
        );
        std::fs::create_dir_all(dir.path().join("daily/s")).unwrap();
        std::fs::write(dir.path().join(&task.target.vault_path), page).unwrap();
        assert_eq!(classify_task(dir.path(), &task).unwrap(), TaskStatus::Done);
    }

    #[test]
    fn only_a_task_whose_inputs_moved_on_is_input_change() {
        for (status, moved) in [
            (TaskStatus::Done, true),
            (TaskStatus::Stale, true),
            (TaskStatus::MissingTarget, true),
            (TaskStatus::Unreadable, true),
            (TaskStatus::InvalidTarget, false),
        ] {
            let gone = TaskNotCurrent {
                status: Some(status),
                detail: format!("task is {}", status.as_str()),
            };
            assert_eq!(gone.is_input_change(), moved, "{status:?}");
            assert_eq!(
                application::is_work_input_changed(&miette::Report::new(gone)),
                moved,
                "an unresolvable target is a fault, never replanned: {status:?}"
            );
        }
        assert!(
            TaskNotCurrent {
                status: None,
                detail: "task left the queue".into(),
            }
            .is_input_change()
        );
    }

    #[test]
    fn divergent_hash_is_stale() {
        let dir = TempDir::new().unwrap();
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n",
                summary_hash("NEWHASH")
            ),
        );
        // Task carries the old hash; the page was re-rendered with a new input.
        let t = task("daily/s/2026-05-23.md", "oldhash");
        assert_eq!(classify_task(dir.path(), &t).unwrap(), TaskStatus::Stale);
    }

    #[test]
    fn absent_page_is_missing_target() {
        let dir = TempDir::new().unwrap();
        let t = task("daily/s/2026-05-23.md", "abc123");
        assert_eq!(
            classify_task(dir.path(), &t).unwrap(),
            TaskStatus::MissingTarget
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_at_the_target_is_an_invalid_target() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("daily/s")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("daily/s/gone.md"),
            dir.path().join("daily/s/2026-05-23.md"),
        )
        .unwrap();
        let t = task("daily/s/2026-05-23.md", "abc123");
        assert_eq!(
            classify_task(dir.path(), &t).unwrap(),
            TaskStatus::InvalidTarget
        );
        let mut invalid = t.clone();
        invalid
            .input
            .insert("generation_policy".into(), "unsupported-v0".into());
        assert_eq!(
            classify_task(dir.path(), &invalid).unwrap(),
            TaskStatus::InvalidRequest,
            "an invalid request stays retained for its repair wherever its target went"
        );

        let ancestor = TempDir::new().unwrap();
        std::fs::create_dir_all(ancestor.path().join("daily")).unwrap();
        std::os::unix::fs::symlink(
            ancestor.path().join("daily/removed"),
            ancestor.path().join("daily/s"),
        )
        .unwrap();
        assert_eq!(
            classify_task(ancestor.path(), &t).unwrap(),
            TaskStatus::InvalidTarget,
            "a dangling directory link above the target is no removed page either"
        );
        std::fs::create_dir(ancestor.path().join("daily/removed")).unwrap();
        assert_eq!(
            classify_task(ancestor.path(), &t).unwrap(),
            TaskStatus::MissingTarget,
            "a directory link that resolves leaves an absent page missing"
        );
    }

    #[test]
    fn page_without_llm_inputs_is_stale() {
        let dir = TempDir::new().unwrap();
        write_page(dir.path(), "daily/s/2026-05-23.md", "id: x\n");
        let t = task("daily/s/2026-05-23.md", "abc123");
        assert_eq!(classify_task(dir.path(), &t).unwrap(), TaskStatus::Stale);
    }

    fn write_queue_file(queue_dir: &Path, name: &str, tasks: &[QueueTask]) -> PathBuf {
        std::fs::create_dir_all(queue_dir).unwrap();
        let path = queue_dir.join(name);
        let lines: String = tasks
            .iter()
            .map(|t| format!("{}\n", serde_json::to_string(t).unwrap()))
            .collect();
        std::fs::write(&path, lines).unwrap();
        path
    }

    /// A page repair answers a task whose target cannot be read; nothing but the queue line
    /// answers one whose retained request is invalid.
    #[test]
    fn an_unreadable_page_and_an_invalid_request_are_counted_apart() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!("llm_inputs:\n  summary: [{}]\n", summary_hash("live")),
        );
        write_page(
            dir.path(),
            "daily/s/2026-05-24.md",
            &format!("llm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        let mut corrupt = task("daily/s/2026-05-24.md", "live");
        corrupt.task_id = "sum-2".into();
        corrupt.input["text"] = "Another observation.".into();
        write_queue_file(
            &queue_dir,
            "pending.jsonl",
            &[task("daily/s/2026-05-23.md", "live"), corrupt],
        );
        let load = queue_load(dir.path()).unwrap();
        assert_eq!(
            (
                load.held_count(TaskStatus::Unreadable),
                load.held_count(TaskStatus::InvalidRequest)
            ),
            (1, 1)
        );
    }

    /// A drain reads only its work, while the counts still describe the whole queue.
    #[test]
    fn a_status_filter_narrows_the_listing_and_keeps_the_whole_tally() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!("id: x\nllm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"),
                task("daily/s/2026-05-23.md", "oldhash"),
                task("daily/s/2026-05-24.md", "live"),
            ],
        );
        let report = queue_status(dir.path(), Some(TaskStatus::Current)).unwrap();
        assert_eq!(
            report.classified,
            [
                TaskStatus::Current,
                TaskStatus::Stale,
                TaskStatus::MissingTarget
            ]
        );
        assert_eq!(report.tasks.len(), 1);
        assert_eq!(report.tasks[0].status, TaskStatus::Current);
        assert_eq!(
            report.tasks[0].created_at,
            "2026-05-23T10:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(queue_status(dir.path(), None).unwrap().tasks.len(), 3);
    }

    #[test]
    fn prune_rewrites_mixed_file_keeping_only_current() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!("id: x\nllm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"),    // current
                task("daily/s/2026-05-23.md", "oldhash"), // stale
                task("daily/s/2026-05-24.md", "live"),    // missing-target
            ],
        );

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(
            summary,
            PruneSummary {
                pruned_stale: 1,
                pruned_missing_target: 1,
                kept_current: 1,
                kept_unreadable: 0,
                kept_invalid_target: 0,
                kept_invalid_request: 0,
                kept_unparseable: 0,
                kept_blocked: 0,
                kept_staged: 0,
                retired_done: 0,
                kept_answered: 0,
                kept_damaged: Default::default(),
                files_rewritten: 1,
                files_deleted: 0,
                files_archived: 0,
            }
        );
        let content = std::fs::read_to_string(&file).unwrap();
        assert_eq!(content.lines().count(), 1);
        let survivor: QueueTask = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(survivor.cache_hash, summary_hash("live"));
        assert_eq!(survivor.target.vault_path, "daily/s/2026-05-23.md");
    }

    /// A task whose page already carries the completion marker for its exact input is
    /// answered, not pending. Counting it as work is what makes a scheduled pipeline spend
    /// an LLM session on a queue with nothing to do.
    /// A `vault.locale` switch re-renders every page's headings but leaves the concept
    /// input hash untouched (locale is not part of that cache identity), so a task queued
    /// before the switch stays hash-current while naming a section that no longer exists.
    /// Treating it as work makes `lore queue apply` — and the whole scheduled pipeline —
    /// fail on it every day, with no janitor able to clear it. Nothing is lost by dropping:
    /// the page carries no completion marker, so the next ingest re-enqueues the work under
    /// the heading the page now has.
    #[test]
    fn a_task_whose_section_no_longer_exists_has_nowhere_to_land() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("daily/s/2026-05-23.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Same input hash, headings re-rendered in another locale.
        std::fs::write(
            &path,
            format!(
                "---\ntype: daily\nid: x\nllm_inputs:\n  summary: {}\n---\n\n## Summary\n\nbody\n",
                summary_hash("abc123")
            ),
        )
        .unwrap();
        assert_eq!(
            classify_task(dir.path(), &task("daily/s/2026-05-23.md", "abc123")).unwrap(),
            TaskStatus::MissingTarget,
            "the task names `## 요약`, which this page no longer has"
        );
    }

    /// The landing check must not fire before the ones that already decide the task's fate,
    /// or a stale task would be reported as un-landable and an answered one re-examined.
    #[test]
    fn a_stale_or_answered_task_keeps_its_status_whatever_the_headings_say() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("daily/s/2026-05-23.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!("---\nid: x\ntype: daily\nllm_inputs:\n  summary: {hash}\n  summary_done: {hash}\n---\n\n## Summary\n\nbody\n", hash = summary_hash("newhash")),
        )
        .unwrap();
        assert_eq!(
            classify_task(dir.path(), &task("daily/s/2026-05-23.md", "oldhash")).unwrap(),
            TaskStatus::Stale
        );
        assert_eq!(
            classify_task(dir.path(), &task("daily/s/2026-05-23.md", "newhash")).unwrap(),
            TaskStatus::Done
        );
    }

    #[test]
    fn a_task_already_answered_on_its_page_is_done_not_current() {
        let dir = TempDir::new().unwrap();
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n  summary_done: {}\n",
                summary_hash("abc123"),
                summary_hash("abc123")
            ),
        );
        assert_eq!(
            classify_task(dir.path(), &task("daily/s/2026-05-23.md", "abc123")).unwrap(),
            TaskStatus::Done
        );
        assert!(!TaskStatus::Done.is_work());
    }

    /// A completion marker left over from an EARLIER input does not answer this task —
    /// the input key decides staleness first, and it wins.
    #[test]
    fn a_marker_from_an_older_input_does_not_make_a_task_done() {
        let dir = TempDir::new().unwrap();
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n  summary_done: {}\n",
                summary_hash("newhash"),
                summary_hash("oldhash")
            ),
        );
        assert_eq!(
            classify_task(dir.path(), &task("daily/s/2026-05-23.md", "newhash")).unwrap(),
            TaskStatus::Current,
            "the page moved to a new input and has not been answered for it"
        );
        assert_eq!(
            classify_task(dir.path(), &task("daily/s/2026-05-23.md", "oldhash")).unwrap(),
            TaskStatus::Stale,
            "a task for the old input is stale regardless of the marker"
        );
    }

    /// A run with nothing left to do would otherwise sit in the queue forever: no session
    /// is spent on it, so nothing ever archives it, and `lore ingest` warns about pending
    /// work on every run. Prune retires it exactly as a drain retires a finished run.
    #[test]
    fn prune_archives_a_run_whose_every_task_is_answered() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n  summary_done: {}\n",
                summary_hash("live"),
                summary_hash("live")
            ),
        );
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[task("daily/s/2026-05-23.md", "live")],
        );

        let dry = prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, true).unwrap();
        assert_eq!(dry.files_archived, 1, "dry-run reports the same retirement");
        assert!(file.exists(), "dry-run archives nothing");

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.retired_done, 1);
        assert_eq!(summary.files_archived, 1);
        assert_eq!(summary.kept_current, 0);
        assert!(!file.exists(), "the settled run leaves the pending queue");
        assert!(
            queue_dir
                .join(lk_queue::PROCESSED_SUBDIR)
                .join("run-1.jsonl")
                .exists(),
            "and lands in processed/, where a drain would have put it"
        );
    }

    /// A run that still has work keeps its answered tasks, so the record a drain archives
    /// stays whole. Only dead tasks are removed.
    /// The summary counts a dead task as pruned; the archive must not still contain it, or
    /// the count asserts a removal that did not happen.
    #[test]
    fn an_archived_run_no_longer_holds_the_tasks_prune_reported_dropping() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n  summary_done: {}\n",
                summary_hash("live"),
                summary_hash("live")
            ),
        );
        write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"),    // done
                task("daily/s/2026-05-23.md", "oldhash"), // stale
                task("daily/s/2026-05-99.md", "live"),    // missing-target
            ],
        );

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.files_archived, 1);
        assert_eq!(summary.pruned_stale, 1);
        assert_eq!(summary.pruned_missing_target, 1);

        let archived = queue_dir
            .join(lk_queue::PROCESSED_SUBDIR)
            .join("run-1.jsonl");
        let content = std::fs::read_to_string(&archived).unwrap();
        assert_eq!(
            content.lines().filter(|l| !l.trim().is_empty()).count(),
            1,
            "only the answered task belongs in the archive:\n{content}"
        );
    }

    /// The rename is the EXCLUSIVE step, so it must come first. Rewriting the pending path
    /// before acquiring the run RECREATES a file a concurrent drain may already have
    /// retired — an atomic write is temp+rename, which creates regardless of what was
    /// there — and the archive would then hold two records for one run.
    ///
    /// Observable without staging a race: when the archive cannot happen at all, the
    /// pending run must be exactly as it was. That also pins what the janitor's idempotence
    /// rests on — a failed archive leaves the run replayable.
    #[test]
    fn a_settled_run_is_acquired_before_any_of_it_is_pruned() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n  summary_done: {}\n",
                summary_hash("live"),
                summary_hash("live")
            ),
        );
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"), // done
                task("daily/s/2026-05-23.md", "old"),  // stale, so a rewrite is wanted
            ],
        );
        let before = std::fs::read_to_string(&file).unwrap();
        // `processed` as a FILE: the archive cannot even create its directory, so the
        // acquire fails before the rename — the same idiom the quarantine tests use.
        std::fs::write(
            queue_dir.join(lk_queue::PROCESSED_SUBDIR),
            "not a directory",
        )
        .unwrap();

        assert!(prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "a run that was never acquired must not have been pruned"
        );
    }

    #[test]
    fn planned_archives_preserve_occupied_names_and_each_other() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper/queue");
        let processed = queue_dir.join(lk_queue::PROCESSED_SUBDIR);
        std::fs::create_dir_all(&processed).unwrap();
        std::fs::write(processed.join("run.jsonl"), "earlier run\n").unwrap();
        let mut before = Vec::new();
        for file in ["run.jsonl", "run.1.jsonl"] {
            write_page(
                dir.path(),
                "daily/s/2026-05-23.md",
                &format!(
                    "llm_inputs:\n  summary: {}\n  summary_done: {}\n",
                    summary_hash("live"),
                    summary_hash("live")
                ),
            );
            let path = write_queue_file(&queue_dir, file, &[task("daily/s/2026-05-23.md", "live")]);
            before.push(std::fs::read_to_string(path).unwrap());
        }
        assert_eq!(
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, true)
                .unwrap()
                .files_archived,
            2
        );
        assert!(!processed.join("run.1.jsonl").exists());
        assert_eq!(
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false)
                .unwrap()
                .files_archived,
            2
        );
        assert_eq!(
            std::fs::read_to_string(processed.join("run.jsonl")).unwrap(),
            "earlier run\n"
        );
        let mut archived = std::fs::read_dir(&processed)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name().unwrap() != "run.jsonl")
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect::<Vec<_>>();
        before.sort();
        archived.sort();
        assert_eq!(archived, before);
        assert_eq!(
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false)
                .unwrap()
                .files_archived,
            0
        );
    }

    #[test]
    fn prune_retires_answered_tasks_while_their_run_still_has_work() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!(
                "id: x\nllm_inputs:\n  summary: {}\n  summary_done: {}\n",
                summary_hash("live"),
                summary_hash("live")
            ),
        );
        write_page(
            dir.path(),
            "daily/s/2026-05-24.md",
            &format!("id: y\nllm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"), // done
                task("daily/s/2026-05-24.md", "live"), // current
                task("daily/s/2026-05-99.md", "live"), // missing-target
            ],
        );

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.retired_done, 1);
        assert_eq!(summary.kept_current, 1);
        assert_eq!(summary.pruned_missing_target, 1);
        assert_eq!(summary.files_rewritten, 1);
        assert_eq!(summary.files_archived, 1);
        let pending = lk_queue::read_tasks(&file).unwrap().tasks;
        assert_eq!(pending.len(), 1, "only the task still owed stays pending");
        assert_eq!(pending[0].target.vault_path, "daily/s/2026-05-24.md");
        let history = lk_queue::read_tasks(
            &queue_dir
                .join(lk_queue::PROCESSED_SUBDIR)
                .join("run-1.jsonl"),
        )
        .unwrap()
        .tasks;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].target.vault_path, "daily/s/2026-05-23.md");
    }

    #[test]
    fn prune_deletes_file_with_no_current_tasks() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[task("daily/s/2026-05-23.md", "x")], // missing-target
        );

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.pruned_missing_target, 1);
        assert_eq!(summary.files_deleted, 1);
        assert!(!file.exists(), "an all-dead file must be deleted");
    }

    #[test]
    fn an_invalid_target_address_is_retained_and_refuses_semantic_selection() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-24.md",
            &format!("id: y\nllm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        let mut current = task("daily/s/2026-05-24.md", "live");
        current.task_id = "sum-current".into();
        let mut empty = task(".", "y");
        empty.task_id = "sum-empty".into();
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[task("../notes.md", "x"), empty, current.clone()],
        );
        let before = std::fs::read_to_string(&file).unwrap();
        let read = lk_vault::ReadControl::default();
        let refused = current_tasks_controlled(dir.path(), &read).unwrap_err();
        assert!(
            refused.to_string().contains("resolves to no page"),
            "a row no session can answer is repaired before semantic work: {refused}"
        );
        let settlement = check::inspect(dir.path()).unwrap();
        assert_eq!(settlement.invalid_target, 2);
        assert!(!settlement.is_settled(), "check reports the row for repair");
        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.kept_invalid_target, 2);
        assert_eq!(summary.pruned_missing_target, 0);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    /// A listed link whose destination is missing is an entry still there, not one another
    /// command retired: reading past it would report the queue settled.
    #[cfg(unix)]
    #[test]
    fn a_dangling_queue_entry_is_a_failure_rather_than_a_retired_one() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper/queue");
        let results = queue_dir.join(lk_queue::RESULTS_SUBDIR);
        std::fs::create_dir_all(&results).unwrap();
        let read = lk_vault::ReadControl::default();
        let pending = queue_dir.join("pending.jsonl");
        std::os::unix::fs::symlink(queue_dir.join("gone.jsonl"), &pending).unwrap();
        for refused in [
            queue_load_controlled(dir.path(), &read).err(),
            current_tasks_controlled(dir.path(), &read).err(),
        ] {
            assert!(refused.unwrap().to_string().contains("pending.jsonl"));
        }
        std::fs::remove_file(&pending).unwrap();
        let suffixes = [".json", lk_queue::SYNTHESIS_RESULT_SUFFIX];
        for name in suffixes.map(|suffix| format!("result{suffix}")) {
            let result = results.join(&name);
            std::os::unix::fs::symlink(results.join("gone.json"), &result).unwrap();
            let refused = readiness::InputReadiness::load_controlled(dir.path(), &read).err();
            assert!(refused.unwrap().to_string().contains(&name), "{name}");
            std::fs::remove_file(&result).unwrap();
        }
    }

    /// A drain retiring a file between the listing and the read must not abandon every
    /// other file in the directory. `prune` and the drain race by design — 1206709 taught
    /// the drain that side; this is the same race seen from here.
    ///
    /// A dangling symlink reproduces the exact state deterministically: `read_dir` lists it,
    /// the read fails `NotFound`, and the existence probe follows it to nothing — which is
    /// what a file moved out from under the scan looks like.
    #[cfg(unix)]
    #[test]
    fn a_run_retired_mid_scan_does_not_abort_the_whole_prune() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!("id: x\nllm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        // `pending_queue_files` sorts by name, so the vanished one is visited first.
        write_queue_file(
            &queue_dir,
            "b-real.jsonl",
            &[
                task("daily/s/2026-05-23.md", "live"),
                task("daily/s/2026-05-99.md", "live"), // missing-target
            ],
        );
        std::os::unix::fs::symlink(
            queue_dir.join("already-archived.jsonl"),
            queue_dir.join("a-gone.jsonl"),
        )
        .unwrap();

        let summary = prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false)
            .expect("a file that raced away is not a failure");
        assert_eq!(
            summary.pruned_missing_target, 1,
            "the surviving file must still be pruned"
        );
        assert_eq!(summary.files_rewritten, 1);
    }

    /// A read that fails for any OTHER reason is a real failure and must still surface —
    /// the guard asks whether the file is gone, not whether reading was inconvenient.
    #[test]
    fn a_run_holding_only_unclassifiable_work_is_not_retired() {
        // Retiring is for a run whose every remaining task is ANSWERED. An unreadable task is
        // not answered — it is waiting for a page repair — and `processed/` is where nothing
        // reclassifies it, so archiving would make the repair this status exists for impossible.
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        std::fs::create_dir_all(dir.path().join("daily/s")).unwrap();
        std::fs::write(
            dir.path().join("daily/s/2026-05-23.md"),
            format!(
                "---\ntype: daily\nllm_inputs:\n  summary: {}\ntitle: Notes: today\n---\n\n## 요약\n\nbody\n",
                summary_hash("live")
            ),
        )
        .unwrap();
        write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[task("daily/s/2026-05-23.md", "live")],
        );

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.kept_unreadable, 1);
        assert_eq!(summary.files_archived, 0, "not retired");
        assert!(
            queue_dir.join("run-1.jsonl").exists(),
            "the file stays pending so a page repair can bring the task back"
        );

        // And the repair does bring it back.
        std::fs::write(
            dir.path().join("daily/s/2026-05-23.md"),
            format!("---\ntype: daily\nllm_inputs:\n  summary: {}\ntitle: \"Notes: today\"\n---\n\n## 요약\n\nbody\n", summary_hash("live")),
        )
        .unwrap();
        let tasks = read_tasks(&queue_dir.join("run-1.jsonl")).unwrap().tasks;
        assert_eq!(
            classify_task(dir.path(), &tasks[0]).unwrap(),
            TaskStatus::Current
        );
    }

    #[test]
    fn a_line_nobody_can_parse_keeps_its_own_file_whole_and_blocks_nothing_else() {
        // The old answer was to fail the prune, which took the only janitor down with it: one
        // malformed line and no command could classify the queue again. The line still must not
        // be dropped — nothing can tell what work it named — so its file keeps every line and
        // only its own GC waits, while every other file is pruned as usual.
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        std::fs::create_dir_all(&queue_dir).unwrap();
        std::fs::write(queue_dir.join("run-1.jsonl"), "{not json\n").unwrap();
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!("llm_inputs:\n  summary: {}\n", summary_hash("gone")),
        );
        write_queue_file(
            &queue_dir,
            "run-2.jsonl",
            &[task("daily/s/2026-05-23.md", "stale-hash")],
        );

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.kept_unparseable, 1);
        assert_eq!(summary.pruned_stale, 1, "the healthy file is still pruned");
        assert_eq!(
            std::fs::read_to_string(queue_dir.join("run-1.jsonl")).unwrap(),
            "{not json\n",
            "the unparseable line is never dropped"
        );
    }

    /// A file holding no tasks at all edited no page, so there is nothing to archive — and
    /// leaving it keeps `lore ingest` warning about pending work no session will ever do.
    #[test]
    fn a_task_less_file_is_deleted_rather_than_left_warning_forever() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        let file = write_queue_file(&queue_dir, "run-1.jsonl", &[]);

        let dry = prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, true).unwrap();
        assert_eq!(dry.files_deleted, 1, "dry-run reports the same retirement");
        assert!(file.exists(), "and deletes nothing");

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.files_deleted, 1);
        assert!(!file.exists());
    }

    #[test]
    fn prune_leaves_all_current_file_byte_identical() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        write_page(
            dir.path(),
            "daily/s/2026-05-23.md",
            &format!("id: x\nllm_inputs:\n  summary: {}\n", summary_hash("live")),
        );
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[task("daily/s/2026-05-23.md", "live")],
        );
        let before = std::fs::read_to_string(&file).unwrap();

        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary.kept_current, 1);
        assert_eq!(summary.files_rewritten, 0);
        assert_eq!(summary.files_deleted, 0);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn prune_dry_run_reports_but_changes_nothing() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        let file = write_queue_file(
            &queue_dir,
            "run-1.jsonl",
            &[task("daily/s/2026-05-23.md", "x")], // missing-target
        );
        let before = std::fs::read_to_string(&file).unwrap();

        let summary = prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, true).unwrap();
        assert_eq!(summary.pruned_missing_target, 1);
        assert_eq!(
            summary.files_deleted, 1,
            "dry-run still reports the outcome"
        );
        assert!(file.exists(), "dry-run must not delete");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn prune_without_queue_dir_is_a_clean_noop() {
        let dir = TempDir::new().unwrap();
        let queue_dir = dir.path().join(".lorekeeper").join("queue");
        let summary =
            prune_queue(dir.path(), &ConfigurationPin::Absent, &queue_dir, false).unwrap();
        assert_eq!(summary, PruneSummary::default());
    }
}
