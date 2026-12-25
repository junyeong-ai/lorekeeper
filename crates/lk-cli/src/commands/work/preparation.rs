use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lk_vault::{MutationPlan, MutationSession};
use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};

use super::host::{DamagedHold, DamagedRecords};
use super::rejudgment::Judged;

#[cfg(unix)]
use lk_core::execution::ExecutionStage;

#[cfg(unix)]
use super::host::{HeldRequest, HoldIdentity, HoldScope, HostAnswers, PendingHold};
#[cfg(unix)]
use crate::commands::execution::preparation::{
    DiscoveryKind, discovery_contract, discovery_schema,
};

const QUEUE_DIRECTORY: &str = ".lorekeeper/queue/preparation-attempts";
const AUDIT_DIRECTORY: &str = ".lorekeeper/audit-preparation-attempts";
const SCHEMA: &str = "native-preparation-attempt-v1";
const MAX_BYTES: usize = 16_384;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Stage {
    ExtractionDiscovery,
    WholeSection,
    AuditDiscovery,
    AuditScreening,
    AuditAssessment,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::commands) enum Key {
    ExtractionDiscovery { task_id: String, cache_hash: String },
    WholeSection { task_id: String, cache_hash: String },
    AuditDiscovery { path: String },
    AuditScreening { path: String },
    AuditAssessment { path: String },
}

impl Key {
    fn task(&self) -> Option<(&str, &str)> {
        match self {
            Self::ExtractionDiscovery {
                task_id,
                cache_hash,
            }
            | Self::WholeSection {
                task_id,
                cache_hash,
            } => Some((task_id, cache_hash)),
            Self::AuditDiscovery { .. }
            | Self::AuditScreening { .. }
            | Self::AuditAssessment { .. } => None,
        }
    }

    fn path(&self) -> PathBuf {
        let directory = if self.task().is_some() {
            QUEUE_DIRECTORY
        } else {
            AUDIT_DIRECTORY
        };
        let bytes = serde_json::to_vec(self).expect("preparation key serializes");
        Path::new(directory).join(format!("{}.json", lk_core::rss_original::digest(&bytes)))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::commands) enum Disposition {
    InvocationFailed {
        failure: super::state::InvocationFailure,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        exhausted: bool,
    },
    NeedsAction {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judged: Option<Judged>,
    },
}

impl Disposition {
    #[cfg(unix)]
    pub(in crate::commands) fn invocation_failed(failure: super::state::InvocationFailure) -> Self {
        Self::InvocationFailed {
            failure,
            exhausted: false,
        }
    }

    #[cfg(unix)]
    pub(in crate::commands) fn needs_action(reason: String) -> Self {
        Self::NeedsAction {
            reason,
            judged: None,
        }
    }

    /// What the attempt records, as the reason its subject waits: the failure's own text, or
    /// the action a model asked for.
    #[cfg(unix)]
    pub(in crate::commands) fn reason(&self) -> String {
        match self {
            Self::InvocationFailed { failure, .. } => failure.to_string(),
            Self::NeedsAction { reason, .. } => reason.clone(),
        }
    }

