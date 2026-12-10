use std::path::{Path, PathBuf};

use lk_core::discovery::DiscoveryQuery;
use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};

pub(super) mod recovery;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiscoveryRequest {
    pub target_revision: String,
    pub queries: Vec<DiscoveryQuery>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryRecord {
    task_id: String,
    cache_hash: String,
    target_revision: String,
    queries: Vec<DiscoveryQuery>,
}

impl DiscoveryRecord {
    fn current_queries(
        &self,
        task: &lk_queue::QueueTask,
        target_revision: &str,
    ) -> miette::Result<Option<Vec<DiscoveryQuery>>> {
        let queries = validate_queries(&self.queries)?;
        Ok((self.task_id == task.task_id
            && self.cache_hash == task.cache_hash
            && self.target_revision == target_revision)
            .then_some(queries))
    }
}

fn path(task_id: &str) -> PathBuf {
    PathBuf::from(".lorekeeper/queue/discovery").join(format!(
        "{}.json",
        lk_core::rss_original::digest(task_id.as_bytes())
    ))
}

pub(super) fn retire(
    root: &Path,
    task: &lk_queue::QueueTask,
    plan: &mut lk_vault::MutationPlan,
) -> miette::Result<()> {
    recovery::retire(root, task, plan)?;
    let Some(raw) = load_record(root, &task.task_id)? else {
        return Ok(());
    };
    let record = parse_record(&raw)?;
    if record.task_id != task.task_id || record.cache_hash != task.cache_hash {
        return Err(miette::miette!(
            "extraction discovery belongs to a different retained task"
        ));
    }
    plan.remove(path(&task.task_id), raw);
    Ok(())
}

pub(super) fn plan_prune(
    root: &Path,
    pending: &std::collections::BTreeSet<(String, String)>,
    plan: &mut lk_vault::MutationPlan,
    damaged: &mut super::host::DamagedRecords,
) -> miette::Result<usize> {
    let directory =
        lk_vault::page_path(root, Path::new(".lorekeeper/queue/discovery")).into_diagnostic()?;
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(miette::miette!(
                "read extraction discovery directory: {error}"
            ));
        }
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.into_diagnostic()?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".recovery.json"))
        {
            removed += usize::from(recovery::prune_entry(root, &entry, pending, plan, damaged)?);
            continue;
        }
        if !entry.file_type().into_diagnostic()?.is_file()
            || entry
                .path()
                .extension()
                .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let relative = Path::new(".lorekeeper/queue/discovery").join(entry.file_name());
        let raw = std::fs::read_to_string(lk_vault::page_path(root, &relative).into_diagnostic()?)
            .into_diagnostic()?;
        let Ok(record) = serde_json::from_str::<DiscoveryRecord>(&raw) else {
            eprintln!(
                "preserving malformed extraction discovery: {}",
                entry.path().display()
            );
            continue;
        };
        if entry.path() != root.join(path(&record.task_id))
            || validate_queries(&record.queries).is_err()
            || pending.contains(&(record.task_id.clone(), record.cache_hash.clone()))
        {
            continue;
        }
        plan.remove(path(&record.task_id), raw);
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
fn prune(
    session: &lk_vault::MutationSession,
    pending: &std::collections::BTreeSet<(String, String)>,
) -> miette::Result<usize> {
    let mut plan = lk_vault::MutationPlan::default();
    let removed = plan_prune(
        session.root(),
        pending,
        &mut plan,
        &mut super::host::DamagedRecords::default(),
    )?;
    if removed != 0 {
        session.apply(plan).map_err(crate::commands::typed_error)?;
    }
    Ok(removed)
}

pub(super) fn validate_queries(queries: &[DiscoveryQuery]) -> miette::Result<Vec<DiscoveryQuery>> {
    if queries.len() > 16 {
        return Err(miette::miette!(
            "extraction discovery accepts at most 16 queries"
        ));
    }
    for query in queries {
        query.validate().into_diagnostic()?;
    }
    let mut queries = queries.to_vec();
    queries.sort();
    queries.dedup();
    Ok(queries)
}

pub(super) fn current(
    root: &Path,
    task: &lk_queue::QueueTask,
) -> miette::Result<Option<Vec<DiscoveryQuery>>> {
    if task.kind != lk_queue::TaskKind::ExtractConcepts {
        return Ok(None);
    }
    let Some(raw) = load_record(root, &task.task_id)? else {
        return Ok(None);
    };
    let target = std::fs::read_to_string(
        lk_vault::page_path(root, Path::new(&task.target.vault_path)).into_diagnostic()?,
    )
    .into_diagnostic()?;
    parse_record(&raw)?.current_queries(task, &lk_core::concept::file_revision(&target))
}

/// Whether the recipe recorded for the extraction `task` asks for another request than one that
/// reads `context` under `queries`: other queries, or the candidate screening a progressive
/// extraction's recipe starts.
#[cfg(unix)]
pub(super) fn is_request_replaced(
    root: &Path,
    config: &lk_core::config::Config,
    task: &lk_queue::QueueTask,
    context: &serde_json::Value,
    queries: &[DiscoveryQuery],
) -> miette::Result<bool> {
    let Some(recipe) = current(root, task)? else {
        return Ok(false);
    };
    Ok(recipe != queries
        || super::is_progressive(config)? && !super::resources::is_screened(context))
}

fn load_record(root: &Path, task_id: &str) -> miette::Result<Option<String>> {
    match std::fs::read_to_string(lk_vault::page_path(root, &path(task_id)).into_diagnostic()?) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(miette::miette!("read extraction discovery: {error}")),
    }
}

