use std::path::{Path, PathBuf};

use lk_graph::audit::{AuditCandidate, AuditPlan, AuditSubjectKind};
use serde::Serialize;

use super::queue::readiness::InputReadiness;

pub(super) mod action;

pub(super) fn assessment_blocker(error: &miette::Report) -> Option<String> {
    use lk_graph::audit::{AuditAssessmentError, AuditReviewState};

    match error.downcast_ref::<lk_graph::GraphError>()? {
        lk_graph::GraphError::AuditAssessment(
            AuditAssessmentError::ReviewNotCurrent {
                state: AuditReviewState::NeedsReassessment,
                ..
            }
            | AuditAssessmentError::FollowUpWithoutOpenReview,
        ) => Some(error.to_string()),
        _ => None,
    }
}

/// Why a follow-up's proposed review would not publish with its assessment: it is not open, names
/// no subject or one the recording does not follow up, rests on evidence the assessment did not
/// read, or cannot publish as it is.
#[cfg(unix)]
pub(super) fn review_refusal(error: &miette::Report) -> Option<String> {
    use lk_graph::audit::AuditAssessmentError;

    match error.downcast_ref::<lk_graph::GraphError>()? {
        lk_graph::GraphError::AuditAssessment(
            AuditAssessmentError::ReviewNotOpen { .. }
            | AuditAssessmentError::ReviewNamesNoSubject { .. }
            | AuditAssessmentError::ReviewSubjectNotFollowedUp { .. }
            | AuditAssessmentError::ReviewEvidenceUnread { .. }
            | AuditAssessmentError::ReviewRefused { .. },
        ) => Some(error.to_string()),
        _ => None,
    }
}

/// Why a sealed assessment cannot record now, holding only its subject: a blocker a later review
/// state can clear, or a review it publishes that its recording refuses.
#[cfg(unix)]
pub(super) fn recording_hold(error: &miette::Report) -> Option<String> {
    assessment_blocker(error).or_else(|| review_refusal(error))
}

/// Carries a caller's typed error through a graph callback whose signature allows only
/// `GraphError`. A `GraphError` passes as itself; any other error (`SourceChanged`, a
/// publication rejection) is kept here while the callback returns
/// `GraphError::CallbackFailed` with this carrier's token, and `restore` reports the kept
/// error when the graph call fails with that token.
pub(super) struct CarriedError {
    token: u64,
    carried: Option<miette::Report>,
}

impl Default for CarriedError {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self {
            token: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            carried: None,
        }
    }
}

impl CarriedError {
    pub(super) fn carry(&mut self, error: miette::Report) -> lk_graph::GraphError {
        match error.downcast::<lk_graph::GraphError>() {
            Ok(error) => error,
            Err(error) => {
                let placeholder = lk_graph::GraphError::CallbackFailed {
                    token: self.token,
                    detail: error.to_string(),
                };
                self.carried.get_or_insert(error);
                placeholder
            }
        }
    }

    pub(super) fn restore(self, error: lk_graph::GraphError) -> miette::Report {
        match (self.carried, &error) {
            (Some(carried), lk_graph::GraphError::CallbackFailed { token, .. })
                if *token == self.token =>
            {
                carried
            }
            _ => super::typed_error(error),
        }
    }
}

fn into_graph_error(error: miette::Report) -> lk_graph::GraphError {
    match error.downcast::<lk_graph::GraphError>() {
        Ok(error) => error,
        Err(error) => lk_graph::GraphError::Io(error.to_string()),
    }
}

pub(super) fn record(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    results: lk_graph::audit::AuditResults,
    guard: impl FnMut(
        &lk_graph::audit::AuditAssessment,
        &[lk_vault::ReviewPublication],
        &mut lk_vault::MutationPlan,
    ) -> miette::Result<()>,
) -> miette::Result<lk_graph::audit::AuditRecordResult> {
    record_controlled(
        session,
        config,
        config_revision,
        results,
        guard,
        &lk_vault::ReadControl::default(),
    )
}

