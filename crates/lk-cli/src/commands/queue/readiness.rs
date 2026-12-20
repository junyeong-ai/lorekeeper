use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use miette::IntoDiagnostic;
use strum::IntoEnumIterator;

use super::{QueueTask, TaskStatus, read_pending_tasks_controlled, resolve_target_path};

pub(crate) struct InputReadiness {
    read: lk_vault::ReadControl,
    tasks: BTreeMap<PathBuf, Vec<QueueTask>>,
    staged: BTreeSet<(String, String)>,
    pages: BTreeMap<PathBuf, ApprovedPage>,
    revisions: BTreeMap<PathBuf, Result<String, TaskStatus>>,
}

struct ApprovedPage {
    revision: String,
    reasons: BTreeMap<String, InputIssue>,
}

/// Why a recorded semantic input is not finished. The repairs differ: an unanswered section is
/// work for a drain, and a missing one must be restored before any answer can land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unfinished {
    Unanswered,
    /// The page records the input but no longer carries the section its answer goes in.
    MissingSection,
    /// The queue cannot tell whether the input was answered: one of its markers is not a string,
    /// or the page's whole `llm_inputs` record is not a mapping.
    Unreadable,
}

impl Unfinished {
    pub(crate) fn describe(self, key: &str) -> String {
        match self {
            Self::Unanswered => format!("unfinished {key}"),
            Self::MissingSection => format!("{key} section missing"),
            Self::Unreadable => format!("{key} markers cannot be read"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputIssue {
    Section(Unfinished),
    Task(TaskStatus),
    StagedResult,
}

impl InputIssue {
    pub(crate) fn is_outstanding_work(self) -> bool {
        matches!(
            self,
            Self::Section(Unfinished::Unanswered)
                | Self::Task(TaskStatus::Current)
                | Self::StagedResult
        )
    }
}

pub(crate) fn unfinished_inputs(page: &lk_vault::VaultPage) -> Vec<(&'static str, Unfinished)> {
    let Some(inputs) = page
        .frontmatter
        .get(lk_core::frontmatter::field::LLM_INPUTS)
        .filter(|inputs| !inputs.is_null())
    else {
        return Vec::new();
    };
    let Some(inputs) = inputs.as_object() else {
        return vec![(
            lk_core::frontmatter::field::LLM_INPUTS,
            Unfinished::Unreadable,
        )];
    };
    let format = page
        .frontmatter
        .get("type")
        .and_then(|value| value.as_str());
    let keys = lk_queue::TargetKind::iter()
        .map(|kind| kind.llm_inputs_key())
        .collect::<BTreeSet<_>>();
    keys.into_iter()
        .filter_map(|key| {
            let mut kinds =
                lk_queue::TargetKind::iter().filter(|kind| kind.llm_inputs_key() == key);
            if kinds
                .clone()
                .any(|kind| super::llm_input_markers(page, kind).is_err())
            {
                return Some((key, Unfinished::Unreadable));
            }
            if inputs.get(key).is_none_or(serde_json::Value::is_null)
                || kinds.any(|kind| lk_pipeline::completed_input(page, kind).is_some())
            {
                return None;
            }
            let missing = lk_queue::TargetKind::iter()
                .find(|kind| kind.llm_inputs_key() == key && Some(kind.page_format()) == format)
                .is_some_and(|kind| lk_pipeline::owned_section(page, kind).is_none());
            let reason = if missing {
                Unfinished::MissingSection
            } else {
                Unfinished::Unanswered
            };
            Some((key, reason))
        })
        .collect()
}

impl InputReadiness {
    #[cfg(test)]
    pub fn load(root: &Path) -> miette::Result<Self> {
        Self::load_controlled(root, &lk_vault::ReadControl::default())
    }

    pub fn load_controlled(root: &Path, read: &lk_vault::ReadControl) -> miette::Result<Self> {
        read.check().into_diagnostic()?;
        let pending = read_pending_tasks_controlled(&root.join(".lorekeeper/queue"), read);
        read.check().into_diagnostic()?;
        let pending = pending?;
        if pending.unparseable != 0 {
            return Err(miette::miette!(
                "unparseable pending tasks have unknown targets; repair them before assessing knowledge"
            ));
        }
        let queue = root.join(".lorekeeper/queue");
        let batch = lk_queue::read_results(&queue);
        read.check().into_diagnostic()?;
        let batch = batch.map_err(|error| miette::miette!("semantic staged results: {error}"))?;
        if !batch.unreadable.is_empty() {
            return Err(miette::miette!(
                "unreadable staged results have unknown targets; repair them before assessing knowledge"
            ));
        }
        let mut staged = BTreeSet::new();
        for (_, result) in batch.ready {
            read.check().into_diagnostic()?;
            staged.insert((result.task_id, result.cache_hash));
        }
        let entries = match std::fs::read_dir(queue.join(lk_queue::RESULTS_SUBDIR)) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(miette::miette!("semantic staged results: {error}")),
        };
        for entry in entries.into_iter().flatten() {
            read.check().into_diagnostic()?;
            let path = entry.map_err(|error| miette::miette!("{error}"))?.path();
            let name = path.to_string_lossy();
            let section = name.ends_with(lk_queue::SECTION_RESULT_SUFFIX);
            if !section && !name.ends_with(lk_queue::SYNTHESIS_RESULT_SUFFIX) {
                continue;
            }
            let raw = match read.read_to_string(&path) {
                Ok(raw) => raw,
                Err(_) if lk_queue::is_retired(&path) => continue,
                Err(error) => {
                    return Err(miette::miette!(
                        "read staged result {}: {error}",
                        path.display()
                    ));
                }
            };
            let identity = if section {
                serde_json::from_str::<lk_queue::SectionResult>(&raw)
                    .map(|result| (result.task_id, result.cache_hash))
            } else {
                serde_json::from_str::<lk_queue::SynthesisResult>(&raw)
                    .map(|result| (result.task_id, result.cache_hash))
            }
            .map_err(|error| {
                miette::miette!("unreadable staged result {}: {error}", path.display())
            })?;
            staged.insert(identity);
        }
        // With every pending task parsed, a staged result matching none is an orphan that
        // apply quarantines and never publishes, so it is not an input dependency.
        staged.retain(|identity| pending.tasks.contains_key(identity));
        let mut tasks: BTreeMap<PathBuf, Vec<QueueTask>> = BTreeMap::new();
        for task in pending.tasks.into_values() {
            read.check().into_diagnostic()?;
            let Some(target) = resolve_target_path(&task.target.vault_path) else {
                continue;
            };
            let Ok(full) = lk_vault::page_path(root, &target) else {
                continue;
            };
            let owner = match lk_core::fs::canonicalize(&full) {
                Ok(owner) => owner,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(miette::miette!(
                        "audit task target {}: {error}",
                        target.display()
                    ));
                }
            };
            tasks.entry(owner).or_default().push(task);
        }
        read.check().into_diagnostic()?;
        Ok(Self {
            read: read.clone(),
            tasks,
            staged,
            pages: BTreeMap::new(),
            revisions: BTreeMap::new(),
        })
    }

    pub fn read_control(&self) -> &lk_vault::ReadControl {
        &self.read
    }

    fn page(&mut self, root: &Path, path: &str) -> miette::Result<BTreeMap<String, InputIssue>> {
        self.read.check().into_diagnostic()?;
        let full = lk_vault::page_path(root, Path::new(path))
            .map_err(|error| miette::miette!("{error}"))?;
        // The page was derived as an input of the subject being checked; its absence now is
        // that subject's drift (`work::SourceChanged`), never a fault of the vault.
        let removed = || {
            miette::Report::new(crate::commands::work::SourceChanged::new(format!(
                "{path} was removed after the inputs naming it were derived"
            )))
        };
        let owner = match lk_core::fs::canonicalize(&full) {
            Ok(owner) => owner,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(removed()),
            Err(error) => return Err(miette::miette!("{path}: {error}")),
        };
        self.read.check().into_diagnostic()?;
        if let Some(page) = self.pages.get(&owner) {
            return Ok(page.reasons.clone());
        }
        let raw = match read_page(&full, &self.read) {
            Ok(raw) => raw,
            Err(lk_vault::VaultError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                return Err(removed());
            }
            Err(error) => return Err(error).into_diagnostic(),
        };
        let page =
            lk_vault::parse_page(&raw).map_err(|error| miette::miette!("{path}: {error}"))?;
        let mut reasons = unfinished_inputs(&page)
            .into_iter()
            .map(|(key, reason)| {
                (
                    format!("{path}: {}", reason.describe(key)),
                    InputIssue::Section(reason),
                )
            })
            .collect::<BTreeMap<_, _>>();
        for task in self.tasks.get(&owner).into_iter().flatten() {
            self.read.check().into_diagnostic()?;
            let target = resolve_target_path(&task.target.vault_path)
                .ok_or_else(|| miette::miette!("readiness task target changed"))?;
            let status = super::classify_with_reader_controlled(
                root,
                task,
                &mut self.revisions,
                super::Artifact::Task,
                &mut |relative| {
                    let absolute = lk_vault::page_path(root, relative)?;
                    if relative == target {
                        if lk_core::fs::canonicalize(&absolute)? != owner {
                            return Err(std::io::Error::other(
                                "readiness task target owner changed",
                            )
                            .into());
                        }
                        Ok(raw.clone())
                    } else {
                        read_page(&absolute, &self.read)
                    }
                },
                &self.read,
            )?
            .status;
            if self
                .staged
                .contains(&(task.task_id.clone(), task.cache_hash.clone()))
                && (matches!(
                    status,
                    TaskStatus::Current | TaskStatus::Unreadable | TaskStatus::InvalidRequest
                ) || status == TaskStatus::Done
                    && task.kind == lk_queue::TaskKind::ExtractConcepts)
            {
                reasons.insert(
                    format!("{path}: unpublished result {}", task.task_id),
                    InputIssue::StagedResult,
                );
            }
            if matches!(
                status,
                TaskStatus::Current | TaskStatus::Unreadable | TaskStatus::InvalidRequest
            ) {
                reasons.insert(
                    format!("{path}: {} task {}", status.as_str(), task.task_id),
                    InputIssue::Task(status),
                );
            }
        }
        self.read.check().into_diagnostic()?;
        self.pages.insert(
            owner,
            ApprovedPage {
                revision: lk_core::concept::file_revision(&raw),
                reasons: reasons.clone(),
            },
        );
        Ok(reasons)
    }

    pub fn guard(&self, root: &Path, plan: &mut lk_vault::MutationPlan) -> miette::Result<()> {
        self.read.check().into_diagnostic()?;
        let root = lk_core::fs::canonicalize(root).map_err(|error| miette::miette!("{error}"))?;
        for (owner, approved) in &self.pages {
            self.read.check().into_diagnostic()?;
            if !approved.reasons.is_empty() {
                return Err(miette::Report::new(UnfinishedAuditInputs(
                    approved.reasons.keys().cloned().collect(),
                )));
            }
            let relative = owner
                .strip_prefix(&root)
                .map_err(|error| miette::miette!("{error}"))?;
            // An approved input a writer edited or removed since it was approved is drift.
            let changed = || {
                miette::Report::new(crate::commands::work::SourceChanged::new(format!(
                    "audit readiness input changed: {}; reread before assessing",
                    relative.display()
                )))
            };
            let raw = match self
                .read
                .read_to_string(&lk_vault::page_path(&root, relative).into_diagnostic()?)
            {
                Ok(raw) => raw,
                Err(lk_vault::VaultError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(changed());
                }
                Err(error) => return Err(error).into_diagnostic(),
            };
            if lk_core::concept::file_revision(&raw) != approved.revision {
                return Err(changed());
            }
            plan.require(relative, raw, lk_vault::Pin::Editable);
        }
        self.read.check().into_diagnostic()?;
        Ok(())
    }

    pub fn unfinished_synthesis(
        &mut self,
        root: &Path,
        task: &QueueTask,
    ) -> miette::Result<Vec<String>> {
        self.read.check().into_diagnostic()?;
        let citations: Vec<lk_core::concept::Citation> = serde_json::from_value(
            task.input
                .get("citations")
                .cloned()
                .ok_or_else(|| miette::miette!("synthesis input has no citations"))?,
        )
        .map_err(|error| miette::miette!("synthesis citations: {error}"))?;
        let target = lk_vault::canonical_page(root, Path::new(&task.target.vault_path))
            .map_err(crate::commands::typed_error)?;
        let mut reasons = BTreeSet::new();
        for citation in citations {
            self.read.check().into_diagnostic()?;
            let owner = lk_vault::canonical_page(root, Path::new(&citation.path))
                .map_err(crate::commands::typed_error)?;
            if owner != target {
                reasons.extend(self.page(root, &citation.path)?.into_keys());
            }
        }
        self.read.check().into_diagnostic()?;
        Ok(reasons.into_iter().collect())
    }

    pub fn unfinished(
        &mut self,
        root: &Path,
        candidate: &lk_graph::audit::AuditCandidate,
    ) -> miette::Result<BTreeMap<String, InputIssue>> {
        self.read.check().into_diagnostic()?;
        let mut reasons = BTreeMap::new();
        for path in candidate.read_pages() {
            self.read.check().into_diagnostic()?;
            reasons.extend(self.page(root, path)?);
        }
        self.read.check().into_diagnostic()?;
        Ok(reasons)
    }

    pub fn require_ready(
        &mut self,
        root: &Path,
        candidate: &lk_graph::audit::AuditCandidate,
    ) -> miette::Result<()> {
        let unfinished = self.unfinished(root, candidate)?;
        if unfinished.is_empty() {
            Ok(())
        } else {
            Err(miette::Report::new(UnfinishedAuditInputs(
                unfinished.into_keys().collect(),
            )))
        }
    }
}

/// Audit inputs with unfinished semantic work when an assessment is about to be recorded.
/// Planning and admission leave such a subject out, so a recording that meets one follows a
/// writer that changed an input's markers after the assessment was prepared: input drift
/// (`drift::is_input_drift`), which a later run plans around.
#[derive(Debug, Clone)]
pub(in crate::commands) struct UnfinishedAuditInputs(pub(in crate::commands) Vec<String>);

impl std::fmt::Display for UnfinishedAuditInputs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "audit inputs have unfinished semantic work: {}",
            self.0.join("; ")
        )
    }
}