fn parse_record(raw: &str) -> miette::Result<DiscoveryRecord> {
    serde_json::from_str(raw).into_diagnostic()
}

pub(super) fn record(
    session: &lk_vault::MutationSession,
    task_id: &str,
    request: DiscoveryRequest,
) -> miette::Result<()> {
    record_selected(session, task_id, request, None).map(|_| ())
}

#[cfg(unix)]
pub(super) fn record_native(
    session: &lk_vault::MutationSession,
    task: &lk_queue::QueueTask,
    request: DiscoveryRequest,
) -> miette::Result<bool> {
    record_selected(session, &task.task_id, request, Some(task))
}

fn record_selected(
    session: &lk_vault::MutationSession,
    task_id: &str,
    request: DiscoveryRequest,
    expected: Option<&lk_queue::QueueTask>,
) -> miette::Result<bool> {
    let root = session.root();
    let _claim = match lk_queue::claim_queue(&root.join(".lorekeeper/queue")).into_diagnostic()? {
        lk_queue::QueueClaim::Held(claim) => claim,
        lk_queue::QueueClaim::Busy => return Err(miette::miette!("queue is busy")),
        lk_queue::QueueClaim::Unavailable(error) => {
            return Err(miette::miette!("queue claim unavailable: {error}"));
        }
    };
    let task = super::super::queue::select_task(
        root,
        task_id,
        if expected.is_some() {
            super::super::queue::TaskSelection::Current
        } else {
            super::super::queue::TaskSelection::CurrentOrDoneExtraction
        },
    )?;
    if let Some(expected) = expected
        && serde_json::to_value(expected).into_diagnostic()?
            != serde_json::to_value(&task).into_diagnostic()?
    {
        return Err(miette::miette!(
            "selected discovery task changed during execution"
        ));
    }
    if task.kind != lk_queue::TaskKind::ExtractConcepts {
        return Err(miette::miette!(
            "discovery recipes require concept extraction"
        ));
    }
    let mut plan = lk_vault::MutationPlan::default();
    // Its discovery answers whatever request an earlier attempt failed.
    super::preparation::plan_retire(
        root,
        &super::preparation::Key::ExtractionDiscovery {
            task_id: task.task_id.clone(),
            cache_hash: task.cache_hash.clone(),
        },
        &mut plan,
    )?;
    let target_path = Path::new(&task.target.vault_path);
    let target = std::fs::read_to_string(lk_vault::page_path(root, target_path).into_diagnostic()?)
        .into_diagnostic()?;
    if expected.is_some()
        && let Some(raw) = load_record(root, &task.task_id)?
        && parse_record(&raw)?
            .current_queries(&task, &lk_core::concept::file_revision(&target))?
            .is_some()
    {
        if plan.has_changes() {
            plan.require(path(task_id), raw, lk_vault::Pin::Editable);
            plan.require(target_path, target, lk_vault::Pin::Editable);
            session.apply(plan).map_err(crate::commands::typed_error)?;
        }
        return Ok(false);
    }
    let queries = validate_queries(&request.queries)?;
    let history = recovery::has_history(root, &task)?;
    if lk_core::concept::file_revision(&target) != request.target_revision {
        return Err(miette::miette!(
            "extraction discovery target changed; reread before choosing queries"
        ));
    }
    let record = DiscoveryRecord {
        task_id: task.task_id,
        cache_hash: task.cache_hash,
        target_revision: request.target_revision,
        queries,
    };
    let after = serde_json::to_string_pretty(&record).into_diagnostic()?;
    let path = path(task_id);
    if history {
        let receipt_path = recovery::path(task_id);
        let raw = super::state::read_optional(root, &receipt_path)?
            .ok_or_else(|| miette::miette!("discovery recovery history disappeared"))?;
        plan.require(receipt_path, raw, lk_vault::Pin::Editable);
    }
    plan.require(target_path, target, lk_vault::Pin::Editable);
    match load_record(root, task_id)? {
        Some(before) => plan.edit(path, before, after),
        None => plan.create(path, after),
    }
    session.apply(plan).map_err(crate::commands::typed_error)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_discovery_keeps_pending_malformed_and_unowned_records() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let recipes = root.join(".lorekeeper/queue/discovery");
        std::fs::create_dir_all(&recipes).unwrap();
        let record = |id: &str| {
            serde_json::to_string(&DiscoveryRecord {
                task_id: id.into(),
                cache_hash: "input".into(),
                target_revision: "target".into(),
                queries: vec![DiscoveryQuery {
                    query: "subject".into(),
                    phrase: false,
                    spacing: false,
                }],
            })
            .unwrap()
        };
        for id in ["pending", "completed"] {
            std::fs::write(root.join(path(id)), record(id)).unwrap();
        }
        std::fs::write(root.join(path("malformed")), "{invalid").unwrap();
        std::fs::write(recipes.join("unowned.json"), record("unowned")).unwrap();
        let pending = [("pending".into(), "input".into())].into_iter().collect();
        assert_eq!(prune(&session, &pending).unwrap(), 1);
        assert!(!root.join(path("completed")).exists());
        assert_eq!(
            std::fs::read_to_string(root.join(path("pending"))).unwrap(),
            record("pending")
        );
        assert_eq!(
            std::fs::read_to_string(root.join(path("malformed"))).unwrap(),
            "{invalid"
        );
        assert!(recipes.join("unowned.json").exists());
        assert_eq!(prune(&session, &pending).unwrap(), 0);
    }
}
