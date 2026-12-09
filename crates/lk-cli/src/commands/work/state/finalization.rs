use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FinalizationActionHistory {
    schema: String,
    work_id: String,
    #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
    actions: BTreeMap<String, String>,
}

impl FinalizationActionHistory {
    pub(super) fn decode(raw: &str, work: &Work) -> miette::Result<Self> {
        let history: Self = crate::commands::work::receipt::decode(raw).map_err(fail)?;
        if history.schema != "work-finalization-action-history-v1"
            || history.work_id != work.plan.id
            || history.actions.is_empty()
        {
            return Err(fail(
                "invalid finalization action history identity or schema",
            ));
        }
        let mut actions = Vec::new();
        for (digest, raw) in &history.actions {
            if *digest != lk_core::rss_original::digest(raw.as_bytes()) {
                return Err(fail(
                    "finalization action history bytes differ from their digest",
                ));
            }
            actions.push(FinalizationAction::decode(raw, work)?);
        }
        if conflicting(&actions) {
            return Err(fail(
                "conflicting finalization actions for the same request",
            ));
        }
        Ok(history)
    }
}

/// Whether two of `actions` judge the same request differently, which no store writes.
fn conflicting(actions: &[FinalizationAction]) -> bool {
    let mut requests = BTreeMap::new();
    actions.iter().any(|action| {
        requests
            .insert(&action.request_revision, action)
            .is_some_and(|prior| prior != action)
    })
}

pub(super) struct CapturedActions {
    active: Option<String>,
    history: Option<String>,
    actions: Vec<FinalizationAction>,
}

impl CapturedActions {
    fn load(root: &Path, work: &Work) -> miette::Result<Self> {
        require_settled(root)?;
        let path = work_path(&work.plan.id, "finalization-action.json")?;
        let history_path = work_path(&work.plan.id, "finalization-action-history.json")?;
        let active = read_hold(root, &path)?;
        let history = read_hold(root, &history_path)?;
        // A history that does not decode names itself; any other refusal names the current
        // receipt, whose earlier judgments the history keeps.
        if let Some(raw) = &history {
            FinalizationActionHistory::decode(raw, work).map_err(|error| {
                crate::commands::work::host::DamagedHold::report(&history_path, error)
            })?;
        }
        Self::decode(active, history, work)
            .map_err(|error| crate::commands::work::host::DamagedHold::report(&path, error))
    }

    pub(super) fn decode(
        active: Option<String>,
        history: Option<String>,
        work: &Work,
    ) -> miette::Result<Self> {
        if history.is_some() && active.is_none() {
            return Err(fail(
                "finalization action history requires its current receipt",
            ));
        }
        let mut actions = Vec::new();
        if let Some(raw) = &active {
            actions.push(FinalizationAction::decode(raw, work)?);
        }
        if let Some(raw) = &history {
            for raw in FinalizationActionHistory::decode(raw, work)?
                .actions
                .values()
            {
                actions.push(FinalizationAction::decode(raw, work)?);
            }
        }
        if conflicting(&actions) {
            return Err(fail(
                "conflicting finalization actions for the same request",
            ));
        }
        Ok(Self {
            active,
            history,
            actions,
        })
    }
}

impl Work {
    #[cfg(test)]
    pub fn load_finalization_action(
        &self,
        root: &Path,
        request: &Value,
    ) -> miette::Result<Option<String>> {
        Ok(self
            .finalization_action_for(root, request, &request["work"]["result_revision"])?
            .map(|action| action.reason))
    }

    fn finalization_action_for(
        &self,
        root: &Path,
        request: &Value,
        completion_revision: &Value,
    ) -> miette::Result<Option<FinalizationAction>> {
        let captured = CapturedActions::load(root, self)?;
        let request_revision =
            lk_core::rss_original::digest(&serde_json::to_vec(request).map_err(fail)?);
        let Some(action) = captured
            .actions
            .iter()
            .find(|action| action.request_revision == request_revision)
        else {
            return Ok(None);
        };
        if completion_revision.as_str() != Some(action.completion_revision.as_str()) {
            return Err(crate::commands::work::host::DamagedHold::report(
                &work_path(&self.plan.id, "finalization-action.json")?,
                "finalization action completion differs from its request",
            ));
        }
        Ok(Some(action.clone()))
    }

