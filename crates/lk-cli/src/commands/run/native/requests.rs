use super::preparation::DiscoverySubject;
use super::*;
use crate::commands::drift::is_input_drift;
use crate::commands::work::audit::WholeSubject;

/// A prepared request, by the parts of it another writer may settle before its call is reserved
/// or while its host runs.
pub(super) enum PendingRequest<'a> {
    Evidence(&'a serde_json::Value),
    Result {
        id: &'a str,
        result: &'a crate::commands::work::ResultFinalization,
    },
    Section {
        id: &'a str,
        section: &'a crate::commands::work::SectionFinalization,
    },
    WholeSection(&'a crate::commands::work::section::Section),
    /// One part per selected task.
    Selected(&'a [serde_json::Value]),
    ExtractionDiscovery {
        task: &'a lk_queue::QueueTask,
        subject: &'a DiscoverySubject,
    },
    /// One part per subject.
    AuditDiscovery(&'a [DiscoverySubject]),
    AuditScreening(&'a lk_graph::audit::selection::ScreeningRequest),
    /// One part per subject, each captured from the candidate at its place.
    Assessments {
        originals: &'a [lk_graph::audit::AuditCandidate],
        subjects: &'a [WholeSubject],
    },
}

/// What a step whose request was not sent for how its parts stand reports.
pub(super) fn unsent_outcome(standings: &[Standing]) -> WorkOutcome {
    if standings
        .iter()
        .all(|standing| *standing == Standing::Answered)
    {
        WorkOutcome::AlreadyComplete
    } else {
        WorkOutcome::Unsent
    }
}

impl Runner<'_> {
    /// How each of these evidence requests stands (`work::inspection_standings`). Reading their
    /// Works again counts as the run's evidence revalidation, as it does before a reply is
    /// recorded.
    pub(super) fn evidence_standings<'r>(
        &mut self,
        session: &lk_vault::MutationSession,
        requests: impl Iterator<Item = (&'r str, &'r serde_json::Value)>,
    ) -> miette::Result<Vec<Standing>> {
        let started = std::time::Instant::now();
        let standings = crate::commands::work::inspection_standings(
            session,
            &self.config,
            &self.config_revision,
            requests,
            self.supervisor.read_control(),
        );
        self.result.work_telemetry.evidence_revalidation_duration_ms +=
            started.elapsed().as_millis() as u64;
        standings
    }

    /// How each part of `request` stands under `session`: the judgment that reserves its call,
    /// records its reply and holds its failure.
    pub(super) fn standings(
        &mut self,
        session: &lk_vault::MutationSession,
        request: &PendingRequest<'_>,
    ) -> miette::Result<Vec<Standing>> {
        use crate::commands::work;
        let (config, revision) = (&self.config, self.config_revision.as_str());
        let read = self.supervisor.read_control();
        match request {
            PendingRequest::Evidence(request) => {
                let id = request["work_id"].as_str().expect("prepared work identity");
                self.evidence_standings(session, std::iter::once((id, *request)))
            }
            PendingRequest::Result { id, result } => {
                work::result_standing(session, config, revision, id, result, read)
                    .map(|standing| vec![standing])
            }
            PendingRequest::Section { id, section } => {
                work::section_standing(session, config, revision, id, section, read)
                    .map(|standing| vec![standing])
            }
            PendingRequest::WholeSection(section) => {
                work::section::standing(session, config, revision, section)
                    .map(|standing| vec![standing])
            }
            PendingRequest::Selected(inputs) => inputs
                .iter()
                .map(|input| {
                    work::generation::selected_standing(session, config, revision, input, read)
                })
                .collect(),
            PendingRequest::ExtractionDiscovery { task, subject } => {
                Ok(vec![subject.standing(session.root(), Some(task), read)?])
            }
            PendingRequest::AuditDiscovery(subjects) => subjects
                .iter()
                .map(|subject| subject.standing(session.root(), None, read))
                .collect(),
            PendingRequest::AuditScreening(packet) => Ok(vec![self.packet_standing(packet)?]),
            PendingRequest::Assessments {
                originals,
                subjects,
            } => Ok(self
                .assessment_standings(originals, subjects)?
                .iter()
                .map(Standing::without_capture)
                .collect()),
        }
    }

    /// The audit subject at `path` as it reads now, or none once it left the vault or an input it
    /// reads changed beneath the read.
    pub(super) fn load_audit_candidate(
        &self,
        path: &str,
    ) -> miette::Result<Option<lk_graph::audit::AuditCandidate>> {
        let read = self.supervisor.read_control();
        let loaded = lk_graph::scan::scan_vault_controlled(
            &self.root,
            self.config.graph.scope.follow_links,
            read,
        )
        .and_then(|pages| {
            lk_graph::audit::load_selected_inputs_controlled(
                &self.root,
                &self.config.vault.dirs,
                &pages,
                &[path.to_owned()],
                read,
            )
        })
        .map_err(typed_error);
        match loaded {
            Ok(mut candidates) => Ok(candidates.pop()),
            Err(error) if is_input_drift(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// How the screening `packet` stands by its subject's screening records
    /// (`selection::recorded_packet_status`).
    pub(super) fn packet_standing(
        &self,
        packet: &lk_graph::audit::selection::ScreeningRequest,
    ) -> miette::Result<Standing> {
        use lk_graph::audit::selection::PacketStatus;
        let status = lk_graph::audit::selection::recorded_packet_status(
            &self.root,
            packet,
            self.supervisor.read_control(),
        )
        .map_err(typed_error);
        match status {
            Ok(PacketStatus::Unrecorded) => Ok(Standing::Open(())),
            Ok(PacketStatus::Recorded) => Ok(Standing::Answered),
            Ok(PacketStatus::Changed) => Ok(Standing::Changed),
            Err(error) if is_input_drift(&error) => Ok(Standing::Changed),
            Err(error) => Err(error),
        }
    }

    /// Leaves a queue request to the writer that settled parts of it and plans the queue again.
    /// The target of a settled part spends its replan: one that changed is planned once more, and
    /// an answered one no more.
    pub(super) fn replan_settled(&mut self, standings: &[Standing]) -> WorkStep {
        let targets = self.finalization_targets();
        for (target, standing) in targets.iter().zip(standings) {
            if !standing.is_open()
                && !self
                    .finalization_replans
                    .try_spend(target, FINALIZATION_CHANGED_AGAIN)
            {
                self.defer_for_drift("finalization inputs unstable", target);
            }
        }
        self.replan_after_hold();
        WorkStep::Replan
    }

    /// Leaves a bounded finalizer's request to the writer that settled it: the completion that
    /// answered it is staged, and what it changed is prepared again.
    pub(super) async fn settle_finalizer(
        &mut self,
        id: &str,
        standings: &[Standing],
        metrics: &mut WorkStepMetrics,
    ) -> WorkStep {
        if standings == [Standing::Changed] {
            return self.work_inputs_changed(
                metrics.stages[0],
                miette::miette!(
                    "another writer changed what this request reads; it is prepared again"
                ),
            );
        }
        let Some((session, _)) = self.mutation_session("bounded work completion").await else {
            return WorkStep::Failed;
        };
        self.restage(&session, id, metrics)
    }

    /// Ends the call whose reply cannot be read as an answer to `request`: it halts the run while
    /// a part still needs that answer, and otherwise leaves the request to the writer that
    /// settled it.
    pub(super) async fn settle_unread_reply<T>(
        &mut self,
        request: &PendingRequest<'_>,
        error: miette::Report,
        metrics: &mut WorkStepMetrics,
    ) -> Option<ResultReply<T>> {
        let started = Instant::now();
        let (session, _) = self.mutation_session("native result response").await?;
        let standings = self.standings(&session, request);
        drop(session);
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        let error = match standings {
            Ok(standings) if !standings.iter().any(Standing::is_open) => {
                metrics.outcome = if standings.contains(&Standing::Answered) {
                    WorkOutcome::AlreadyComplete
                } else {
                    WorkOutcome::InputsChanged
                };
                return Some(ResultReply::Settled(standings));
            }
            Ok(_) => error,
            Err(error) => error,
        };
        self.failure("native result response", error);
        None
    }
}
