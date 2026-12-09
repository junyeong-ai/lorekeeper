use super::*;
use crate::commands::work::host::{DamagedHold, HostAnswers};
use crate::commands::work::rejudgment::Judged;

mod rejection;
pub(super) use rejection::path as rejection_path;
pub(crate) use rejection::{
    ObservationCandidate, ObservationRecordPlan, ObservationRejections, ObservationViolation,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputCapacity {
    pub actual_bytes: usize,
    pub max_bytes: usize,
}

impl std::fmt::Display for OutputCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "worker output requires {} bytes, above its {} byte allowance; no observation was recorded",
            self.actual_bytes, self.max_bytes
        )
    }
}

impl OutputCapacity {
    /// Whether this names an allowance a request of `work` sets and an answer above it: a result
    /// allowance, within the result bound, or the whole observation a finalizer leaves a root
    /// replacement, below the input bound that finalizer exceeded.
    fn is_rejection_for(&self, work: &Work) -> bool {
        self.max_bytes > 0
            && self.actual_bytes > self.max_bytes
            && (self.max_bytes <= work.plan.max_result_bytes
                || self.max_bytes < work.max_input_bytes)
    }
}

impl std::error::Error for OutputCapacity {}
impl miette::Diagnostic for OutputCapacity {}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InspectionActions {
    schema: String,
    work_id: String,
    #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
    actions: BTreeMap<String, InspectionAction>,
}

#[derive(Clone, Copy, PartialEq)]
enum InspectionActionUse {
    Admission,
    #[cfg(unix)]
    Refinement,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InspectionAction {
    pub input_revision: String,
    pub request_revision: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<OutputCapacity>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "refinement_response"
    )]
    pub refinement_request: Option<RefinementResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged: Option<Judged>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RefinementResponse {
    pub response_revision: String,
    pub response_json_bytes: usize,
}

fn refinement_response<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<RefinementResponse>, D::Error> {
    RefinementResponse::deserialize(deserializer).map(Some)
}

impl InspectionAction {
    pub(super) fn build(request: &Value, contract: &str, reason: String) -> miette::Result<Self> {
        Ok(Self {
            input_revision: request["input_revision"]
                .as_str()
                .ok_or_else(|| fail("inspection request has no input revision"))?
                .into(),
            request_revision: request_revision(request, contract)?,
            reason,
            capacity: None,
            refinement_request: None,
            judged: None,
        })
    }

    pub(super) fn validate(&self, work: &Work) -> miette::Result<()> {
        require_id(&self.input_revision)?;
        require_id(&self.request_revision)?;
        nonblank(&self.reason)?;
        if let Some(response) = &self.refinement_request {
            require_id(&response.response_revision)?;
            if work.plan.max_part_characters.is_none()
                || response.response_json_bytes == 0
                || response.response_json_bytes > work.plan.max_result_bytes
                || self.capacity.is_some()
            {
                return Err(fail("invalid inspection refinement request"));
            }
        }
        if let Some(capacity) = &self.capacity
            && !capacity.is_rejection_for(work)
        {
            return Err(fail("invalid inspection capacity rejection"));
        }
        Ok(())
    }
}

impl InspectionActions {
    #[cfg(unix)]
    pub(super) fn build_refinement(
        work: &Work,
        node: &str,
        action: InspectionAction,
    ) -> miette::Result<String> {
        action.validate(work)?;
        let raw = encoded(&Self {
            schema: "inspection-actions-v3".into(),
            work_id: work.plan.id.clone(),
            actions: BTreeMap::from([(node.into(), action)]),
        })?;
        if raw.len() > work.max_input_bytes {
            return Err(InputCapacity {
                actual_bytes: raw.len(),
                max_bytes: work.max_input_bytes,
            }
            .into());
        }
        Ok(raw)
    }