    fn validate(&self) -> miette::Result<()> {
        match self {
            Self::InvocationFailed { failure, .. } => failure.validate(),
            Self::NeedsAction { reason, .. } => {
                if reason.trim().is_empty()
                    || serde_json::to_vec(reason).into_diagnostic()?.len() > 256
                {
                    return Err(miette::miette!(
                        "preparation action requires a nonblank reason within 256 compact JSON bytes"
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: String,
    key: Key,
    subject: String,
    subject_revision: String,
    input_revision: String,
    contract_revision: String,
    /// The Work whose completion a bounded assessment read; a whole assessment and every other
    /// stage read none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_id: Option<String>,
    disposition: Disposition,
}

#[cfg(unix)]
impl Receipt {
    fn host_identity(&self) -> HoldIdentity {
        HoldIdentity::Preparation {
            key: self.key.clone(),
        }
    }

    fn retry_command(&self) -> String {
        let scope = match &self.key {
            Key::ExtractionDiscovery { task_id, .. } | Key::WholeSection { task_id, .. } => {
                format!("--task-id {task_id}")
            }
            Key::AuditDiscovery { path }
            | Key::AuditScreening { path }
            | Key::AuditAssessment { path } => format!("--path {path}"),
        };
        let stage = serde_json::to_value(&self.key).expect("preparation key serializes")["stage"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        format!(
            "lore work retry-preparation --stage {stage} {scope} --input-revision {}",
            self.input_revision
        )
    }
}

/// Every pending unanswered preparation hold, for choosing a probe.
#[cfg(unix)]
pub(in crate::commands) fn pending_holds(root: &Path) -> miette::Result<Vec<PendingHold>> {
    let mut holds = Vec::new();
    for directory in [QUEUE_DIRECTORY, AUDIT_DIRECTORY] {
        for path in super::host::store_entries(root, Path::new(directory))? {
            // A damaged record holds its own target, which planning reports; it names no
            // pending failure to probe.
            let Some((_, receipt)) = (match read(root, &path) {
                Err(error) if DamagedHold::reason(&error).is_some() => continue,
                read => read?,
            }) else {
                continue;
            };
            let Disposition::InvocationFailed {
                failure,
                exhausted: false,
            } = &receipt.disposition
            else {
                continue;
            };
            if !failure.is_unanswered() {
                continue;
            }
            let scope = match receipt.key.task() {
                Some((task_id, cache_hash)) => HoldScope::Queue {
                    task_id: task_id.into(),
                    cache_hash: cache_hash.into(),
                },
                None => HoldScope::Audit {
                    path: receipt.subject.clone(),
                    subject_revision: receipt.subject_revision.clone(),
                },
            };
            let request = match &receipt.key {
                Key::ExtractionDiscovery { .. } => HeldRequest::Discovery,
                Key::WholeSection { .. } => HeldRequest::Section,
                Key::AuditDiscovery { .. } => HeldRequest::Subject {
                    stage: ExecutionStage::Discovery,
                },
                Key::AuditScreening { .. } => HeldRequest::Subject {
                    stage: ExecutionStage::Screening,
                },
                Key::AuditAssessment { .. } => match &receipt.work_id {
                    Some(work_id) => HeldRequest::Finalization {
                        work_id: work_id.clone(),
                    },
                    None => HeldRequest::Subject {
                        stage: ExecutionStage::Audit,
                    },
                },
            };
            holds.push(PendingHold {
                identity: receipt.host_identity(),
                engine: Some(failure.engine()),
                scope,
                host: failure.host().cloned(),
                refusal: failure.refusal(),
                request,
            });
        }
    }
    Ok(holds)
}

fn revision(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read(root: &Path, path: &Path) -> miette::Result<Option<(String, Receipt)>> {
    let Some(raw) = super::host::read_record(root, path, Some(MAX_BYTES))? else {
        return Ok(None);
    };
    let receipt = decode(path, &raw).map_err(|error| DamagedHold::report(path, error))?;
    Ok(Some((raw, receipt)))
}

/// The attempt `raw` holds at `path`, checked as its store writes it.
fn decode(path: &Path, raw: &str) -> miette::Result<Receipt> {
    if raw.len() > MAX_BYTES {
        return Err(miette::miette!(
            "preparation attempt exceeds its storage bound"
        ));
    }
    let value = lk_core::json::decode_object(raw.as_bytes())
        .map_err(|_| miette::miette!("preparation attempt requires unique JSON fields"))?;
    let receipt: Receipt = serde_json::from_value(value)
        .map_err(|_| miette::miette!("invalid preparation attempt fields"))?;
    if receipt.schema != SCHEMA
        || receipt.key.path() != path
        || !revision(&receipt.subject_revision, 64)
        || !revision(&receipt.input_revision, 64)
        || !revision(&receipt.contract_revision, 64)
        || receipt.work_id.as_ref().is_some_and(|work_id| {
            !matches!(receipt.key, Key::AuditAssessment { .. }) || !revision(work_id, 64)
        })
    {
        return Err(miette::miette!(
            "invalid preparation attempt identity or scope"
        ));
    }
    // A probe resolves the subject on disk, so it must name a page below the vault.
    let subject = Path::new(&receipt.subject);
    if subject.as_os_str().is_empty()
        || !subject
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(miette::miette!(
            "preparation attempt subject is not a vault-relative path"
        ));
    }
    if let Some((task, cache)) = receipt.key.task() {
        if task.trim().is_empty() || !revision(cache, 32) {
            return Err(miette::miette!("invalid preparation task identity"));
        }
    } else {
        let (Key::AuditDiscovery { path }
        | Key::AuditScreening { path }
        | Key::AuditAssessment { path }) = &receipt.key
        else {
            unreachable!()
        };
        if path != &receipt.subject {
            return Err(miette::miette!(
                "preparation attempt subject differs from its key"
            ));
        }
    }
    receipt.disposition.validate()?;
    Ok(receipt)
}

/// The completion a bounded assessment reads: the Work and its `result_revision`.
#[cfg(unix)]
pub(in crate::commands) struct BoundedCompletion<'a> {
    pub work_id: &'a str,
    pub revision: &'a str,
}

#[cfg(unix)]
pub(in crate::commands) struct Binding {
    key: Key,
    subject: String,
    subject_revision: String,
    input_revision: String,
    contract_revision: String,
    work_id: Option<String>,
}

#[cfg(unix)]
impl Binding {
    /// A task's extraction discovery under the discovery contract of `max_response_bytes`.
    pub fn extraction_discovery(
        task: &lk_queue::QueueTask,
        subject_revision: &str,
        max_response_bytes: usize,
    ) -> miette::Result<Self> {
        Self::build(
            Key::ExtractionDiscovery {
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
            },
            task.target.vault_path.clone(),
            subject_revision.into(),
            &serde_json::json!({"task":task,"subject_revision":subject_revision}),
            &discovery_contract(DiscoveryKind::Extraction, max_response_bytes),
            &discovery_schema(DiscoveryKind::Extraction),
        )
    }

    /// An audit subject's discovery under the discovery contract of `max_response_bytes`,
    /// whichever subjects share its batch.
    pub fn audit_discovery(
        path: &str,
        subject_revision: &str,
        max_response_bytes: usize,
    ) -> miette::Result<Self> {
        Self::build(
            Key::AuditDiscovery { path: path.into() },
            path.into(),
            subject_revision.into(),
            &serde_json::json!({"path":path,"subject_revision":subject_revision}),
            &discovery_contract(DiscoveryKind::Audit, max_response_bytes),
            &discovery_schema(DiscoveryKind::Audit),
        )
    }

    pub fn audit_screening(
        request: &lk_graph::audit::selection::ScreeningRequest,
        native: &serde_json::Value,
        schema: &serde_json::Value,
    ) -> miette::Result<Self> {
        Self::build(
            Key::AuditScreening {
                path: request.subject.clone(),
            },
            request.subject.clone(),
            request.subject_file_revision.clone(),
            &serde_json::to_value(request).into_diagnostic()?,
            native,
            schema,
        )
    }

    /// A tool-enabled whole or bounded assessment of one audit subject, bound to its
    /// semantic context so that assessment-rule changes alone keep the hold. A bounded one also
    /// binds the completion it reads (its reduced root or frontier proof, whose revision covers
    /// the Work it belongs to), so observations recorded since are a fresh judgment, and names
    /// that Work, whose changed observation supersedes it (`plan_supersede`).
    pub fn audit_assessment(
        path: &str,
        subject_revision: &str,
        context_revision: &str,
        completion: Option<BoundedCompletion<'_>>,
        request: &serde_json::Value,
        schema: &serde_json::Value,
    ) -> miette::Result<Self> {
        let mut input = serde_json::json!({"path":path,"context_revision":context_revision});
        if let Some(completion) = &completion {
            input["completion"] = completion.revision.into();
        }
        Ok(Self {
            work_id: completion.map(|completion| completion.work_id.to_owned()),
            ..Self::build(
                Key::AuditAssessment { path: path.into() },
                path.into(),
                subject_revision.into(),
                &input,
                request,
                schema,
            )?
        })
    }

    /// `request` and `schema` are the contract a needs-action answers: a request that carries
    /// only this input, or what a batched request asks apart from its peers.
    pub fn build(
        key: Key,
        subject: String,
        subject_revision: String,
        input: &serde_json::Value,
        request: &serde_json::Value,
        schema: &serde_json::Value,
    ) -> miette::Result<Self> {
        let digest = |value: &serde_json::Value| -> miette::Result<String> {
            Ok(lk_core::rss_original::digest(
                &serde_json::to_vec(value).into_diagnostic()?,
            ))
        };
        Ok(Self {
            key,
            subject,
            subject_revision,
            input_revision: digest(input)?,
            contract_revision: digest(&serde_json::json!({"request":request,"schema":schema}))?,
            work_id: None,
        })
    }

    /// The retained attempt for this exact input, if one was recorded. A failed invocation
    /// holds the input whatever the request's contract; a needs-action judged the request it
    /// answered, so it holds only under that contract, as a screening's semantic hold does.
    fn retained(&self, root: &Path) -> miette::Result<Option<(String, Receipt)>> {
        let path = self.key.path();
        let Some((raw, receipt)) = read(root, &path)? else {
            return Ok(None);
        };
        // The key names its subject, so a record at this key naming another is one its store
        // never writes.
        if receipt.subject != self.subject {
            return Err(DamagedHold::report(
                &path,
                "preparation attempt names another subject than its key",
            ));
        }
        Ok((receipt.subject_revision == self.subject_revision
            && receipt.input_revision == self.input_revision
            && (receipt.contract_revision == self.contract_revision
                || matches!(receipt.disposition, Disposition::InvocationFailed { .. })))
        .then_some((raw, receipt)))
    }

    /// The hold on this input, a damaged record at its key included (`DamagedHold`).
    pub fn held(&self, root: &Path) -> miette::Result<Option<String>> {
        let retained = match self.retained(root) {
            Ok(retained) => retained,
            Err(error) => return DamagedHold::reason(&error).map(Some).ok_or(error),
        };
        let Some((_, receipt)) = retained else {
            return Ok(None);
        };
        let retry = receipt.retry_command();
        let reason = match &receipt.disposition {
            Disposition::InvocationFailed { failure, exhausted } => {
                let Some(reason) = HostAnswers::load(root)?
                    .standing(&receipt.host_identity(), failure, *exhausted)
                    .reason(failure, &retry)
                else {
                    return Ok(None);
                };
                reason
            }
            Disposition::NeedsAction { reason, judged } => {
                let Some(reason) = super::rejudgment::standing(
                    *judged,
                    format!("{reason}; use {retry} after diagnosis"),
                ) else {
                    return Ok(None);
                };
                reason
            }
        };
        Ok(Some(format!(
            "{reason}; retained preparation input {}",
            receipt.input_revision
        )))
    }

    /// Plans this input's attempt; a needs-action is judged with it, renewing the judgment of
    /// the needs-action it replaces for the same input and contract.
    pub fn plan_record(
        &self,
        root: &Path,
        mut disposition: Disposition,
    ) -> miette::Result<MutationPlan> {
        if self.held(root)?.is_some() {
            return Err(miette::miette!("preparation already has a current hold"));
        }
        let prior = self.retained(root)?.map(|(_, receipt)| receipt.disposition);
        match (&mut disposition, prior) {
            (
                Disposition::InvocationFailed { failure, exhausted },
                Some(Disposition::InvocationFailed {
                    failure: prior,
                    exhausted: prior_exhausted,
                }),
            ) => {
                *exhausted =
                    HostAnswers::load(root)?.settle(failure, Some((&prior, prior_exhausted)));
            }
            (Disposition::NeedsAction { judged, .. }, prior) => {
                *judged = Some(Judged::recorded(match prior {
                    Some(Disposition::NeedsAction {
                        judged: prior_judged,
                        ..
                    }) => Some(prior_judged),
                    _ => None,
                }));
            }
            (Disposition::InvocationFailed { .. }, _) => {}
        }
        let path = self.key.path();
        let before = read(root, &path)?.map(|(raw, _)| raw);
        let raw = serde_json::to_string(&Receipt {
            schema: SCHEMA.into(),
            key: self.key.clone(),
            subject: self.subject.clone(),
            subject_revision: self.subject_revision.clone(),
            input_revision: self.input_revision.clone(),
            contract_revision: self.contract_revision.clone(),
            work_id: self.work_id.clone(),
            disposition,
        })
        .into_diagnostic()?;
        if raw.len() > MAX_BYTES {
            return Err(miette::miette!(
                "preparation attempt exceeds its storage bound"
            ));
        }
        let value: Receipt = crate::commands::work::receipt::decode(&raw).into_diagnostic()?;
        value.disposition.validate()?;
        let mut plan = MutationPlan::default();
        plan.publish_expected(root, path, before, raw)
            .into_diagnostic()?;
        Ok(plan)
    }
}

/// Retires the attempt retained for `key` in `plan`, which publishes that stage's result for
/// the subject's current input. Whatever input the attempt failed on (an older context,
/// another profile's request), nothing of the stage is pending any more, so the failure
/// neither holds the subject nor stays pending as a probe.
pub(in crate::commands) fn plan_retire(
    root: &Path,
    key: &Key,
    plan: &mut MutationPlan,
) -> miette::Result<()> {
    let path = key.path();
    if let super::host::Retirement::Remove(raw) = super::host::retired_record(root, &path)? {
        plan.remove(path, raw);
    }
    Ok(())
}

/// Plans the removal of the bounded assessment attempt that a changed observation of the Work
/// `work_id` supersedes: its request read a completion the Work has moved past, so no route
/// sends it again. Another configuration's Work of the same subject, and a whole assessment,
/// keep theirs.
#[cfg(unix)]
pub(in crate::commands) fn plan_supersede(
    root: &Path,
    path: &str,
    work_id: &str,
    plan: &mut MutationPlan,
) -> miette::Result<()> {
    let key = Key::AuditAssessment { path: path.into() };
    // A damaged attempt names no Work it could be bound to; it keeps holding its subject.
    let retained = match read(root, &key.path()) {
        Err(error) if DamagedHold::reason(&error).is_some() => return Ok(()),
        retained => retained?,
    };
    if let Some((raw, receipt)) = retained
        && receipt.work_id.as_deref() == Some(work_id)
    {
        plan.remove(key.path(), raw);
    }
    Ok(())
}

/// Plans the removal of the stage's attempt.
#[cfg(unix)]
pub(in crate::commands) fn plan_retry(
    root: &Path,
    key: &Key,
    input_revision: &str,
) -> miette::Result<MutationPlan> {
    let path = key.path();
    let (raw, receipt) =
        read(root, &path)?.ok_or_else(|| miette::miette!("preparation has no retained attempt"))?;
    if receipt.input_revision != input_revision {
        return Err(miette::miette!(
            "preparation retry names a different retained input"
        ));
    }
    let subject = lk_vault::page_path(root, Path::new(&receipt.subject)).into_diagnostic()?;
    let bytes = std::fs::read_to_string(subject).into_diagnostic()?;
    if lk_core::concept::file_revision(&bytes) != receipt.subject_revision {
        return Err(miette::miette!(
            "preparation subject changed; its old hold does not authorize the current input"
        ));
    }
    let mut plan = MutationPlan::default();
    plan.require(Path::new(&receipt.subject), bytes, lk_vault::Pin::Editable);
    plan.remove(path, raw);
    Ok(plan)
}

/// The attempts in `directory`; damaged attempts are kept in `damaged`.
fn entries(
    root: &Path,
    directory: &str,
    damaged: &mut DamagedRecords,
) -> miette::Result<Vec<(PathBuf, String, Receipt)>> {
    let absolute = lk_vault::page_path(root, Path::new(directory)).into_diagnostic()?;
    match lk_core::fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(miette::miette!(
                "preparation attempt store must be a direct directory"
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).into_diagnostic(),
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(absolute).into_diagnostic()? {
        let path = Path::new(directory).join(entry.into_diagnostic()?.file_name());
        match read(root, &path) {
            Ok(Some((raw, receipt))) => entries.push((path, raw, receipt)),
            Ok(None) => {
                return Err(miette::miette!(
                    "preparation attempt disappeared during capture"
                ));
            }
            Err(error) => damaged.keep(error)?,
        }
    }
    Ok(entries)
}

pub(in crate::commands) fn plan_prune_queue(
    root: &Path,
    pending: &BTreeSet<(String, String)>,
    plan: &mut MutationPlan,
    damaged: &mut DamagedRecords,
) -> miette::Result<usize> {
    let mut removed = 0;
    for (path, raw, receipt) in entries(root, QUEUE_DIRECTORY, damaged)? {
        let (task, cache) = receipt
            .key
            .task()
            .ok_or_else(|| miette::miette!("audit preparation stored in queue attempts"))?;
        if !pending.contains(&(task.into(), cache.into())) {
            plan.remove(path, raw);
            removed += 1;
        } else {
            plan.require(path, raw, lk_vault::Pin::Editable);
        }
    }
    Ok(removed)
}

pub(in crate::commands) fn audit_present(root: &Path) -> miette::Result<bool> {
    let absolute = lk_vault::page_path(root, Path::new(AUDIT_DIRECTORY)).into_diagnostic()?;
    match lk_core::fs::symlink_metadata(absolute) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(miette::miette!(
            "audit preparation store must be a direct directory"
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).into_diagnostic(),
    }
}

pub(in crate::commands) fn prune_absent_audits(
    root: &Path,
    session: Option<&MutationSession>,
    damaged: &mut DamagedRecords,
) -> miette::Result<usize> {
    let mut plan = MutationPlan::default();
    let mut removed = 0;
    for (path, raw, receipt) in entries(root, AUDIT_DIRECTORY, damaged)? {
        let subject = lk_vault::page_path(root, Path::new(&receipt.subject)).into_diagnostic()?;
        match lk_core::fs::symlink_metadata(subject) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                plan.require_absent(Path::new(&receipt.subject));
                plan.remove(path, raw);
                removed += 1;
            }
            Err(error) => return Err(error).into_diagnostic(),
        }
    }
    if let Some(session) = session
        && removed > 0
    {
        session.apply(plan).map_err(crate::commands::typed_error)?;
    }
    Ok(removed)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preparation_attempts_bind_inputs_survive_contract_changes_and_follow_owner_retention() {
        for key in [
            Key::ExtractionDiscovery {
                task_id: "task".into(),
                cache_hash: "a".repeat(32),
            },
            Key::WholeSection {
                task_id: "task".into(),
                cache_hash: "a".repeat(32),
            },
            Key::AuditDiscovery {
                path: "wiki/documents/source.md".into(),
            },
            Key::AuditScreening {
                path: "wiki/documents/source.md".into(),
            },
            Key::AuditAssessment {
                path: "wiki/documents/source.md".into(),
            },
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
            let subject = "wiki/documents/source.md";
            std::fs::write(root.join(subject), "Source").unwrap();
            let binding = Binding::build(
                key.clone(),
                subject.into(),
                lk_core::concept::file_revision("Source"),
                &json!({"scope":"same"}),
                &json!({"instructions":"old"}),
                &json!({}),
            )
            .unwrap();
            let session = MutationSession::acquire(root).unwrap();
            let failure =
                Disposition::invocation_failed(super::super::state::InvocationFailure::Exited {
                    engine: lk_core::execution::AgentEngine::Codex,
                    code: 1,
                    host: Some(crate::commands::work::state::HostEnd {
                        profile: "codex".into(),
                        at: jiff::Timestamp::now(),
                        probe_failures: 0,
                        rejudgments: 0,
                    }),
                });
            session
                .apply(binding.plan_record(root, failure).unwrap())
                .unwrap();
            let raw = std::fs::read(root.join(key.path())).unwrap();
            let elsewhere = Binding::build(
                key.clone(),
                "wiki/documents/other.md".into(),
                binding.subject_revision.clone(),
                &json!({"scope":"same"}),
                &json!({"instructions":"old"}),
                &json!({}),
            )
            .unwrap();
            assert!(
                elsewhere
                    .held(root)
                    .unwrap()
                    .unwrap()
                    .contains("hold record"),
                "a record naming another subject than its key is damaged"
            );
            let changed_contract = Binding::build(
                key.clone(),
                subject.into(),
                binding.subject_revision.clone(),
                &json!({"scope":"same"}),
                &json!({"instructions":"new"}),
                &json!({"new":"schema"}),
            )
            .unwrap();
            assert!(changed_contract.held(root).unwrap().is_some());
            assert_eq!(std::fs::read(root.join(key.path())).unwrap(), raw);
            assert!(plan_retry(root, &key, &"b".repeat(64)).is_err());
            std::thread::sleep(std::time::Duration::from_millis(2));
            crate::commands::work::host::record_answer(
                root,
                lk_core::execution::AgentEngine::Codex,
                "codex",
                None,
                jiff::Timestamp::now(),
            )
            .unwrap();
            assert!(binding.held(root).unwrap().is_none());
            session
                .apply(
                    binding
                        .plan_record(
                            root,
                            Disposition::invocation_failed(
                                super::super::state::InvocationFailure::Exited {
                                    engine: lk_core::execution::AgentEngine::Codex,
                                    code: 1,
                                    host: Some(crate::commands::work::state::HostEnd {
                                        profile: "codex".into(),
                                        at: jiff::Timestamp::now(),
                                        probe_failures: 0,
                                        rejudgments: 0,
                                    }),
                                },
                            ),
                        )
                        .unwrap(),
                )
                .unwrap();
            assert!(
                binding
                    .held(root)
                    .unwrap()
                    .unwrap()
                    .contains("again after the host answered")
            );
            let raw = std::fs::read(root.join(key.path())).unwrap();
            let preview = plan_retry(root, &key, &binding.input_revision).unwrap();
            preview.validate_addresses(root).unwrap();
            assert_eq!(std::fs::read(root.join(key.path())).unwrap(), raw);
            std::fs::write(root.join(subject), "Changed source").unwrap();
            assert!(session.apply(preview).is_err());
            assert_eq!(std::fs::read(root.join(key.path())).unwrap(), raw);
            if key.task().is_some() {
                let mut keep = MutationPlan::default();
                assert_eq!(
                    plan_prune_queue(
                        root,
                        &BTreeSet::from([("task".into(), "a".repeat(32))]),
                        &mut keep,
                        &mut DamagedRecords::default()
                    )
                    .unwrap(),
                    0
                );
                let mut prune = MutationPlan::default();
                assert_eq!(
                    plan_prune_queue(
                        root,
                        &BTreeSet::new(),
                        &mut prune,
                        &mut DamagedRecords::default()
                    )
                    .unwrap(),
                    1
                );
                session.apply(prune).unwrap();
            } else {
                assert_eq!(
                    prune_absent_audits(root, Some(&session), &mut DamagedRecords::default())
                        .unwrap(),
                    0
                );
                std::fs::remove_file(root.join(subject)).unwrap();
                assert_eq!(
                    prune_absent_audits(root, None, &mut DamagedRecords::default()).unwrap(),
                    1
                );
                assert_eq!(std::fs::read(root.join(key.path())).unwrap(), raw);
                assert_eq!(
                    prune_absent_audits(root, Some(&session), &mut DamagedRecords::default())
                        .unwrap(),
                    1
                );
            }
            assert!(!root.join(key.path()).exists());
        }
    }

    /// A needs-action answered the request it was asked, so a changed instruction contract
    /// asks again, while an unchanged one stays held without a call until its re-judgment.
    #[test]
    fn a_needs_action_holds_only_under_the_contract_it_answered() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        let subject = "wiki/documents/source.md";
        std::fs::write(root.join(subject), "Source").unwrap();
        let key = Key::ExtractionDiscovery {
            task_id: "task".into(),
            cache_hash: "a".repeat(32),
        };
        let bind = |instructions: &str| {
            Binding::build(
                key.clone(),
                subject.into(),
                lk_core::concept::file_revision("Source"),
                &json!({"scope":"same"}),
                &json!({"instructions":instructions}),
                &json!({}),
            )
            .unwrap()
        };
        let session = MutationSession::acquire(root).unwrap();
        let action = || Disposition::needs_action("The subject page could not be read.".into());
        let record = |contract| {
            session
                .apply(bind(contract).plan_record(root, action()).unwrap())
                .unwrap();
        };
        record("old");
        assert!(bind("old").held(root).unwrap().is_some());
        assert!(bind("new").held(root).unwrap().is_none());
        record("new");
        assert!(bind("new").held(root).unwrap().is_some());
        assert!(bind("old").held(root).unwrap().is_none());
        assert!(bind("new").plan_record(root, action()).is_err());
        let day = jiff::SignedDuration::from_hours(24);
        let attempt = root.join(bind("new").key.path());
        super::super::rejudgment::age(&attempt, day);
        assert!(bind("new").held(root).unwrap().is_none());
        record("new");
        super::super::rejudgment::age(&attempt, day);
        assert!(
            bind("new").held(root).unwrap().is_some(),
            "a renewed needs-action stands for two days"
        );
    }

    #[test]
    fn malformed_preparation_state_never_becomes_an_empty_allowance() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let key = Key::AuditDiscovery {
            path: "source.md".into(),
        };
        std::fs::write(root.join("source.md"), "Source").unwrap();
        let binding = Binding::audit_discovery(
            "source.md",
            &lk_core::concept::file_revision("Source"),
            4096,
        )
        .unwrap();
        let session = MutationSession::acquire(root).unwrap();
        session
            .apply(
                binding
                    .plan_record(
                        root,
                        Disposition::invocation_failed(
                            super::super::state::InvocationFailure::Exited {
                                engine: lk_core::execution::AgentEngine::Codex,
                                code: 1,
                                host: Some(crate::commands::work::state::HostEnd {
                                    profile: "codex".into(),
                                    at: jiff::Timestamp::now(),
                                    probe_failures: 0,
                                    rejudgments: 0,
                                }),
                            },
                        ),
                    )
                    .unwrap(),
            )
            .unwrap();
        let path = root.join(key.path());
        let raw = std::fs::read_to_string(&path).unwrap();
        let outside = Key::AuditDiscovery {
            path: "../outside.md".into(),
        };
        std::fs::write(
            root.join(outside.path()),
            raw.replace("source.md", "../outside.md"),
        )
        .unwrap();
        assert!(binding.held(root).unwrap().is_some());
        assert_eq!(
            pending_holds(root).unwrap().len(),
            1,
            "a record naming no vault page holds its own target and is never probed"
        );
        std::fs::remove_file(root.join(outside.path())).unwrap();
        for invalid in [
            b"[]".to_vec(),
            raw.replacen("\"code\":1", "\"code\":2,\"code\":1", 1)
                .into_bytes(),
            " ".repeat(MAX_BYTES + 1).into_bytes(),
            "é".repeat(MAX_BYTES / 2 + 1).into_bytes(),
            vec![b'{', 0xff, b'}'],
        ] {
            std::fs::write(&path, &invalid).unwrap();
            let held = binding.held(root).unwrap().unwrap();
            assert!(
                held.contains("hold record"),
                "a damaged attempt holds its request"
            );
            if invalid.len() > MAX_BYTES {
                assert!(held.contains("storage bound"), "{held}");
            }
            assert!(plan_retry(root, &key, &binding.input_revision).is_err());
            let mut damaged = DamagedRecords::default();
            assert_eq!(
                prune_absent_audits(root, Some(&session), &mut damaged).unwrap(),
                0
            );
            assert_eq!(damaged.len(), 1, "retention keeps a damaged attempt");
            assert_eq!(std::fs::read(&path).unwrap(), invalid);
            let mut retirement = MutationPlan::default();
            let retired = plan_retire(root, &key, &mut retirement);
            if std::str::from_utf8(&invalid).is_ok() {
                retired.unwrap();
                session.apply(retirement).unwrap();
                assert!(
                    !path.exists(),
                    "the publication answering its request removes a damaged attempt as it stands"
                );
            } else {
                retired.unwrap();
                assert!(
                    !retirement.has_changes(),
                    "an attempt that is not text stays for an operator"
                );
            }
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let held = binding.held(root).unwrap().unwrap();
        assert!(held.contains("not a regular file"), "{held}");
        let mut damaged = DamagedRecords::default();
        assert_eq!(
            prune_absent_audits(root, Some(&session), &mut damaged).unwrap(),
            0
        );
        assert_eq!(
            damaged.len(),
            1,
            "retention keeps an entry that is no attempt"
        );
        let mut retirement = MutationPlan::default();
        plan_retire(root, &key, &mut retirement).unwrap();
        assert!(!retirement.has_changes());
        assert!(path.is_dir());
    }
}
