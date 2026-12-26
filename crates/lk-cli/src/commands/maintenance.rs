use std::collections::{HashMap, HashSet};

use super::find_config;

mod drafts;
mod logs;

/// Seconds-since-epoch cutoff for pruning: entries with `seen_at`/mtime older than this
/// are removed. Clamped at 0 so a retention horizon exceeding the time since the Unix
/// epoch keeps everything, never a negative cutoff that would wrap when cast to `u64`
/// and wipe the entire cache. Saturating arithmetic keeps it sound for any input.
fn prune_cutoff_secs(now_secs: i64, retention_days: i64) -> i64 {
    now_secs
        .saturating_sub(retention_days.saturating_mul(86_400))
        .max(0)
}

/// Retain the latest attempt and latest collection in append order, matching
/// `IngestLog::load_source_states`. A failed attempt never replaces a collection.
fn retained_log_state(entries: &[(usize, lk_vault::LogEntry)]) -> HashSet<usize> {
    let mut newest: HashMap<&str, (usize, Option<usize>)> = HashMap::new();
    for (line_no, entry) in entries {
        let state = newest.entry(&entry.source_id).or_insert((*line_no, None));
        state.0 = *line_no;
        if entry.status.is_collected() {
            state.1 = Some(*line_no);
        }
    }
    newest
        .into_values()
        .flat_map(|(attempt, collection)| std::iter::once(attempt).chain(collection))
        .collect()
}

/// Which lines of the ingest log this run deletes: those older than the horizon that are
/// neither a source's latest attempt nor its latest collection. An expired line that IS
/// state stays, which is the whole rule, and it is decided here rather than inline so the
/// rule has one testable statement instead of only the helper that feeds it.
///
/// A malformed line parses as nothing, so it is never state and never expired: it is
/// carried through verbatim, leaving corruption visible instead of quietly rewritten away.
fn expired_log_lines(lines: &[&str], cutoff_secs: i64) -> HashSet<usize> {
    let parsed: Vec<(usize, lk_vault::LogEntry)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| serde_json::from_str(line).ok().map(|e| (i, e)))
        .collect();
    let state = retained_log_state(&parsed);
    parsed
        .iter()
        .filter(|(i, e)| e.timestamp.as_second() < cutoff_secs && !state.contains(i))
        .map(|(i, _)| *i)
        .collect()
}