    #[cfg(unix)]
    pub(super) fn matching_action(
        &self,
        work: &Work,
        request: &Value,
        contract: &str,
    ) -> miette::Result<Option<InspectionAction>> {
        if self
            .judgment(work, request, contract, InspectionActionUse::Refinement)?
            .is_none()
        {
            return Ok(None);
        }
        Ok(self
            .actions
            .get(request["node_id"].as_str().expect("validated node"))
            .cloned())
    }
    /// The compaction each refusal for size asks, by node.
    pub(super) fn compactions(
        &self,
    ) -> impl Iterator<Item = (&str, super::compaction::Compaction)> {
        self.actions.iter().filter_map(|(node, action)| {
            action.capacity.as_ref().map(|capacity| {
                (
                    node.as_str(),
                    super::compaction::Compaction::from_capacity(&action.input_revision, capacity),
                )
            })
        })
    }

    /// The Work's stored actions; a record that does not decode is a `DamagedHold`.
    pub(super) fn load(root: &Path, work: &Work) -> miette::Result<Option<Self>> {
        let path = work_path(&work.plan.id, "inspection-actions.json")?;
        read_hold(root, &path)?
            .map(|raw| Self::decode(&raw, work).map_err(|error| DamagedHold::report(&path, error)))
            .transpose()
    }

    pub(super) fn decode(raw: &str, work: &Work) -> miette::Result<Self> {
        let actions: Self = crate::commands::work::receipt::decode(raw).map_err(fail)?;
        if !matches!(
            actions.schema.as_str(),
            "inspection-actions-v1" | "inspection-actions-v2" | "inspection-actions-v3"
        ) || (actions.schema == "inspection-actions-v3"
            && work.plan.max_part_characters.is_none())
            || actions.work_id != work.plan.id
            || actions.actions.is_empty()
        {
            return Err(fail("invalid inspection action receipt identity or schema"));
        }
        let nodes = work.nodes()?;
        for (node, action) in &actions.actions {
            action.validate(work)?;
            if action.refinement_request.is_some() && actions.schema != "inspection-actions-v3" {
                return Err(fail(
                    "refinement request requires its declared action format",
                ));
            }
            if !nodes.iter().any(|candidate| &candidate.id == node) {
                return Err(fail("inspection action names an unknown work node"));
            }
            require_id(&action.input_revision)?;
            require_id(&action.request_revision)?;
            nonblank(&action.reason)?;
            if action.capacity.is_some()
                && !matches!(
                    actions.schema.as_str(),
                    "inspection-actions-v2" | "inspection-actions-v3"
                )
            {
                return Err(fail("invalid inspection capacity rejection"));
            }
        }
        Ok(actions)
    }

    /// The action holding `request`, with the request it was recorded for.
    fn judgment(
        &self,
        work: &Work,
        request: &Value,
        contract: &str,
        usage: InspectionActionUse,
    ) -> miette::Result<Option<Judgment>> {
        let Some(node) = request["node_id"].as_str() else {
            return Err(fail("inspection request has no node identity"));
        };
        let Some(action) = self.actions.get(node) else {
            return Ok(None);
        };
        if action.request_revision != request_revision(request, contract)? {
            // A refusal for size asks the compaction a compacted request carries, so only another
            // action holds that request across contract changes.
            if usage == InspectionActionUse::Admission
                && work.plan.policy == lk_core::semantic::SEMANTIC_POLICY
                && request["work_id"] == work.plan.id
                && request["input_revision"].as_str() == Some(action.input_revision.as_str())
                && !(action.capacity.is_some() && request.get("compaction").is_some())
            {
                let mut input = super::compaction::without_compaction(request);
                input
                    .as_object_mut()
                    .ok_or_else(|| fail("inspection request is not an object"))?
                    .remove("input_revision");
                if revision(&input)? == action.input_revision {
                    return Ok(Some(Judgment {
                        request_revision: action.request_revision.clone(),
                        judged: action.judged,
                        reason: format!(
                            "legacy input remains held under its saved action; the native contract no longer matches, so explicit action is required: {}",
                            action.reason
                        ),
                    }));
                }
            }
            return Ok(None);
        }
        if request["work_id"] != work.plan.id
            || request["input_revision"].as_str() != Some(action.input_revision.as_str())
        {
            return Err(DamagedHold::report(
                &work_path(&work.plan.id, "inspection-actions.json")?,
                "inspection action identity differs from its request",
            ));
        }
        Ok(Some(Judgment {
            request_revision: action.request_revision.clone(),
            judged: action.judged,
            reason: action.reason.clone(),
        }))
    }
}

