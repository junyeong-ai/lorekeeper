use super::*;
use crate::commands::drift::is_input_drift;
use crate::commands::work::audit::{Judged, WholeSubject};

impl Runner<'_> {
    /// The current subject of each of `originals`, or none for one a writer removed from the
    /// vault, all from one scan.
    fn resolve_audit_subjects(
        &mut self,
        originals: &[lk_graph::audit::AuditCandidate],
    ) -> miette::Result<Vec<Option<lk_graph::audit::AuditCandidate>>> {
        if originals.is_empty() {
            return Ok(Vec::new());
        }
        let pages = lk_graph::scan::scan_vault_controlled(
            &self.root,
            self.config.graph.scope.follow_links,
            self.supervisor.read_control(),
        )
        .map_err(typed_error)?;
        let workflow = self
            .lease
            .as_ref()
            .ok_or_else(|| miette::miette!("audit has no workflow lease"))?;
        let current = lk_graph::audit::resolve_batch_subjects_controlled(
            &self.root,
            &self.config.vault.dirs,
            &pages,
            originals,
            workflow.id(),
            self.supervisor.read_control(),
        )
        .map_err(typed_error)?;
        for (original, subject) in originals.iter().zip(&current) {
            if let Some(subject) = subject {
                self.audit_replans.inherit(&original.path, &subject.path);
            }
        }
        Ok(current)
    }

    /// The current subject of each of `originals` that still needs its assessment. One a writer
    /// removed is deferred and one a writer assessed is recorded settled.
    pub(super) fn resolve_due_subjects(
        &mut self,
        originals: &[lk_graph::audit::AuditCandidate],
    ) -> miette::Result<Vec<Option<lk_graph::audit::AuditCandidate>>> {
        let resolved = self.resolve_audit_subjects(originals)?;
        Ok(originals
            .iter()
            .zip(resolved)
            .map(|(original, candidate)| match candidate {
                Some(candidate) if is_settled(&candidate) => {
                    self.record_settled_audit_subject(candidate.path);
                    None
                }
                Some(candidate) => Some(candidate),
                None => {
                    self.defer_removed_audit_subject(&original.path, Some(original));
                    None
                }
            })
            .collect())
    }

    /// Leaves the `slots` of `batch`, whose request no longer stands, to what their subjects read
    /// now: one that is still due spends its replan, and one a writer removed or assessed, or
    /// whose inputs outgrew their bounds, leaves the batch. Returns whether the run goes on.
    fn settle_slots(
        &mut self,
        batch: &[lk_graph::audit::AuditCandidate],
        bindings: &[replans::Slot],
        slots: &[usize],
        pending: &mut std::collections::BTreeSet<usize>,
    ) -> bool {
        let originals = slots
            .iter()
            .map(|index| batch[*index].clone())
            .collect::<Vec<_>>();
        let current = match self.resolve_due_subjects(&originals) {
            Ok(current) => current,
            Err(error) => return self.failure("audit fresh scope", error),
        };
        for (index, candidate) in slots.iter().zip(current) {
            let Some(candidate) = candidate else {
                pending.remove(index);
                continue;
            };
            match self.capture_subject(&candidate) {
                Err(error) if is_audit_capacity(&error) => {
                    self.defer_audit_capacity(&candidate, &error);
                }
                Err(error) => return self.failure("audit input capture", error),
                Ok(_) if self.audit_replans.try_spend(&bindings[*index]) => continue,
                Ok(_) => self.defer_audit_inputs(&batch[*index], AUDIT_UNSTABLE.into()),
            }
            pending.remove(index);
        }
        true
    }

    /// `candidate` as a whole subject, or none while its screening is open again or a page its
    /// inputs read changed beneath the capture.
    fn capture_subject(
        &self,
        candidate: &lk_graph::audit::AuditCandidate,
    ) -> miette::Result<Option<WholeSubject>> {
        if screening_reopened(candidate) {
            return Ok(None);
        }
        match crate::commands::work::audit::capture_controlled(
            &self.root,
            &self.config,
            &self.config_revision,
            candidate,
            self.supervisor.read_control(),
        ) {
            Ok(subject) => Ok(Some(subject)),
            Err(error) if is_input_drift(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// How each of `subjects`, captured from the one of `originals` at its place, stands now, with
    /// its fresh capture while its request is open.
    pub(super) fn assessment_standings(
        &mut self,
        originals: &[lk_graph::audit::AuditCandidate],
        subjects: &[WholeSubject],
    ) -> miette::Result<Vec<Standing<Box<WholeSubject>>>> {
        let current = self.resolve_audit_subjects(originals)?;
        subjects
            .iter()
            .zip(current)
            .map(|(subject, candidate)| {
                let Some(candidate) = candidate else {
                    return Ok(Standing::Changed);
                };
                if is_settled(&candidate) {
                    return Ok(Standing::Answered);
                }
                match self.capture_subject(&candidate) {
                    Ok(Some(fresh)) if subject.same_input(&fresh) => {
                        Ok(Standing::Open(Box::new(fresh)))
                    }
                    Ok(_) => Ok(Standing::Changed),
                    Err(error) if is_audit_capacity(&error) => Ok(Standing::Changed),
                    Err(error) => Err(error),
                }
            })
            .collect()
    }

    /// Publishes the assessment a bounded Work staged, unless another writer assessed its subject
    /// or changed its inputs while the claim was awaited: the step then replans.
    pub(super) async fn publish_bounded_assessment(&mut self, work: &str) -> WorkStep {
        let name = "bounded audit publication";
        let Some((session, _)) = self.mutation_session(name).await else {
            return WorkStep::Failed;
        };
        let recorded = crate::commands::work::record_audit_controlled(
            &session,
            &self.config,
            &self.config_revision,
            work,
            self.supervisor.read_control(),
        );
        drop(session);
        match recorded {
            Ok(recorded) => {
                self.record_audit_reviews(recorded.reviews);
                self.record(name, StageState::Completed, None);
                WorkStep::Staged
            }
            Err(error) if is_input_drift(&error) => {
                self.work_inputs_changed(ExecutionStage::Audit, error)
            }
            Err(error) => match crate::commands::audit::recording_hold(&error) {
                Some(reason) => WorkStep::Deferred(reason),
                None => {
                    self.failure(name, error);
                    WorkStep::Failed
                }
            },
        }
    }

    /// Holds each subject whose proposed review its recording found no address for, as an action
    /// naming that review, under the claims an admission's hold takes.
    fn hold_unplaced_reviews(
        &self,
        session: &lk_vault::MutationSession,
        unplaced: &[(WholeSubject, &Vec<usize>, String)],
    ) -> miette::Result<()> {
        let _queue_claim =
            crate::commands::queue::claim_writer(&self.root.join(".lorekeeper/queue"), false)?;
        let mut readiness =
            InputAvailability::load_controlled(&self.root, self.supervisor.read_control())?;
        let mut holds = lk_vault::MutationPlan::default();
        for (fresh, _, reason) in unplaced {
            readiness.require_ready(&fresh.candidate)?;
            fresh.plan_hold(&self.root, reason.clone(), &mut holds)?;
        }
        readiness.guard(&mut holds)?;
        session.apply(holds).map_err(typed_error)
    }

    /// Counts the reviews follow-ups published with their assessments.
    fn record_audit_reviews(&mut self, reviews: Vec<String>) {
        self.result.work_telemetry.retained_progress.audit_reviews += reviews.len();
        for review in reviews {
            self.record("audit review", StageState::Completed, Some(review));
        }
    }

    /// Records that a writer assessed a selected subject's current input, which leaves the batch
    /// with that assessment kept.
    fn record_settled_audit_subject(&mut self, path: String) {
        self.record("audit subject settled", StageState::Skipped, Some(path));
    }

    pub(super) async fn whole_audit(&mut self, batch: &[lk_graph::audit::AuditCandidate]) {
        use crate::commands::work::AuditRoute;
        use crate::commands::work::audit::{capture_controlled, whole_request};
        use execution::audit::Judgment;
        let bindings = batch
            .iter()
            .map(|candidate| self.audit_replans.bind(&candidate.path))
            .collect::<Vec<_>>();
        let mut pending = (0..batch.len()).collect::<std::collections::BTreeSet<_>>();
        // Subjects screened again after their screening reopened; a second reopening defers.
        let mut rescreened = std::collections::BTreeSet::new();
        while !pending.is_empty() {
            if !self.call_budget_available() || !self.configuration_is_current() {
                return;
            }
            let originals = pending
                .iter()
                .map(|index| batch[*index].clone())
                .collect::<Vec<_>>();
            let current = match self.resolve_due_subjects(&originals) {
                Ok(current) => current,
                Err(error) => {
                    self.failure("audit fresh scope", error);
                    return;
                }
            };
            let mut readiness = match InputAvailability::load_controlled(
                &self.root,
                self.supervisor.read_control(),
            ) {
                Ok(readiness) => readiness,
                Err(error) => {
                    self.failure("audit input readiness", error);
                    return;
                }
            };
            let mut subjects = Vec::<crate::commands::work::audit::WholeSubject>::new();
            let mut slots = Vec::<Vec<usize>>::new();
            let mut missing = Vec::new();
            for (index, candidate) in pending
                .iter()
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .zip(current)
            {
                let Some(candidate) = candidate else {
                    pending.remove(&index);
                    continue;
                };
                // A selected replan (`audit_plan`) that deferred or removed the subject left
                // its discovery missing; the run already counted it, and it is not planned again.
                if self.audit_deferrals.deferred.contains_key(&candidate.path)
                    || self.audit_deferrals.removed.contains(&candidate.path)
                {
                    pending.remove(&index);
                    continue;
                }
                match readiness.check(&candidate) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.deferred("audit input dependencies", &candidate.path);
                        if let Some(deferred) = readiness.deferred().last().cloned() {
                            self.defer_audit(deferred);
                        }
                        pending.remove(&index);
                        continue;
                    }
                    Err(error) => {
                        self.failure("audit input readiness", typed_error(error));
                        return;
                    }
                }
                // Missing discovery, or screening a candidate edit reopened, is planned again
                // (discovery, screening) before the subject is captured.
                if candidate.discovery.is_none() || screening_reopened(&candidate) {
                    if candidate.discovery.is_some() && !rescreened.insert(index) {
                        self.defer_audit_inputs(
                            &candidate,
                            "screening reopened again after its rescreen".into(),
                        );
                        pending.remove(&index);
                        continue;
                    }
                    missing.push(candidate.path);
                    continue;
                }
                if let Some(position) = subjects
                    .iter()
                    .position(|subject| subject.candidate.path == candidate.path)
                {
                    slots[position].push(index);
                    continue;
                }
                let subject = match capture_controlled(
                    &self.root,
                    &self.config,
                    &self.config_revision,
                    &candidate,
                    self.supervisor.read_control(),
                ) {
                    Ok(subject) => subject,
                    Err(error) if is_semantic_context_changed(&error) => {
                        self.defer_audit_inputs(&candidate, error.to_string());
                        pending.remove(&index);
                        continue;
                    }
                    // A subject that outgrew its bounds since it was planned leaves the batch.
                    Err(error) if is_audit_capacity(&error) => {
                        self.defer_audit_capacity(&candidate, &error);
                        pending.remove(&index);
                        continue;
                    }
                    Err(error) => {
                        self.failure("audit input capture", error);
                        return;
                    }
                };
                if let Some(reason) = subject.hold() {
                    self.deferred(
                        "whole audit action",
                        format!("{}: {reason}", candidate.path),
                    );
                    self.count_audit_deferral(&candidate.path, None);
                    pending.remove(&index);
                    continue;
                }
                subjects.push(subject);
                slots.push(vec![index]);
            }
            if !missing.is_empty() {
                missing.sort();
                missing.dedup();
                if self.replan_audit(&missing).await.is_none() {
                    return;
                }
                continue;
            }
            if subjects.is_empty() {
                break;
            }
            let paths = subjects
                .iter()
                .map(|subject| subject.candidate.path.clone())
                .collect::<Vec<_>>();
            let selected = match lk_graph::scan::scan_vault_controlled(
                &self.root,
                self.config.graph.scope.follow_links,
                self.supervisor.read_control(),
            )
            .map_err(typed_error)
            .and_then(|pages| {
                lk_graph::audit::plan_selected_partitioned_controlled(
                    &self.root,
                    &self.config.vault.dirs,
                    lk_graph::audit::AuditCorpus::from(&self.config.graph.audit),
                    &pages,
                    paths.len(),
                    &paths,
                    self.config.graph.audit.max_input_bytes,
                    self.supervisor.read_control(),
                )
                .map_err(typed_error)
            }) {
                Ok(selected) => selected,
                // A subject or a page it reads changed after its capture: that subject is
                // deferred, and the rest are captured and measured again.
                Err(error) => {
                    let changed = match error.downcast_ref::<lk_graph::GraphError>() {
                        Some(
                            lk_graph::GraphError::AuditSubjectInputChanged { subject, .. }
                            | lk_graph::GraphError::AuditSubjectRemoved(subject),
                        ) => subjects
                            .iter()
                            .position(|planned| planned.candidate.path == *subject),
                        _ => None,
                    };
                    let Some(position) = changed else {
                        self.failure("audit current input bound", error);
                        return;
                    };
                    self.defer_audit_inputs(&subjects[position].candidate, error.to_string());
                    for index in &slots[position] {
                        pending.remove(index);
                    }
                    continue;
                }
            };
            let mut bounded = selected.input.ensure_ready().is_err();
            let Some((session, waited)) = self.mutation_session("audit request planning").await
            else {
                return;
            };
            if waited {
                // Another writer ran; the subjects captured above may be stale.
                continue;
            }
            let mut required = Vec::with_capacity(subjects.len());
            let mut left = false;
            for (subject, indexes) in subjects.iter().zip(&slots) {
                match crate::commands::work::audit_route_controlled(
                    &session,
                    &self.config,
                    &self.config_revision,
                    &subject.candidate,
                    self.supervisor.read_control(),
                ) {
                    Ok(route) => required.push(route == AuditRoute::Bounded),
                    // That subject is deferred; the rest are captured and measured again.
                    Err(error) if is_semantic_context_changed(&error) => {
                        self.defer_audit_inputs(&subject.candidate, error.to_string());
                        for index in indexes {
                            pending.remove(index);
                        }
                        left = true;
                    }
                    Err(error) if is_audit_capacity(&error) => {
                        self.defer_audit_capacity(&subject.candidate, &error);
                        for index in indexes {
                            pending.remove(index);
                        }
                        left = true;
                    }
                    Err(error) => {
                        drop(session);
                        self.failure("audit request planning", error);
                        return;
                    }
                }
            }
            drop(session);
            if left {
                continue;
            }
            bounded |= required[0];
            if bounded {
                let Some(jobs) = self
                    .prepare_audit_jobs(&[subjects[0].candidate.clone()])
                    .await
                else {
                    return;
                };
                let Some(work) = jobs.get(&subjects[0].candidate.path) else {
                    for index in &slots[0] {
                        pending.remove(index);
                    }
                    continue;
                };
                let outcome = loop {
                    if !self.call_budget_available() {
                        return;
                    }
                    match self.bounded_step(work, ExecutionStage::Audit).await {
                        WorkStep::Pending => continue,
                        WorkStep::Staged => break self.publish_bounded_assessment(work).await,
                        outcome => break outcome,
                    }
                };
                match outcome {
                    WorkStep::Staged => {
                        for index in &slots[0] {
                            self.audit_batch
                                .get_or_insert_with(Vec::new)
                                .push(batch[*index].clone());
                            pending.remove(index);
                        }
                    }
                    WorkStep::Replan => {
                        // Resolving carries a proven survivor's budget before a workflow
                        // checkpoint.
                        if !self.settle_slots(batch, &bindings, &slots[0], &mut pending) {
                            return;
                        }
                    }
                    WorkStep::Deferred(reason) => {
                        self.count_audit_deferral(&subjects[0].candidate.path, None);
                        self.deferred("bounded audit action", reason);
                        for index in &slots[0] {
                            pending.remove(index);
                        }
                    }
                    WorkStep::Failed => return,
                    WorkStep::Pending => unreachable!("pending steps continue above"),
                }
                continue;
            }
            let mut count = 0;
            let mut request = None;
            for length in 1..=subjects.len() {
                if required[length - 1] {
                    break;
                }
                let candidate = whole_request(&self.config, &subjects[..length]);
                let candidate = match candidate {
                    Ok(candidate) => candidate,
                    Err(error)
                        if error
                            .downcast_ref::<crate::commands::work::generation::ResultCapacity>()
                            .is_some()
                            && count > 0 =>
                    {
                        break;
                    }
                    Err(error) => {
                        self.failure("whole audit request", error);
                        return;
                    }
                };
                if serde_json::to_vec(&candidate)
                    .expect("audit request serializes")
                    .len()
                    > self
                        .config
                        .execution
                        .effective_work()
                        .expect("validated work policy")
                        .max_input_bytes
                {
                    break;
                }
                count = length;
                request = Some(candidate);
            }
            let Some(request) = request else {
                self.failure(
                    "whole audit request",
                    miette::miette!("selected subject requires bounded Work"),
                );
                return;
            };
            subjects.truncate(count);
            slots.truncate(count);
            let mut metrics = WorkStepMetrics::new(WorkRole::Finalizer);
            metrics.stages = vec![ExecutionStage::Audit];
            let originals = slots
                .iter()
                .map(|indices| batch[indices[0]].clone())
                .collect::<Vec<_>>();
            let judgments = match self
                .request_result(
                    &PendingRequest::Assessments {
                        originals: &originals,
                        subjects: &subjects,
                    },
                    &request,
                    &execution::audit::schema(),
                    &mut metrics,
                    |response| execution::audit::decode_batch(response, count),
                )
                .await
            {
                Some(ResultReply::Complete(judgments)) => judgments,
                // The subjects that still need their assessment are captured and sent again.
                Some(ResultReply::Settled(standings)) => {
                    self.record_work_step(metrics);
                    let settled = slots
                        .iter()
                        .zip(standings)
                        .filter(|(_, standing)| !standing.is_open())
                        .flat_map(|(indices, _)| indices.iter().copied())
                        .collect::<Vec<_>>();
                    if !self.settle_slots(batch, &bindings, &settled, &mut pending) {
                        return;
                    }
                    continue;
                }
                Some(ResultReply::HostUnavailable(reason)) => {
                    self.record_work_step(metrics);
                    self.defer_audit_for_host(
                        subjects
                            .iter()
                            .map(|subject| subject.candidate.path.as_str()),
                        &reason,
                    );
                    for index in slots.iter().flatten() {
                        pending.remove(index);
                    }
                    continue;
                }
                Some(ResultReply::InvocationFailed(failure)) => {
                    let mut settled = Vec::new();
                    let step = self
                        .hold_failed_request(None, &mut metrics, |runner, session| {
                            // Only a subject that still needs its assessment is held.
                            let standings = runner.assessment_standings(&originals, &subjects)?;
                            let is_answered = standings
                                .iter()
                                .all(|standing| matches!(standing, Standing::Answered));
                            let mut plan = lk_vault::MutationPlan::default();
                            let mut held = Vec::new();
                            for (indices, standing) in slots.iter().zip(standings) {
                                let Standing::Open(current) = standing else {
                                    settled.extend(indices.iter().copied());
                                    continue;
                                };
                                let binding = current.plan_failure_hold(
                                    session.root(),
                                    &request,
                                    failure.clone(),
                                    &mut plan,
                                )?;
                                held.push((current.candidate.path, binding));
                            }
                            if is_answered {
                                return Ok(FailedRequest::Answered);
                            }
                            session.apply(plan).map_err(typed_error)?;
                            held.into_iter()
                                .map(|(path, binding)| {
                                    let reason =
                                        binding.held(session.root())?.ok_or_else(|| {
                                            miette::miette!(
                                                "audit assessment hold changed after recording"
                                            )
                                        })?;
                                    runner.count_audit_deferral(&path, None);
                                    Ok(format!("{path}: {reason}"))
                                })
                                .collect::<miette::Result<_>>()
                                .map(FailedRequest::Held)
                        })
                        .await;
                    self.record_work_step(metrics);
                    if matches!(step, WorkStep::Failed) {
                        return;
                    }
                    // A held subject waits for its host or an operator.
                    for index in slots.iter().flatten() {
                        pending.remove(index);
                    }
                    pending.extend(&settled);
                    if !self.settle_slots(batch, &bindings, &settled, &mut pending) {
                        return;
                    }
                    continue;
                }
                None => {
                    self.record_work_step(metrics);
                    return;
                }
            };
            let started = Instant::now();
            let Some((session, _)) = self.mutation_session("whole audit publication").await else {
                self.record_work_step(metrics);
                return;
            };
            let queue_claim = match crate::commands::queue::claim_writer(
                &self.root.join(".lorekeeper/queue"),
                false,
            ) {
                Ok(claim) => claim,
                Err(error) => {
                    self.record_work_step(metrics);
                    self.failure("audit input readiness", error);
                    return;
                }
            };
            let mut readiness = match InputAvailability::load_controlled(
                &self.root,
                self.supervisor.read_control(),
            ) {
                Ok(readiness) => readiness,
                Err(error) => {
                    self.record_work_step(metrics);
                    self.failure("audit input readiness", error);
                    return;
                }
            };
            let mut action_readiness = match InputAvailability::load_controlled(
                &self.root,
                self.supervisor.read_control(),
            ) {
                Ok(readiness) => readiness,
                Err(error) => {
                    self.record_work_step(metrics);
                    self.failure("audit action readiness", error);
                    return;
                }
            };
            let standings = match self.assessment_standings(&originals, &subjects) {
                Ok(standings) => standings,
                Err(error) => {
                    self.record_work_step(metrics);
                    self.failure("audit input revalidation", error);
                    return;
                }
            };
            let mut actions = lk_vault::MutationPlan::default();
            let mut held = 0;
            let mut action_holds = Vec::new();
            let mut reply_holds = Vec::new();
            let mut completed = Vec::new();
            // The slots whose judgment answered a subject that a writer assessed, or inputs that
            // changed, while its host ran.
            let mut settled = Vec::new();
            let mut answered = false;
            let mut stale = false;
            for ((indices, standing), judgment) in slots.iter().zip(standings).zip(judgments) {
                let fresh = match standing {
                    Standing::Open(fresh) => *fresh,
                    Standing::Answered => {
                        answered = true;
                        settled.extend(indices.iter().copied());
                        continue;
                    }
                    Standing::Changed => {
                        stale = true;
                        settled.extend(indices.iter().copied());
                        continue;
                    }
                };
                let candidate = fresh.candidate.clone();
                match readiness.check(&candidate) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.deferred("audit input dependencies", &candidate.path);
                        if let Some(deferred) = readiness.deferred().last().cloned() {
                            self.defer_audit(deferred);
                        }
                        for index in indices {
                            pending.remove(index);
                        }
                        continue;
                    }
                    Err(error) => {
                        self.record_work_step(metrics);
                        self.failure("audit input readiness", typed_error(error));
                        return;
                    }
                }
                // A reply attributed to its subject that breaks the assessment contract holds only
                // that subject's exact input, until an explicit retry; its peers record.
                let judgment = match judgment {
                    Ok(judgment) => judgment,
                    Err(breach) => {
                        let failure = self.invalid_response(&breach.reply, &metrics);
                        match fresh.plan_failure_hold(&self.root, &request, failure, &mut actions) {
                            Ok(binding) => {
                                reply_holds.push((candidate.path.clone(), binding, breach.detail));
                            }
                            Err(error) => {
                                self.record_work_step(metrics);
                                self.failure("whole audit reply hold", error);
                                return;
                            }
                        }
                        for index in indices {
                            pending.remove(index);
                        }
                        continue;
                    }
                };
                let judged = match judgment {
                    Judgment::Complete {
                        disposition,
                        reason,
                        review,
                    } => match fresh.judge(&self.root, &self.config, disposition, reason, review) {
                        Ok(Judged::Assessed(assessment, review)) => Ok((assessment, review)),
                        Ok(Judged::NeedsAction(reason)) => Err(reason),
                        Err(error) => {
                            self.record_work_step(metrics);
                            self.failure("audit assembly", error);
                            return;
                        }
                    },
                    Judgment::NeedsAction(reason) => Err(reason),
                };
                match judged {
                    Ok((assessment, review)) => {
                        completed.push((assessment, fresh, indices, review));
                    }
                    Err(reason) => {
                        if let Err(error) = action_readiness.require_ready(&candidate) {
                            self.record_work_step(metrics);
                            self.failure("audit action readiness", error);
                            return;
                        }
                        if let Err(error) =
                            fresh.plan_hold(&self.root, reason.clone(), &mut actions)
                        {
                            self.record_work_step(metrics);
                            self.failure("whole audit action", error);
                            return;
                        }
                        held += 1;
                        action_holds.push((candidate.path.clone(), reason));
                        for index in indices {
                            pending.remove(index);
                        }
                    }
                }
            }
            if let Err(error) = action_readiness
                .guard(&mut actions)
                .and_then(|()| session.apply(actions).map_err(typed_error))
            {
                self.record_work_step(metrics);
                self.failure("whole audit action publication", error);
                return;
            }
            // A hold's stage is reported, and its subject counted, once its guarded plan
            // published it.
            for (path, reason) in action_holds {
                self.deferred("whole audit action", format!("{path}: {reason}"));
                self.count_audit_deferral(&path, None);
            }
            let rejected = !reply_holds.is_empty();
            for (path, binding, detail) in reply_holds {
                match binding.held(&self.root) {
                    Ok(Some(reason)) => {
                        self.deferred(
                            "whole audit reply rejected",
                            format!("{path}: {detail}; {reason}"),
                        );
                        self.count_audit_deferral(&path, None);
                    }
                    Ok(None) => {
                        self.record_work_step(metrics);
                        self.failure(
                            "whole audit reply hold",
                            miette::miette!("audit assessment hold changed after recording"),
                        );
                        return;
                    }
                    Err(error) => {
                        self.record_work_step(metrics);
                        self.failure("whole audit reply hold", error);
                        return;
                    }
                }
            }
            drop(queue_claim);
            self.result.work_telemetry.retained_progress.action_receipts += held;
            if answered {
                metrics.outcome = WorkOutcome::AlreadyComplete;
            }
            if stale {
                metrics.outcome = WorkOutcome::InputsChanged;
            }
            if rejected {
                metrics.outcome = WorkOutcome::Rejected;
            }
            if held > 0 {
                metrics.outcome = WorkOutcome::NeedsAction;
            }
            if !completed.is_empty() {
                // A review its recording finds no address for holds only the subjects recording
                // with it; the rest of the batch records without them.
                let mut unplaced: Vec<(WholeSubject, &Vec<usize>, String)> = Vec::new();
                let recorded = loop {
                    let results = lk_graph::audit::AuditResults {
                        assessments: completed
                            .iter()
                            .map(|(assessment, _, _, _)| assessment.clone())
                            .collect(),
                        reviews: completed
                            .iter()
                            .filter_map(|(_, _, _, review)| review.clone())
                            .collect(),
                    };
                    let recorded = crate::commands::audit::record_controlled(
                        &session,
                        &self.config,
                        &self.config_revision,
                        results,
                        |assessment, _, mutation| {
                            completed
                                .iter()
                                .find(|(result, _, _, _)| result.path == assessment.path)
                                .expect("assembled assessment belongs to captured input")
                                .1
                                .guard(mutation);
                            // What the subjects held back read stays guarded, so no review takes
                            // an absence their holds guard.
                            if completed
                                .first()
                                .is_some_and(|(first, _, _, _)| first.path == assessment.path)
                            {
                                for (held, _, _) in &unplaced {
                                    held.guard(mutation);
                                }
                            }
                            Ok(())
                        },
                        self.supervisor.read_control(),
                    );
                    let error = match recorded {
                        Ok(recorded) => break Ok(Some(recorded)),
                        Err(error) => error,
                    };
                    let Some((review, assessments)) =
                        crate::commands::audit::review_address_taken(&error)
                    else {
                        break Err(error);
                    };
                    let before = completed.len();
                    completed.retain_mut(|(assessment, fresh, indices, _)| {
                        if !assessments.contains(&assessment.path) {
                            return true;
                        }
                        unplaced.push((
                            fresh.clone(),
                            *indices,
                            format!(
                                "{}; its proposed review {review} was refused: {error}",
                                assessment.reason
                            ),
                        ));
                        false
                    });
                    if completed.len() == before {
                        break Err(error);
                    }
                    if completed.is_empty() {
                        break Ok(None);
                    }
                };
                match recorded {
                    Ok(recorded) => {
                        if let Some(recorded) = recorded {
                            self.record_audit_reviews(recorded.reviews);
                        }
                    }
                    Err(error) => {
                        self.record_work_step(metrics);
                        self.failure("whole audit publication", error);
                        return;
                    }
                }
                if !completed.is_empty() {
                    for (_, _, indices, _) in completed {
                        for index in indices {
                            self.audit_batch
                                .get_or_insert_with(Vec::new)
                                .push(batch[*index].clone());
                            pending.remove(index);
                        }
                    }
                    metrics.outcome = WorkOutcome::Staged;
                    self.record("whole audit publication", StageState::Completed, None);
                }
                if !unplaced.is_empty() {
                    if let Err(error) = self.hold_unplaced_reviews(&session, &unplaced) {
                        self.record_work_step(metrics);
                        self.failure("whole audit action publication", error);
                        return;
                    }
                    self.result.work_telemetry.retained_progress.action_receipts += unplaced.len();
                    for (fresh, indices, reason) in unplaced {
                        self.deferred(
                            "whole audit action",
                            format!("{}: {reason}", fresh.candidate.path),
                        );
                        self.count_audit_deferral(&fresh.candidate.path, None);
                        for index in indices {
                            pending.remove(index);
                        }
                    }
                    metrics.outcome = WorkOutcome::NeedsAction;
                }
            }
            metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
            self.record_work_step(metrics);
            drop(session);
            if stale {
                self.record("whole audit replanning", StageState::Skipped, Some("selected inputs changed; discard the old judgment and reread current inputs within the same run budget".into()));
            }
            if !self.settle_slots(batch, &bindings, &settled, &mut pending) {
                return;
            }
        }
        if self.audit_batch.as_ref().is_none_or(Vec::is_empty) {
            self.result.audit = Some(Vec::new());
        }
    }
}

/// Whether the subject's current input is assessed, so that no audit route sends it (`audit_plan`
/// selects only subjects that are due).
fn is_settled(candidate: &lk_graph::audit::AuditCandidate) -> bool {
    candidate.reason == lk_graph::audit::AuditReason::Current
}

/// Whether a candidate's screened discovery has undecided rows again, as after an edit to a
/// candidate while its subject's host ran: its ready-only capture would refuse it.
fn screening_reopened(candidate: &lk_graph::audit::AuditCandidate) -> bool {
    candidate
        .discovery
        .as_ref()
        .and_then(|discovery| discovery.selection.as_ref())
        .is_some_and(|progress| !progress.is_ready())
}