pub async fn run(
    opts: &super::GlobalOptions,
    dry_run: bool,
    wait_for_vault: bool,
    prune_queue: bool,
    log_dir: Option<&std::path::Path>,
) -> miette::Result<()> {
    let config_path = find_config(opts)?;
    let (config, config_revision) = super::load_config_with_revision(&config_path)?;
    let prefix = if dry_run { "[dry-run] " } else { "" };
    if let Some(directory) = log_dir {
        for log in logs::rotate(directory, &super::schedule::log_files(&config), dry_run)? {
            eprintln!(
                "{prefix}job log: kept {} as its earlier copy.",
                log.display()
            );
        }
    }
    let vault_root = lk_core::fs::canonical_prefix(&config.vault.root_path());
    let work_present = lk_core::fs::try_exists(vault_root.join(".lorekeeper/work"))
        .map_err(|error| miette::miette!("inspect work store: {error}"))?;
    let audit_actions_present = super::audit::action::present(&vault_root)?;
    let audit_preparation_present = super::work::preparation::audit_present(&vault_root)?;
    let audit_selections_present = lk_graph::audit::selection::present(&vault_root)
        .map_err(|error| miette::miette!("{error}"))?;
    let retired_selection_present = super::work::retired_selection::present(&vault_root)?;
    let drafts_present = drafts::present(&vault_root)?;
    #[cfg(unix)]
    let work_lease = if (work_present
        || audit_actions_present
        || audit_selections_present
        || audit_preparation_present
        || retired_selection_present
        || drafts_present)
        && !dry_run
    {
        if wait_for_vault {
            Some(
                super::workflow::WorkflowLease::acquire_selected(
                    opts,
                    &config,
                    &vault_root,
                    config_path.clone(),
                    config_revision.clone(),
                    true,
                    super::workflow::Claim::Turn,
                )
                .await?,
            )
        } else {
            let lease = super::workflow::WorkflowLease::prepare_selected(
                opts,
                &config,
                &vault_root,
                config_path.clone(),
                config_revision.clone(),
            )?;
            lease.root_pin().validate()?;
            match lease.try_lock() {
                Ok(()) => {
                    lease.root_pin().validate()?;
                    Some(lease)
                }
                Err(std::fs::TryLockError::WouldBlock) => None,
                Err(error) => return Err(miette::miette!("work retention lease: {error}")),
            }
        }
    } else {
        None
    };
    #[cfg(unix)]
    let work_available = dry_run || work_lease.is_some();
    #[cfg(not(unix))]
    let work_available = { dry_run };
    if !dry_run {
        std::fs::create_dir_all(&vault_root).map_err(|e| miette::miette!("create vault: {e}"))?;
    }
    #[cfg(unix)]
    let root_pin = if dry_run {
        None
    } else if let Some(lease) = &work_lease {
        Some(lease.root_pin().clone())
    } else {
        Some(super::workflow::VaultRootPin::capture(
            &config.vault.root_path(),
            &vault_root,
        )?)
    };
    let _mutation = if dry_run {
        None
    } else {
        let pin = super::ConfigurationPin::from_loaded(config_path, config_revision);
        Some(
            super::publication::acquire_mutation_checked(&vault_root, wait_for_vault, move || {
                pin.validate()?;
                #[cfg(unix)]
                if let Some(root) = &root_pin {
                    root.validate()?;
                }
                Ok(())
            })
            .await?,
        )
    };
    let vault_root = _mutation
        .as_ref()
        .map(|session| session.root().to_path_buf())
        .unwrap_or(vault_root);
    let retention_days = config.maintenance.retention_days;
    let log_path = vault_root.join(".lorekeeper").join("ingest.jsonl");
    let cutoff_secs = prune_cutoff_secs(jiff::Timestamp::now().as_second(), retention_days);

    let mut damaged = super::work::host::DamagedRecords::default();
    let mut selection_references = std::collections::BTreeSet::new();
    let mut selection_guards = lk_vault::MutationPlan::default();
    if work_present {
        if work_available {
            let report =
                super::work::state::prune_published(&vault_root, _mutation.as_ref(), cutoff_secs)?;
            eprintln!(
                "{prefix}work: pruned {} published work(s), {} bytes; retained {} unpublished, referenced, unexpired or unowned work(s); cleared {} empty work directories.",
                report.removed, report.bytes, report.retained, report.empty_directories
            );
            selection_references = report.selection_references;
            selection_guards = report.selection_guards;
            damaged = report.damaged;
            let index =
                super::work::state::reconcile_observation_index(&vault_root, _mutation.as_ref())?;
            eprintln!(
                "{prefix}observation index: indexed {} and removed {} entries to match stored work.",
                index.indexed, index.removed
            );
        } else {
            eprintln!("{prefix}work: retained; exclusive Unix workflow access is unavailable.");
        }
    }
    if audit_selections_present {
        if work_available {
            let report = lk_graph::audit::selection::prune(
                &vault_root,
                _mutation.as_ref(),
                &selection_references,
                selection_guards,
                cutoff_secs,
            )
            .map_err(|error| miette::miette!("{error}"))?;
            eprintln!(
                "{prefix}audit selection: pruned {} expired unreferenced states, {} packets, {} bytes; cleared {} empty directories.",
                report.states, report.packets, report.bytes, report.empty_directories
            );
        } else {
            eprintln!(
                "{prefix}audit selection: retained; exclusive Unix workflow access is unavailable."
            );
        }
    }
    if audit_actions_present {
        if work_available {
            let removed = super::audit::action::prune(
                &vault_root,
                _mutation.as_ref(),
                cutoff_secs,
                &mut damaged,
            )?;
            eprintln!(
                "{prefix}audit actions: pruned {removed} expired receipts for absent subjects; existing subjects remain held."
            );
        } else {
            eprintln!(
                "{prefix}audit actions: retained; exclusive Unix workflow access is unavailable."
            );
        }
    }
    if audit_preparation_present && work_available {
        let removed = super::work::preparation::prune_absent_audits(
            &vault_root,
            _mutation.as_ref(),
            &mut damaged,
        )?;
        eprintln!("{prefix}audit preparation: pruned {removed} attempts for absent subjects.");
    }
    if retired_selection_present {
        if work_available {
            revalidate(_mutation.as_ref())?;
            let report = super::work::retired_selection::retire(&vault_root, _mutation.as_ref())?;
            eprintln!(
                "{prefix}retired selection store: removed {} file(s) in {} directories, {} bytes; no command reads this store.",
                report.files, report.directories, report.bytes
            );
        } else {
            eprintln!(
                "{prefix}retired selection store: retained; exclusive Unix workflow access is unavailable."
            );
        }
    }
    if drafts_present {
        if work_available {
            let report = drafts::prune(&vault_root, _mutation.as_ref(), cutoff_secs)?;
            eprintln!(
                "{prefix}drafts: removed {} draft(s) unused for {retention_days}d, {} file(s), {} bytes; kept {} recent and {} holding links or special files.",
                report.removed, report.files, report.bytes, report.recent, report.unsupported
            );
        } else {
            eprintln!("{prefix}drafts: retained; exclusive Unix workflow access is unavailable.");
        }
    }

    // 1. Prune ingest log
    if lk_core::fs::exists(&log_path) {
        let content = tokio::fs::read_to_string(&log_path)
            .await
            .map_err(|e| miette::miette!("read log: {e}"))?;

        let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
        let expired = expired_log_lines(&lines, cutoff_secs);

        let kept: Vec<&str> = lines
            .iter()
            .enumerate()
            .filter(|(i, _)| !expired.contains(i))
            .map(|(_, line)| *line)
            .collect();

        if !dry_run && !expired.is_empty() {
            revalidate(_mutation.as_ref())?;
            let new_content = kept.join("\n") + "\n";
            super::write_atomic(log_path.clone(), new_content.into_bytes())
                .await
                .map_err(|e| miette::miette!("write log: {e}"))?;
        }

        eprintln!(
            "{prefix}log: pruned {} entries older than {retention_days}d \
             (kept {} of {}, including each source's latest attempt and collection).",
            expired.len(),
            kept.len(),
            lines.len()
        );
    } else {
        eprintln!("{prefix}log: no log file to maintain.");
    }

    // 2. Prune processed queue files (older than retention). Pending queue files
    // (the top-level .lorekeeper/queue/*.jsonl) are NEVER deleted by maintenance —
    // they represent unfinished semantic work that `/lore-process` must drain.
    let queue_dir = vault_root.join(".lorekeeper").join("queue");
    let processed_dir = queue_dir.join(lk_queue::PROCESSED_SUBDIR);
    if lk_core::fs::exists(&processed_dir) {
        // Retention deletes only history this vault holds: a linked directory or entry may
        // lead anywhere, so it is refused or skipped rather than followed.
        let directory = lk_core::fs::symlink_metadata(&processed_dir)
            .map_err(|e| miette::miette!("inspect queue/processed: {e}"))?;
        if !directory.is_dir() {
            return Err(miette::miette!(
                "queue/processed must be a directory inside the vault, not a link"
            ));
        }
        let _claim = super::queue::claim_writer(&queue_dir, dry_run)?;
        let mut entries = tokio::fs::read_dir(&processed_dir)
            .await
            .map_err(|e| miette::miette!("read queue/processed: {e}"))?;
        let mut pruned = 0usize;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| miette::miette!("queue entry: {e}"))?
        {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "jsonl")
                || !entry
                    .file_type()
                    .await
                    .map_err(|e| miette::miette!("queue entry: {e}"))?
                    .is_file()
            {
                continue;
            }
            let metadata = entry
                .metadata()
                .await
                .map_err(|e| miette::miette!("metadata: {e}"))?;
            let mtime_secs = metadata.modified().ok().and_then(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs() as i64)
            });
            if mtime_secs.is_some_and(|m| m < cutoff_secs) {
                if !dry_run {
                    revalidate(_mutation.as_ref())?;
                    tokio::fs::remove_file(&path)
                        .await
                        .map_err(|e| miette::miette!("remove {}: {e}", path.display()))?;
                }
                pruned += 1;
            }
        }
        eprintln!("{prefix}queue: pruned {pruned} processed file(s) older than {retention_days}d.");
    } else {
        eprintln!("{prefix}queue: no processed/ directory to maintain.");
    }

    // Stale `.jsonl.tmp` files left over from crashes mid-flush are NOT pruned here —
    // `lore ingest` does that at startup, where it's guaranteed not to race a concurrent
    // ingest's active flush. Maintenance touches only post-rename artifacts.
    //
    // The per-date streaming event logs (`.lorekeeper/events/{source}/{date}.jsonl`) are
    // NEVER pruned: they are the permanent raw layer a streaming source projects its daily
    // pages from, so `lore ingest --date <past>` can re-render ANY day — a deleted or
    // damaged page self-heals only as far back as the log exists. Knowledge layers are
    // permanent; retention applies to operational history only. Immutable RSS/manual
    // originals in `.lorekeeper/evidence/` are likewise not retention targets.
    //
    // The intent plane's own stores divide the same way. The TRANSITION LOG is knowledge — it
    // is what a completed task becomes, and `lore ingest --date <past>` reproduces a day's
    // archive from it — so it is never pruned, which is also what makes "have I answered this
    // observation before" exact rather than bounded by a horizon. The proposal snapshots and
    // the standing reminders are STATE, not history: pruning them would retract what a source
    // said is open and what a person asked to be told.
    //
    // The intent plane's stores are STATE, not history: pruning them would retract what a
    // source says is open, what a person asked to be told, and what a calendar holds. Each is a
    // snapshot of a window rather than a file per day, so none of them grows without bound —
    // there is nothing here for a horizon to answer.
    //
    // What is removed is a snapshot no CONFIGURED source answers for. A source deleted from
    // `config.yaml` leaves a file that can never be read again, and a file nothing can read is
    // not state. Disabling a source is not deleting it: `enabled: false` is a pause, and its
    // snapshot is kept for the day it comes back.
    if let Some(personal) = &config.personal
        && personal.tasks.is_some()
    {
        // Held for this whole block when it WRITES: `Judged::orphans` reads a day's file and the
        // retirement writes back what survives, which is a read-modify-write on the same file
        // `lore task candidate` appends to under this lock, and a janitor overlapping one drops
        // a judgment nobody has seen. A dry run does neither, so it takes nothing — it reports
        // the same counts and changes nothing, like every other mutating command, and a plane
        // nothing can hold is not a reason to refuse a report.
        let _held = (!dry_run)
            .then(|| lk_task::PlaneLock::hold(&vault_root))
            .transpose()
            .map_err(|e| miette::miette!("{e}"))?;
        let configured: Vec<String> = config.sources.keys().cloned().collect();
        let mut snapshots = lk_task::Candidates::new(&vault_root)
            .orphans(&configured)
            .map_err(|e| miette::miette!("{e}"))?;
        snapshots.extend(
            lk_task::Schedule::new(&vault_root)
                .orphans(&configured)
                .map_err(|e| miette::miette!("{e}"))?,
        );
        // The same rule one level down. A snapshot is keyed by SOURCE, so an orphan is a whole
        // file; a judgment is keyed by DATE and one day's file holds every source's, so an
        // orphan is a ROW and what is left is written back. Without this the judgments of a
        // source deleted from `config.yaml` stayed on disk forever — the one store here that no
        // declared lifetime covered, because nothing could ever read them again and nothing
        // swept them either.
        let judgments = lk_task::Judged::new(&vault_root)
            .orphans(&configured)
            .map_err(|e| miette::miette!("{e}"))?;
        // Judgments have no other copy, so they retire through the journal: preflight checks the
        // bytes read and the session's precondition the configuration and root they were derived
        // under, both immediately before anything is written.
        if let Some(session) = &_mutation {
            let mut plan = lk_vault::MutationPlan::default();
            for retirement in snapshots.iter().chain(&judgments) {
                let path = retirement
                    .path
                    .strip_prefix(session.root())
                    .map_err(|error| miette::miette!("intent store outside the vault: {error}"))?;
                match &retirement.after {
                    Some(after) => plan.edit(path, retirement.before.clone(), after.clone()),
                    None => plan.remove(path, retirement.before.clone()),
                }
            }
            session
                .apply(plan)
                .map_err(|error| miette::miette!("{error}"))?;
        }
        if !snapshots.is_empty() {
            eprintln!(
                "{prefix}intent: removed {} snapshot(s) no configured source answers for.",
                snapshots.len()
            );
        }
        if !judgments.is_empty() {
            eprintln!(
                "{prefix}intent: cleared judgments in {} file(s) no configured source answers for.",
                judgments.len()
            );
        }
    }

    let queue_blocked = match (prune_queue, &_mutation) {
        (false, _) => false,
        (true, Some(session)) => super::queue::prune_with_session(session, false)?,
        (true, None) => super::queue::prune_reported(opts, None, false, true)?,
    };
    let cutoff = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(cutoff_secs as u64))
        .ok_or_else(|| miette::miette!("invalid projection cache retention cutoff"))?;
    revalidate(_mutation.as_ref())?;
    let removed = lk_source::content::prune_projection_cache(&vault_root, cutoff, dry_run)
        .map_err(|error| miette::miette!("{error}"))?;
    if removed != 0 {
        eprintln!("{prefix}projection cache: pruned {removed} expired derived entries.");
    }
    for record in damaged.iter() {
        eprintln!("{prefix}{record}");
    }
    if queue_blocked || !damaged.is_empty() {
        return Err(miette::miette!(
            "maintenance kept records and queue work only a repair releases; the lines above name them"
        ));
    }
    Ok(())
}