pub(super) fn request_revision(request: &Value, contract: &str) -> miette::Result<String> {
    revision(&json!({"request":request,"contract":contract}))
}

/// One judgment holding an inspection request, whichever record keeps it: an observation
/// rejection, a needs-action, a refusal for size or a refinement request the Work could not
/// take.
pub(super) struct Judgment {
    pub request_revision: String,
    pub judged: Option<Judged>,
    pub reason: String,
}

/// The records that can hold one Work's inspection requests, each read once.
struct HoldRecords<'a> {
    rejected: Option<&'a ObservationRejections>,
    refinements: Option<&'a super::refinement::Refinements>,
    actions: Option<&'a InspectionActions>,
    attempts: Option<&'a super::attempts::InspectionAttempts>,
    answers: &'a HostAnswers,
}

/// What holds one inspection request: the judgments of it, each standing until its
/// re-judgment comes due, and its host's failure, which stands as its host's answers decide.
struct InspectionHolds {
    judgments: Vec<Judgment>,
    failure: Option<String>,
}

impl HoldRecords<'_> {
    /// Every record holding `request`. A request asked again after one judgment can be held by
    /// another kind of judgment, so each store's is reported.
    fn holds(
        &self,
        work: &Work,
        request: &Value,
        contract: &str,
    ) -> miette::Result<InspectionHolds> {
        let mut judgments = Vec::new();
        if let Some(rejected) = self.rejected
            && let Some((reason, judged)) = rejected.reason(work, request, contract)?
        {
            judgments.push(Judgment {
                request_revision: request_revision(request, contract)?,
                judged,
                reason,
            });
        }
        if let Some(refinements) = self.refinements
            && let Some(action) = refinements.action(work, request, contract)?
        {
            judgments.push(Judgment {
                request_revision: action.request_revision,
                judged: action.judged,
                reason: action.reason,
            });
        }
        if let Some(actions) = self.actions
            && let Some(judgment) =
                actions.judgment(work, request, contract, InspectionActionUse::Admission)?
        {
            judgments.push(judgment);
        }
        let failure = self
            .attempts
            .map(|attempts| attempts.reason(request, contract, self.answers))
            .transpose()?
            .flatten();
        Ok(InspectionHolds { judgments, failure })
    }
}

impl InspectionHolds {
    /// The hold admission keeps: the judgments of each request whose latest judgment stands,
    /// since they judged that request on one schedule, else the failure.
    fn standing(self) -> Option<String> {
        let mut requests: Vec<(String, Option<Judged>, Vec<String>)> = Vec::new();
        for judgment in self.judgments {
            match requests
                .iter_mut()
                .find(|(revision, ..)| *revision == judgment.request_revision)
            {
                Some((_, judged, reasons)) => {
                    *judged = (*judged).max(judgment.judged);
                    reasons.push(judgment.reason);
                }
                None => requests.push((
                    judgment.request_revision,
                    judgment.judged,
                    vec![judgment.reason],
                )),
            }
        }
        let standing = requests
            .into_iter()
            .filter_map(|(_, judged, reasons)| {
                crate::commands::work::rejudgment::standing(judged, reasons.join("; "))
            })
            .collect::<Vec<_>>();
        if standing.is_empty() {
            self.failure
        } else {
            Some(standing.join("; "))
        }
    }

    /// The latest judgment of the request `request_revision` names, when any record holds it.
    pub(super) fn prior(&self, request_revision: &str) -> Option<Option<Judged>> {
        self.judgments
            .iter()
            .filter(|judgment| judgment.request_revision == request_revision)
            .map(|judgment| judgment.judged)
            .max()
    }