/// Records `results` through the shared audit owner with `guard`'s steps, and retires each
/// recorded subject's retained audit-assessment attempt in the same mutation: whichever path
/// publishes an assessment (`wiki audit-record`, a native whole or bounded audit), whatever
/// input or profile the attempt failed on, nothing of the stage is pending any more.
pub(super) fn record_controlled(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    results: lk_graph::audit::AuditResults,
    mut guard: impl FnMut(
        &lk_graph::audit::AuditAssessment,
        &[lk_vault::ReviewPublication],
        &mut lk_vault::MutationPlan,
    ) -> miette::Result<()>,
    read: &lk_vault::ReadControl,
) -> miette::Result<lk_graph::audit::AuditRecordResult> {
    read.check().map_err(super::typed_error)?;
    let root = session.root();
    let pages = lk_graph::scan::scan_vault_controlled(root, config.graph.scope.follow_links, read)
        .map_err(super::typed_error)?;
    let selection = results
        .assessments
        .iter()
        .map(|assessment| assessment.path.clone())
        .collect::<Vec<_>>();
    let selected = lk_graph::audit::plan_selected_partitioned_controlled(
        root,
        &config.vault.dirs,
        lk_graph::audit::AuditCorpus::from(&config.graph.audit),
        &pages,
        selection.len(),
        &selection,
        config.graph.audit.max_input_bytes,
        read,
    )
    .map_err(super::typed_error)?;
    if selected
        .candidates
        .iter()
        .any(|candidate| candidate.discovery.is_none())
    {
        return Err(miette::miette!(
            "audit requires current related-document discovery; run wiki audit-discover, then reread the expanded audit-plan"
        ));
    }
    let _queue_claim = super::queue::claim_writer(&root.join(".lorekeeper/queue"), false)?;
    let mut readiness = InputReadiness::load_controlled(root, read)?;
    for candidate in &selected.candidates {
        readiness.require_ready(root, candidate)?;
    }
    let mut readiness = Some(readiness);
    let mut carried = CarriedError::default();
    let recorded = lk_graph::audit::record_with_guard_controlled(
        session,
        &config.vault.dirs,
        lk_graph::audit::AuditCorpus::from(&config.graph.audit),
        &pages,
        results,
        config.graph.audit.max_input_bytes,
        |assessment, reviews, mutation| {
            if let Some(readiness) = readiness.take() {
                let guarded = readiness.guard(root, mutation);
                read.check().map_err(lk_graph::GraphError::from)?;
                guarded.map_err(|error| carried.carry(error))?;
            }
            guard(assessment, reviews, mutation).map_err(|error| carried.carry(error))?;
            super::work::preparation::plan_retire(
                root,
                &super::work::preparation::Key::AuditAssessment {
                    path: assessment.path.clone(),
                },
                mutation,
            )
            .map_err(|error| carried.carry(error))?;
            action::guard_completed(root, &assessment.path, mutation)
                .map_err(|error| carried.carry(error))?;
            super::work::guard_audit_controlled(
                root,
                config,
                config_revision,
                assessment,
                reviews,
                mutation,
                read,
            )
            .map(|completed| {
                if completed {
                    lk_graph::audit::AuditReadCoverage::CompletedWork
                } else {
                    lk_graph::audit::AuditReadCoverage::WholeInput
                }
            })
            .map_err(|error| carried.carry(error))
        },
        read,
    );
    recorded.map_err(|error| carried.restore(error))
}

/// Records an audit discovery recipe through the shared audit owner and retires the subject's
/// retained audit-discovery attempt in the same mutation, also when `IfMissing` keeps a recipe
/// already current: whichever path publishes the stage's result (`wiki audit-discover`, a
/// native discovery), nothing of the stage is pending any more. Whether a recipe was recorded.
pub(super) fn record_discovery_controlled(
    session: &lk_vault::MutationSession,
    dirs: &lk_core::config::VaultDirs,
    pages: &[lk_graph::scan::ScannedPage],
    request: lk_graph::audit::AuditDiscoveryRequest,
    write: lk_graph::audit::DiscoveryWrite,
    read: &lk_vault::ReadControl,
) -> Result<bool, lk_graph::GraphError> {
    let root = session.root();
    let path = request.path.clone();
    lk_graph::audit::record_discovery_with_guard_controlled(
        session,
        dirs,
        pages,
        request,
        write,
        |mutation| {
            super::work::preparation::plan_retire(
                root,
                &super::work::preparation::Key::AuditDiscovery { path },
                mutation,
            )
            .map_err(into_graph_error)
        },
        read,
    )
}

