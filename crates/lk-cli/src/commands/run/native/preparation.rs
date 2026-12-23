use super::*;
use crate::commands::execution::preparation::Outcome;
use crate::commands::work::preparation::{Binding, Disposition};
use crate::commands::work::state::RequestHold;

pub(super) struct DiscoverySubject {
    path: String,
    revision: String,
}

/// The page at `path`, or none once a writer removed it.
fn read_present(
    root: &Path,
    path: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Option<String>> {
    let absolute = lk_vault::page_path(root, Path::new(path)).map_err(typed_error)?;
    match read.read_to_string(&absolute) {
        Ok(raw) => Ok(Some(raw)),
        Err(lk_vault::VaultError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(typed_error(error)),
    }
}

impl DiscoverySubject {
    fn load(root: &Path, path: &str, read: &lk_vault::ReadControl) -> miette::Result<Self> {
        let raw = read_present(root, path, read)?.ok_or_else(|| {
            miette::Report::new(crate::commands::work::SourceChanged::new(format!(
                "{path} was removed after its discovery was planned"
            )))
        })?;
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
        let raw = read_present(root, &self.path, read)?;
        Ok(raw.filter(|raw| lk_core::concept::file_revision(raw) == self.revision))
    }

    fn is_current(&self, root: &Path, read: &lk_vault::ReadControl) -> miette::Result<bool> {
        Ok(self.read_current(root, read)?.is_some())
    }

    /// How the subject's discovery request stands, for its extraction `task` or its audit, with
    /// the bytes it reads while it is open.
    fn load_standing(
        &self,
        root: &Path,
        task: Option<&lk_queue::QueueTask>,
        read: &lk_vault::ReadControl,
    ) -> miette::Result<Standing<String>> {
        let Some(raw) = self.read_current(root, read)? else {
            return Ok(Standing::Changed);
        };
        let is_answered = match task {
            Some(task) => {
                match crate::commands::queue::current_task_controlled(root, &task.task_id, read) {
                    Ok(_) => {}
                    Err(error) if is_work_input_changed(&error) => return Ok(Standing::Changed),
                    Err(error) => return Err(error),
                }
                crate::commands::work::has_current_discovery(root, task)?
            }
            None => lk_graph::audit::has_current_discovery(root, &self.path, &raw, read)
                .map_err(typed_error)?,
        };
        Ok(if is_answered {
            Standing::Answered
        } else {
            Standing::Open(raw)
        })
    }

    pub(super) fn standing(
        &self,
        root: &Path,
        task: Option<&lk_queue::QueueTask>,
        read: &lk_vault::ReadControl,
    ) -> miette::Result<Standing> {
        self.load_standing(root, task, read)
            .map(|standing| standing.without_capture())
    }
}

/// What a discovery step reports of its subjects: what it recorded, else what it holds, else what
/// another writer settled.
fn discovery_outcome(subjects: &[WorkOutcome]) -> WorkOutcome {
    [
        WorkOutcome::Recorded,
        WorkOutcome::NeedsAction,
        WorkOutcome::Failed,
        WorkOutcome::InputsChanged,
    ]
    .into_iter()
    .find(|outcome| subjects.contains(outcome))
    .unwrap_or(WorkOutcome::AlreadyComplete)
}

/// The reason `binding` holds its request, read while the session that recorded the attempt
/// still keeps every other writer from settling it.
fn recorded_hold(root: &Path, binding: &Binding) -> miette::Result<String> {
    binding
        .held(root)?
        .ok_or_else(|| miette::miette!("recorded preparation attempt does not hold its request"))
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

    /// Holds `candidate`'s screening request for the reason its reply or host gave, unless another
    /// writer recorded the packet, whose decisions are kept, or changed it. A held or changed
    /// subject is deferred. Returns whether the run goes on.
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
        let Some((session, _)) = self.recording_session("audit screening attempt").await else {
            return false;
        };
        let recorded = (|| -> miette::Result<RequestHold> {
            let Some(current) = self.load_audit_candidate(path)? else {
                return Ok(RequestHold::Changed);
            };
            let mut plan = binding.plan_record(session.root(), disposition.clone())?;
            match lk_graph::audit::selection::guard_packet(
                session.root(),
                &self.config.vault.dirs,
                &current,
                request,
                &mut plan,
                self.supervisor.read_control(),
            )
            .map_err(typed_error)
            {
                Ok(lk_graph::audit::selection::PacketStatus::Unrecorded) => {}
                Ok(lk_graph::audit::selection::PacketStatus::Recorded) => {
                    return Ok(RequestHold::Answered);
                }
                Ok(lk_graph::audit::selection::PacketStatus::Changed) => {
                    return Ok(RequestHold::Changed);
                }
                Err(error) if crate::commands::drift::is_input_drift(&error) => {
                    return Ok(RequestHold::Changed);
                }
                Err(error) => return Err(error),
            }
            self.supervisor
                .read_control()
                .check()
                .map_err(typed_error)?;
            session.apply(plan).map_err(typed_error)?;
            Ok(RequestHold::Held(disposition.reason()))
        })();
        drop(session);
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        match recorded {
            Ok(RequestHold::Held(reason)) => {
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
            Ok(RequestHold::Answered) => {
                metrics.outcome = WorkOutcome::AlreadyComplete;
                true
            }
            Ok(RequestHold::Changed) => {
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
        let mut input = subject.input(0);
        for key in ["focus", "source_type", "concept_policy"] {
            if let Some(value) = task.input.get(key) {
                input[key] = value.clone();
            }
        }
        execution::preparation::discovery_batch(
            &[input],
            execution::preparation::DiscoveryKind::Extraction,
            self.config
                .execution
                .effective_work()
                .expect("validated work policy")
                .max_input_bytes,
            self.discovery_allowance(),
        )
    }

    /// The response allowance every discovery request is asked under.
    fn discovery_allowance(&self) -> usize {
        self.config
            .execution
            .effective_work()
            .expect("validated work policy")
            .max_result_bytes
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
        if let Some(reason) = crate::commands::work::discovery_recovery_damage(&self.root, task)? {
            return Ok(Some(reason));
        }
        Binding::extraction_discovery(task, &subject.revision, self.discovery_allowance())?
            .held(&self.root)
    }

    /// Holds `subject`'s discovery request for the reason its reply or host gave, unless another
    /// writer recorded its discovery or changed it meanwhile, even after a peer's hold of the
    /// same reply failed. Returns the subject's outcome, or none when the run stops.
    async fn hold_discovery(
        &mut self,
        subject: &DiscoverySubject,
        binding: &Binding,
        task: Option<&lk_queue::QueueTask>,
        disposition: Disposition,
        metrics: &mut WorkStepMetrics,
    ) -> Option<WorkOutcome> {
        let started = Instant::now();
        let (session, _) = self
            .recording_session("discovery attempt recording")
            .await?;
        let recorded = (|| -> miette::Result<RequestHold> {
            let _queue = task
                .map(|_| {
                    crate::commands::queue::claim_writer(
                        &session.root().join(".lorekeeper/queue"),
                        false,
                    )
                })
                .transpose()?;
            let read = self.supervisor.read_control();
            let raw = match subject.load_standing(session.root(), task, read)? {
                Standing::Open(raw) => raw,
                Standing::Answered => return Ok(RequestHold::Answered),
                Standing::Changed => return Ok(RequestHold::Changed),
            };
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
            recorded_hold(session.root(), binding).map(RequestHold::Held)
        })();
        drop(session);
        metrics.revalidation_record_duration_ms = Some(
            metrics.revalidation_record_duration_ms.unwrap_or(0)
                + started.elapsed().as_millis() as u64,
        );
        match recorded {
            Ok(RequestHold::Held(reason)) => {
                let is_action = matches!(disposition, Disposition::NeedsAction { .. });
                self.result.work_telemetry.retained_progress.action_receipts +=
                    usize::from(is_action);
                if task.is_none() {
                    self.defer_audit_subject(&subject.path, reason.clone(), None);
                }
                self.deferred(
                    "discovery input held",
                    format!("{}: {reason}", subject.path),
                );
                Some(if is_action {
                    WorkOutcome::NeedsAction
                } else {
                    WorkOutcome::Failed
                })
            }
            Ok(RequestHold::Answered) => Some(WorkOutcome::AlreadyComplete),
            Ok(RequestHold::Changed) => {
                match task {
                    Some(_) => {
                        self.defer_for_drift("discovery input changed", &subject.path);
                    }
                    None => self.defer_discovery_drift(&subject.path),
                }
                Some(WorkOutcome::InputsChanged)
            }
            Err(error) if task.is_some() && is_work_input_changed(&error) => {
                self.defer_for_drift("discovery input changed", &subject.path);
                Some(WorkOutcome::InputsChanged)
            }
            Err(error) => {
                self.failure("discovery attempt recording", error);
                None
            }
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
        if !self.can_prepare_calls("extraction discovery preparation") {
            return false;
        }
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
        let schema = execution::preparation::discovery_schema(
            execution::preparation::DiscoveryKind::Extraction,
        );
        let binding = match Binding::extraction_discovery(
            task,
            &subject.revision,
            self.discovery_allowance(),
        ) {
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
        let pending = PendingRequest::ExtractionDiscovery {
            task,
            subject: &subject,
        };
        let response = self
            .request_result(&pending, &request, &schema, &mut metrics, Ok)
            .await;
        let outcome = match response {
            Some(ResultReply::HostUnavailable(reason)) => {
                self.record_work_step(metrics);
                self.defer_turn_for_host(&reason);
                return true;
            }
            Some(ResultReply::Settled(_)) => {
                self.record_work_step(metrics);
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
                        Ok(Outcome::NeedsAction(reason)) => Err(Disposition::needs_action(reason)),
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
                let held = self
                    .hold_discovery(&subject, &binding, Some(task), disposition, &mut metrics)
                    .await;
                if let Some(outcome) = held {
                    metrics.outcome = outcome;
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
        if !self.can_prepare_calls("audit discovery preparation") {
            return false;
        }
        let mut subjects = Vec::new();
        for path in paths {
            match DiscoverySubject::load(&self.root, path, self.supervisor.read_control()) {
                Ok(subject) => subjects.push(subject),
                Err(error) if crate::commands::drift::is_input_drift(&error) => {
                    self.defer_discovery_drift(path);
                }
                Err(error) => return self.failure("audit discovery input", error),
            }
        }
        let schema =
            execution::preparation::discovery_schema(execution::preparation::DiscoveryKind::Audit);
        let limit = self.discovery_allowance();
        let mut available = Vec::new();
        for subject in subjects {
            let binding = match Binding::audit_discovery(&subject.path, &subject.revision, limit) {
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
            // Every subject left this run's plans; replanning goes on with the rest.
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
            .map(|subject| Binding::audit_discovery(&subject.path, &subject.revision, limit))
            .collect::<miette::Result<Vec<_>>>();
        let bindings = match bindings {
            Ok(bindings) => bindings,
            Err(error) => return self.failure("audit discovery binding", error),
        };
        let mut metrics = WorkStepMetrics::new(WorkRole::Discovery);
        metrics.stages.push(ExecutionStage::Discovery);
        let response = self
            .request_result(
                &PendingRequest::AuditDiscovery(&subjects),
                &request,
                &schema,
                &mut metrics,
                Ok,
            )
            .await;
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
                                Err(Disposition::needs_action(reason))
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
            Some(ResultReply::Settled(standings)) => {
                self.record_work_step(metrics);
                for (subject, standing) in subjects.iter().zip(standings) {
                    if standing == Standing::Changed {
                        self.defer_discovery_drift(&subject.path);
                    }
                }
                return true;
            }
            None => {
                self.record_work_step(metrics);
                return false;
            }
        };
        // Every subject of the request either records its recipe or leaves this run's plans
        // (held, or changed while its host ran), so replanning goes on with the rest. A hold
        // that cannot be recorded stops the run after its peers' recipes are settled, wherever
        // the session they record in can recover a journal that failure left pending.
        let mut settled = Vec::new();
        let mut complete = Vec::new();
        let mut failed = false;
        for ((subject, binding), outcome) in subjects.into_iter().zip(bindings).zip(outcomes) {
            match outcome {
                Ok(queries) => complete.push((subject, queries)),
                Err(disposition) => {
                    let held = self
                        .hold_discovery(&subject, &binding, None, disposition, &mut metrics)
                        .await;
                    failed |= held.is_none();
                    settled.push(held.unwrap_or(WorkOutcome::Failed));
                }
            }
        }
        if complete.is_empty() {
            metrics.outcome = discovery_outcome(&settled);
            self.record_work_step(metrics);
            return !failed;
        }
        let started = Instant::now();
        let Some((session, _)) = self.recording_session("audit discovery recording").await else {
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
        for (subject, queries) in complete {
            match subject.is_current(session.root(), self.supervisor.read_control()) {
                Ok(true) => {}
                Ok(false) => {
                    self.defer_discovery_drift(&subject.path);
                    settled.push(WorkOutcome::InputsChanged);
                    continue;
                }
                Err(error) => {
                    self.record_work_step(metrics);
                    return self.failure("audit discovery input", error);
                }
            }
            let path = subject.path.clone();
            let output = lk_graph::audit::AuditDiscoveryRequest {
                path: subject.path,
                file_revision: subject.revision,
                queries,
            };
            let recorded = crate::commands::audit::record_discovery_controlled(
                &session,
                &self.config.vault.dirs,
                &pages,
                output,
                lk_graph::audit::DiscoveryWrite::IfMissing,
                self.supervisor.read_control(),
            )
            .map_err(typed_error);
            match recorded {
                // Counted as it is recorded, so a later subject's failure keeps the count.
                Ok(changed) => {
                    self.result
                        .work_telemetry
                        .retained_progress
                        .discovery_recipes += usize::from(changed);
                    settled.push(if changed {
                        WorkOutcome::Recorded
                    } else {
                        WorkOutcome::AlreadyComplete
                    });
                }
                Err(error) if crate::commands::drift::is_input_drift(&error) => {
                    self.defer_discovery_drift(&path);
                    settled.push(WorkOutcome::InputsChanged);
                }
                Err(error) => {
                    self.record_work_step(metrics);
                    return self.failure("audit discovery recording", error);
                }
            }
        }
        metrics.outcome = discovery_outcome(&settled);
        metrics.revalidation_record_duration_ms = Some(
            metrics.revalidation_record_duration_ms.unwrap_or(0)
                + started.elapsed().as_millis() as u64,
        );
        self.record_work_step(metrics);
        !failed
    }
}
