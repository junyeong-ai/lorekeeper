use super::*;

/// What a finalizer answers: queue tasks, or the assessment of an audit subject.
pub(super) enum FinalizerOwner {
    Tasks(Vec<lk_queue::QueueTask>),
    Subject(String),
}

impl FinalizerOwner {
    pub fn tasks(&self) -> &[lk_queue::QueueTask] {
        match self {
            Self::Tasks(tasks) => tasks,
            Self::Subject(_) => &[],
        }
    }

    /// The names the cursor of its stage rotates over.
    fn turns(&self) -> Vec<String> {
        match self {
            Self::Tasks(tasks) => targets(tasks),
            Self::Subject(subject) => vec![subject.clone()],
        }
    }
}

/// A finalizer ready to send: the call that ends in the publication of what it answers.
pub(super) struct FinalizerTurn {
    owner: FinalizerOwner,
    binding: Option<scheduler::TurnBinding>,
    request: FinalizerRequest,
    metrics: WorkStepMetrics,
}

impl FinalizerTurn {
    pub fn assessment(
        subject: String,
        request: FinalizerRequest,
        metrics: WorkStepMetrics,
    ) -> Self {
        Self {
            owner: FinalizerOwner::Subject(subject),
            binding: None,
            request,
            metrics,
        }
    }
}

pub(super) enum FinalizerRequest {
    WholeSection(Box<crate::commands::work::section::Section>),
    Section {
        id: String,
        section: Box<crate::commands::work::SectionFinalization>,
    },
    Result {
        id: String,
        result: Box<crate::commands::work::ResultFinalization>,
    },
    /// Tasks one call answers whole.
    Selected {
        inputs: Vec<serde_json::Value>,
        request: serde_json::Value,
    },
}

impl FinalizerRequest {
    fn pending(&self) -> PendingRequest<'_> {
        match self {
            Self::WholeSection(section) => PendingRequest::WholeSection(section),
            Self::Section { id, section } => PendingRequest::Section { id, section },
            Self::Result { id, result } => PendingRequest::Result { id, result },
            Self::Selected { inputs, .. } => PendingRequest::Selected(inputs),
        }
    }
}

/// What preparing a finalizer leaves to do: its call, or the step it settled without one.
pub(super) enum FinalizerPreparation {
    Call(FinalizerRequest, Box<WorkStepMetrics>),
    Settled(WorkStep),
}

/// A turn of a wave with its built call.
struct FinalizerCall {
    turn: FinalizerTurn,
    sent: execution::ChildRequest,
    output: FinalizerOutput,
}

enum FinalizerOutput {
    Observation(ObservationOutput),
    Result(execution::result::Output),
}

/// What became of a turn: another writer settled it before its call, or its call ended.
enum FinalizerReply {
    Settled(Vec<Standing>),
    Attempt(FinalizerOutput, execution::ChildAttempt),
}

/// How one finalizer of a wave ended.
pub(super) struct FinalizerEnd {
    pub owner: FinalizerOwner,
    /// Whether one call answered its tasks whole.
    pub is_whole_input: bool,
    pub step: WorkStep,
    /// Whether it staged a result, which a step that also deferred a task does not say.
    pub is_staged: bool,
}

#[derive(Default)]
pub(super) struct FinalizerWave {
    pub ends: Vec<FinalizerEnd>,
    /// A finalizer failed, or the run ends or plans again before the rest were sent.
    pub is_cut_short: bool,
}

fn targets(tasks: &[lk_queue::QueueTask]) -> Vec<String> {
    tasks
        .iter()
        .map(|task| task.target.vault_path.clone())
        .collect()
}

/// Whether a finalizer of `kind` can be in flight beside those of `wave`. An extraction may create
/// or rewrite any concept page, which another extraction resolves its names against and a
/// synthesis reads, so only dated sections are sent beside one.
pub(super) fn joins_wave(wave: &[lk_queue::TaskKind], kind: lk_queue::TaskKind) -> bool {
    use lk_queue::TaskKind::{ExtractConcepts, SynthesizeConcept};
    match kind {
        ExtractConcepts => !wave
            .iter()
            .any(|other| matches!(other, ExtractConcepts | SynthesizeConcept)),
        SynthesizeConcept => !wave.contains(&ExtractConcepts),
        _ => true,
    }
}