/// Records an audit screening state through the shared audit owner. Decisions that answer the
/// subject's next packet also retire its retained audit-screening attempt in the same mutation:
/// whichever path records them (`wiki audit-select`, a native packet), the packet the attempt
/// held is answered or no run sends it again. Any other recording leaves that packet as it was,
/// so the attempt stays. Whether a state was recorded.
pub(super) fn record_screening_controlled(
    session: &lk_vault::MutationSession,
    dirs: &lk_core::config::VaultDirs,
    pages: &[lk_graph::scan::ScannedPage],
    output: lk_graph::audit::selection::ScreeningOutput,
    limits: lk_graph::audit::selection::ScreeningLimits,
    read: &lk_vault::ReadControl,
) -> Result<bool, lk_graph::GraphError> {
    let root = session.root();
    let path = match &output {
        lk_graph::audit::selection::ScreeningOutput::Record { path, .. }
        | lk_graph::audit::selection::ScreeningOutput::Refresh { path, .. } => path.clone(),
    };
    lk_graph::audit::selection::record_with_guard(
        session,
        dirs,
        pages,
        output,
        limits,
        |mutation, answered| {
            if answered {
                super::work::preparation::plan_retire(
                    root,
                    &super::work::preparation::Key::AuditScreening { path },
                    mutation,
                )
                .map_err(into_graph_error)?;
            }
            Ok(())
        },
        read,
    )
}

pub(super) const MAX_DEFERRED_DETAILS: usize = 100;

#[derive(Clone, Serialize)]
pub(super) struct DeferredAudit {
    pub kind: AuditSubjectKind,
    pub path: String,
    pub file_revision: String,
    pub input_revision: String,
    pub reasons: Vec<String>,
}

pub(super) struct InputAvailability {
    root: PathBuf,
    readiness: InputReadiness,
    deferred: Vec<DeferredAudit>,
    deferred_count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CandidateReadiness {
    Ready,
    OutstandingWork,
    Blocked,
}

impl InputAvailability {
    pub fn load(root: &Path) -> miette::Result<Self> {
        Self::load_controlled(root, &lk_vault::ReadControl::default())
    }

    pub fn load_controlled(root: &Path, read: &lk_vault::ReadControl) -> miette::Result<Self> {
        Ok(Self {
            root: root.to_path_buf(),
            readiness: InputReadiness::load_controlled(root, read)?,
            deferred: Vec::new(),
            deferred_count: 0,
        })
    }

    pub fn check(&mut self, candidate: &AuditCandidate) -> Result<bool, lk_graph::GraphError> {
        Ok(self.check_readiness(candidate)? == CandidateReadiness::Ready)
    }

    pub fn check_readiness(
        &mut self,
        candidate: &AuditCandidate,
    ) -> Result<CandidateReadiness, lk_graph::GraphError> {
        let captured = self.readiness.unfinished(&self.root, candidate);
        self.readiness
            .read_control()
            .check()
            .map_err(lk_graph::GraphError::from)?;
        let (state, reasons) = match captured {
            Ok(reasons) if reasons.is_empty() => return Ok(CandidateReadiness::Ready),
            Ok(reasons) => {
                let state = if reasons.values().all(|issue| issue.is_outstanding_work()) {
                    CandidateReadiness::OutstandingWork
                } else {
                    CandidateReadiness::Blocked
                };
                (state, reasons.into_keys().collect())
            }
            // A page its inputs read was removed after it was derived: this subject waits for a
            // later plan, and its peers stay available.
            Err(error) if error.downcast_ref::<super::work::SourceChanged>().is_some() => {
                (CandidateReadiness::Blocked, vec![error.to_string()])
            }
            Err(error) => return Err(lk_graph::GraphError::Io(error.to_string())),
        };
        self.defer(candidate, reasons);
        Ok(state)
    }

    pub fn defer(&mut self, candidate: &AuditCandidate, reasons: Vec<String>) -> bool {
        self.deferred_count += 1;
        if self.deferred.len() < MAX_DEFERRED_DETAILS {
            self.deferred.push(DeferredAudit {
                kind: candidate.kind,
                path: candidate.path.clone(),
                file_revision: candidate.file_revision.clone(),
                input_revision: candidate.input_revision.clone(),
                reasons,
            });
        }
        false
    }

    #[cfg(unix)]
    pub fn require_ready(&mut self, candidate: &AuditCandidate) -> miette::Result<()> {
        self.readiness.require_ready(&self.root, candidate)
    }

    #[cfg(unix)]
    pub fn guard(&self, mutation: &mut lk_vault::MutationPlan) -> miette::Result<()> {
        self.readiness.guard(&self.root, mutation)
    }

    pub fn deferred(&self) -> &[DeferredAudit] {
        &self.deferred
    }