/// Retention outside the journal derives what it deletes from the configuration and root this
/// run selected, so it runs the session's precondition immediately before each deletion; a dry
/// run holds no session and deletes nothing.
fn revalidate(session: Option<&lk_vault::MutationSession>) -> miette::Result<()> {
    session.map_or(Ok(()), |session| {
        session
            .validate()
            .map_err(|error| miette::miette!("{error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::{expired_log_lines, prune_cutoff_secs, retained_log_state};

    fn line(source_id: &str, secs: i64, status: lk_vault::LogStatus) -> String {
        serde_json::to_string(&entry(source_id, secs, status)).unwrap()
    }

    /// The helper below computes the protected set; this is the only statement that the
    /// prune HONOURS it. Both halves of the rule are exercised at once — the old line that
    /// is state must survive, and the old line that is not must go — because an
    /// implementation that dropped either half still satisfies the other.
    #[test]
    fn an_expired_line_that_is_a_sources_only_collection_is_not_pruned() {
        let owned = [
            line("jira", 100, lk_vault::LogStatus::Skipped), // ancient, but jira's state
            "{ not json".to_owned(),                         // corruption, carried verbatim
            line("jira", 200, lk_vault::LogStatus::Failed),  // ancient history
            line("jira", 300, lk_vault::LogStatus::Failed),  // latest attempt
            line("gmail", 5_000, lk_vault::LogStatus::Skipped), // inside the horizon
        ];
        let lines: Vec<&str> = owned.iter().map(String::as_str).collect();

        let mut expired: Vec<usize> = expired_log_lines(&lines, 1_000).into_iter().collect();
        expired.sort();
        // The malformed line sits BETWEEN the two that matter, so the returned indices
        // address positions in the input rather than in the parsed subset — the two diverge
        // the moment a line fails to parse, and this function's answer is fed straight back
        // as an index into the input.
        assert_eq!(
            expired,
            vec![2],
            "retain the last collection, latest attempt and malformed line; expire the older failure"
        );
    }

    /// Age alone is not enough and state alone is not enough — the rule is the conjunction.
    /// A recent line is never pruned even though it is not anyone's state.
    #[test]
    fn a_line_inside_the_horizon_survives_whether_or_not_it_is_state() {
        let owned = [
            line("jira", 5_000, lk_vault::LogStatus::Failed),
            line("jira", 6_000, lk_vault::LogStatus::Skipped),
            // The horizon itself: an entry exactly `retention_days` old has reached the
            // horizon, not passed it, so it is kept. Pinned because either boundary reads
            // as reasonable and the difference is invisible until a day's history vanishes
            // one run early.
            line("jira", 1_000, lk_vault::LogStatus::Failed),
        ];
        let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
        assert!(
            expired_log_lines(&lines, 1_000).is_empty(),
            "nothing has passed the horizon here"
        );
    }

    fn entry(source_id: &str, secs: i64, status: lk_vault::LogStatus) -> lk_vault::LogEntry {
        lk_vault::LogEntry {
            timestamp: jiff::Timestamp::from_second(secs).unwrap(),
            source_id: source_id.into(),
            status,
            observation: None,
            event_count: 0,
            duration_ms: 1,
            error: None,
        }
    }

    fn collected(source_id: &str, secs: i64) -> lk_vault::LogEntry {
        entry(source_id, secs, lk_vault::LogStatus::Skipped)
    }

    fn failed(source_id: &str, secs: i64) -> lk_vault::LogEntry {
        entry(source_id, secs, lk_vault::LogStatus::Failed)
    }

    /// Retention prunes HISTORY. The newest COLLECTED entry per source is not history — it
    /// is the state `lore health` reads — so it survives any horizon.
    #[test]
    fn each_sources_latest_collection_survives_any_horizon() {
        let entries = vec![
            (0, collected("jira", 100)),
            (1, collected("jira", 200)),
            (2, collected("gmail", 50)),
        ];
        let mut state: Vec<usize> = retained_log_state(&entries).into_iter().collect();
        state.sort();
        assert_eq!(
            state,
            vec![1, 2],
            "the newest collection per source, and only those"
        );
    }

    #[test]
    fn a_recent_failure_never_shadows_the_older_success_a_health_check_reads() {
        let entries = vec![
            (0, collected("jira", 100)),
            (1, failed("jira", 200)),
            (2, failed("jira", 300)),
        ];
        let state = retained_log_state(&entries);
        assert_eq!(state, [0, 2].into_iter().collect());
    }

    #[test]
    fn a_tie_on_timestamp_still_yields_exactly_one_line_per_source() {
        let entries = vec![
            (0, collected("jira", 100)),
            (1, collected("jira", 100)),
            (2, collected("gmail", 100)),
        ];
        let state = retained_log_state(&entries);
        assert_eq!(state.len(), 2, "one line per source: {state:?}");
        assert!(state.contains(&2), "gmail must be represented");
        assert!(
            state.contains(&1),
            "the later line wins a tie deterministically"
        );
    }

    #[test]
    fn a_source_with_only_failures_retains_its_latest_attempt() {
        assert_eq!(
            retained_log_state(&[(0, failed("jira", 100))]),
            [0].into_iter().collect()
        );
        assert!(retained_log_state(&[]).is_empty());
    }

    #[test]
    fn cutoff_is_now_minus_retention() {
        assert_eq!(prune_cutoff_secs(1_000_000, 1), 1_000_000 - 86_400);
    }

    #[test]
    fn cutoff_clamps_to_zero_for_retention_longer_than_epoch() {
        // A retention horizon longer than the time elapsed keeps everything (cutoff 0),
        // never a negative value that would wrap to a huge u64 and wipe the cache.
        assert_eq!(prune_cutoff_secs(1_000_000, 1_000_000), 0);
        assert_eq!(prune_cutoff_secs(i64::MAX / 2, i64::MAX), 0);
    }
}