impl Runner<'_> {
    /// Sends one wave of queue finalizers, a call for each of `jobs`.
    pub(super) async fn finalizer_wave(
        &mut self,
        jobs: Vec<QueueDispatch>,
        bindings: Vec<Option<scheduler::TurnBinding>>,
        eligible: &scheduler::Candidates,
    ) -> FinalizerWave {
        let mut wave = FinalizerWave::default();
        let Some(turns) = self.prepare_finalizers(jobs, bindings, &mut wave).await else {
            wave.is_cut_short = true;
            return wave;
        };
        self.send_finalizers(turns, scheduler::Stage::Queue, eligible, &mut wave)
            .await;
        wave
    }

    /// Sends a call for each of `turns` and settles every returned peer before returning. Under
    /// the claim that reserves their calls, a request another writer settled leaves the wave and
    /// the open ones are reserved together. The cursor of `stage` passes, among `eligible`, the
    /// turns the wave sends.
    pub(super) async fn send_finalizers(
        &mut self,
        turns: Vec<FinalizerTurn>,
        stage: scheduler::Stage,
        eligible: &scheduler::Candidates,
        wave: &mut FinalizerWave,
    ) {
        let Some(calls) = self.build_finalizer_calls(turns, wave).await else {
            return;
        };
        let Some(calls) = self
            .reserve_finalizer_calls(calls, stage, eligible, wave)
            .await
        else {
            return;
        };
        let mut turns = Vec::with_capacity(calls.len());
        let mut requests = Vec::with_capacity(calls.len());
        for call in calls {
            turns.push((call.turn, call.output));
            requests.push(call.sent);
        }
        let attempts = self
            .supervisor
            .run_requests(requests, self.host_output)
            .await;
        if let Some(cancelled) = attempts
            .iter()
            .filter_map(|attempt| attempt.result.as_ref().ok())
            .find(|child| child.cancelled)
        {
            self.record(
                match stage {
                    scheduler::Stage::Queue => "queue finalizers",
                    scheduler::Stage::Audit => "audit assessments",
                },
                StageState::Cancelled,
                cancelled.detail.clone(),
            );
            for ((mut turn, _), attempt) in turns.into_iter().zip(attempts) {
                turn.metrics.agent_duration_ms = Some(attempt.duration_ms);
                self.result.semantic_duration_ms += attempt.duration_ms;
                turn.metrics.outcome = WorkOutcome::Cancelled;
                self.record_work_step(turn.metrics);
            }
            wave.is_cut_short = true;
            return;
        }
        for ((turn, output), attempt) in turns.into_iter().zip(attempts) {
            self.settle_finalizer_turn(turn, FinalizerReply::Attempt(output, attempt), wave)
                .await;
        }
    }

    /// Prepares the request of each job from its current inputs, or settles the job that needs no
    /// call. `None` ends the wave before any was prepared.
    async fn prepare_finalizers(
        &mut self,
        jobs: Vec<QueueDispatch>,
        bindings: Vec<Option<scheduler::TurnBinding>>,
        wave: &mut FinalizerWave,
    ) -> Option<Vec<FinalizerTurn>> {
        let (session, waited) = self.mutation_session("queue finalizer preparation").await?;
        if waited {
            self.refresh_queue_inputs(WRITER_WAITED);
            return None;
        }
        if !self.can_prepare_calls("queue finalizer preparation") {
            return None;
        }
        let mut turns = Vec::new();
        for (job, binding) in jobs.into_iter().zip(bindings) {
            let (tasks, prepared) = match job {
                QueueDispatch::Section { task } => {
                    self.reserved_targets = targets(std::slice::from_ref(&task));
                    let prepared = self.prepare_whole_section(&session, &task);
                    (vec![task], prepared)
                }
                QueueDispatch::Finalization { id, task } => {
                    self.reserved_targets = targets(std::slice::from_ref(&task));
                    let prepared = self.prepare_frontier_finalizer(&session, id, &task);
                    (vec![task], prepared)
                }
                QueueDispatch::RootFinalization { id, task } => {
                    self.reserved_targets = targets(std::slice::from_ref(&task));
                    let prepared = self.prepare_root_finalizer(&session, id, &task);
                    (vec![task], prepared)
                }
                QueueDispatch::WholeInput { tasks, inputs } => {
                    self.reserved_targets = targets(&tasks);
                    let prepared = self.prepare_selected(&tasks, inputs);
                    (tasks, prepared)
                }
                QueueDispatch::Discovery { .. }
                | QueueDispatch::Partitioned { .. }
                | QueueDispatch::Source { .. }
                | QueueDispatch::Screening { .. } => {
                    unreachable!("a finalizer wave holds only finalizers")
                }
            };
            match prepared {
                FinalizerPreparation::Call(request, metrics) => turns.push(FinalizerTurn {
                    owner: FinalizerOwner::Tasks(tasks),
                    binding,
                    request,
                    metrics: *metrics,
                }),
                FinalizerPreparation::Settled(step) => {
                    wave.is_cut_short |= matches!(step, WorkStep::Failed);
                    wave.ends.push(FinalizerEnd {
                        owner: FinalizerOwner::Tasks(tasks),
                        is_whole_input: false,
                        is_staged: matches!(step, WorkStep::Staged),
                        step,
                    });
                }
            }
        }
        Some(turns)
    }

    fn prepare_selected(
        &mut self,
        tasks: &[lk_queue::QueueTask],
        inputs: Vec<serde_json::Value>,
    ) -> FinalizerPreparation {
        let mut metrics = WorkStepMetrics::new(WorkRole::Finalizer);
        metrics.stages = tasks
            .iter()
            .map(|task| generation_stage(task.kind))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let started = Instant::now();
        match crate::commands::work::native::selected_request(&self.config, &inputs) {
            Ok(request) => {
                metrics.preparation_duration_ms = Some(started.elapsed().as_millis() as u64);
                FinalizerPreparation::Call(
                    FinalizerRequest::Selected { inputs, request },
                    Box::new(metrics),
                )
            }
            Err(error) => {
                self.failure("native selected request", error);
                FinalizerPreparation::Settled(WorkStep::Failed)
            }
        }
    }

    fn prepare_whole_section(
        &mut self,
        session: &lk_vault::MutationSession,
        task: &lk_queue::QueueTask,
    ) -> FinalizerPreparation {
        use crate::commands::work::section::Preparation;
        let mut metrics = WorkStepMetrics::new(WorkRole::Finalizer);
        let started = Instant::now();
        let prepared = crate::commands::work::section::prepare_controlled(
            session,
            &self.config,
            &self.config_revision,
            &task.task_id,
            self.supervisor.read_control(),
        );
        metrics.preparation_duration_ms = Some(started.elapsed().as_millis() as u64);
        let step = match prepared {
            Ok(Preparation::Ready(section)) => {
                return FinalizerPreparation::Call(
                    FinalizerRequest::WholeSection(section),
                    Box::new(metrics),
                );
            }
            Ok(Preparation::NeedsAction(reason)) => {
                metrics.outcome = WorkOutcome::NeedsAction;
                WorkStep::Deferred(reason)
            }
            Ok(Preparation::Capacity(reason)) => WorkStep::Deferred(reason),
            Err(error) if is_work_input_changed(&error) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.finalization_inputs_changed("whole-section inputs changed", error)
            }
            Err(error) => {
                self.failure("whole-section preparation", error);
                WorkStep::Failed
            }
        };
        self.record_work_step(metrics);
        FinalizerPreparation::Settled(step)
    }

    /// Prepares the finalizer of a Work from its admissible frontier.
    fn prepare_frontier_finalizer(
        &mut self,
        session: &lk_vault::MutationSession,
        id: String,
        task: &lk_queue::QueueTask,
    ) -> FinalizerPreparation {
        let metrics = bounded_metrics(&id, task);
        let started = Instant::now();
        match crate::commands::work::prepare_native_finalization(
            session,
            &self.config,
            &self.config_revision,
            &id,
            true,
            self.supervisor.read_control(),
        ) {
            Ok(checkpoint) => self.checkpoint_finalizer(session, id, metrics, checkpoint),
            Err(error) => self.refuse_bounded_finalizer(metrics, started, error),
        }
    }

    /// Prepares the finalizer of a Work whose root is complete. One another writer reopened is
    /// planned again.
    fn prepare_root_finalizer(
        &mut self,
        session: &lk_vault::MutationSession,
        id: String,
        task: &lk_queue::QueueTask,
    ) -> FinalizerPreparation {
        use crate::commands::work::NativeStep;
        let mut metrics = bounded_metrics(&id, task);
        let started = Instant::now();
        match crate::commands::work::prepare_native_step(
            session,
            &self.config,
            &self.config_revision,
            &id,
            None,
            self.supervisor.read_control(),
        ) {
            Ok(NativeStep::Finalization {
                root_node,
                checkpoint,
            }) => {
                metrics.node_id = Some(root_node);
                self.checkpoint_finalizer(session, id, metrics, checkpoint)
            }
            Ok(NativeStep::Inspection { .. }) => {
                self.queue_replan.refresh();
                FinalizerPreparation::Settled(WorkStep::Failed)
            }
            Err(error) => self.refuse_bounded_finalizer(metrics, started, error),
        }
    }

    fn refuse_bounded_finalizer(
        &mut self,
        mut metrics: WorkStepMetrics,
        started: Instant,
        error: miette::Report,
    ) -> FinalizerPreparation {
        metrics.preparation_duration_ms = Some(started.elapsed().as_millis() as u64);
        let changed = is_work_input_changed(&error);
        if changed {
            metrics.outcome = WorkOutcome::InputsChanged;
        }
        self.record_work_step(metrics);
        FinalizerPreparation::Settled(if changed {
            self.finalization_inputs_changed("bounded finalization inputs changed", error)
        } else if crate::commands::work::state::is_input_capacity(&error) {
            let reason = error.to_string();
            self.deferred("bounded work capacity", &reason);
            WorkStep::Deferred(reason)
        } else {
            self.failure("bounded work completion", error);
            WorkStep::Failed
        })
    }

    /// The call a finalization checkpoint still needs, or the step it settles without one.
    pub(super) fn checkpoint_finalizer(
        &mut self,
        session: &lk_vault::MutationSession,
        id: String,
        mut metrics: WorkStepMetrics,
        checkpoint: crate::commands::work::FinalizationCheckpoint,
    ) -> FinalizerPreparation {
        use crate::commands::work::{FinalizationPreparation, NativeFinalization};
        metrics.preparation_duration_ms = Some(checkpoint.preparation_duration_ms);
        metrics.verification_duration_ms = Some(checkpoint.verification_duration_ms);
        let step = match checkpoint.state {
            NativeFinalization::Ready(FinalizationPreparation::Result(result)) => {
                return FinalizerPreparation::Call(
                    FinalizerRequest::Result { id, result },
                    Box::new(metrics),
                );
            }
            NativeFinalization::Ready(FinalizationPreparation::Ready(section)) => {
                return FinalizerPreparation::Call(
                    FinalizerRequest::Section { id, section },
                    Box::new(metrics),
                );
            }
            NativeFinalization::Ready(FinalizationPreparation::Capacity {
                request_bytes,
                max_input_bytes,
            }) => {
                let reason = crate::commands::work::finalization_capacity_reason(
                    request_bytes,
                    max_input_bytes,
                );
                self.record(
                    "bounded section capacity",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                WorkStep::Deferred(reason)
            }
            NativeFinalization::Ready(FinalizationPreparation::NeedsAction(reason)) => {
                metrics.outcome = WorkOutcome::NeedsAction;
                self.record(
                    "bounded section action",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                WorkStep::Deferred(reason)
            }
            NativeFinalization::Finished => {
                metrics.outcome = WorkOutcome::Restaged;
                self.restage(session, &id, &mut metrics)
            }
            NativeFinalization::Replan => {
                self.queue_replan = QueueReplan::Invalidate;
                return FinalizerPreparation::Settled(WorkStep::Failed);
            }
        };
        self.record_work_step(metrics);
        FinalizerPreparation::Settled(step)
    }

    /// Builds the call of each turn on its host. A turn routed to a host this run tripped is
    /// deferred alone. `None` once no call is left to send.
    async fn build_finalizer_calls(
        &mut self,
        turns: Vec<FinalizerTurn>,
        wave: &mut FinalizerWave,
    ) -> Option<Vec<FinalizerCall>> {
        let mut calls = Vec::new();
        let mut pending = turns.into_iter();
        while let Some(mut turn) = pending.next() {
            self.reserved_targets = targets(turn.owner.tasks());
            let metrics = &mut turn.metrics;
            let built = match &turn.request {
                FinalizerRequest::WholeSection(section) => self
                    .prepare_observation_call(&section.request, metrics)
                    .await
                    .map(|(sent, output)| (sent, FinalizerOutput::Observation(output))),
                FinalizerRequest::Section { section, .. } => self
                    .prepare_result_call(
                        &section.request,
                        &execution::finalization::schema(&section.request),
                        metrics,
                    )
                    .await
                    .map(|(sent, output)| (sent, FinalizerOutput::Result(output))),
                FinalizerRequest::Result { result, .. } => self
                    .prepare_result_call(
                        &result.request,
                        &result.request["response_schema"],
                        metrics,
                    )
                    .await
                    .map(|(sent, output)| (sent, FinalizerOutput::Result(output))),
                FinalizerRequest::Selected { request, .. } => self
                    .prepare_result_call(request, &request["response_schema"], metrics)
                    .await
                    .map(|(sent, output)| (sent, FinalizerOutput::Result(output))),
            };
            match built {
                Ok((sent, output)) => calls.push(FinalizerCall { turn, sent, output }),
                Err(Uncalled::HostUnavailable(reason)) => {
                    self.record_work_step(turn.metrics);
                    let step = self.defer_turn_for_host(&reason);
                    wave.ends.push(FinalizerEnd {
                        owner: turn.owner,
                        is_whole_input: false,
                        is_staged: false,
                        step,
                    });
                }
                Err(Uncalled::Ended) => {
                    self.record_work_step(turn.metrics);
                    let unsent = calls.into_iter().map(|call| call.turn).chain(pending);
                    self.leave_finalizers(unsent, wave);
                    return None;
                }
            }
        }
        (!calls.is_empty()).then_some(calls)
    }

    /// Reserves the calls still open and the turns they take. `None` once none is left to send.
    async fn reserve_finalizer_calls(
        &mut self,
        mut calls: Vec<FinalizerCall>,
        stage: scheduler::Stage,
        eligible: &scheduler::Candidates,
        wave: &mut FinalizerWave,
    ) -> Option<Vec<FinalizerCall>> {
        fn turns(calls: Vec<FinalizerCall>) -> impl Iterator<Item = FinalizerTurn> {
            calls.into_iter().map(|call| call.turn)
        }
        if !self.admits_calls(calls.len()) {
            self.leave_finalizers(turns(calls), wave);
            return None;
        }
        let claim = match stage {
            scheduler::Stage::Queue => "queue scheduling",
            scheduler::Stage::Audit => "audit scheduling",
        };
        let Some((session, waited)) = self.mutation_session(claim).await else {
            self.leave_finalizers(turns(calls), wave);
            return None;
        };
        // An audit Work is revalidated against current inputs when its reply is recorded.
        if waited && stage == scheduler::Stage::Queue {
            self.refresh_queue_inputs(WRITER_WAITED);
            self.leave_finalizers(turns(calls), wave);
            return None;
        }
        // Preparing the hosts let another writer in.
        if calls
            .iter_mut()
            .any(|call| self.passes_probe_turn(&mut call.turn.metrics))
        {
            self.leave_finalizers(turns(calls), wave);
            return None;
        }
        let mut standings = Vec::with_capacity(calls.len());
        for call in &calls {
            match self.standings(&session, &call.turn.request.pending()) {
                Ok(standing) => standings.push(standing),
                Err(error) => {
                    self.failure("call admission", error);
                    self.leave_finalizers(turns(calls), wave);
                    return None;
                }
            }
        }
        let (open, settled): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .zip(standings)
            .partition(|(_, standings)| standings.iter().all(Standing::is_open));
        let open = open.into_iter().map(|(call, _)| call).collect::<Vec<_>>();
        if !open.is_empty() && !self.reserve_calls(open.len()) {
            self.leave_finalizers(
                open.into_iter()
                    .chain(settled.into_iter().map(|(call, _)| call))
                    .map(|call| call.turn),
                wave,
            );
            return None;
        }
        if !open.is_empty()
            && let Err(error) = self.pass_finalizer_turns(&session, &open, stage, eligible)
        {
            self.failure(claim, error);
            wave.is_cut_short = true;
            return None;
        }
        drop(session);
        for (mut call, standings) in settled {
            call.turn.metrics.outcome = unsent_outcome(&standings);
            self.settle_finalizer_turn(call.turn, FinalizerReply::Settled(standings), wave)
                .await;
        }
        if open.is_empty() {
            return None;
        }
        eprintln!(
            "{}",
            serde_json::json!({
                "type":"lore.finalizer-wave",
                "stage":match stage {
                    scheduler::Stage::Queue => "queue",
                    scheduler::Stage::Audit => "audit",
                },
                "request_count":open.len(),
                "max_parallel":self.config.execution.effective_work().map_or(1, |work| work.max_parallel),
                "elapsed_job_ms":self.started_at.elapsed().as_millis(),
            })
        );
        Some(open)
    }

    /// Passes the cursor over the turns of `calls` and charges the ones they continue or begin.
    fn pass_finalizer_turns(
        &mut self,
        session: &lk_vault::MutationSession,
        calls: &[FinalizerCall],
        stage: scheduler::Stage,
        eligible: &scheduler::Candidates,
    ) -> miette::Result<()> {
        let sent = calls
            .iter()
            .flat_map(|call| call.turn.owner.turns())
            .collect::<Vec<_>>();
        scheduler::pass_in_session(session, stage, eligible, &sent)?;
        let bindings = calls
            .iter()
            .filter_map(|call| call.turn.binding.clone())
            .collect::<Vec<_>>();
        let begun = bindings
            .iter()
            .filter(|binding| self.queue_admitted.remaining(binding) == 0)
            .cloned()
            .collect::<Vec<_>>();
        if !begun.is_empty() {
            self.queue_admitted.admit(&begun)?;
        }
        if !bindings.is_empty() {
            self.queue_admitted.charge(&bindings)?;
        }
        Ok(())
    }

    /// Ends the wave before these turns were sent.
    fn leave_finalizers(
        &mut self,
        turns: impl Iterator<Item = FinalizerTurn>,
        wave: &mut FinalizerWave,
    ) {
        wave.is_cut_short = true;
        for mut turn in turns {
            turn.metrics.outcome = if self.result.cancelled {
                WorkOutcome::Cancelled
            } else {
                WorkOutcome::Unsent
            };
            self.record_work_step(turn.metrics);
        }
    }

    /// Settles one turn of a wave on its own: a peer's outcome decides nothing here.
    async fn settle_finalizer_turn(
        &mut self,
        turn: FinalizerTurn,
        reply: FinalizerReply,
        wave: &mut FinalizerWave,
    ) {
        self.reserved_targets = targets(turn.owner.tasks());
        let FinalizerTurn {
            owner,
            request,
            mut metrics,
            ..
        } = turn;
        let is_whole_input = matches!(request, FinalizerRequest::Selected { .. });
        let step = match request {
            FinalizerRequest::WholeSection(section) => {
                let reply = match reply {
                    FinalizerReply::Settled(standings) => {
                        Some(ObservationReply::Settled(standings))
                    }
                    FinalizerReply::Attempt(FinalizerOutput::Observation(output), attempt) => {
                        self.observation_reply(&output, attempt, &mut metrics)
                    }
                    FinalizerReply::Attempt(FinalizerOutput::Result(_), _) => {
                        unreachable!("a whole section is sent to the observation host")
                    }
                };
                self.settle_whole_section(*section, reply, &mut metrics)
                    .await
            }
            FinalizerRequest::Section { id, section } => {
                // A result object that breaks its contract is this task's rejection; output that
                // is no result object is not read as its reply.
                let decode = |value: serde_json::Value| {
                    if value.is_object() {
                        Ok(value)
                    } else {
                        Err(miette::miette!("section reply is not a result object"))
                    }
                };
                let pending = PendingRequest::Section {
                    id: &id,
                    section: &section,
                };
                let reply = self
                    .finalizer_reply(&pending, &section.request, reply, &mut metrics, decode)
                    .await;
                self.settle_section(&id, *section, reply, &mut metrics)
                    .await
            }
            FinalizerRequest::Result { id, result } => {
                let pending = PendingRequest::Result {
                    id: &id,
                    result: &result,
                };
                let reply = self
                    .finalizer_reply(
                        &pending,
                        &result.request,
                        reply,
                        &mut metrics,
                        single_result,
                    )
                    .await;
                self.settle_result(&id, &result, reply, &mut metrics).await
            }
            FinalizerRequest::Selected { inputs, request } => {
                let reply = self
                    .finalizer_reply(
                        &PendingRequest::Selected(&inputs),
                        &request,
                        reply,
                        &mut metrics,
                        |value| crate::commands::work::generation::replies(value, inputs.len()),
                    )
                    .await;
                self.settle_selected(&inputs, &request, reply, &mut metrics)
                    .await
            }
        };
        let is_staged = matches!(step, WorkStep::Staged) || metrics.outcome == WorkOutcome::Staged;
        self.record_work_step(metrics);
        wave.is_cut_short |= matches!(step, WorkStep::Failed);
        wave.ends.push(FinalizerEnd {
            owner,
            is_whole_input,
            step,
            is_staged,
        });
    }

    async fn finalizer_reply<T>(
        &mut self,
        pending: &PendingRequest<'_>,
        request: &serde_json::Value,
        reply: FinalizerReply,
        metrics: &mut WorkStepMetrics,
        decode: impl FnOnce(serde_json::Value) -> miette::Result<T>,
    ) -> Option<ResultReply<T>> {
        match reply {
            FinalizerReply::Settled(standings) => Some(ResultReply::Settled(standings)),
            FinalizerReply::Attempt(FinalizerOutput::Result(output), attempt) => {
                self.result_reply(pending, request, &output, attempt, metrics, decode)
                    .await
            }
            FinalizerReply::Attempt(FinalizerOutput::Observation(_), _) => {
                unreachable!("only a whole section is sent to the observation host")
            }
        }
    }

    /// Records what the host returned for tasks one call answered whole.
    async fn settle_selected(
        &mut self,
        inputs: &[serde_json::Value],
        request: &serde_json::Value,
        reply: Option<ResultReply<Vec<serde_json::Value>>>,
        metrics: &mut WorkStepMetrics,
    ) -> WorkStep {
        let replies = match reply {
            Some(ResultReply::Complete(replies)) => replies,
            Some(ResultReply::Settled(standings)) => {
                return self.replan_settled(&standings);
            }
            Some(ResultReply::HostUnavailable(reason)) => {
                return self.defer_turn_for_host(&reason);
            }
            Some(ResultReply::InvocationFailed(failure)) => {
                return self
                    .hold_failed_request(None, metrics, |runner, session| {
                        let mut held = Vec::new();
                        for input in inputs {
                            let hold = crate::commands::work::generation::hold_selected_controlled(
                                session,
                                &runner.config,
                                &runner.config_revision,
                                request,
                                input,
                                failure.clone(),
                                runner.supervisor.read_control(),
                            )?;
                            if let RequestHold::Held(reason) = hold {
                                held.push(reason);
                            }
                        }
                        Ok(FailedRequest::Held(held))
                    })
                    .await;
            }
            None => return WorkStep::Failed,
        };
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("native selected result").await else {
            return WorkStep::Failed;
        };
        let mut deferred = false;
        let mut failed = false;
        let mut staged = false;
        let mut recovered = false;
        let mut needs_action = false;
        let mut review_deferred = false;
        let mut rejected = false;
        let mut inputs_changed = false;
        for (input, reply) in inputs.iter().zip(replies) {
            let target = input["task"]["target"]["vault_path"]
                .as_str()
                .expect("selected task target")
                .to_owned();
            match crate::commands::work::generation::finish_selected_controlled(
                &session,
                &self.config,
                &self.config_revision,
                request,
                input,
                reply,
                self.finalization_replans
                    .review_allowance(std::slice::from_ref(&target)),
                self.supervisor.read_control(),
            ) {
                Ok(crate::commands::work::generation::SelectedFinish::DiscoveryRecorded) => {
                    self.result
                        .work_telemetry
                        .retained_progress
                        .discovery_recipes += 1;
                    recovered = true;
                    self.record(
                        "extraction discovery recovery",
                        StageState::Skipped,
                        input["task"]["task_id"].as_str().map(str::to_owned),
                    );
                }
                Ok(crate::commands::work::generation::SelectedFinish::ReviewRecorded(path)) => {
                    self.result
                        .work_telemetry
                        .retained_progress
                        .synthesis_reviews += 1;
                    recovered = true;
                    self.finalization_replans.spend_review(&target);
                    self.record("synthesis review", StageState::Completed, Some(path));
                }
                Ok(crate::commands::work::generation::SelectedFinish::ReviewDeferred(reason)) => {
                    deferred = true;
                    review_deferred = true;
                    self.finalization_replans.defer(&target, &reason);
                    self.record("synthesis review", StageState::Skipped, Some(reason));
                }
                Ok(crate::commands::work::generation::SelectedFinish::NeedsAction(reason)) => {
                    self.result.work_telemetry.retained_progress.action_receipts += 1;
                    deferred = true;
                    needs_action = true;
                    self.record("native selected action", StageState::Skipped, Some(reason));
                }
                Ok(crate::commands::work::generation::SelectedFinish::Staged(refused_review)) => {
                    self.record_refused_review(refused_review);
                    staged = true;
                    self.record(
                        "native selected result",
                        StageState::Completed,
                        Some(
                            input["task"]["task_id"]
                                .as_str()
                                .expect("selected task")
                                .into(),
                        ),
                    );
                }
                Ok(crate::commands::work::generation::SelectedFinish::ScopeChanged) => {
                    deferred = true;
                    inputs_changed = true;
                    self.record("expanded extraction work", StageState::Skipped, Some("selected scope changed; old semantic reply was not adopted; preparing fresh work".into()));
                    if !self
                        .finalization_replans
                        .try_spend(&target, FINALIZATION_CHANGED_AGAIN)
                    {
                        self.defer_for_drift("finalization inputs unstable", &target);
                    }
                }
                Ok(crate::commands::work::generation::SelectedFinish::Rejected(reason)) => {
                    deferred = true;
                    rejected = true;
                    self.record(
                        "native selected rejection",
                        StageState::Skipped,
                        Some(reason),
                    );
                }
                Err(error) => {
                    failed = true;
                    self.failure("native selected result", error);
                }
            }
        }
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        metrics.outcome = if staged {
            WorkOutcome::Staged
        } else if recovered {
            WorkOutcome::Recorded
        } else if failed {
            WorkOutcome::Failed
        } else if needs_action {
            WorkOutcome::NeedsAction
        } else if review_deferred {
            WorkOutcome::ReviewDeferred
        } else if inputs_changed {
            WorkOutcome::InputsChanged
        } else if rejected {
            WorkOutcome::Rejected
        } else {
            WorkOutcome::Unsettled
        };
        if failed {
            WorkStep::Failed
        } else if recovered {
            self.replan_after_hold();
            WorkStep::Replan
        } else if deferred {
            WorkStep::Deferred("selected tasks require explicit actions".into())
        } else {
            WorkStep::Staged
        }
    }

    /// Records what the host returned for a task's whole section.
    async fn settle_whole_section(
        &mut self,
        section: crate::commands::work::section::Section,
        reply: Option<ObservationReply>,
        metrics: &mut WorkStepMetrics,
    ) -> WorkStep {
        let response = match reply {
            Some(ObservationReply::HostUnavailable(reason)) => {
                return self.defer_turn_for_host(&reason);
            }
            Some(ObservationReply::Settled(standings)) => {
                return self.replan_settled(&standings);
            }
            Some(ObservationReply::InvocationFailed(failure)) => Err(failure),
            Some(ObservationReply::Output { engine, child, .. }) => {
                let bytes = child.stdout.as_slice();
                match execution::finalization::decode(
                    engine,
                    bytes,
                    section.max_response_bytes,
                    &section.request,
                )
                .and_then(|(response, size)| {
                    section.validate_response(&response)?;
                    Ok((response, size))
                }) {
                    Ok((response, size)) => {
                        metrics.answered = true;
                        metrics.result_json_bytes = Some(size);
                        Ok(response)
                    }
                    Err(error) => {
                        metrics.result_json_bytes = error
                            .downcast_ref::<crate::commands::work::state::OutputCapacity>()
                            .map(|capacity| capacity.actual_bytes);
                        metrics.host_failure =
                            Some(execution::diagnostic::HostFailure::from_child(
                                engine,
                                execution::diagnostic::Phase::Response,
                                &child,
                            ));
                        let failure = execution::observation::response_failure(
                            engine,
                            bytes,
                            metrics.host_end.clone(),
                        );
                        metrics.ended_by(&failure);
                        Err(failure)
                    }
                }
            }
            None => return WorkStep::Failed,
        };
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("whole-section publication").await else {
            if self.result.cancelled {
                metrics.outcome = WorkOutcome::Cancelled;
            }
            return WorkStep::Failed;
        };
        let response = match response {
            Ok(response) => response,
            Err(failure) => {
                let result = crate::commands::work::section::hold(
                    &session,
                    &self.config,
                    &self.config_revision,
                    section,
                    failure,
                );
                metrics.revalidation_record_duration_ms =
                    Some(started.elapsed().as_millis() as u64);
                metrics.outcome = WorkOutcome::Failed;
                return match result {
                    Ok(RequestHold::Held(reason)) => {
                        self.deferred("whole-section invocation held", &reason);
                        self.replan_after_hold();
                        WorkStep::Deferred(reason)
                    }
                    Ok(RequestHold::Answered | RequestHold::Changed) => {
                        self.defer_for_drift(
                            "whole-section inputs changed",
                            "inputs changed after the failed invocation; no hold was recorded and fresh preparation replaces the request",
                        );
                        self.replan_after_hold();
                        WorkStep::Replan
                    }
                    Err(error) => {
                        self.failure("whole-section attempt recording", error);
                        WorkStep::Failed
                    }
                };
            }
        };
        let held = if matches!(
            response,
            execution::finalization::SectionResponse::InvalidBody(_)
        ) {
            WorkOutcome::Rejected
        } else {
            WorkOutcome::NeedsAction
        };
        let result = crate::commands::work::section::finish(
            &session,
            &self.config,
            &self.config_revision,
            section,
            response,
        );
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        match result {
            Ok(Some(reason)) => {
                self.result.work_telemetry.retained_progress.action_receipts +=
                    usize::from(matches!(held, WorkOutcome::NeedsAction));
                metrics.outcome = held;
                self.record(
                    "whole-section action",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                WorkStep::Deferred(reason)
            }
            Ok(None) => {
                metrics.outcome = WorkOutcome::Staged;
                self.record(
                    "whole-section result",
                    StageState::Completed,
                    Some("guarded result staged".into()),
                );
                WorkStep::Staged
            }
            Err(error) if is_work_input_changed(&error) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.finalization_inputs_changed("whole-section inputs changed", error)
            }
            Err(error) => {
                self.failure("whole-section publication", error);
                WorkStep::Failed
            }
        }
    }

    /// Records what the host returned for a bounded Work's section.
    async fn settle_section(
        &mut self,
        id: &str,
        section: crate::commands::work::SectionFinalization,
        reply: Option<ResultReply<serde_json::Value>>,
        metrics: &mut WorkStepMetrics,
    ) -> WorkStep {
        let reply = match reply {
            Some(ResultReply::Complete(reply)) => reply,
            Some(ResultReply::Settled(standings)) => {
                return self.settle_finalizer(id, &standings, metrics).await;
            }
            Some(ResultReply::HostUnavailable(reason)) => {
                return self.defer_turn_for_host(&reason);
            }
            Some(ResultReply::InvocationFailed(failure)) => {
                return self
                    .hold_failed_request(Some(id), metrics, |runner, session| {
                        crate::commands::work::hold_section(
                            session,
                            &runner.config,
                            &runner.config_revision,
                            id,
                            &section,
                            failure,
                            runner.supervisor.read_control(),
                        )
                        .map(FailedRequest::from)
                    })
                    .await;
            }
            None => return WorkStep::Failed,
        };
        let (response, bytes) =
            match execution::finalization::decode_value(reply.clone(), &section.request) {
                Ok(decoded) => decoded,
                Err(error) => {
                    metrics.outcome = WorkOutcome::Rejected;
                    return self
                        .reject_section(id, &section, reply, error, metrics)
                        .await;
                }
            };
        metrics.result_json_bytes = Some(bytes);
        let started_at = Instant::now();
        let Some((session, _)) = self.mutation_session("bounded section finalization").await else {
            if self.result.cancelled {
                metrics.outcome = WorkOutcome::Cancelled;
            }
            return WorkStep::Failed;
        };
        let (finished, action) = match response {
            execution::finalization::SectionResponse::Complete(body) => (
                crate::commands::work::finish_section(
                    &session,
                    &self.config,
                    &self.config_revision,
                    id,
                    section,
                    body,
                    self.supervisor.read_control(),
                ),
                None,
            ),
            execution::finalization::SectionResponse::NeedsAction(reason) => (
                crate::commands::work::record_finalization_action(
                    &session,
                    &self.config,
                    &self.config_revision,
                    id,
                    section,
                    reason.clone(),
                    self.supervisor.read_control(),
                ),
                Some((reason, WorkOutcome::NeedsAction)),
            ),
            execution::finalization::SectionResponse::InvalidBody(reason) => (
                crate::commands::work::record_finalization_action(
                    &session,
                    &self.config,
                    &self.config_revision,
                    id,
                    section,
                    reason.clone(),
                    self.supervisor.read_control(),
                ),
                Some((reason, WorkOutcome::Rejected)),
            ),
        };
        metrics.revalidation_record_duration_ms = Some(started_at.elapsed().as_millis() as u64);
        match finished {
            Ok(crate::commands::work::SectionFinish::Answered) => {
                self.adopt_finished(&session, id, metrics)
            }
            Ok(crate::commands::work::SectionFinish::Recorded) => match action {
                Some((reason, outcome)) => {
                    self.result.work_telemetry.retained_progress.action_receipts +=
                        usize::from(matches!(outcome, WorkOutcome::NeedsAction));
                    metrics.outcome = outcome;
                    self.record(
                        "bounded section action",
                        StageState::Skipped,
                        Some(reason.clone()),
                    );
                    WorkStep::Deferred(reason)
                }
                None => {
                    metrics.outcome = WorkOutcome::Staged;
                    self.record(
                        "bounded work completion",
                        StageState::Completed,
                        Some(id.into()),
                    );
                    WorkStep::Staged
                }
            },
            Err(error) if is_work_input_changed(&error) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.finalization_inputs_changed("bounded section inputs changed", error)
            }
            Err(error) => {
                self.failure("bounded section finalization", error);
                WorkStep::Failed
            }
        }
    }

    /// Holds a bounded section reply that breaks its result contract as that task's rejection,
    /// for its exact current input.
    async fn reject_section(
        &mut self,
        id: &str,
        section: &crate::commands::work::SectionFinalization,
        reply: serde_json::Value,
        breach: miette::Report,
        metrics: &mut WorkStepMetrics,
    ) -> WorkStep {
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("bounded section rejection").await else {
            return WorkStep::Failed;
        };
        let held = crate::commands::work::reject_section(
            &session,
            &self.config,
            &self.config_revision,
            id,
            section,
            reply,
            &breach.to_string(),
            self.supervisor.read_control(),
        );
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        match held {
            Ok(RequestHold::Answered) => self.adopt_finished(&session, id, metrics),
            Ok(RequestHold::Held(reason)) => {
                self.record(
                    "bounded section rejection",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                self.replan_after_hold();
                WorkStep::Deferred(reason)
            }
            Ok(RequestHold::Changed) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                self.finalization_inputs_changed(
                    "bounded section inputs changed",
                    miette::miette!(
                        "{breach}; its inputs changed before the reply was held, so fresh preparation replaces the request"
                    ),
                )
            }
            Err(error) => {
                self.failure("bounded section rejection", error);
                WorkStep::Failed
            }
        }
    }

    /// Records what the host returned for a bounded Work's whole result.
    async fn settle_result(
        &mut self,
        id: &str,
        result: &crate::commands::work::ResultFinalization,
        reply: Option<ResultReply<serde_json::Value>>,
        metrics: &mut WorkStepMetrics,
    ) -> WorkStep {
        let reply = match reply {
            Some(ResultReply::Complete(reply)) => reply,
            Some(ResultReply::Settled(standings)) => {
                return self.settle_finalizer(id, &standings, metrics).await;
            }
            Some(ResultReply::HostUnavailable(reason)) => {
                return self.defer_turn_for_host(&reason);
            }
            Some(ResultReply::InvocationFailed(failure)) => {
                return self
                    .hold_failed_request(Some(id), metrics, |runner, session| {
                        crate::commands::work::hold_result(
                            session,
                            &runner.config,
                            &runner.config_revision,
                            id,
                            result,
                            failure,
                            runner.supervisor.read_control(),
                        )
                        .map(FailedRequest::from)
                    })
                    .await;
            }
            None => return WorkStep::Failed,
        };
        let started = Instant::now();
        let Some((session, _)) = self.mutation_session("native finalization").await else {
            return WorkStep::Failed;
        };
        let targets = self.finalization_targets();
        let finished = crate::commands::work::finish_result(
            &session,
            &self.config,
            &self.config_revision,
            id,
            result,
            reply,
            self.finalization_replans.review_allowance(&targets),
            self.supervisor.read_control(),
        );
        metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
        match finished {
            Ok(crate::commands::work::ResultFinish::Answered) => {
                self.adopt_finished(&session, id, metrics)
            }
            Ok(crate::commands::work::ResultFinish::Rejected(reason)) => {
                metrics.outcome = WorkOutcome::Rejected;
                self.record(
                    "native finalization rejection",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                WorkStep::Deferred(reason)
            }
            Ok(crate::commands::work::ResultFinish::UnusableAssessment { reply, detail }) => {
                // Held in the session that judged the reply, so no writer lands between them.
                let held = crate::commands::work::hold_result(
                    &session,
                    &self.config,
                    &self.config_revision,
                    id,
                    result,
                    self.invalid_response(&reply, metrics),
                    self.supervisor.read_control(),
                );
                metrics.revalidation_record_duration_ms =
                    Some(started.elapsed().as_millis() as u64);
                match held {
                    Ok(RequestHold::Answered) => self.adopt_finished(&session, id, metrics),
                    Ok(RequestHold::Held(reason)) => {
                        metrics.outcome = WorkOutcome::Rejected;
                        self.record(
                            "native finalization rejection",
                            StageState::Skipped,
                            Some(format!("{detail}; {reason}")),
                        );
                        self.replan_after_hold();
                        WorkStep::Deferred(reason)
                    }
                    Ok(RequestHold::Changed) => {
                        metrics.outcome = WorkOutcome::InputsChanged;
                        self.record(
                            "bounded audit inputs changed",
                            StageState::Skipped,
                            Some(format!(
                                "{detail}; its inputs changed before the reply was held, so fresh preparation replaces the request"
                            )),
                        );
                        WorkStep::Replan
                    }
                    Err(error) => {
                        self.failure("native finalization rejection", error);
                        WorkStep::Failed
                    }
                }
            }
            Ok(crate::commands::work::ResultFinish::NeedsAction(reason)) => {
                metrics.outcome = WorkOutcome::NeedsAction;
                self.result.work_telemetry.retained_progress.action_receipts += 1;
                self.record(
                    "native finalization action",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                WorkStep::Deferred(reason)
            }
            Ok(crate::commands::work::ResultFinish::Staged(refused_review)) => {
                self.record_refused_review(refused_review);
                metrics.outcome = WorkOutcome::Staged;
                self.record(
                    "bounded work completion",
                    StageState::Completed,
                    Some(id.into()),
                );
                WorkStep::Staged
            }
            Ok(crate::commands::work::ResultFinish::ReviewRecorded(path)) => {
                metrics.outcome = WorkOutcome::Recorded;
                self.result
                    .work_telemetry
                    .retained_progress
                    .synthesis_reviews += 1;
                for target in &targets {
                    self.finalization_replans.spend_review(target);
                }
                self.record("synthesis review", StageState::Completed, Some(path));
                self.replan_after_hold();
                WorkStep::Replan
            }
            Ok(crate::commands::work::ResultFinish::ReviewDeferred(reason)) => {
                metrics.outcome = WorkOutcome::ReviewDeferred;
                for target in &targets {
                    self.finalization_replans.defer(target, &reason);
                }
                self.record(
                    "synthesis review",
                    StageState::Skipped,
                    Some(reason.clone()),
                );
                WorkStep::Deferred(reason)
            }
            Ok(crate::commands::work::ResultFinish::DiscoveryRecorded) => {
                metrics.outcome = WorkOutcome::Recorded;
                self.result
                    .work_telemetry
                    .retained_progress
                    .discovery_recipes += 1;
                self.record(
                    "extraction discovery recovery",
                    StageState::Skipped,
                    Some(id.into()),
                );
                self.replan_after_hold();
                WorkStep::Replan
            }
            Err(error) if is_work_input_changed(&error) => {
                metrics.outcome = WorkOutcome::InputsChanged;
                if metrics.stages == [ExecutionStage::Audit] {
                    self.record(
                        "bounded audit inputs changed",
                        StageState::Skipped,
                        Some(error.to_string()),
                    );
                    WorkStep::Replan
                } else {
                    self.finalization_inputs_changed("bounded finalization inputs changed", error)
                }
            }
            Err(error) => {
                self.failure("native finalization", error);
                WorkStep::Failed
            }
        }
    }
}

fn bounded_metrics(id: &str, task: &lk_queue::QueueTask) -> WorkStepMetrics {
    let mut metrics = WorkStepMetrics::new(WorkRole::Finalizer);
    metrics.stages.push(generation_stage(task.kind));
    metrics.work_id = Some(id.to_owned());
    metrics
}

fn single_result(response: serde_json::Value) -> miette::Result<serde_json::Value> {
    crate::commands::work::generation::replies(response, 1).map(|mut replies| replies.remove(0))
}

#[cfg(test)]
mod tests {
    use super::joins_wave;
    use lk_queue::TaskKind::{ExtractConcepts, Summarize, SynthesizeConcept};

    #[test]
    fn an_extraction_shares_its_wave_with_dated_sections_alone() {
        assert!(joins_wave(&[], ExtractConcepts));
        assert!(joins_wave(&[Summarize], ExtractConcepts));
        assert!(joins_wave(&[ExtractConcepts], Summarize));
        assert!(joins_wave(
            &[Summarize, SynthesizeConcept],
            SynthesizeConcept
        ));
        assert!(!joins_wave(&[ExtractConcepts], ExtractConcepts));
        assert!(!joins_wave(&[SynthesizeConcept], ExtractConcepts));
        assert!(!joins_wave(
            &[Summarize, ExtractConcepts],
            SynthesizeConcept
        ));
    }
}
