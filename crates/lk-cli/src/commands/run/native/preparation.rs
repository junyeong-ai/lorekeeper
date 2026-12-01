use super::*;
use crate::commands::execution::preparation::Outcome;
use crate::commands::work::preparation::{Binding, Disposition};

struct DiscoverySubject {
    path: String,
    revision: String,
}

impl DiscoverySubject {
    fn load(root: &Path, path: &str, read: &lk_vault::ReadControl) -> miette::Result<Self> {
        let absolute = lk_vault::page_path(root, Path::new(path)).map_err(typed_error)?;
        let raw = read.read_to_string(&absolute).map_err(typed_error)?;
        Ok(Self {
            path: path.into(),
            revision: lk_core::concept::file_revision(&raw),
        })
    }

    fn input(&self, index: usize) -> serde_json::Value {
        serde_json::json!({"subject_ref":format!("s{index}"),"path":self.path,"file_revision":self.revision})
    }

    /// The subject's bytes while it still reads as it was loaded; none once a writer changed
    /// or removed it.
    fn read_current(
        &self,
        root: &Path,
        read: &lk_vault::ReadControl,
    ) -> miette::Result<Option<String>> {
        let absolute = lk_vault::page_path(root, Path::new(&self.path)).map_err(typed_error)?;
        match read.read_to_string(&absolute) {
            Ok(raw) => Ok((lk_core::concept::file_revision(&raw) == self.revision).then_some(raw)),
            Err(lk_vault::VaultError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(typed_error(error)),
        }
    }

    fn is_current(&self, root: &Path, read: &lk_vault::ReadControl) -> miette::Result<bool> {
        Ok(self.read_current(root, read)?.is_some())
    }
}

/// The reason `binding` holds its request, read while the session that recorded the attempt
/// still keeps every other writer from settling it.
fn recorded_hold(root: &Path, binding: &Binding) -> miette::Result<String> {
    binding
        .held(root)?
        .ok_or_else(|| miette::miette!("recorded preparation attempt does not hold its request"))
}

/// What became of a discovery request its host did not answer.
enum DiscoveryHold {
    Held(String),
    /// Another writer recorded the subject's discovery while the host ran: it is kept.
    Answered,
    Changed,
}

impl Runner<'_> {
    pub(super) fn invalid_preparation_response(
        &self,
        response: &serde_json::Value,
        metrics: &WorkStepMetrics,
    ) -> Disposition {
        Disposition::invocation_failed(self.invalid_response(response, metrics))
    }

    /// The answered but unusable `response` the step `metrics` measures, as the failure its hold
    /// records: no later answer of its host releases it, only an explicit retry.
    pub(in crate::commands::run) fn invalid_response(
        &self,
        response: &serde_json::Value,
        metrics: &WorkStepMetrics,
    ) -> crate::commands::work::state::InvocationFailure {
        let bytes = serde_json::to_vec(response).expect("decoded response serializes");
        crate::commands::work::state::InvocationFailure::InvalidResponse {
            engine: self.agent_profile(metrics).engine(),
            revision: lk_core::rss_original::digest(&bytes),
            bytes: bytes.len(),
            host: metrics.host_end.clone(),
        }
    }