    /// The needs-action holding this finalization request while it stands: `None` once its
    /// re-judgment came due (`work::rejudgment`), so the request is asked again.
    pub fn standing_finalization_action(
        &self,
        root: &Path,
        request: &Value,
        completion_revision: &Value,
    ) -> miette::Result<Option<String>> {
        Ok(self
            .finalization_action_for(root, request, completion_revision)?
            .and_then(|action| super::super::rejudgment::standing(action.judged, action.reason)))
    }

    #[cfg(test)]
    pub fn plan_finalization_action(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        expected: &Value,
        request: &Value,
        reason: String,
    ) -> miette::Result<MutationPlan> {
        self.plan_finalization_action_for(
            root,
            resources,
            expected,
            request,
            reason,
            CompletionKind::Root,
        )
    }

    pub(in crate::commands::work) fn plan_finalization_action_for(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        expected: &Value,
        request: &Value,
        reason: String,
        kind: CompletionKind,
    ) -> miette::Result<MutationPlan> {
        let completed = self.capture_native_completion(root, resources, kind)?;
        if completed.result() != expected {
            return Err(fail(
                "completed observations changed before recording required finalization action",
            ));
        }
        let mut action = FinalizationAction {
            schema: match completed.kind() {
                CompletionKind::Root => "bounded-finalization-action-v1",
                CompletionKind::Frontier => "frontier-finalization-action-v1",
            }
            .into(),
            work_id: self.plan.id.clone(),
            root_node: completed.root_node.clone(),
            completion_revision: completed.completion_revision()?,
            request_revision: lk_core::rss_original::digest(
                &serde_json::to_vec(request).map_err(fail)?,
            ),
            reason,
            judged: None,
        };
        let path = work_path(&self.plan.id, "finalization-action.json")?;
        let captured = CapturedActions::load(root, self)?;
        let prior = captured
            .actions
            .iter()
            .find(|prior| prior.request_revision == action.request_revision);
        action.judged = Some(super::super::rejudgment::Judged::recorded(
            prior.map(|prior| prior.judged),
        ));
        // A hold that came due was asked again, and its new answer replaces it.
        if prior.is_some_and(|prior| {
            prior != &action && super::super::rejudgment::held_until(prior.judged).is_some()
        }) {
            return Err(fail(
                "conflicting finalization actions for the same request",
            ));
        }
        let raw = encoded(&action)?;
        FinalizationAction::decode(&raw, self)?;
        let history_path = work_path(&self.plan.id, "finalization-action-history.json")?;
        let mut plan = MutationPlan::default();
        completed.plan_read_guards(&mut plan);
        if let Some(before) = &captured.active
            && before != &raw
        {
            let mut history = match &captured.history {
                Some(raw) => FinalizationActionHistory::decode(raw, self)?,
                None => FinalizationActionHistory {
                    schema: "work-finalization-action-history-v1".into(),
                    work_id: self.plan.id.clone(),
                    actions: BTreeMap::new(),
                },
            };
            // The history keeps the actions of the Work's other requests, which still hold
            // them; a new judgment of the same request replaces its earlier one.
            history.actions.retain(|_, kept| {
                FinalizationAction::decode(kept, self)
                    .is_ok_and(|kept| kept.request_revision != action.request_revision)
            });
            if FinalizationAction::decode(before, self)?.request_revision != action.request_revision
            {
                history.actions.insert(
                    lk_core::rss_original::digest(before.as_bytes()),
                    before.clone(),
                );
            }
            match captured.history {
                Some(before) if history.actions.is_empty() => plan.remove(history_path, before),
                None if history.actions.is_empty() => plan.require_absent(history_path),
                before => {
                    let after = encoded(&history)?;
                    if before.as_deref() == Some(after.as_str()) {
                        plan.require(history_path, after, lk_vault::Pin::Editable);
                    } else {
                        plan.publish_expected(root, history_path, before, after)
                            .map_err(fail)?;
                    }
                }
            }
        } else {
            match captured.history {
                Some(raw) => plan.require(history_path, raw, lk_vault::Pin::Editable),
                None => plan.require_absent(history_path),
            }
        }
        if captured.active.as_deref() == Some(raw.as_str()) {
            plan.require(path, raw, lk_vault::Pin::Editable);
        } else {
            plan.publish_expected(root, path, captured.active, raw)
                .map_err(fail)?;
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{context, finish, limits, resources};
    use super::*;

    #[test]
    fn a_needs_action_stands_until_its_rejudgment_and_a_new_answer_renews_it() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        finish(&work, &session, &source);
        let completed = work.result(root.path(), &source).unwrap();
        let request = json!({"work":completed});
        let record = |reason: &str| {
            let plan = work.plan_finalization_action_for(
                root.path(),
                &source,
                &completed,
                &request,
                reason.into(),
                CompletionKind::Root,
            )?;
            session.apply(plan).unwrap();
            miette::Result::<()>::Ok(())
        };
        let standing = || {
            work.standing_finalization_action(root.path(), &request, &completed["result_revision"])
                .unwrap()
        };
        let active = root
            .path()
            .join(work_path(&work.plan.id, "finalization-action.json").unwrap());
        let day = jiff::SignedDuration::from_hours(24);
        record("First judgment.").unwrap();
        assert!(
            standing()
                .unwrap()
                .starts_with("First judgment.; asked again automatically after")
        );
        assert!(
            record("Another judgment.").is_err(),
            "a standing hold refuses a different answer to its request"
        );
        super::super::super::rejudgment::age(&active, day);
        assert_eq!(standing(), None, "a day later its request is asked again");
        record("Second judgment.").unwrap();
        let reason = standing().unwrap();
        assert!(reason.starts_with("Second judgment.;"), "{reason}");
        super::super::super::rejudgment::age(&active, day);
        assert!(
            standing().is_some(),
            "a renewed hold stands for two days, not one"
        );
        super::super::super::rejudgment::age(&active, day);
        assert_eq!(standing(), None);
    }

    #[test]
    fn replacement_retains_exact_actions_and_guards_both_files() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        finish(&work, &session, &source);
        let completed = work.result(root.path(), &source).unwrap();
        let first = json!({"work":completed,"rules":"first"});
        let second = json!({"work":completed,"rules":"second"});
        session
            .apply(
                work.plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &first,
                    "First exact hold.".into(),
                )
                .unwrap(),
            )
            .unwrap();
        let active_path = work_path(&work.plan.id, "finalization-action.json").unwrap();
        let history_path = work_path(&work.plan.id, "finalization-action-history.json").unwrap();
        let old = std::fs::read_to_string(root.path().join(&active_path)).unwrap();
        let mutation = work
            .plan_finalization_action(
                root.path(),
                &source,
                &completed,
                &second,
                "Second exact hold.".into(),
            )
            .unwrap();
        std::fs::write(root.path().join(&history_path), "{}").unwrap();
        assert!(session.apply(mutation).is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join(&active_path)).unwrap(),
            old
        );
        std::fs::remove_file(root.path().join(&history_path)).unwrap();
        session
            .apply(
                work.plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &second,
                    "Second exact hold.".into(),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            work.load_finalization_action(root.path(), &first)
                .unwrap()
                .as_deref(),
            Some("First exact hold.")
        );
        assert_eq!(
            work.load_finalization_action(root.path(), &second)
                .unwrap()
                .as_deref(),
            Some("Second exact hold.")
        );
        let history_raw = std::fs::read_to_string(root.path().join(&history_path)).unwrap();
        let history = FinalizationActionHistory::decode(&history_raw, &work).unwrap();
        assert_eq!(history.actions.values().collect::<Vec<_>>(), vec![&old]);
        let active = std::fs::read_to_string(root.path().join(&active_path)).unwrap();
        FinalizationAction::decode(&active, &work).unwrap();
        let unchanged = work
            .plan_finalization_action(
                root.path(),
                &source,
                &completed,
                &second,
                "Second exact hold.".into(),
            )
            .unwrap();
        std::fs::write(root.path().join(&active_path), format!("{active}\n")).unwrap();
        assert!(session.apply(unchanged).is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join(&history_path)).unwrap(),
            history_raw
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(&active_path)).unwrap(),
            format!("{active}\n")
        );
        std::fs::write(root.path().join(&active_path), &active).unwrap();
        let mut corrupt: Value = serde_json::from_str(&history_raw).unwrap();
        let digest = lk_core::rss_original::digest(old.as_bytes());
        corrupt["actions"][&digest] = json!(format!("{old}\n"));
        let duplicate = history_raw.replacen(
            &format!("\"{digest}\":"),
            &format!("\"{digest}\":null,\"{digest}\":"),
            1,
        );
        for raw in ["{}".into(), encoded(&corrupt).unwrap(), duplicate] {
            std::fs::write(root.path().join(&history_path), &raw).unwrap();
            assert!(work.load_finalization_action(root.path(), &second).is_err());
            assert!(
                work.plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &second,
                    "Second exact hold.".into()
                )
                .is_err()
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(&active_path)).unwrap(),
                active
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(&history_path)).unwrap(),
                raw
            );
        }
    }

    #[test]
    fn interrupted_replacement_recovers_history_and_current_receipt_together() {
        for completed_edits in [0, 1, 2] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let source = resources();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            finish(&work, &session, &source);
            let completed = work.result(root.path(), &source).unwrap();
            let first = json!({"work":completed,"rules":"first"});
            let second = json!({"work":completed,"rules":"second"});
            session
                .apply(
                    work.plan_finalization_action(
                        root.path(),
                        &source,
                        &completed,
                        &first,
                        "First hold.".into(),
                    )
                    .unwrap(),
                )
                .unwrap();
            let mutation = work
                .plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &second,
                    "Second hold.".into(),
                )
                .unwrap();
            let plan_revision = lk_core::concept::file_revision(&encoded(&mutation).unwrap());
            let mutation = serde_json::to_value(mutation).unwrap();
            let steps = mutation["steps"].as_array().unwrap();
            let first_edit = steps
                .iter()
                .position(|step| {
                    step["kind"] == "create"
                        || (step["kind"] == "edit" && step["before"] != step["after"])
                })
                .unwrap();
            for step in steps.iter().skip(first_edit).take(completed_edits) {
                std::fs::write(
                    root.path().join(step["path"].as_str().unwrap()),
                    step["after"].as_str().unwrap(),
                )
                .unwrap();
            }
            let count = first_edit + completed_edits;
            let journal = root.path().join(".lorekeeper/mutation");
            std::fs::write(
                journal.join("pending.json"),
                encoded(&json!({"version":1,"plan":mutation})).unwrap(),
            )
            .unwrap();
            std::fs::write(journal.join("progress.json"), encoded(&json!({"plan_revision":plan_revision,"completed":count,"checksum":lk_core::concept::file_revision(&format!("{plan_revision}:{count}"))})).unwrap()).unwrap();
            drop(session);
            assert!(work.load_finalization_action(root.path(), &first).is_err());
            let _session = MutationSession::acquire(root.path()).unwrap();
            assert_eq!(
                work.load_finalization_action(root.path(), &first)
                    .unwrap()
                    .as_deref(),
                Some("First hold.")
            );
            assert_eq!(
                work.load_finalization_action(root.path(), &second)
                    .unwrap()
                    .as_deref(),
                Some("Second hold.")
            );
            assert!(!journal.join("pending.json").exists());
        }
    }
}
