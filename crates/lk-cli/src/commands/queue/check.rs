use std::path::{Path, PathBuf};

use miette::IntoDiagnostic;

use super::{queue_load_controlled, resolve_vault_root};

/// Shared read-only update/check boundary. Inspecting never recovers a journal or
/// removes a result, including when a caller explicitly permits outstanding work.
#[derive(serde::Serialize)]
pub(crate) struct QueueSettlement {
    pub current: usize,
    pub unreadable: usize,
    pub invalid_request: usize,
    pub invalid_target: usize,
    pub unparseable_lines: usize,
    pub staged_results: Vec<String>,
    pub pending_mutation: bool,
    /// The unreadable and invalid-request tasks the counts above report, with their targets.
    #[serde(skip)]
    pub held: Vec<super::HeldTask>,
}

impl QueueSettlement {
    pub fn is_settled(&self) -> bool {
        self.current == 0
            && self.unreadable == 0
            && self.invalid_request == 0
            && self.invalid_target == 0
            && self.unparseable_lines == 0
            && self.staged_results.is_empty()
            && !self.pending_mutation
    }
}

pub(crate) fn inspect(root: &Path) -> miette::Result<QueueSettlement> {
    inspect_controlled(root, &lk_vault::ReadControl::default())
}

pub(crate) fn inspect_controlled(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<QueueSettlement> {
    inspect_using(root, &read.fresh())
}

pub(in crate::commands) fn inspect_for_selection(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<QueueSettlement> {
    inspect_using(root, read)
}

fn inspect_using(root: &Path, read: &lk_vault::ReadControl) -> miette::Result<QueueSettlement> {
    read.check().into_diagnostic()?;
    let load = queue_load_controlled(root, read)?;
    let results = root
        .join(".lorekeeper/queue")
        .join(lk_queue::RESULTS_SUBDIR);
    let mut staged = Vec::new();
    let entries = std::fs::read_dir(&results);
    read.check().into_diagnostic()?;
    match entries {
        Ok(entries) => {
            for entry in entries {
                read.check().into_diagnostic()?;
                let path = entry
                    .map_err(|e| miette::miette!("read results: {e}"))?
                    .path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    staged.push(path.file_name().unwrap().to_string_lossy().into_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(miette::miette!("read results: {error}")),
    }
    read.check().into_diagnostic()?;
    staged.sort();
    let pending = lk_core::fs::symlink_metadata(root.join(".lorekeeper/mutation/pending.json"));
    read.check().into_diagnostic()?;
    let pending_mutation = match pending {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(miette::miette!("inspect mutation journal: {error}")),
    };
    read.check().into_diagnostic()?;
    Ok(QueueSettlement {
        current: load.work,
        unreadable: load.held_count(super::TaskStatus::Unreadable),
        invalid_request: load.held_count(super::TaskStatus::InvalidRequest),
        invalid_target: load.invalid_target,
        unparseable_lines: load.unparseable,
        staged_results: staged,
        pending_mutation,
        held: load.held,
    })
}

pub(super) fn run(
    opts: &crate::commands::GlobalOptions,
    root: Option<PathBuf>,
) -> miette::Result<()> {
    let (root, _) = resolve_vault_root(opts, root)?;
    let state = inspect(&root)?;
    let ok = state.is_settled();
    let report = serde_json::json!({
        "ok": ok,
        "data": state,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| miette::miette!("{e}"))?
    );
    if !ok {
        return Err(miette::miette!(
            "queue is not settled; inspect the reported tasks, results or mutation journal"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_inspection_never_reports_an_empty_queue_as_settled() {
        use std::sync::{Arc, atomic::AtomicBool};

        let directory = tempfile::tempdir().unwrap();
        assert!(inspect(directory.path()).unwrap().is_settled());
        let read = lk_vault::ReadControl::new(Arc::new(AtomicBool::new(true)));
        assert!(inspect_controlled(directory.path(), &read).is_err());
        assert!(!directory.path().join(".lorekeeper").exists());
    }

    #[cfg(unix)]
    #[test]
    fn final_settlement_rereads_pending_rows_with_a_stale_cache_entry() {
        let directory = tempfile::tempdir().unwrap();
        let queue = directory.path().join(".lorekeeper/queue");
        std::fs::create_dir_all(&queue).unwrap();
        let path = queue.join("pending.jsonl");
        std::fs::write(&path, "x\n").unwrap();
        let read = lk_vault::ReadControl::default().with_kept_file_fixture(&path, b" \n".to_vec());
        assert!(
            inspect_for_selection(directory.path(), &read)
                .unwrap()
                .is_settled()
        );
        let final_state = inspect_controlled(directory.path(), &read).unwrap();
        assert_eq!(final_state.unparseable_lines, 1);
        assert!(!final_state.is_settled());
    }
}