    pub fn deferred_count(&self) -> usize {
        self.deferred_count
    }
}

#[derive(Serialize)]
pub(super) struct ReadyAuditPlan {
    #[serde(flatten)]
    plan: AuditPlan,
    readiness: AuditReadiness,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum ReadinessScope {
    Encountered,
    Selection,
}

#[derive(Serialize)]
struct AuditReadiness {
    scope: ReadinessScope,
    ready: Vec<ReadyAudit>,
    deferred: Vec<DeferredAudit>,
    deferred_count: usize,
}

#[derive(Serialize)]
struct ReadyAudit {
    kind: AuditSubjectKind,
    path: String,
    file_revision: String,
    input_revision: String,
}

impl From<&AuditCandidate> for ReadyAudit {
    fn from(candidate: &AuditCandidate) -> Self {
        Self {
            kind: candidate.kind,
            path: candidate.path.clone(),
            file_revision: candidate.file_revision.clone(),
            input_revision: candidate.input_revision.clone(),
        }
    }
}

pub(super) fn plan_ready(
    root: &Path,
    config: &lk_core::config::Config,
    pages: &[lk_graph::scan::ScannedPage],
    limit: usize,
    paths: &[String],
) -> miette::Result<ReadyAuditPlan> {
    let mut availability = InputAvailability::load(root)?;
    let mut ready = Vec::new();
    let plan = if paths.is_empty() {
        let plan = lk_graph::audit::plan_available_partitioned(
            root,
            &config.vault.dirs,
            lk_graph::audit::AuditCorpus::from(&config.graph.audit),
            pages,
            limit,
            config.graph.audit.max_input_bytes,
            &mut |candidate| availability.check(candidate),
        )
        .map_err(|error| miette::miette!("{error}"))?;
        ready.extend(plan.candidates.iter().map(ReadyAudit::from));
        plan
    } else {
        let plan = lk_graph::audit::plan_selected_partitioned(
            root,
            &config.vault.dirs,
            lk_graph::audit::AuditCorpus::from(&config.graph.audit),
            pages,
            limit,
            paths,
            config.graph.audit.max_input_bytes,
        )
        .map_err(|error| miette::miette!("{error}"))?;
        for candidate in &plan.candidates {
            if availability
                .check(candidate)
                .map_err(|error| miette::miette!("{error}"))?
            {
                ready.push(ReadyAudit::from(candidate));
            }
        }
        plan
    };
    Ok(ReadyAuditPlan {
        plan,
        readiness: AuditReadiness {
            scope: if paths.is_empty() {
                ReadinessScope::Encountered
            } else {
                ReadinessScope::Selection
            },
            ready,
            deferred: availability.deferred().to_vec(),
            deferred_count: availability.deferred_count(),
        },
    })
}

#[cfg(test)]
mod carried_error_tests {
    use super::CarriedError;

    #[test]
    fn a_callback_error_keeps_its_type_through_a_graph_call() {
        let mut carried = CarriedError::default();
        let placeholder = carried.carry(miette::Report::new(
            crate::commands::work::SourceChanged::new("wiki/concepts/a.md was removed"),
        ));
        let restored = carried.restore(placeholder);
        assert!(
            restored
                .downcast_ref::<crate::commands::work::SourceChanged>()
                .is_some()
        );
        let mut carried = CarriedError::default();
        let graph = carried.carry(crate::commands::typed_error(
            lk_graph::GraphError::AuditSubjectRemoved("wiki/concepts/a.md".into()),
        ));
        assert!(matches!(
            graph,
            lk_graph::GraphError::AuditSubjectRemoved(_)
        ));
        let mut carried = CarriedError::default();
        carried.carry(miette::miette!("first"));
        let unrelated = carried.restore(lk_graph::GraphError::Io("first".into()));
        assert_eq!(
            unrelated.to_string(),
            "I/O error: first",
            "an error that only reads like the carried one is not it"
        );
        let mut first = CarriedError::default();
        let mut second = CarriedError::default();
        let foreign = second.carry(miette::Report::new(
            crate::commands::work::SourceChanged::new("wiki/concepts/b.md was removed"),
        ));
        first.carry(miette::Report::new(
            crate::commands::work::SourceChanged::new("wiki/concepts/b.md was removed"),
        ));
        assert!(
            first
                .restore(foreign)
                .downcast_ref::<lk_graph::GraphError>()
                .is_some(),
            "another carrier's placeholder is not this carrier's error"
        );
    }
}