    #[cfg(test)]
    fn recorded(self) -> Option<String> {
        if self.judgments.is_empty() {
            return self.failure;
        }
        Some(
            self.judgments
                .into_iter()
                .map(|judgment| judgment.reason)
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

impl Work {
    fn inspection_holds(
        &self,
        root: &Path,
        request: &Value,
        contract: &str,
    ) -> miette::Result<InspectionHolds> {
        let actions = InspectionActions::load(root, self)?;
        let captured = self.capture_refinements(root)?;
        let rejected = ObservationRejections::load(root, self, &captured.nodes)?;
        let attempts = super::attempts::InspectionAttempts::load(root, self, &captured.nodes)?;
        HoldRecords {
            rejected: rejected.as_ref().map(|(_, _, rejected)| rejected),
            refinements: captured.state.as_ref(),
            actions: actions.as_ref(),
            attempts: attempts.as_ref(),
            answers: &HostAnswers::load(root)?,
        }
        .holds(self, request, contract)
    }

    /// Whatever holds `request`, a judgment whose re-judgment came due included.
    #[cfg(test)]
    pub fn load_inspection_hold(
        &self,
        root: &Path,
        request: &Value,
        contract: &str,
    ) -> miette::Result<Option<String>> {
        Ok(self.inspection_holds(root, request, contract)?.recorded())
    }

    /// The hold that keeps `request` from being asked now: a judgment of it only until its
    /// re-judgment comes due (`work::rejudgment`).
    pub fn standing_inspection_hold(
        &self,
        root: &Path,
        request: &Value,
        contract: &str,
    ) -> miette::Result<Option<String>> {
        Ok(self.inspection_holds(root, request, contract)?.standing())
    }

    /// The Work's progress, and the hold that keeps it from being asked now: a standing hold of
    /// its first ready node or of any ready node a record holds.
    pub fn prepare_inspection_admission(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        contract: impl Fn(&Value) -> miette::Result<String>,
    ) -> miette::Result<(WorkProgress, Option<String>)> {
        let actions = InspectionActions::load(root, self)?;
        let evaluated = self.evaluate(root, resources)?;
        let rejected = evaluated
            .raw
            .get(&rejection::path(self)?)
            .map(|pinned| ObservationRejections::decode(&pinned.raw, self, &evaluated.nodes))
            .transpose()?;
        let progress = evaluated.progress()?;
        let attempts = super::attempts::InspectionAttempts::load(root, self, &evaluated.nodes)?;
        let answers = HostAnswers::load(root)?;
        let records = HoldRecords {
            rejected: rejected.as_ref(),
            refinements: evaluated.refinements.as_ref(),
            actions: actions.as_ref(),
            attempts: attempts.as_ref(),
            answers: &answers,
        };
        let ready = super::attempts::probe_first(&progress.ready, attempts.as_ref(), &answers);
        for id in ready {
            if ready.first() != Some(id)
                && !actions
                    .as_ref()
                    .is_some_and(|actions| actions.actions.contains_key(id))
                && !evaluated
                    .refinements
                    .as_ref()
                    .is_some_and(|state| state.has_action_for_node(id))
                && !rejected
                    .as_ref()
                    .is_some_and(|rejected| rejected.has_node(id))
                && !attempts
                    .as_ref()
                    .is_some_and(|attempts| attempts.has_node(id))
            {
                continue;
            }
            let node = evaluated
                .nodes
                .iter()
                .find(|node| &node.id == id)
                .expect("ready node belongs to the evaluated tree");
            let request = self
                .node_request(node, &evaluated)
                .map_err(NodeInputError::report)?;
            if let Some(reason) = records
                .holds(self, &request, &contract(&request)?)?
                .standing()
            {
                return Ok((progress, Some(reason)));
            }
        }
        if !progress.complete
            && let Some(refinements) = &evaluated.refinements
        {
            refinements.available_slots(self)?;
        }
        Ok((progress, None))
    }

    pub fn plan_inspection_action(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
        contract: &str,
        reason: String,
    ) -> miette::Result<MutationPlan> {
        self.plan_inspection_block(
            root,
            resources,
            request,
            contract,
            InspectionAction::build(request, contract, reason)?,
            None,
        )
    }

    pub fn plan_inspection_capacity(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
        contract: &str,
        capacity: OutputCapacity,
        draft: Option<WorkOutput>,
    ) -> miette::Result<MutationPlan> {
        let mut action = InspectionAction::build(request, contract, capacity.to_string())?;
        action.capacity = Some(capacity);
        self.plan_inspection_block(root, resources, request, contract, action, draft)
    }

    #[cfg(unix)]
    pub fn plan_inspection_refinement_hold(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
        contract: &str,
        reason: String,
        response: RefinementResponse,
    ) -> miette::Result<MutationPlan> {
        let mut action = InspectionAction::build(request, contract, reason)?;
        action.refinement_request = Some(response);
        self.plan_inspection_block(root, resources, request, contract, action, None)
    }

    fn plan_inspection_block(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
        contract: &str,
        mut action: InspectionAction,
        draft: Option<WorkOutput>,
    ) -> miette::Result<MutationPlan> {
        action.validate(self)?;
        action.judged = Some(Judged::recorded(
            self.inspection_holds(root, request, contract)?
                .prior(&action.request_revision),
        ));
        let evaluated = self.evaluate(root, resources)?;
        let node = evaluated
            .nodes
            .iter()
            .find(|node| request["node_id"].as_str() == Some(node.id.as_str()))
            .ok_or_else(|| fail("inspection action names an unknown node"))?;
        if !evaluated.ready.contains(&node.id) {
            return Err(fail("inspection action requires an unfinished ready node"));
        }
        let current = self
            .node_request(node, &evaluated)
            .map_err(NodeInputError::report)?;
        if &current != request {
            return Err(fail("inspection action request changed before recording"));
        }
        if current["input_revision"].as_str() != Some(action.input_revision.as_str())
            || request_revision(&current, contract)? != action.request_revision
            || (action.refinement_request.is_some()
                && (node.refinement.is_some() || current["inspection"]["can_refine"] != true))
        {
            return Err(fail("inspection action differs from its current request"));
        }
        // An answer refused for its size that would record but for it is the draft its node's
        // compaction presents, when that request fits its bound and the stored compaction allows
        // it (`Compaction::next_draft`): a refusal under a draft that did not shrink or reached
        // the bound holds, and so does one under a replacement. Otherwise a compaction request
        // a refusal derived is stored with what holds it, so the held request stays the one
        // asked.
        let stored = Self::stored_compaction(node, &action.input_revision, &evaluated);
        let children = match &node.kind {
            NodeKind::Inspect { .. } => Vec::new(),
            NodeKind::Reduce { children } => children
                .iter()
                .map(|id| &evaluated.current[id].output)
                .collect(),
        };
        let drafted = match (draft, &action.capacity) {
            (Some(draft), Some(capacity))
                if super::validate_output(&draft, node, &children).is_ok() =>
            {
                match super::compaction::Compaction::next_draft(
                    stored,
                    &action.input_revision,
                    capacity,
                    draft,
                )? {
                    Some(compaction) => {
                        let mut presented = super::compaction::without_compaction(request);
                        presented["compaction"] = compaction.request(compaction.draft.as_ref());
                        self.presents_draft(&presented)?.then_some(compaction)
                    }
                    None => None,
                }
            }
            _ => None,
        };
        let compaction = match drafted {
            Some(drafted) => Some(drafted),
            None => super::compaction::Compaction::from_request(request)?
                .filter(|_| !Self::stores_compaction_for(node, request, &evaluated)),
        };
        let node_id = node.id.clone();
        let nodes = evaluated.nodes.clone();
        let compactions = (
            evaluated.compactions.clone(),
            evaluated.compactions_raw.clone(),
        );
        let mut plan = self.plan_inspection_record(root, request, action, evaluated)?;
        let (stored, before) = compactions;
        match (compaction, before) {
            (Some(compaction), before) => {
                stored.plan_insert(self, &nodes, root, before, &node_id, compaction, &mut plan)?;
            }
            // The held request reads the stored compactions it leaves as they are.
            (None, Some(before)) => {
                plan.require(super::compaction::path(self)?, before, Pin::Editable);
            }
            (None, None) => {}
        }
        Ok(plan)
    }

    /// Records `action` for the ready node `request` asks, in the refinement sidecar once the
    /// Work holds one.
    fn plan_inspection_record(
        &self,
        root: &Path,
        request: &Value,
        action: InspectionAction,
        evaluated: Evaluation<'_>,
    ) -> miette::Result<MutationPlan> {
        if let Some(refinements) = evaluated.refinements.clone() {
            return refinements.plan_action(self, root, request, action, evaluated);
        }
        let node = request["node_id"]
            .as_str()
            .ok_or_else(|| fail("inspection request has no node identity"))?;
        let path = work_path(&self.plan.id, "inspection-actions.json")?;
        let before = read_optional(root, &path)?;
        let mut actions = match &before {
            Some(raw) => InspectionActions::decode(raw, self)?,
            None => InspectionActions {
                schema: "inspection-actions-v1".into(),
                work_id: self.plan.id.clone(),
                actions: BTreeMap::new(),
            },
        };
        if action.capacity.is_some() && actions.schema != "inspection-actions-v3" {
            actions.schema = "inspection-actions-v2".into();
        }
        if action.refinement_request.is_some() {
            actions.schema = "inspection-actions-v3".into();
        }
        actions.actions.insert(node.into(), action);
        let mut plan = MutationPlan::default();
        plan.require_absent(super::refinement::path(self)?);
        let output = output_path(&self.plan.id, node)?;
        if !evaluated.raw.contains_key(&output) {
            plan.require_absent(output);
        }
        for (path, raw) in evaluated.raw {
            plan.require_pinned(path, raw);
        }
        plan.publish_expected(root, path, before, encoded(&actions)?)
            .map_err(fail)?;
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{context, limits, resources};
    use super::*;

    #[test]
    fn exact_legacy_input_stays_held_after_native_contract_changes_without_rewriting_receipts() {
        for reduce in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let source = resources();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            assert!(work.plan.max_part_characters.is_none());
            let request = loop {
                let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
                let request = request.unwrap();
                if !reduce || request["kind"] == "reduce" {
                    break request;
                }
                work.record(
                    &session,
                    WorkOutput {
                        work_id: work.plan.id.clone(),
                        node_id: request["node_id"].as_str().unwrap().into(),
                        input_revision: request["input_revision"].as_str().unwrap().into(),
                        summary: "The complete assigned source range was read.".into(),
                        findings: vec![],
                        source_questions: vec![],
                        unresolved: vec![],
                        resolutions: vec![],
                    },
                    &source,
                )
                .unwrap();
            };
            session
                .apply(
                    work.plan_inspection_action(
                        root.path(),
                        &source,
                        &request,
                        "old-native-contract",
                        "Explicit legacy action.".into(),
                    )
                    .unwrap(),
                )
                .unwrap();
            let path = root
                .path()
                .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
            let before = std::fs::read(&path).unwrap();
            let held = work
                .load_inspection_hold(root.path(), &request, "new-native-contract")
                .unwrap()
                .unwrap();
            assert!(held.contains("legacy input remains held"));
            #[cfg(unix)]
            assert!(
                InspectionActions::decode(std::str::from_utf8(&before).unwrap(), &work)
                    .unwrap()
                    .matching_action(&work, &request, "new-native-contract")
                    .unwrap()
                    .is_none()
            );
            let mut changed = request.clone();
            changed["context"]["purpose"]["locale"] = json!("changed");
            assert!(
                work.load_inspection_hold(root.path(), &changed, "new-native-contract")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_judged_hold_is_asked_again_when_due_while_its_host_failure_still_holds() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let request = work
            .prepare_inspection(root.path(), &source)
            .unwrap()
            .1
            .unwrap();
        let contract = "contract";
        let actions = root
            .path()
            .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
        let day = jiff::SignedDuration::from_hours(24);
        let hold = |reason: &str| {
            session
                .apply(
                    work.plan_inspection_action(
                        root.path(),
                        &source,
                        &request,
                        contract,
                        reason.into(),
                    )
                    .unwrap(),
                )
                .unwrap();
        };
        let standing = || {
            work.standing_inspection_hold(root.path(), &request, contract)
                .unwrap()
        };
        hold("First judgment.");
        assert!(
            standing()
                .unwrap()
                .starts_with("First judgment.; asked again automatically after")
        );
        crate::commands::work::rejudgment::age(&actions, day);
        assert_eq!(standing(), None, "a day later its request is asked again");
        hold("Second judgment.");
        assert!(standing().unwrap().starts_with("Second judgment.;"));
        crate::commands::work::rejudgment::age(&actions, day);
        assert!(
            standing().is_some(),
            "a renewed hold stands for two days, not one"
        );
        crate::commands::work::rejudgment::age(&actions, day);
        assert_eq!(standing(), None);
        let (plan, _) = work
            .plan_inspection_attempt(
                root.path(),
                &source,
                &request,
                contract,
                super::super::AttemptUpdate::Failed(super::super::InvocationFailure::TimedOut {
                    engine: lk_core::execution::AgentEngine::Codex,
                    host: Some(super::super::HostEnd {
                        profile: "codex".into(),
                        at: jiff::Timestamp::now(),
                        probe_failures: 0,
                        rejudgments: 0,
                    }),
                }),
            )
            .unwrap();
        session.apply(plan).unwrap();
        assert!(
            standing().unwrap().contains("session timeout"),
            "a judgment that came due leaves its request to its host's failure"
        );
    }

    #[test]
    fn admission_checks_exact_actions_on_current_ready_nodes_without_writes() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work = Work::build_partitioned(
            &source,
            "subject",
            context("subject"),
            limits(),
            Partition::Inspection,
        )
        .unwrap()
        .persist(&session, lk_vault::MutationPlan::default())
        .unwrap();
        let (progress, requests) = work.prepare_inspections(root.path(), &source, 2).unwrap();
        assert_eq!(requests.len(), 2);
        let request = &requests[1];
        let plan = work
            .plan_inspection_action(
                root.path(),
                &source,
                request,
                "contract-1",
                "Explicit action.".into(),
            )
            .unwrap();
        session.apply(plan).unwrap();
        let path = root
            .path()
            .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
        let before = std::fs::read(&path).unwrap();
        let (current, hold) = work
            .prepare_inspection_admission(root.path(), &source, |_| Ok("contract-1".into()))
            .unwrap();
        assert_eq!(current.ready, progress.ready);
        assert_eq!(current.completed, progress.completed);
        assert!(
            hold.unwrap()
                .starts_with("Explicit action.; asked again automatically after")
        );
        assert!(
            work.prepare_inspection_admission(root.path(), &source, |_| Ok("contract-2".into()),)
                .unwrap()
                .1
                .is_none()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::write(&path, "[]").unwrap();
        assert!(
            work.prepare_inspection_admission(root.path(), &source, |_| Ok("contract-1".into()),)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            work.prepare_inspection_admission(root.path(), &source, |_| Ok("contract-1".into()),)
                .is_err()
        );
    }

    #[test]
    fn actions_bind_each_exact_ready_request_and_preserve_other_nodes() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work = Work::build_partitioned(
            &source,
            "subject",
            context("subject"),
            limits(),
            Partition::Inspection,
        )
        .unwrap()
        .persist(&session, lk_vault::MutationPlan::default())
        .unwrap();
        let manifest = std::fs::read(
            root.path()
                .join(work_path(&work.plan.id, "plan.json").unwrap()),
        )
        .unwrap();
        let (progress, requests) = work.prepare_inspections(root.path(), &source, 2).unwrap();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let plan = work
                .plan_inspection_action(
                    root.path(),
                    &source,
                    request,
                    "contract-1",
                    "Explicit processing action.".into(),
                )
                .unwrap();
            session.apply(plan).unwrap();
        }
        for request in &requests {
            assert!(
                work.load_inspection_hold(root.path(), request, "contract-1")
                    .unwrap()
                    .is_some()
            );
            assert!(
                work.load_inspection_hold(root.path(), request, "contract-2")
                    .unwrap()
                    .is_none()
            );
        }
        let mut changed = requests[0].clone();
        changed["context"]["purpose"]["locale"] = json!("en");
        assert!(
            work.load_inspection_hold(root.path(), &changed, "contract-1")
                .unwrap()
                .is_none()
        );
        assert!(
            work.plan_inspection_action(
                root.path(),
                &source,
                &changed,
                "contract-1",
                "Must refuse.".into()
            )
            .is_err()
        );
        let after = work.progress(root.path(), &source).unwrap();
        assert_eq!(after.completed, progress.completed);
        assert!(!after.complete);
        assert_eq!(
            std::fs::read(
                root.path()
                    .join(work_path(&work.plan.id, "plan.json").unwrap())
            )
            .unwrap(),
            manifest
        );
        let path = root
            .path()
            .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
        let original = std::fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&original).unwrap();
        let raw = serde_json::to_string(&value).unwrap();
        let needle = "\"reason\":\"Explicit processing action.\"";
        assert!(raw.contains(needle));
        let node = requests[0]["node_id"].as_str().unwrap();
        let duplicate_field = raw.replacen(needle, &format!("\"reason\":null,{needle}"), 1);
        let duplicate_node = raw.replacen(
            "\"actions\":{",
            &format!(
                "\"actions\":{{{}:{},",
                serde_json::to_string(node).unwrap(),
                value["actions"][node]
            ),
            1,
        );
        for corrupt in [duplicate_field, duplicate_node] {
            std::fs::write(&path, &corrupt).unwrap();
            assert!(
                work.load_inspection_hold(root.path(), &requests[0], "contract-1")
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
        }
        std::fs::write(&path, &original).unwrap();
        for corrupt in [json!([]), json!({}), {
            let mut value: Value = serde_json::from_str(&original).unwrap();
            value["actions"] = json!({});
            value
        }] {
            std::fs::write(&path, encoded(&corrupt).unwrap()).unwrap();
            assert!(
                work.load_inspection_hold(root.path(), &requests[0], "contract-2")
                    .is_err()
            );
            assert!(
                work.plan_inspection_action(
                    root.path(),
                    &source,
                    &requests[0],
                    "contract-2",
                    "Action.".into()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn interrupted_actions_recheck_absent_nodes_and_preserved_dependencies() {
        for (edit_receipted, refinement) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let source = resources();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
            let request = request.unwrap();
            let plan = work
                .plan_inspection_action(
                    root.path(),
                    &source,
                    &request,
                    "contract",
                    "Action required.".into(),
                )
                .unwrap();
            let plan_revision = lk_core::concept::file_revision(&encoded(&plan).unwrap());
            let plan = serde_json::to_value(plan).unwrap();
            let steps = plan["steps"].as_array().unwrap();
            let edit = steps.last().unwrap();
            let path = root.path().join(edit["path"].as_str().unwrap());
            let completed = steps.len() - usize::from(!edit_receipted);
            drop(session);
            let directory = root.path().join(".lorekeeper/mutation");
            std::fs::write(
                directory.join("pending.json"),
                encoded(&json!({"version":1,"plan":plan})).unwrap(),
            )
            .unwrap();
            std::fs::write(&path, edit["after"].as_str().unwrap()).unwrap();
            std::fs::write(directory.join("progress.json"), encoded(&json!({
                "plan_revision":plan_revision,"completed":completed,
                "checksum":lk_core::concept::file_revision(&format!("{plan_revision}:{completed}")),
            })).unwrap()).unwrap();
            let changed = root.path().join(if refinement {
                super::super::refinement::path(&work).unwrap()
            } else {
                output_path(&work.plan.id, request["node_id"].as_str().unwrap()).unwrap()
            });
            std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
            std::fs::write(&changed, "Unexpected concurrent state.").unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(MutationSession::acquire(root.path()).is_err());
            assert_eq!(before, std::fs::read(&path).unwrap());
            assert!(directory.join("pending.json").exists());
            std::fs::remove_file(&changed).unwrap();
            let _recovered = MutationSession::acquire(root.path()).unwrap();
            assert!(!directory.join("pending.json").exists());
            assert!(
                work.load_inspection_hold(root.path(), &request, "contract")
                    .unwrap()
                    .is_some()
            );
            assert_eq!(work.progress(root.path(), &source).unwrap().completed, 0);
        }
    }
}
