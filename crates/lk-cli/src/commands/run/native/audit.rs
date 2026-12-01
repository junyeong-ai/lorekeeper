use super::*;

impl Runner<'_> {
    pub(super) fn current_audit_subjects(
        &mut self,
        batch: &[lk_graph::audit::AuditCandidate],
    ) -> miette::Result<Vec<lk_graph::audit::AuditCandidate>> {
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
            batch,
            workflow.id(),
            self.supervisor.read_control(),
        )
        .map_err(typed_error)?;
        for (original, subject) in batch.iter().zip(&current) {
            self.audit_replans.inherit(&original.path, &subject.path);
        }
        Ok(current)
    }

    /// Resolves `originals` to their current subjects, leaving out each one a writer removed
    /// from the vault (`AuditSubjectRemoved`), which is deferred and counted: the positions of
    /// `originals` kept, and their current subjects in that order.
    fn current_audit_subjects_kept(
        &mut self,
        originals: &[lk_graph::audit::AuditCandidate],
    ) -> miette::Result<(Vec<usize>, Vec<lk_graph::audit::AuditCandidate>)> {
        let mut kept = (0..originals.len()).collect::<Vec<_>>();
        loop {
            let batch = kept
                .iter()
                .map(|position| originals[*position].clone())
                .collect::<Vec<_>>();
            let error = match self.current_audit_subjects(&batch) {
                Ok(current) => return Ok((kept, current)),
                Err(error) => error,
            };
            let Some(lk_graph::GraphError::AuditSubjectRemoved(path)) =
                error.downcast_ref::<lk_graph::GraphError>()
            else {
                return Err(error);
            };
            let Some(position) = kept
                .iter()
                .position(|position| originals[*position].path == *path)
            else {
                return Err(error);
            };
            let removed = &originals[kept.remove(position)];
            self.defer_removed_audit_subject(&removed.path.clone(), Some(&removed.clone()));
        }
    }

    /// Records that a writer assessed a selected subject's current input, which leaves the batch
    /// with that assessment kept.
    pub(super) fn record_settled_audit_subject(&mut self, path: String) {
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
            let current = match self.current_audit_subjects(&originals) {
                Ok(current) => current,
                Err(error) => match error.downcast_ref::<lk_graph::GraphError>() {
                    // A subject a writer removed since it was planned leaves the batch; its
                    // peers are resolved again without it.
                    Some(lk_graph::GraphError::AuditSubjectRemoved(path)) => {
                        let path = path.clone();
                        let planned = originals.iter().find(|original| original.path == path);
                        self.defer_removed_audit_subject(&path, planned);
                        pending.retain(|index| batch[*index].path != path);
                        continue;
                    }
                    _ => {
                        self.failure("audit fresh scope", error);
                        return;
                    }
                },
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
                // A page a subject reads changed after its capture: that subject is deferred,
                // and the rest are captured and measured again.
                Err(error) => {
                    let changed = match error.downcast_ref::<lk_graph::GraphError>() {
                        Some(lk_graph::GraphError::AuditSubjectInputChanged {
                            subject, ..
                        }) => subjects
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
                        outcome => break outcome,
                    }
                };
                match outcome {
                    WorkStep::Staged => {
                        let Some((session, _)) =
                            self.mutation_session("bounded audit publication").await
                        else {
                            return;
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
                            Ok(_) => {
                                self.record(
                                    "bounded audit publication",
                                    StageState::Completed,
                                    None,
                                );
                            }
                            Err(error) => {
                                let Some(reason) =
                                    crate::commands::audit::assessment_blocker(&error)
                                else {
                                    self.failure("bounded audit publication", error);
                                    return;
                                };
                                self.deferred("bounded audit assessment", reason);
                                self.count_audit_deferral(&subjects[0].candidate.path, None);
                                for index in &slots[0] {
                                    pending.remove(index);
                                }
                                continue;
                            }
                        }
                        for index in &slots[0] {
                            self.audit_batch
                                .get_or_insert_with(Vec::new)
                                .push(batch[*index].clone());
                            pending.remove(index);
                        }
                    }
                    WorkStep::Replan => {
                        for index in &slots[0] {
                            if !self.audit_replans.try_spend(&bindings[*index]) {
                                self.defer_audit_inputs(&batch[*index], AUDIT_UNSTABLE.into());
                                pending.remove(index);
                            }
                        }
                        // Carry a proven survivor's budget before a workflow checkpoint; a subject
                        // a writer removed leaves the batch.
                        let remaining = slots[0]
                            .iter()
                            .copied()
                            .filter(|index| pending.contains(index))
                            .collect::<Vec<_>>();
                        let originals = remaining
                            .iter()
                            .map(|index| batch[*index].clone())
                            .collect::<Vec<_>>();
                        if !remaining.is_empty() {
                            match self.current_audit_subjects_kept(&originals) {
                                Ok((kept, _)) => {
                                    for (position, index) in remaining.iter().enumerate() {
                                        if !kept.contains(&position) {
                                            pending.remove(index);
                                        }
                                    }
                                }
                                Err(error) => {
                                    self.failure("audit fresh scope", error);
                                    return;
                                }
                            }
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
            let response = match self
                .request_result(&request, &execution::audit::schema(), &mut metrics)
                .await
            {
                Some(ResultReply::Complete(response)) => response,
                Some(ResultReply::HostUnavailable(reason)) => {
                    self.record_work_step(metrics);
                    self.defer_audit_for_host(
                        subjects
                            .iter()
                            .map(|subject| subject.candidate.path.as_str()),
                        &reason,
                    );
                    return;
                }
                Some(ResultReply::InvocationFailed(failure)) => {
                    let originals = slots
                        .iter()
                        .map(|indices| batch[indices[0]].clone())
                        .collect::<Vec<_>>();
                    self.hold_failed_request(&mut metrics, |runner, session| {
                        // A subject removed or changed since the request holds nothing; its
                        // peers' exact inputs are held.
                        let (kept, fresh) = runner.current_audit_subjects_kept(&originals)?;
                        let mut plan = lk_vault::MutationPlan::default();
                        let mut held = Vec::new();
                        for (position, candidate) in kept.into_iter().zip(fresh) {
                            let subject = &subjects[position];
                            // Reopened screening is changed input: it is prepared afresh. A
                            // subject a writer assessed meanwhile is settled.
                            if screening_reopened(&candidate) || is_settled(&candidate) {
                                continue;
                            }
                            let current = match capture_controlled(
                                session.root(),
                                &runner.config,
                                &runner.config_revision,
                                &candidate,
                                runner.supervisor.read_control(),
                            ) {
                                Ok(current) => current,
                                // A changed input holds nothing; the next capture judges it
                                // afresh.
                                Err(error) if is_semantic_context_changed(&error) => continue,
                                // An outgrown one holds nothing either, and leaves the run as
                                // its capture would.
                                Err(error) if is_audit_capacity(&error) => {
                                    runner.defer_audit_capacity(&candidate, &error);
                                    continue;
                                }
                                Err(error) => return Err(error),
                            };
                            if subject.same_input(&current) {
                                let binding = current.plan_failure_hold(
                                    session.root(),
                                    &request,
                                    failure.clone(),
                                    &mut plan,
                                )?;
                                held.push((candidate.path, binding));
                            }
                        }
                        session.apply(plan).map_err(typed_error)?;
                        held.into_iter()
                            .map(|(path, binding)| {
                                let reason = binding.held(session.root())?.ok_or_else(|| {
                                    miette::miette!("audit assessment hold changed after recording")
                                })?;
                                runner.count_audit_deferral(&path, None);
                                Ok(format!("{path}: {reason}"))
                            })
                            .collect::<miette::Result<_>>()
                            .map(FailedRequest::Held)
                    })
                    .await;
                    self.record_work_step(metrics);
                    return;
                }
                None => {
                    self.record_work_step(metrics);
                    return;
                }
            };
            let judgments = match execution::audit::decode_batch(response, count) {
                Ok(judgments) => judgments,
                Err(error) => {
                    self.record_work_step(metrics);
                    self.failure("whole audit response", error);
                    return;
                }
            };
            let started = Instant::now();
            let Some((session, _)) = self.mutation_session("whole audit publication").await else {
                self.record_work_step(metrics);
                return;
            };
            let originals = slots
                .iter()
                .map(|indices| batch[indices[0]].clone())
                .collect::<Vec<_>>();
            // A subject a writer removed while the host ran leaves the batch; its peers'
            // judgments are checked and recorded.
            let (kept, fresh) = match self.current_audit_subjects_kept(&originals) {
                Ok(resolved) => resolved,
                Err(error) => {
                    self.record_work_step(metrics);
                    self.failure("audit fresh scope", error);
                    return;
                }
            };
            for (position, indices) in slots.iter().enumerate() {
                if !kept.contains(&position) {
                    for index in indices {
                        pending.remove(index);
                    }
                }
            }
            let mut judgments = judgments.into_iter().map(Some).collect::<Vec<_>>();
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
            let mut actions = lk_vault::MutationPlan::default();
            let mut held = 0;
            let mut action_holds = Vec::new();
            let mut reply_holds = Vec::new();
            let mut completed = Vec::new();
            // Whether a judgment answered inputs that changed while its host ran.
            let mut stale = false;
            for (position, candidate) in kept.into_iter().zip(fresh) {
                let (subject, indices) = (&subjects[position], &slots[position]);
                let judgment = judgments[position]
                    .take()
                    .expect("one judgment per subject");
                // A writer assessed the subject while the host ran: its assessment is kept.
                if is_settled(&candidate) {
                    for index in indices {
                        pending.remove(index);
                    }
                    self.record_settled_audit_subject(candidate.path);
                    continue;
                }
                // A candidate edited while the host ran reopens screening: the judgment then
                // answers reads that changed, like any other changed input.
                let fresh = if screening_reopened(&candidate) {
                    None
                } else {
                    match capture_controlled(
                        &self.root,
                        &self.config,
                        &self.config_revision,
                        &candidate,
                        self.supervisor.read_control(),
                    ) {
                        Ok(fresh) => Some(fresh),
                        // A page its inputs read changed after resolution: the judgment is stale.
                        Err(error) if is_semantic_context_changed(&error) => None,
                        // Inputs that outgrew their bounds while the host ran: the judgment is
                        // discarded and the subject leaves the batch; its peers record.
                        Err(error) if is_audit_capacity(&error) => {
                            self.defer_audit_capacity(&candidate, &error);
                            for index in indices {
                                pending.remove(index);
                            }
                            continue;
                        }
                        Err(error) => {
                            self.record_work_step(metrics);
                            self.failure("audit input revalidation", error);
                            return;
                        }
                    }
                };
                let Some(fresh) = fresh.filter(|fresh| subject.same_input(fresh)) else {
                    stale = true;
                    for index in indices {
                        if !self.audit_replans.try_spend(&bindings[*index]) {
                            self.defer_audit_inputs(&batch[*index], AUDIT_UNSTABLE.into());
                            pending.remove(index);
                        }
                    }
                    self.record("whole audit replanning", StageState::Skipped, Some("selected inputs changed; discard the old judgment and reread current inputs within the same run budget".into()));
                    continue;
                };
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
                let assessment = match judgment {
                    Judgment::Complete {
                        disposition,
                        reason,
                    } => match fresh.assessment(disposition, reason) {
                        Ok(assessment) => Ok(assessment),
                        Err(error) => match crate::commands::audit::assessment_blocker(&error) {
                            Some(reason) => Err(reason),
                            None => {
                                self.record_work_step(metrics);
                                self.failure("audit assembly", error);
                                return;
                            }
                        },
                    },
                    Judgment::NeedsAction(reason) => Err(reason),
                };
                match assessment {
                    Ok(assessment) => {
                        completed.push((assessment, fresh, indices));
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
                let results = lk_graph::audit::AuditResults {
                    assessments: completed
                        .iter()
                        .map(|(assessment, _, _)| assessment.clone())
                        .collect(),
                };
                let recorded = crate::commands::audit::record_controlled(
                    &session,
                    &self.config,
                    &self.config_revision,
                    results,
                    |assessment, mutation| {
                        completed
                            .iter()
                            .find(|(result, _, _)| result.path == assessment.path)
                            .expect("assembled assessment belongs to captured input")
                            .1
                            .guard(mutation);
                        Ok(())
                    },
                    self.supervisor.read_control(),
                );
                if let Err(error) = recorded {
                    self.record_work_step(metrics);
                    self.failure("whole audit publication", error);
                    return;
                }
                for (_, _, indices) in completed {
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
            metrics.revalidation_record_duration_ms = Some(started.elapsed().as_millis() as u64);
            self.record_work_step(metrics);
        }
        if self.audit_batch.as_ref().is_none_or(Vec::is_empty) {
            self.result.audit = Some(Vec::new());
        }
    }
}

/// Whether the subject's current input is assessed, so that no audit route sends it (`audit_plan`
/// selects only subjects that are due).
pub(super) fn is_settled(candidate: &lk_graph::audit::AuditCandidate) -> bool {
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