impl std::error::Error for UnfinishedAuditInputs {}
impl miette::Diagnostic for UnfinishedAuditInputs {}

fn read_page(path: &Path, read: &lk_vault::ReadControl) -> Result<String, lk_vault::VaultError> {
    read.check()?;
    #[cfg(test)]
    PAGE_READS.with_borrow_mut(|paths| paths.push(path.to_path_buf()));
    read.read_to_string(path)
}

#[cfg(test)]
thread_local! {
    static PAGE_READS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(root: &Path) -> lk_graph::audit::AuditCandidate {
        let pages = lk_graph::scan::scan_vault(root, false).unwrap();
        lk_graph::audit::plan_selected_partitioned(
            root,
            &Default::default(),
            lk_graph::audit::AuditCorpus::from(&lk_core::config::GraphAuditConfig::default()),
            &pages,
            1,
            &["wiki/documents/subject.md".into()],
            u64::MAX,
        )
        .unwrap()
        .candidates
        .remove(0)
    }

    fn write(root: &Path, path: &str, body: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn synthesis(citations: Vec<lk_core::concept::Citation>) -> QueueTask {
        lk_queue::QueueLlmClient::new(PathBuf::new()).build_task(
            "synthesis",
            lk_queue::TaskKind::SynthesizeConcept,
            lk_queue::ConceptSynthesisRequest {
                citations,
                locale: Default::default(),
                related_anchor: Some("## Related Concepts".into()),
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/concepts/topic.md".into(),
                    kind: lk_queue::TargetKind::ConceptSynthesis,
                    anchor: "## Synthesis".into(),
                },
            },
        )
    }

    #[test]
    fn readiness_reuses_captured_target_bytes_and_cancellation_cannot_approve_cached_pages() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = tempfile::tempdir().unwrap();
        let path = "wiki/documents/subject.md";
        let raw = "---\ntype: document\nllm_inputs: {summary: pending-a}\n---\n## Summary\n\n";
        write(root.path(), path, raw);
        let client = lk_queue::QueueLlmClient::new(root.path().join(".lorekeeper/queue"));
        let tasks = ["pending-a", "pending-b"].map(|hash| {
            client.build_task(
                hash,
                lk_queue::TaskKind::Summarize,
                lk_queue::SummarizeRequest {
                    text: format!("Source observation {hash}"),
                    max_sentences: 1,
                    focus: None,
                    locale: Default::default(),
                    source_type: None,
                    target: lk_queue::TaskTarget {
                        vault_path: path.into(),
                        kind: lk_queue::TargetKind::DocumentSummary,
                        anchor: "## Summary".into(),
                    },
                },
            )
        });
        write(
            root.path(),
            path,
            &raw.replace("pending-a", &tasks[0].cache_hash),
        );
        write(
            root.path(),
            ".lorekeeper/queue/pending.jsonl",
            &tasks
                .iter()
                .map(|task| serde_json::to_string(task).unwrap() + "\n")
                .collect::<String>(),
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let read = lk_vault::ReadControl::new(cancelled.clone());
        let mut readiness = InputReadiness::load_controlled(root.path(), &read).unwrap();
        PAGE_READS.with_borrow_mut(Vec::clear);
        let reasons = readiness.page(root.path(), path).unwrap();
        assert_eq!(
            reasons.get(&format!("{path}: current task {}", tasks[0].task_id)),
            Some(&InputIssue::Task(TaskStatus::Current)),
        );
        assert!(
            !reasons
                .keys()
                .any(|reason| reason.contains(&tasks[1].task_id))
        );
        assert_eq!(readiness.page(root.path(), path).unwrap(), reasons);
        PAGE_READS.with_borrow(|paths| assert_eq!(paths, &[root.path().join(path)]));
        cancelled.store(true, Ordering::Relaxed);
        assert!(readiness.page(root.path(), path).is_err());
        assert!(
            readiness
                .guard(root.path(), &mut Default::default())
                .is_err()
        );
        assert!(InputReadiness::load_controlled(root.path(), &read).is_err());
        assert!(super::super::current_tasks_controlled(root.path(), &read).is_err());
    }

    #[test]
    fn controlled_classification_cancellation_never_becomes_unreadable_or_a_cached_revision() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = tempfile::tempdir().unwrap();
        let target = "wiki/concepts/topic.md";
        let source = "wiki/documents/source.md";
        let evidence = "---\ntype: document\n---\nAn observation.\n";
        let task = synthesis(vec![lk_core::concept::Citation::new(
            Path::new(source),
            &lk_vault::parse_page(evidence).unwrap(),
        )]);
        let body = format!(
            "---\ntype: concept\nllm_inputs: {{synthesis: {}}}\n---\n## Synthesis\n\n## Related Concepts\n\n",
            task.cache_hash
        );
        write(root.path(), target, &body);
        write(root.path(), source, evidence);
        for cancel_at in [target, source] {
            let cancelled = Arc::new(AtomicBool::new(false));
            let read = lk_vault::ReadControl::new(cancelled.clone());
            let mut revisions = BTreeMap::new();
            let mut reads = Vec::new();
            let result = super::super::classify_with_reader_controlled(
                root.path(),
                &task,
                &mut revisions,
                super::super::Artifact::Task,
                &mut |path| {
                    reads.push(path.to_owned());
                    if path == Path::new(cancel_at) {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                    read.read_to_string(&root.path().join(path))
                },
                &read,
            );
            assert!(
                result.is_err(),
                "cancellation must escape task classification"
            );
            assert!(revisions.is_empty());
            assert_eq!(reads.last().unwrap(), Path::new(cancel_at));
            cancelled.store(false, Ordering::Relaxed);
            assert_eq!(
                super::super::classify_task(root.path(), &task, &mut revisions).unwrap(),
                TaskStatus::Current
            );
        }
    }

    #[test]
    fn selection_under_page_reuse_reads_new_queue_files_and_changed_evidence() {
        let root = tempfile::tempdir().unwrap();
        let source = "wiki/documents/source.md";
        let evidence = "---\ntype: document\n---\nAn observation.\n";
        let task = synthesis(vec![lk_core::concept::Citation::new(
            Path::new(source),
            &lk_vault::parse_page(evidence).unwrap(),
        )]);
        write(
            root.path(),
            "wiki/concepts/topic.md",
            &format!(
                "---\ntype: concept\nllm_inputs: {{synthesis: {}}}\n---\n## Synthesis\n\n## Related Concepts\n\n",
                task.cache_hash
            ),
        );
        write(root.path(), source, evidence);
        write(root.path(), ".lorekeeper/queue/first.jsonl", "");
        let read = lk_vault::ReadControl::default().with_immediate_page_reuse();
        let current = || {
            super::super::current_tasks_controlled(root.path(), &read)
                .unwrap()
                .current
                .into_iter()
                .map(|task| task.task_id)
                .collect::<Vec<_>>()
        };
        assert!(current().is_empty());

        write(
            root.path(),
            ".lorekeeper/queue/second.jsonl",
            &(serde_json::to_string(&task).unwrap() + "\n"),
        );
        assert_eq!(current(), std::slice::from_ref(&task.task_id));
        assert_eq!(current(), std::slice::from_ref(&task.task_id));
        let selected = super::super::select_task_controlled(
            root.path(),
            &task.task_id,
            super::super::TaskSelection::Current,
            &read,
        );
        assert_eq!(selected.unwrap().task_id, task.task_id);

        write(
            root.path(),
            source,
            "---\ntype: document\n---\nA revised and longer observation.\n",
        );
        assert!(current().is_empty());
        assert!(
            super::super::select_task_controlled(
                root.path(),
                &task.task_id,
                super::super::TaskSelection::Current,
                &read,
            )
            .is_err()
        );
    }

    #[test]
    fn synthesis_waits_for_its_mutable_origins_without_waiting_for_unrelated_inputs() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "wiki/concepts/topic.md",
            "---\ntype: concept\nllm_inputs: {synthesis: pending}\n---\n## Synthesis\n\n",
        );
        let pending = "---\ntype: document\nllm_inputs: {summary: pending}\n---\n## Summary\n\n";
        write(root.path(), "wiki/documents/source.md", pending);
        write(root.path(), "wiki/documents/unrelated.md", pending);
        let citation = lk_core::concept::Citation::new(
            Path::new("wiki/documents/source.md"),
            &lk_vault::parse_page(pending).unwrap(),
        );
        let task = synthesis(vec![citation.clone()]);
        let blocked = InputReadiness::load(root.path())
            .unwrap()
            .unfinished_synthesis(root.path(), &task)
            .unwrap();
        assert_eq!(blocked, ["wiki/documents/source.md: unfinished summary"]);
        write(
            root.path(),
            "wiki/documents/source.md",
            &pending.replace(
                "summary: pending",
                "summary: pending, summary_done: pending",
            ),
        );
        assert!(
            InputReadiness::load(root.path())
                .unwrap()
                .unfinished_synthesis(root.path(), &task)
                .unwrap()
                .is_empty()
        );
        let own = synthesis(vec![lk_core::concept::Citation::at_revision(
            Path::new("wiki/concepts/topic.md"),
            "captured".into(),
        )]);
        assert!(
            InputReadiness::load(root.path())
                .unwrap()
                .unfinished_synthesis(root.path(), &own)
                .unwrap()
                .is_empty()
        );
        write(root.path(), "wiki/documents/source.md", pending);
        let selected = synthesis(vec![lk_core::concept::Citation {
            rss_event: Some(lk_core::rss_evidence::RssEventSelector {
                schema: lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA.into(),
                event_id: "news:2026-10-22:0000000000000000".into(),
            }),
            revision: "a".repeat(64),
            ..citation
        }]);
        assert_eq!(
            InputReadiness::load(root.path())
                .unwrap()
                .unfinished_synthesis(root.path(), &selected)
                .unwrap(),
            blocked
        );
    }

    #[test]
    fn authored_pages_need_no_markers_but_exact_context_requires_completed_owned_inputs() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "wiki/documents/subject.md",
            "---\ntype: document\n---\n[Context](context.md)\n",
        );
        write(
            root.path(),
            "wiki/documents/context.md",
            "---\ntype: document\nllm_inputs: {summary: pending}\n---\n## Summary\nDraft.\n",
        );
        let selected = candidate(root.path());
        let mut readiness = InputReadiness::load(root.path()).unwrap();
        let error = readiness.require_ready(root.path(), &selected).unwrap_err();
        assert!(error.to_string().contains("context.md: unfinished summary"));
        assert!(
            crate::commands::drift::is_input_drift(&error),
            "a recording that meets unfinished inputs follows a writer, never a fault"
        );
        write(
            root.path(),
            "wiki/documents/context.md",
            "---\ntype: document\nllm_inputs: {summary: pending, summary_done: pending}\n---\n## Summary\n\n",
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
        assert!(!root.path().join(".lorekeeper").exists());
    }

    #[test]
    fn completed_annual_narrative_does_not_require_another_periods_heading() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "wiki/documents/subject.md",
            "---\ntype: document\n---\nAuthored source.\n",
        );
        let heading = lk_core::i18n::Locale::default().strings().overall_summary;
        write(
            root.path(),
            "annual/2025.md",
            &format!(
                "---\ntype: annual-review\nllm_inputs: {{narrative: assessed, narrative_done: assessed}}\n---\n## {heading}\n\n"
            ),
        );
        let mut subject = candidate(root.path());
        subject
            .evidence
            .push(lk_core::concept::Citation::at_revision(
                Path::new("annual/2025.md"),
                "captured".into(),
            ));
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &subject)
            .unwrap();
    }

    #[test]
    fn null_inputs_leave_untracked_subjects_and_later_ready_work_eligible() {
        let root = tempfile::tempdir().unwrap();
        for (name, inputs) in [
            ("a", "llm_inputs: null\n"),
            ("b", "llm_inputs: {summary: null}\n"),
            ("c", ""),
        ] {
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                &format!("---\ntype: document\n{inputs}---\nAuthored source.\n"),
            );
        }
        let pages = lk_graph::scan::scan_vault(root.path(), false).unwrap();
        let mut readiness = InputReadiness::load(root.path()).unwrap();
        let plan = lk_graph::audit::plan_available_partitioned(
            root.path(),
            &Default::default(),
            lk_graph::audit::AuditCorpus {
                kinds: &[lk_graph::audit::AuditSubjectKind::Document].into(),
                min_sources: 0,
            },
            &pages,
            3,
            u64::MAX,
            &mut |candidate| {
                readiness
                    .unfinished(root.path(), candidate)
                    .map(|reasons| reasons.is_empty())
                    .map_err(|error| lk_graph::GraphError::Io(error.to_string()))
            },
        )
        .unwrap();
        assert_eq!(plan.candidates.len(), 3);
        assert_eq!(plan.candidates[0].path, "wiki/documents/a.md");
        assert_eq!(plan.candidates[1].path, "wiki/documents/b.md");
        assert_eq!(plan.candidates[2].path, "wiki/documents/c.md");
        write(
            root.path(),
            "wiki/documents/subject.md",
            "---\ntype: document\nllm_inputs: unstructured\n---\nAuthored source.\n",
        );
        let subject = candidate(root.path());
        let mut readiness = InputReadiness::load(root.path()).unwrap();
        let issues = readiness.unfinished(root.path(), &subject).unwrap();
        assert_eq!(
            issues.values().copied().collect::<Vec<_>>(),
            [InputIssue::Section(Unfinished::Unreadable)],
        );
        assert!(readiness.require_ready(root.path(), &subject).is_err());
    }

    #[test]
    fn readiness_guards_refuse_marker_only_changes_before_planning_and_publication() {
        let root = tempfile::tempdir().unwrap();
        let ready = "---\ntype: document\nllm_inputs: {summary: captured, summary_done: captured}\n---\n## Summary\nA completed interpretation.\n";
        let changed = ready.replace(", summary_done: captured", "");
        write(root.path(), "wiki/documents/subject.md", ready);
        let selected = candidate(root.path());
        let mut readiness = InputReadiness::load(root.path()).unwrap();
        readiness.require_ready(root.path(), &selected).unwrap();
        write(root.path(), "wiki/documents/subject.md", &changed);
        assert!(
            readiness
                .guard(root.path(), &mut Default::default())
                .unwrap_err()
                .to_string()
                .contains("readiness input changed")
        );
        write(root.path(), "wiki/documents/subject.md", ready);
        let mut plan = lk_vault::MutationPlan::default();
        readiness.guard(root.path(), &mut plan).unwrap();
        plan.create("assessment.json", "completed".into());
        write(root.path(), "wiki/documents/subject.md", &changed);
        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        assert!(session.apply(plan).is_err());
        assert!(!root.path().join("assessment.json").exists());
        assert_eq!(
            std::fs::read_to_string(root.path().join("wiki/documents/subject.md")).unwrap(),
            changed
        );
    }

    #[test]
    fn unreadable_unrelated_task_is_ignored_but_unknown_target_lines_block() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "wiki/documents/subject.md",
            "---\ntype: document\n---\nAuthored source.\n",
        );
        write(
            root.path(),
            "wiki/documents/unrelated.md",
            "---\ntype: document\n---\nSeparate source.\n",
        );
        let request = lk_queue::SummarizeRequest {
            text: "Separate source".into(),
            max_sentences: 1,
            focus: None,
            locale: Default::default(),
            source_type: None,
            target: lk_queue::TaskTarget {
                vault_path: "wiki/documents/unrelated.md".into(),
                kind: lk_queue::TargetKind::DocumentSummary,
                anchor: "## Summary".into(),
            },
        };
        let client = lk_queue::QueueLlmClient::new(root.path().join(".lorekeeper/queue"));
        let mut task = client.build_task("pending", lk_queue::TaskKind::Summarize, request);
        task.input
            .insert("max_sentences".into(), serde_json::json!("invalid"));
        write(
            root.path(),
            ".lorekeeper/queue/pending.jsonl",
            &(serde_json::to_string(&task).unwrap() + "\n"),
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
        write(root.path(), ".lorekeeper/queue/pending.jsonl", "not-json\n");
        assert!(
            InputReadiness::load(root.path())
                .err()
                .unwrap()
                .to_string()
                .contains("unknown targets")
        );
    }

    #[test]
    fn completed_section_and_stale_proposals_do_not_block_assessment() {
        let root = tempfile::tempdir().unwrap();
        let client = lk_queue::QueueLlmClient::new(root.path().join(".lorekeeper/queue"));
        let task = client.build_task(
            "pending",
            lk_queue::TaskKind::Summarize,
            lk_queue::SummarizeRequest {
                text: "Source".into(),
                max_sentences: 1,
                focus: None,
                locale: Default::default(),
                source_type: None,
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/documents/subject.md".into(),
                    kind: lk_queue::TargetKind::DocumentSummary,
                    anchor: "## Summary".into(),
                },
            },
        );
        write(
            root.path(),
            "wiki/documents/subject.md",
            &format!(
                "---\ntype: document\nllm_inputs: {{summary: {}, summary_done: {}}}\n---\n## Summary\nAnswered.\n",
                task.cache_hash, task.cache_hash
            ),
        );
        write(
            root.path(),
            ".lorekeeper/queue/pending.jsonl",
            &(serde_json::to_string(&task).unwrap() + "\n"),
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
        let result = lk_queue::SectionResult {
            context_revision: None,
            task_id: task.task_id,
            cache_hash: task.cache_hash,
            target_revision: "captured".into(),
            body: "Staged answer".into(),
        };
        write(
            root.path(),
            ".lorekeeper/queue/results/pending.section.json",
            &serde_json::to_string(&result).unwrap(),
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
        write(
            root.path(),
            "wiki/documents/subject.md",
            "---\ntype: document\nllm_inputs: {summary: newer, summary_done: newer}\n---\n## Summary\nA completed newer interpretation.\n",
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
    }

    #[test]
    fn answered_extraction_with_a_publishable_result_blocks_but_superseded_result_does_not() {
        let root = tempfile::tempdir().unwrap();
        let client = lk_queue::QueueLlmClient::new(root.path().join(".lorekeeper/queue"));
        let heading = lk_core::i18n::Locale::default().strings().related_concepts;
        let date = jiff::civil::date(2026, 10, 20);
        let task = client.build_task(
            "pending",
            lk_queue::TaskKind::ExtractConcepts,
            lk_queue::ExtractConceptsRequest {
                text: "Source".into(),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                date,
                focus: None,
                locale: Default::default(),
                categories: vec![],
                rss_original: None,
                concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/documents/subject.md".into(),
                    kind: lk_queue::TargetKind::DocumentConcepts,
                    anchor: format!("## {heading}"),
                },
            },
        );
        let page = format!(
            "---\ntype: document\nllm_inputs: {{concepts: {}, concepts_done: {}}}\n---\n## {heading}\n\n",
            task.cache_hash, task.cache_hash
        );
        write(root.path(), "wiki/documents/subject.md", &page);
        write(
            root.path(),
            "wiki/concepts/topic.md",
            "---\ntype: concept\n---\n## Synthesis\n\n",
        );
        let dependent = synthesis(vec![lk_core::concept::Citation::new(
            Path::new("wiki/documents/subject.md"),
            &lk_vault::parse_page(&page).unwrap(),
        )]);
        write(
            root.path(),
            ".lorekeeper/queue/pending.jsonl",
            &(serde_json::to_string(&task).unwrap() + "\n"),
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
        assert!(
            InputReadiness::load(root.path())
                .unwrap()
                .unfinished_synthesis(root.path(), &dependent)
                .unwrap()
                .is_empty()
        );
        let result = lk_queue::TaskResult {
            selection: None,
            task_id: task.task_id,
            cache_hash: task.cache_hash,
            target_revision: lk_core::concept::file_revision(&page),
            context_revision: "captured".into(),
            discovery: vec![],
            concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
            target: task.target,
            date,
            concepts: vec![],
        };
        write(
            root.path(),
            ".lorekeeper/queue/results/pending.json",
            &serde_json::to_string(&result).unwrap(),
        );
        assert!(
            InputReadiness::load(root.path())
                .unwrap()
                .require_ready(root.path(), &candidate(root.path()))
                .unwrap_err()
                .to_string()
                .contains("unpublished result")
        );
        assert!(
            InputReadiness::load(root.path())
                .unwrap()
                .unfinished_synthesis(root.path(), &dependent)
                .unwrap()
                .iter()
                .any(|reason| reason.contains("unpublished result"))
        );
        write(
            root.path(),
            "wiki/documents/subject.md",
            &format!(
                "---\ntype: document\nllm_inputs: {{concepts: newer, concepts_done: newer}}\n---\n## {heading}\n\n"
            ),
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_aliases_share_task_readiness_but_hardlink_entries_stay_distinct() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "wiki/documents/subject.md",
            "---\ntype: document\nllm_inputs: {summary: pending, summary_done: pending}\n---\n## Summary\nAnswered.\n",
        );
        std::os::unix::fs::symlink("documents", root.path().join("wiki/alias")).unwrap();
        let client = lk_queue::QueueLlmClient::new(root.path().join(".lorekeeper/queue"));
        let task = client.build_task(
            "pending",
            lk_queue::TaskKind::Summarize,
            lk_queue::SummarizeRequest {
                text: "Source".into(),
                max_sentences: 1,
                focus: None,
                locale: Default::default(),
                source_type: None,
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/alias/subject.md".into(),
                    kind: lk_queue::TargetKind::DocumentSummary,
                    anchor: "## Summary".into(),
                },
            },
        );
        let raw = serde_json::to_value(&task).unwrap();
        let mut invalid = raw.clone();
        invalid["input"]["max_sentences"] = serde_json::json!("invalid");
        write(
            root.path(),
            ".lorekeeper/queue/pending.jsonl",
            &(serde_json::to_string(&invalid).unwrap() + "\n"),
        );
        assert!(
            InputReadiness::load(root.path())
                .unwrap()
                .require_ready(root.path(), &candidate(root.path()))
                .is_err()
        );
        std::fs::hard_link(
            root.path().join("wiki/documents/subject.md"),
            root.path().join("wiki/documents/hard.md"),
        )
        .unwrap();
        invalid["target"]["vault_path"] = serde_json::json!("wiki/documents/hard.md");
        write(
            root.path(),
            ".lorekeeper/queue/pending.jsonl",
            &(serde_json::to_string(&invalid).unwrap() + "\n"),
        );
        InputReadiness::load(root.path())
            .unwrap()
            .require_ready(root.path(), &candidate(root.path()))
            .unwrap();
    }
}