    /// Holds `candidate`'s screening request for the reason its reply or host gave, or discards
    /// that outcome once the packet changed. Either way the subject is deferred; returns whether
    /// the run continues with its peers.
    pub(super) async fn hold_audit_screening(
        &mut self,
        candidate: &lk_graph::audit::AuditCandidate,
        request: &lk_graph::audit::selection::ScreeningRequest,
        binding: &Binding,
        disposition: Disposition,
        metrics: &mut WorkStepMetrics,
    ) -> bool {
        let path = candidate.path.as_str();
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("audit screening attempt").await else {
            return false;
        };
        let recorded = (|| -> miette::Result<Option<String>> {
            let fresh = self.audit_plan(&[path.into()])?;
            let Some(current) = fresh.candidates.iter().find(|current| current.path == path) else {
                return Ok(None);
            };
            let mut plan = binding.plan_record(session.root(), disposition.clone())?;
            match lk_graph::audit::selection::guard_packet(
                session.root(),
                &self.config.vault.dirs,
                current,
                request,
                &mut plan,
                self.supervisor.read_control(),
            ) {
                Ok(lk_graph::audit::selection::PacketStatus::Unrecorded) => {}
                Ok(
                    lk_graph::audit::selection::PacketStatus::Recorded
                    | lk_graph::audit::selection::PacketStatus::Changed,
                )
                | Err(lk_graph::GraphError::AuditInputChanged(_)) => return Ok(None),
                Err(error) => return Err(typed_error(error)),
            }
            self.supervisor
                .read_control()
                .check()
                .map_err(typed_error)?;
            session.apply(plan).map_err(typed_error)?;
            recorded_hold(session.root(), binding).map(Some)
        })();
        drop(session);
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        match recorded {
            Ok(Some(reason)) => {
                metrics.outcome = if matches!(disposition, Disposition::NeedsAction { .. }) {
                    WorkOutcome::NeedsAction
                } else {
                    WorkOutcome::Failed
                };
                self.result.work_telemetry.retained_progress.action_receipts +=
                    usize::from(matches!(disposition, Disposition::NeedsAction { .. }));
                self.defer_audit_subject(path, reason.clone(), None);
                self.deferred("audit screening input held", reason);
                true
            }
            Ok(None) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.defer_audit_inputs(
                    candidate,
                    "the returned failure no longer names an unrecorded current packet".into(),
                );
                true
            }
            Err(error) => self.failure("audit screening attempt", error),
        }
    }

    fn extraction_discovery_request(
        &self,
        task: &lk_queue::QueueTask,
        subject: &DiscoverySubject,
    ) -> (usize, serde_json::Value) {
        let budget = self
            .config
            .execution
            .effective_work()
            .expect("validated work policy");
        let mut input = subject.input(0);
        for key in ["focus", "source_type", "concept_policy"] {
            if let Some(value) = task.input.get(key) {
                input[key] = value.clone();
            }
        }
        execution::preparation::discovery_batch(
            &[input],
            execution::preparation::DiscoveryKind::Extraction,
            budget.max_input_bytes,
            budget.max_result_bytes,
        )
    }

    pub(super) fn extraction_discovery_hold(
        &self,
        task: &lk_queue::QueueTask,
    ) -> miette::Result<Option<String>> {
        let subject = DiscoverySubject::load(
            &self.root,
            &task.target.vault_path,
            self.supervisor.read_control(),
        )?;
        if self.extraction_discovery_request(task, &subject).0 == 0 {
            return Ok(Some("complete extraction discovery request or its minimum response exceeds the configured byte allowance".into()));
        }
        Binding::extraction_discovery(
            task,
            &subject.revision,
            &serde_json::json!({}),
            &serde_json::json!({}),
        )?
        .held(&self.root)
    }

    /// Holds `subject`'s discovery request for the reason its reply or host gave, unless another
    /// writer recorded its discovery or changed it meanwhile. Returns whether the run goes on.
    async fn hold_discovery(
        &mut self,
        subject: &DiscoverySubject,
        binding: &Binding,
        task: Option<&lk_queue::QueueTask>,
        disposition: Disposition,
        metrics: &mut WorkStepMetrics,
    ) -> bool {
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("discovery attempt recording").await else {
            return false;
        };
        let recorded = (|| -> miette::Result<DiscoveryHold> {
            let _queue = task
                .map(|_| {
                    crate::commands::queue::claim_writer(
                        &session.root().join(".lorekeeper/queue"),
                        false,
                    )
                })
                .transpose()?;
            let read = self.supervisor.read_control();
            let Some(raw) = subject.read_current(session.root(), read)? else {
                return Ok(DiscoveryHold::Changed);
            };
            let is_answered = match task {
                Some(task) => crate::commands::work::has_current_discovery(session.root(), task)?,
                None => lk_graph::audit::has_current_discovery(
                    session.root(),
                    &subject.path,
                    &raw,
                    read,
                )
                .map_err(typed_error)?,
            };
            if is_answered {
                return Ok(DiscoveryHold::Answered);
            }
            let mut plan = binding.plan_record(session.root(), disposition.clone())?;
            plan.require(Path::new(&subject.path), raw, lk_vault::Pin::Editable);
            if let Some(task) = task {
                crate::commands::queue::guard_current_task(session.root(), task, &mut plan)?;
            }
            self.supervisor
                .read_control()
                .check()
                .map_err(typed_error)?;
            session.apply(plan).map_err(typed_error)?;
            recorded_hold(session.root(), binding).map(DiscoveryHold::Held)
        })();
        drop(session);
        metrics.revalidation_record_duration_ms = Some(
            metrics.revalidation_record_duration_ms.unwrap_or(0)
                + started.elapsed().as_millis() as u64,
        );
        match recorded {
            Ok(DiscoveryHold::Held(reason)) => {
                metrics.outcome = if matches!(disposition, Disposition::NeedsAction { .. }) {
                    WorkOutcome::NeedsAction
                } else {
                    WorkOutcome::Failed
                };
                self.result.work_telemetry.retained_progress.action_receipts +=
                    usize::from(matches!(disposition, Disposition::NeedsAction { .. }));
                if task.is_none() {
                    self.defer_audit_subject(&subject.path, reason.clone(), None);
                }
                self.deferred(
                    "discovery input held",
                    format!("{}: {reason}", subject.path),
                );
                true
            }
            Ok(DiscoveryHold::Answered) => {
                metrics.outcome = WorkOutcome::AlreadyComplete;
                true
            }
            Ok(DiscoveryHold::Changed) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                match task {
                    Some(_) => {
                        self.defer_for_drift("discovery input changed", &subject.path);
                    }
                    None => self.defer_discovery_drift(&subject.path),
                }
                true
            }
            Err(error) if task.is_some() && is_work_input_changed(&error) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.defer_for_drift("discovery input changed", &subject.path);
                true
            }
            Err(error) => self.failure("discovery attempt recording", error),
        }
    }

    /// An audit subject a writer changed or removed while its discovery ran leaves this run's
    /// plans like any late drift, so replanning goes on with its peers.
    fn defer_discovery_drift(&mut self, path: &str) {
        self.defer_audit_subject(
            path,
            "its input changed while it was discovered".into(),
            None,
        );
        self.defer_for_drift("audit discovery changed", path);
    }

    pub(super) async fn discover_extraction(&mut self, task: &lk_queue::QueueTask) -> bool {
        let subject = match DiscoverySubject::load(
            &self.root,
            &task.target.vault_path,
            self.supervisor.read_control(),
        ) {
            Ok(subject) => subject,
            Err(error) => return self.failure("extraction discovery input", error),
        };
        let (count, request) = self.extraction_discovery_request(task, &subject);
        if count == 0 {
            return self.deferred(
                "extraction discovery capacity",
                "complete request or its minimum response exceeds the configured byte allowance",
            );
        }
        let schema = execution::preparation::discovery_schema();
        let binding =
            match Binding::extraction_discovery(task, &subject.revision, &request, &schema) {
                Ok(binding) => binding,
                Err(error) => return self.failure("extraction discovery binding", error),
            };
        match binding.held(&self.root) {
            Ok(Some(reason)) => {
                self.deferred("extraction discovery held", reason);
                return false;
            }
            Ok(None) => {}
            Err(error) => return self.failure("extraction discovery hold", error),
        }
        let mut metrics = WorkStepMetrics::new(WorkRole::Discovery);
        metrics.stages.push(ExecutionStage::Discovery);
        let response = self.request_result(&request, &schema, &mut metrics).await;
        let outcome = match response {
            Some(ResultReply::HostUnavailable(reason)) => {
                self.record_work_step(metrics);
                self.defer_turn_for_host(&reason);
                return true;
            }
            Some(ResultReply::InvocationFailed(failure)) => {
                Err(Disposition::invocation_failed(failure))
            }
            Some(ResultReply::Complete(response)) => {
                match execution::preparation::discovery_outcomes(
                    response.clone(),
                    1,
                    execution::preparation::DiscoveryKind::Extraction,
                ) {
                    Ok(mut outcomes) => match outcomes.remove(0) {
                        Ok(Outcome::Complete(queries)) => Ok(queries),
                        Ok(Outcome::NeedsAction(reason)) => {
                            Err(Disposition::NeedsAction { reason })
                        }
                        Err(breach) => {
                            Err(self.invalid_preparation_response(&breach.reply, &metrics))
                        }
                    },
                    Err(_) => Err(self.invalid_preparation_response(&response, &metrics)),
                }
            }
            None => {
                self.record_work_step(metrics);
                return false;
            }
        };
        let queries = match outcome {
            Ok(queries) => queries,
            Err(disposition) => {
                if self
                    .hold_discovery(&subject, &binding, Some(task), disposition, &mut metrics)
                    .await
                {
                    self.replan_after_hold();
                }
                self.record_work_step(metrics);
                return false;
            }
        };
        let started = Instant::now();
        let Some((session, _)) = self
            .mutation_session("extraction discovery recording")
            .await
        else {
            self.record_work_step(metrics);
            return false;
        };
        match subject.is_current(session.root(), self.supervisor.read_control()) {
            Ok(true) => {}
            Ok(false) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.record_work_step(metrics);
                self.queue_replan = QueueReplan::Invalidate;
                return true;
            }
            Err(error) => {
                self.record_work_step(metrics);
                return self.failure("extraction discovery input", error);
            }
        }
        let recorded = crate::commands::work::record_native_discovery(
            &session,
            task,
            subject.revision,
            queries,
        );
        drop(session);
        match recorded {
            Ok(changed) => {
                metrics.outcome = if changed {
                    WorkOutcome::Recorded
                } else {
                    WorkOutcome::AlreadyComplete
                };
                metrics.revalidation_record_duration_ms =
                    Some(started.elapsed().as_millis() as u64);
                self.result
                    .work_telemetry
                    .retained_progress
                    .discovery_recipes += usize::from(changed);
                self.record_work_step(metrics);
                true
            }
            Err(error) if is_work_input_changed(&error) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.record_work_step(metrics);
                self.queue_replan = QueueReplan::Invalidate;
                true
            }
            Err(error) => {
                self.record_work_step(metrics);
                self.failure("extraction discovery recording", error)
            }
        }
    }

    pub(super) async fn discover_audit(&mut self, paths: &[String]) -> bool {
        let subjects = paths
            .iter()
            .map(|path| DiscoverySubject::load(&self.root, path, self.supervisor.read_control()))
            .collect::<miette::Result<Vec<_>>>();
        let subjects = match subjects {
            Ok(subjects) => subjects,
            Err(error) => return self.failure("audit discovery input", error),
        };
        let schema = execution::preparation::discovery_schema();
        let limit = self
            .config
            .execution
            .effective_work()
            .expect("validated work policy")
            .max_result_bytes;
        let mut available = Vec::new();
        for subject in subjects {
            let binding = match Binding::audit_discovery(
                &subject.path,
                &subject.revision,
                &serde_json::json!({}),
                &schema,
            ) {
                Ok(binding) => binding,
                Err(error) => return self.failure("audit discovery binding", error),
            };
            match binding.held(&self.root) {
                Ok(Some(reason)) => {
                    self.defer_audit_subject(&subject.path, reason.clone(), None);
                    self.deferred("audit discovery held", reason);
                }
                Ok(None) => available.push(subject),
                Err(error) => return self.failure("audit discovery hold", error),
            }
        }
        let mut subjects = available;
        if subjects.is_empty() {
            // Every subject was held and left this run's plans; replanning goes on with the rest.
            return true;
        }
        let inputs = subjects
            .iter()
            .enumerate()
            .map(|(index, subject)| subject.input(index))
            .collect::<Vec<_>>();
        let (count, request) = execution::preparation::discovery_batch(
            &inputs,
            execution::preparation::DiscoveryKind::Audit,
            self.config
                .execution
                .effective_work()
                .expect("validated work policy")
                .max_input_bytes,
            limit,
        );
        if count == 0 {
            let reason = "one complete discovery subject or its minimum response exceeds the configured byte allowance".to_string();
            self.defer_audit_subject(&subjects[0].path, reason.clone(), None);
            self.deferred(
                "audit discovery capacity",
                format!("{}: {reason}", subjects[0].path),
            );
            return true;
        }
        subjects.truncate(count);
        let bindings = subjects
            .iter()
            .map(|subject| {
                Binding::audit_discovery(&subject.path, &subject.revision, &request, &schema)
            })
            .collect::<miette::Result<Vec<_>>>();
        let bindings = match bindings {
            Ok(bindings) => bindings,
            Err(error) => return self.failure("audit discovery binding", error),
        };
        let mut metrics = WorkStepMetrics::new(WorkRole::Discovery);
        metrics.stages.push(ExecutionStage::Discovery);
        let response = self.request_result(&request, &schema, &mut metrics).await;
        let outcomes = match response {
            Some(ResultReply::Complete(response)) => {
                match execution::preparation::discovery_outcomes(
                    response.clone(),
                    subjects.len(),
                    execution::preparation::DiscoveryKind::Audit,
                ) {
                    // A subject whose own reply breaks the contract holds only that subject.
                    Ok(outcomes) => outcomes
                        .into_iter()
                        .map(|outcome| match outcome {
                            Ok(Outcome::Complete(queries)) => Ok(queries),
                            Ok(Outcome::NeedsAction(reason)) => {
                                Err(Disposition::NeedsAction { reason })
                            }
                            Err(breach) => {
                                Err(self.invalid_preparation_response(&breach.reply, &metrics))
                            }
                        })
                        .collect::<Vec<_>>(),
                    Err(_) => {
                        let disposition = self.invalid_preparation_response(&response, &metrics);
                        subjects.iter().map(|_| Err(disposition.clone())).collect()
                    }
                }
            }
            Some(ResultReply::InvocationFailed(failure)) => subjects
                .iter()
                .map(|_| Err(Disposition::invocation_failed(failure.clone())))
                .collect(),
            Some(ResultReply::HostUnavailable(reason)) => {
                self.record_work_step(metrics);
                self.defer_audit_for_host(
                    subjects.iter().map(|subject| subject.path.as_str()),
                    &reason,
                );
                return true;
            }
            None => {
                self.record_work_step(metrics);
                return false;
            }
        };
        // Every subject of the request either records its recipe or leaves this run's plans
        // (held, or changed while its host ran), so replanning goes on with the rest.
        let mut complete = Vec::new();
        for ((subject, binding), outcome) in subjects.into_iter().zip(bindings).zip(outcomes) {
            match outcome {
                Ok(queries) => complete.push((subject, queries)),
                Err(disposition) => {
                    self.hold_discovery(&subject, &binding, None, disposition, &mut metrics)
                        .await;
                    if self.result.is_halted() || self.result.cancelled {
                        self.record_work_step(metrics);
                        return false;
                    }
                }
            }
        }
        if complete.is_empty() {
            self.record_work_step(metrics);
            return true;
        }
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("audit discovery recording").await else {
            self.record_work_step(metrics);
            return false;
        };
        let pages = match lk_graph::scan::scan_vault_controlled(
            session.root(),
            self.config.graph.scope.follow_links,
            self.supervisor.read_control(),
        ) {
            Ok(pages) => pages,
            Err(error) => {
                self.record_work_step(metrics);
                return self.failure("audit discovery recording", typed_error(error));
            }
        };
        let (mut recorded, mut standing) = (0, 0);
        for (subject, queries) in complete {
            match subject.is_current(session.root(), self.supervisor.read_control()) {
                Ok(true) => {}
                Ok(false) => {
                    self.defer_discovery_drift(&subject.path);
                    continue;
                }
                Err(error) => {
                    self.record_work_step(metrics);
                    return self.failure("audit discovery input", error);
                }
            }
            let output = lk_graph::audit::AuditDiscoveryRequest {
                path: subject.path,
                file_revision: subject.revision,
                queries,
            };
            match crate::commands::audit::record_discovery_controlled(
                &session,
                &self.config.vault.dirs,
                &pages,
                output,
                lk_graph::audit::DiscoveryWrite::IfMissing,
                self.supervisor.read_control(),
            ) {
                // Counted as it is recorded, so a later subject's failure keeps the count.
                Ok(changed) => {
                    recorded += usize::from(changed);
                    standing += usize::from(!changed);
                    self.result
                        .work_telemetry
                        .retained_progress
                        .discovery_recipes += usize::from(changed);
                }
                Err(error) => {
                    self.record_work_step(metrics);
                    return self.failure("audit discovery recording", typed_error(error));
                }
            }
        }
        metrics.outcome = match (recorded, standing) {
            // A held peer's outcome stands while no recipe was recorded or kept.
            (0, 0) if !matches!(metrics.outcome, WorkOutcome::Unsettled) => metrics.outcome,
            (0, 0) => WorkOutcome::InputsChanged,
            (0, _) => WorkOutcome::AlreadyComplete,
            _ => WorkOutcome::Recorded,
        };
        metrics.revalidation_record_duration_ms = Some(
            metrics.revalidation_record_duration_ms.unwrap_or(0)
                + started.elapsed().as_millis() as u64,
        );
        self.record_work_step(metrics);
        true
    }
}
