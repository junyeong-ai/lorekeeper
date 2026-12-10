use super::*;
use inspection::{InspectionAction, InspectionActions, request_revision};
use lk_core::semantic::SemanticPart;

const SCHEMA: &str = "inspection-refinements-v1";
const QUEUE_SCHEMA: &str = "inspection-refinements-v2";
const INSPECTION_SCHEMA: &str = "inspection-refinements-v3";

fn refinement_schema(work: &Work) -> miette::Result<&'static str> {
    if work.plan.max_part_characters.is_some() {
        return Ok(INSPECTION_SCHEMA);
    }
    let subject: super::super::resources::Subject =
        serde_json::from_value(work.context["subject"].clone()).map_err(fail)?;
    Ok(match subject {
        super::super::resources::Subject::Audit { .. } => SCHEMA,
        super::super::resources::Subject::Queue { .. } => QUEUE_SCHEMA,
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Refinements {
    schema: String,
    work_id: String,
    legacy_revision: String,
    #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
    entries: BTreeMap<String, Refinement>,
    #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
    actions: BTreeMap<String, ActionRecord>,
}

pub(super) struct CapturedRefinements {
    pub nodes: Vec<Node>,
    pub state: Option<Refinements>,
    /// The refinement sidecar and the original actions it expands, both retained.
    pub files: BTreeMap<PathBuf, lk_vault::Pinned>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Refinement {
    input_revision: String,
    request_revision: String,
    max_part_characters: usize,
    parts: Vec<SemanticPart>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionRecord {
    node_id: String,
    action: InspectionAction,
}

#[derive(Serialize)]
#[cfg(unix)]
pub(in crate::commands::work) struct RefinementPreview {
    pub work_id: String,
    pub node_id: String,
    pub max_part_characters: usize,
    pub inspection_nodes: Vec<String>,
    pub reduction_nodes: usize,
    pub already_refined: bool,
    workload: RefinementWorkload,
}

#[derive(Serialize)]
#[cfg(unix)]
struct RefinementWorkload {
    original_inspection: super::super::workload::InspectionWorkload,
    original_canonical_request_bytes: Option<usize>,
    max_input_bytes: usize,
    completed_observation_nodes: usize,
    pending_observation_nodes_before: usize,
    pending_observation_nodes_after: usize,
    added_observation_nodes: usize,
}

#[cfg(unix)]
impl RefinementPreview {
    pub(in crate::commands::work) fn added_nodes(&self) -> usize {
        self.workload.added_observation_nodes
    }
}

pub(super) fn path(work: &Work) -> miette::Result<PathBuf> {
    work_path(&work.plan.id, "inspection-refinements.json")
}

/// Whether the action this sidecar retains still holds its request by its judgment; one whose
/// re-judgment came due was asked again, and its new answer replaces it.
fn is_standing(retained: &ActionRecord) -> bool {
    crate::commands::work::rejudgment::held_until(retained.action.judged).is_some()
}

fn characters(ranges: &[SemanticRange]) -> miette::Result<usize> {
    ranges.iter().try_fold(0usize, |count, range| {
        range
            .end
            .checked_sub(range.start)
            .and_then(|length| count.checked_add(length))
            .ok_or_else(|| fail("invalid refinement character count"))
    })
}

fn verify_coverage(assigned: &[SemanticRange], parts: &[SemanticPart]) -> miette::Result<()> {
    let mut index = 0;
    let mut cursor = assigned
        .first()
        .ok_or_else(|| fail("refinement has no assigned evidence"))?
        .start;
    for range in parts.iter().flat_map(|part| &part.ranges) {
        let expected = assigned
            .get(index)
            .ok_or_else(|| fail("refinement adds unassigned evidence"))?;
        if range.resource != expected.resource
            || range.start != cursor
            || range.end < range.start
            || range.end > expected.end
            || (range.start == range.end && expected.start != expected.end)
        {
            return Err(fail(
                "refinement coverage is missing, overlapping or outside its assignment",
            ));
        }
        cursor = range.end;
        if cursor == expected.end {
            index += 1;
            cursor = assigned.get(index).map_or(0, |range| range.start);
        }
    }
    if index != assigned.len() {
        return Err(fail("refinement does not cover the complete assignment"));
    }
    Ok(())
}

impl Refinement {
    fn part_id(
        &self,
        work: &Work,
        node: &str,
        index: usize,
        ranges: &[SemanticRange],
    ) -> miette::Result<String> {
        revision(&json!([
            refinement_schema(work)?,
            work.plan.id,
            node,
            self.input_revision,
            self.request_revision,
            self.max_part_characters,
            index,
            ranges
        ]))
    }

    fn tree(&self, work: &Work, parent: &Node) -> miette::Result<Vec<Node>> {
        require_id(&self.input_revision)?;
        require_id(&self.request_revision)?;
        if !matches!(parent.kind, NodeKind::Inspect { .. })
            || self.parts.len() < 2
            || self.max_part_characters == 0
            || self.max_part_characters >= characters(&parent.ranges)?
        {
            return Err(fail(
                "refinement requires a strictly smaller inspection assignment",
            ));
        }
        verify_coverage(&parent.ranges, &self.parts)?;
        let provenance = revision(self)?;
        let mut leaves = Vec::new();
        for (index, part) in self.parts.iter().enumerate() {
            if part.ranges.is_empty()
                || characters(&part.ranges)? == 0
                || characters(&part.ranges)? > self.max_part_characters
                || part.id != self.part_id(work, &parent.id, index, &part.ranges)?
            {
                return Err(fail(
                    "invalid refinement part identity, character bound or assignment",
                ));
            }
            leaves.push(Node {
                id: part.id.clone(),
                kind: NodeKind::Inspect {
                    part_id: part.id.clone(),
                },
                ranges: part.ranges.clone(),
                refinement: Some(provenance.clone()),
            });
        }
        if work.reserved_reduce_bytes(&leaves[..2])? > work.max_input_bytes {
            return Err(fail(
                "refinement cannot reserve a two-child reduction within the input bound",
            ));
        }
        let mut nodes = work.reduce_nodes(
            leaves,
            work.max_input_bytes,
            Some(&provenance),
            |children| {
                revision(&json!([
                    refinement_schema(work)?,
                    "reduce",
                    work.plan.id,
                    provenance,
                    children
                ]))
            },
        )?;
        let root = nodes.last_mut().expect("refinement has a reduction");
        root.id.clone_from(&parent.id);
        root.ranges.clone_from(&parent.ranges);
        Ok(nodes)
    }
}

impl Refinements {
    /// The compaction each refusal for size this sidecar holds asks, by node.
    pub(super) fn compactions(
        &self,
    ) -> impl Iterator<Item = (&str, super::compaction::Compaction)> {
        self.actions.values().filter_map(|record| {
            record.action.capacity.as_ref().map(|capacity| {
                (
                    record.node_id.as_str(),
                    super::compaction::Compaction::from_capacity(
                        &record.action.input_revision,
                        capacity,
                    ),
                )
            })
        })
    }

    pub(super) fn has_action_for_node(&self, node: &str) -> bool {
        self.actions.values().any(|action| action.node_id == node)
    }
    fn encode(&self, work: &Work) -> miette::Result<String> {
        let raw = encoded(self)?;
        if raw.len() > work.max_input_bytes {
            return Err(InputCapacity {
                actual_bytes: raw.len(),
                max_bytes: work.max_input_bytes,
            }
            .into());
        }
        Ok(raw)
    }

    fn expand(&self, work: &Work) -> miette::Result<Vec<Node>> {
        if self.schema != refinement_schema(work)?
            || self.work_id != work.plan.id
            || self.entries.is_empty()
        {
            return Err(fail("invalid inspection refinement identity or schema"));
        }
        require_id(&self.legacy_revision)?;
        let mut nodes = work.nodes()?;
        let mut expanded = BTreeSet::new();
        let mut at = 0;
        while at < nodes.len() {
            let node = &nodes[at];
            if let Some(entry) = self.entries.get(&node.id)
                && !expanded.contains(&node.id)
            {
                let action = self
                    .actions
                    .get(&entry.request_revision)
                    .ok_or_else(|| fail("refinement originating action is missing"))?;
                if action.node_id != node.id || action.action.input_revision != entry.input_revision
                {
                    return Err(fail(
                        "refinement originating action differs from its assignment",
                    ));
                }
                let tree = entry.tree(work, node)?;
                expanded.insert(node.id.clone());
                nodes.splice(at..=at, tree);
            } else {
                at += 1;
            }
        }
        let known: BTreeSet<_> = nodes.iter().map(|node| node.id.as_str()).collect();
        if known.len() != nodes.len() || expanded.len() != self.entries.len() {
            return Err(fail(
                "refinement contains duplicate, unreachable or cyclic nodes",
            ));
        }
        for (key, action) in &self.actions {
            action.action.validate(work)?;
            if key != &action.action.request_revision || !known.contains(action.node_id.as_str()) {
                return Err(fail("refinement action names an unknown request or node"));
            }
        }
        Ok(nodes)
    }

    pub(super) fn validate_inputs(
        &self,
        work: &Work,
        inputs: &SemanticInputs<'_>,
        nodes: &[Node],
    ) -> miette::Result<()> {
        for (id, entry) in &self.entries {
            let node = nodes
                .iter()
                .find(|node| &node.id == id)
                .expect("expanded refinement node");
            let part = inputs.input_for_ranges(id, &node.ranges).map_err(fail)?;
            let request = work
                .inspect_input(id, part)
                .map_err(NodeInputError::report)?;
            if request["input_revision"].as_str() != Some(entry.input_revision.as_str()) {
                return Err(fail("refinement source assignment or context changed"));
            }
        }
        Ok(())
    }

    pub(super) fn action(
        &self,
        work: &Work,
        request: &Value,
        contract: &str,
    ) -> miette::Result<Option<InspectionAction>> {
        let key = request_revision(request, contract)?;
        let Some(record) = self.actions.get(&key) else {
            return Ok(None);
        };
        if request["work_id"] != work.plan.id
            || request["node_id"].as_str() != Some(record.node_id.as_str())
            || request["input_revision"].as_str() != Some(record.action.input_revision.as_str())
        {
            return Err(crate::commands::work::host::DamagedHold::report(
                &path(work)?,
                "refinement action identity differs from its request",
            ));
        }
        Ok(Some(record.action.clone()))
    }

    pub(super) fn available_slots(&self, work: &Work) -> miette::Result<usize> {
        let placeholder = "0".repeat(64);
        let reserve = encoded(&json!({placeholder.clone(): ActionRecord {
            node_id:placeholder.clone(), action:InspectionAction {
                input_revision:placeholder.clone(), request_revision:placeholder.clone(),
                reason:String::new(),
                refinement_request: work.plan.max_part_characters.map(|_| inspection::RefinementResponse {
                    response_revision: placeholder.clone(), response_json_bytes: usize::MAX,
                }),
                capacity:Some(inspection::OutputCapacity { actual_bytes:usize::MAX,
                    max_bytes:work.plan.max_result_bytes }),
                judged:Some(crate::commands::work::rejudgment::Judged::widest()),
            }
        }}))?
        .len()
        .checked_add(work.plan.max_result_bytes)
        .ok_or_else(|| fail("refinement action reservation overflow"))?;
        let bytes = self.encode(work)?.len();
        let slots = work.max_input_bytes.saturating_sub(bytes) / reserve;
        if slots == 0 {
            return Err(InputCapacity {
                actual_bytes: bytes.saturating_add(reserve),
                max_bytes: work.max_input_bytes,
            }
            .into());
        }
        Ok(slots)
    }

    pub(super) fn plan_action(
        mut self,
        work: &Work,
        root: &Path,
        request: &Value,
        action: InspectionAction,
        evaluated: Evaluation<'_>,
    ) -> miette::Result<MutationPlan> {
        action.validate(work)?;
        let record = ActionRecord {
            node_id: request["node_id"]
                .as_str()
                .ok_or_else(|| fail("inspection request has no node identity"))?
                .into(),
            action,
        };
        if let Some(prior) = self.actions.get(&record.action.request_revision)
            && prior != &record
            && is_standing(prior)
        {
            return Err(fail(
                "refinement action cannot replace a different retained response",
            ));
        }
        self.actions
            .insert(record.action.request_revision.clone(), record);
        let after = self.encode(work)?;
        let target = path(work)?;
        let mut mutation = MutationPlan::default();
        let before = evaluated.raw.get(&target).map(|pinned| pinned.raw.clone());
        let output = output_path(
            &work.plan.id,
            request["node_id"].as_str().expect("validated node"),
        )?;
        if !evaluated.raw.contains_key(&output) {
            mutation.require_absent(output);
        }
        for (dependency, raw) in evaluated.raw {
            if dependency != target {
                mutation.require_pinned(dependency, raw);
            }
        }
        mutation
            .publish_expected(root, target, before, after)
            .map_err(fail)?;
        Ok(mutation)
    }
}

impl Work {
    pub(super) fn capture_refinements(&self, root: &Path) -> miette::Result<CapturedRefinements> {
        let raw = read_optional(root, &path(self)?)?;
        match raw {
            None => Ok(CapturedRefinements {
                nodes: self.nodes()?,
                state: None,
                files: BTreeMap::new(),
            }),
            Some(raw) => {
                if raw.len() > self.max_input_bytes {
                    return Err(fail("stored refinement exceeds its input bound"));
                }
                let state: Refinements = super::super::receipt::decode(&raw).map_err(fail)?;
                let nodes = state.expand(self)?;
                let legacy_path = work_path(&self.plan.id, "inspection-actions.json")?;
                let legacy_raw = read_hold(root, &legacy_path)?
                    .ok_or_else(|| fail("refinement original actions are missing"))?;
                InspectionActions::decode(&legacy_raw, self).map_err(|error| {
                    crate::commands::work::host::DamagedHold::report(&legacy_path, error)
                })?;
                if lk_core::concept::file_revision(&legacy_raw) != state.legacy_revision {
                    return Err(fail("refinement original actions changed"));
                }
                Ok(CapturedRefinements {
                    nodes,
                    state: Some(state),
                    files: BTreeMap::from([
                        (
                            path(self)?,
                            lk_vault::Pinned::new(raw, lk_vault::Pin::Retained),
                        ),
                        (
                            legacy_path,
                            lk_vault::Pinned::new(legacy_raw, lk_vault::Pin::Retained),
                        ),
                    ]),
                })
            }
        }
    }

    #[cfg(unix)]
    pub(in crate::commands::work) fn plan_refinement(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        node_id: &str,
        max_part_characters: usize,
        contract: impl Fn(&Value) -> miette::Result<String>,
    ) -> miette::Result<(MutationPlan, RefinementPreview)> {
        self.plan_refinement_action(
            root,
            resources,
            node_id,
            max_part_characters,
            contract,
            None,
        )
    }

    #[cfg(unix)]
    pub(in crate::commands::work) fn plan_native_refinement(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
        contract: &str,
        reason: String,
        response: inspection::RefinementResponse,
    ) -> miette::Result<(MutationPlan, RefinementPreview)> {
        let node_id = request["node_id"]
            .as_str()
            .ok_or_else(|| fail("refinement request has no node identity"))?;
        let part = self
            .plan
            .parts
            .iter()
            .find(|part| part.id == node_id)
            .ok_or_else(|| fail("automatic refinement requires an original inspection"))?;
        let count = characters(&part.ranges)?;
        if self.plan.max_part_characters.is_none()
            || count < 2
            || request["inspection"]["can_refine"] != true
        {
            return Err(fail(
                "automatic refinement is not available for this inspection",
            ));
        }
        let mut action = InspectionAction::build(request, contract, reason)?;
        action.refinement_request = Some(response);
        self.plan_refinement_action(
            root,
            resources,
            node_id,
            count.div_ceil(2),
            |_| Ok(contract.into()),
            Some(action),
        )
    }

    #[cfg(unix)]
    fn plan_refinement_action(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        node_id: &str,
        max_part_characters: usize,
        contract: impl Fn(&Value) -> miette::Result<String>,
        incoming: Option<InspectionAction>,
    ) -> miette::Result<(MutationPlan, RefinementPreview)> {
        let evaluated = self.evaluate(root, resources)?;
        let node = evaluated
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .ok_or_else(|| fail("unknown inspection node"))?;
        let legacy_path = work_path(&self.plan.id, "inspection-actions.json")?;
        let mut legacy_raw = match evaluated.raw.get(&legacy_path) {
            Some(pinned) => Some(pinned.raw.clone()),
            None => read_optional(root, &legacy_path)?,
        };
        let legacy_before = legacy_raw.clone();
        if let Some(action) = &incoming {
            action.validate(self)?;
            if action.refinement_request.is_none() || self.plan.max_part_characters.is_none() {
                return Err(fail(
                    "automatic refinement requires its typed native request",
                ));
            }
            if legacy_raw.is_none() {
                legacy_raw = Some(InspectionActions::build_refinement(
                    self,
                    node_id,
                    action.clone(),
                )?);
            }
        }
        let mut state = match evaluated.refinements.clone() {
            Some(state) => state,
            None => Refinements {
                schema: refinement_schema(self)?.into(),
                work_id: self.plan.id.clone(),
                legacy_revision: lk_core::concept::file_revision(
                    legacy_raw.as_deref().ok_or_else(|| {
                        fail("refinement requires an exact current native processing action")
                    })?,
                ),
                entries: BTreeMap::new(),
                actions: BTreeMap::new(),
            },
        };
        if let Some(action) = &incoming {
            let record = ActionRecord {
                node_id: node_id.into(),
                action: action.clone(),
            };
            if state
                .actions
                .get(&action.request_revision)
                .is_some_and(|prior| prior != &record && is_standing(prior))
            {
                return Err(fail(
                    "refinement request cannot replace its captured response",
                ));
            }
            state
                .actions
                .insert(action.request_revision.clone(), record);
        }
        let mut mutation = MutationPlan::default();
        let already_refined = state.entries.contains_key(node_id);
        if already_refined && incoming.is_some() {
            return Err(fail(
                "inspection was already refined before its native response",
            ));
        }
        let mut original_canonical_request_bytes = None;
        let parent_output = output_path(&self.plan.id, node_id)?;
        if !already_refined && !evaluated.raw.contains_key(&parent_output) {
            mutation.require_absent(parent_output.clone());
        }
        if !already_refined {
            if !matches!(node.kind, NodeKind::Inspect { .. }) || !evaluated.ready.contains(&node.id)
            {
                return Err(fail("refinement requires an unfinished ready inspection"));
            }
            let canonical = self
                .node_input(node, &evaluated.inputs, &evaluated.current)
                .map_err(NodeInputError::report)?;
            original_canonical_request_bytes = Some(encoded(&canonical)?.len());
            let request = self
                .node_request(node, &evaluated)
                .map_err(NodeInputError::report)?;
            let contract = contract(&request)?;
            if let Some(action) = &incoming
                && (node.refinement.is_some()
                    || request["input_revision"].as_str() != Some(action.input_revision.as_str())
                    || request_revision(&request, &contract)? != action.request_revision)
            {
                return Err(fail(
                    "native refinement request differs from its original assignment",
                ));
            }
            let action = match state.action(self, &request, &contract)? {
                Some(action) => Some(action),
                None => legacy_raw
                    .as_ref()
                    .map(|raw| InspectionActions::decode(raw, self))
                    .transpose()?
                    .map(|actions| actions.matching_action(self, &request, &contract))
                    .transpose()?
                    .flatten(),
            }
            .ok_or_else(|| fail("refinement requires an exact current native processing action"))?;
            if max_part_characters == 0 || max_part_characters >= characters(&node.ranges)? {
                return Err(fail(
                    "refinement requires a positive, strictly smaller character bound",
                ));
            }
            let groups = evaluated
                .inputs
                .refine_ranges(&node.ranges, max_part_characters, self.max_input_bytes / 64)
                .map_err(fail)?;
            let mut entry = Refinement {
                input_revision: action.input_revision.clone(),
                request_revision: action.request_revision.clone(),
                max_part_characters,
                parts: Vec::new(),
            };
            for (index, ranges) in groups.into_iter().enumerate() {
                let id = entry.part_id(self, node_id, index, &ranges)?;
                entry.parts.push(SemanticPart { id, ranges });
            }
            entry.tree(self, node)?;
            state
                .actions
                .entry(action.request_revision.clone())
                .or_insert(ActionRecord {
                    node_id: node_id.into(),
                    action,
                });
            state.entries.insert(node_id.into(), entry);
        }
        let entry = &state.entries[node_id];
        if entry.max_part_characters != max_part_characters {
            return Err(fail(
                "existing refinement is immutable; refine an unfinished child instead",
            ));
        }
        let nodes = state.expand(self)?;
        state.validate_inputs(self, &evaluated.inputs, &nodes)?;
        if !already_refined {
            state.available_slots(self)?;
        }
        let provenance = revision(entry)?;
        let preview = RefinementPreview {
            work_id: self.plan.id.clone(),
            node_id: node_id.into(),
            max_part_characters,
            inspection_nodes: entry.parts.iter().map(|part| part.id.clone()).collect(),
            reduction_nodes: nodes
                .iter()
                .filter(|node| {
                    node.refinement.as_ref() == Some(&provenance)
                        && matches!(node.kind, NodeKind::Reduce { .. })
                })
                .count(),
            already_refined,
            workload: RefinementWorkload {
                original_inspection: super::super::workload::InspectionWorkload::build(
                    &node.ranges,
                    &self.plan.resources,
                )?,
                original_canonical_request_bytes,
                max_input_bytes: self.max_input_bytes,
                completed_observation_nodes: evaluated.current.len(),
                pending_observation_nodes_before: evaluated.nodes.len() - evaluated.current.len(),
                pending_observation_nodes_after: nodes.len() - evaluated.current.len(),
                added_observation_nodes: nodes.len() - evaluated.nodes.len(),
            },
        };
        let target = path(self)?;
        let before = evaluated.raw.get(&target).map(|pinned| pinned.raw.clone());
        // A ready inspection that still holds an observation was asked again in its place; its
        // refinement replaces that observation with its parts' and settles what asked again.
        let replaced = (!already_refined)
            .then(|| {
                evaluated
                    .raw
                    .get(&parent_output)
                    .map(|pinned| pinned.raw.clone())
            })
            .flatten();
        let (reobservations, reobservations_raw) = (
            evaluated.reobservations.clone(),
            evaluated.reobservations_raw.clone(),
        );
        for (dependency, raw) in evaluated.raw {
            if dependency != target && (replaced.is_none() || dependency != parent_output) {
                mutation.require_pinned(dependency, raw);
            }
        }
        if let Some(raw) = replaced {
            mutation.remove(parent_output, raw);
        }
        if !already_refined {
            reobservations.plan_replaced(self, root, reobservations_raw, node_id, &mut mutation)?;
        }
        match legacy_before {
            Some(raw) => mutation.require(legacy_path, raw, lk_vault::Pin::Retained),
            None => {
                let raw =
                    legacy_raw.ok_or_else(|| fail("refinement originating receipt is missing"))?;
                mutation
                    .publish_expected(root, legacy_path.clone(), None, raw.clone())
                    .map_err(fail)?;
                mutation.require(legacy_path, raw, lk_vault::Pin::Retained);
            }
        };
        if already_refined {
            mutation.require(
                target,
                before.expect("existing refinement"),
                lk_vault::Pin::Editable,
            );
        } else {
            mutation
                .publish_expected(root, target, before, state.encode(self)?)
                .map_err(fail)?;
        }
        Ok((mutation, preview))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use lk_core::semantic::SemanticAuthority;

    fn fixture(session: &MutationSession) -> (Work, Vec<SemanticResource>) {
        let resources = vec![SemanticResource {
            address: "wiki/documents/source.md".into(),
            revision: "source-revision".into(),
            authority: SemanticAuthority::Page,
            text: "단계🙂 source paragraph.\n\n".repeat(900),
        }];
        let context = json!({"subject":{"kind":"audit", "path":"wiki/documents/source.md",
            "file_revision":"a".repeat(64), "input_revision":"b".repeat(64)},
            "purpose":{"kind":"audit", "locale":"en"}, "output_contract":"audit"});
        let work = Work::create(
            session,
            &resources,
            "subject",
            context,
            WorkLimits {
                max_input_bytes: 16000,
                max_result_bytes: 1200,
            },
        )
        .unwrap();
        (work, resources)
    }

    fn output(work: &Work, root: &Path, resources: &[SemanticResource], node: &str) -> WorkOutput {
        let request = work.input(root, node, resources).unwrap();
        let source_questions = if request["kind"] == "inspect" {
            vec![WorkQuestion {
                id: format!("{node}:source"),
                question: "The source leaves this fact unverified.".into(),
                evidence: vec![
                    serde_json::from_value(request["input"]["ranges"][0]["range"].clone()).unwrap(),
                ],
            }]
        } else {
            request["children"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|child| {
                    serde_json::from_value::<WorkOutput>(child["output"].clone())
                        .unwrap()
                        .source_questions
                })
                .collect()
        };
        WorkOutput {
            work_id: work.plan.id.clone(),
            node_id: node.into(),
            input_revision: request["input_revision"].as_str().unwrap().into(),
            summary: "Complete assigned observation.".into(),
            findings: Vec::new(),
            source_questions,
            unresolved: Vec::new(),
            resolutions: Vec::new(),
        }
    }

    fn hold(work: &Work, session: &MutationSession, resources: &[SemanticResource], node: &str) {
        let request = work.input(session.root(), node, resources).unwrap();
        let mutation = work
            .plan_inspection_action(
                session.root(),
                resources,
                &request,
                "contract",
                "Assigned inspection needs a smaller explicit unit.".into(),
            )
            .unwrap();
        session.apply(mutation).unwrap();
    }

    #[test]
    fn a_reobserved_inspection_refines_in_place_of_its_observation() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let resources = vec![SemanticResource {
            address: "wiki/documents/source.md".into(),
            revision: "source".into(),
            authority: SemanticAuthority::Page,
            text: "Condition, exception and attributable evidence.🙂\n\n".repeat(1400),
        }];
        let context = json!({"subject":{"kind":"audit","path":"wiki/documents/source.md",
            "file_revision":"a".repeat(64),"input_revision":"b".repeat(64)},
            "purpose":{"kind":"audit","locale":"en"},"output_contract":"audit"});
        let work = Work::build_partitioned(
            &resources,
            "native-subject",
            context,
            WorkLimits {
                max_input_bytes: 16000,
                max_result_bytes: 1200,
            },
            Partition::Inspection,
        )
        .unwrap()
        .persist(&session, lk_vault::MutationPlan::default())
        .unwrap();
        let part = work.plan.parts[0].clone();
        loop {
            let progress = work.progress(root.path(), &resources).unwrap();
            if progress.complete {
                break;
            }
            for id in progress.ready {
                let mut observation =
                    super::super::tests::draft(&work, root.path(), &id, &resources);
                if id == part.id {
                    observation.unresolved.push(WorkQuestion {
                        id: format!("{id}:blocker"),
                        question: "Required processing input is missing.".into(),
                        evidence: vec![part.ranges[0].clone()],
                    });
                }
                work.record(&session, observation, &resources).unwrap();
            }
        }
        crate::commands::work::rejudgment::age(
            &root
                .path()
                .join(super::super::reobservation::path(&work).unwrap()),
            jiff::SignedDuration::from_hours(24),
        );
        let super::super::Blockers::Due(plan) = work
            .plan_blocker_rejudgment(root.path(), &resources)
            .unwrap()
        else {
            panic!("the blocking observation is due");
        };
        session.apply(plan).unwrap();
        let (_, requests) = work
            .prepare_inspections(root.path(), &resources, 1)
            .unwrap();
        let request = &requests[0];
        assert_eq!(request["node_id"], part.id.as_str());
        assert_eq!(request["inspection"]["can_refine"], true);
        let (mutation, _) = work
            .plan_native_refinement(
                root.path(),
                &resources,
                request,
                "contract",
                "Smaller reading units requested.".into(),
                inspection::RefinementResponse {
                    response_revision: lk_core::rss_original::digest(b"smaller units"),
                    response_json_bytes: 180,
                },
            )
            .unwrap();
        session.apply(mutation).unwrap();
        let work = Work::load(root.path(), &work.plan.id).unwrap();
        assert!(!work.progress(root.path(), &resources).unwrap().complete);
        assert!(
            !root
                .path()
                .join(output_path(&work.plan.id, &part.id).unwrap())
                .exists()
        );
        assert!(
            !root
                .path()
                .join(super::super::reobservation::path(&work).unwrap())
                .exists()
        );
    }

    #[test]
    fn native_refinement_preserves_paid_state_and_limits_each_original_lineage() {
        for prior_action in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let resources = vec![SemanticResource {
                address: "wiki/documents/source.md".into(),
                revision: "source".into(),
                authority: SemanticAuthority::Page,
                text: "Condition, exception and attributable evidence.🙂\n\n".repeat(1400),
            }];
            let context = json!({"subject":{"kind":"audit","path":"wiki/documents/source.md",
                "file_revision":"a".repeat(64),"input_revision":"b".repeat(64)},
                "purpose":{"kind":"audit","locale":"en"},"output_contract":"audit"});
            let work = Work::build_partitioned(
                &resources,
                "native-subject",
                context,
                WorkLimits {
                    max_input_bytes: 16000,
                    max_result_bytes: 1200,
                },
                Partition::Inspection,
            )
            .unwrap()
            .persist(&session, lk_vault::MutationPlan::default())
            .unwrap();
            let first = &work.plan.parts[0].id;
            work.record(
                &session,
                output(&work, root.path(), &resources, first),
                &resources,
            )
            .unwrap();
            let manifest = root
                .path()
                .join(work_path(&work.plan.id, "plan.json").unwrap());
            let paid = root.path().join(output_path(&work.plan.id, first).unwrap());
            let original_manifest = std::fs::read(&manifest).unwrap();
            let original_paid = std::fs::read(&paid).unwrap();
            let (before, requests) = work
                .prepare_inspections(root.path(), &resources, 3)
                .unwrap();
            assert!(requests.len() >= 2);
            let request = &requests[0];
            let node = request["node_id"].as_str().unwrap();
            assert_eq!(request["inspection"]["can_refine"], true);
            let legacy_path = root
                .path()
                .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
            let old_action = if prior_action {
                hold(
                    &work,
                    &session,
                    &resources,
                    requests[1]["node_id"].as_str().unwrap(),
                );
                Some(std::fs::read(&legacy_path).unwrap())
            } else {
                None
            };
            let response = inspection::RefinementResponse {
                response_revision: lk_core::rss_original::digest(
                    b"supervised private fixture response",
                ),
                response_json_bytes: 180,
            };
            let mut changed = request.clone();
            changed["context"]["purpose"]["locale"] = "ko".into();
            assert!(
                work.plan_native_refinement(
                    root.path(),
                    &resources,
                    &changed,
                    "contract",
                    "Smaller reading units requested.".into(),
                    response.clone()
                )
                .is_err()
            );
            let mut invalid_response = response.clone();
            invalid_response.response_json_bytes = work.plan.max_result_bytes + 1;
            assert!(
                work.plan_native_refinement(
                    root.path(),
                    &resources,
                    request,
                    "contract",
                    "Smaller reading units requested.".into(),
                    invalid_response
                )
                .is_err()
            );
            let (mutation, preview) = work
                .plan_native_refinement(
                    root.path(),
                    &resources,
                    request,
                    "contract",
                    "Smaller reading units requested.".into(),
                    response.clone(),
                )
                .unwrap();
            assert!(preview.added_nodes() > 0);
            session.apply(mutation).unwrap();
            assert_eq!(std::fs::read(&manifest).unwrap(), original_manifest);
            assert_eq!(std::fs::read(&paid).unwrap(), original_paid);
            if let Some(old_action) = old_action {
                assert_eq!(std::fs::read(&legacy_path).unwrap(), old_action);
            }
            let saved = std::fs::read(root.path().join(path(&work).unwrap())).unwrap();
            let sidecar: Value = serde_json::from_slice(&saved).unwrap();
            assert_eq!(sidecar["schema"], INSPECTION_SCHEMA);
            let key = request_revision(request, "contract").unwrap();
            assert_eq!(
                sidecar["actions"][&key]["action"]["refinement_request"]["response_revision"],
                response.response_revision
            );
            let work = Work::load(root.path(), &work.plan.id).unwrap();
            assert_eq!(
                work.progress(root.path(), &resources).unwrap().completed,
                before.completed
            );
            let child = &preview.inspection_nodes[0];
            let child_request = work.input(root.path(), child, &resources).unwrap();
            assert_eq!(child_request["inspection"]["can_refine"], false);
            assert!(
                work.plan_native_refinement(
                    root.path(),
                    &resources,
                    &child_request,
                    "contract",
                    "Another automatic split.".into(),
                    response.clone()
                )
                .is_err()
            );
            assert!(
                work.plan_native_refinement(
                    root.path(),
                    &resources,
                    request,
                    "contract",
                    "A late old request.".into(),
                    response
                )
                .is_err()
            );
            let (repeat, repeated) = work
                .plan_refinement(
                    root.path(),
                    &resources,
                    node,
                    preview.max_part_characters,
                    |_| Ok("contract".into()),
                )
                .unwrap();
            assert!(repeated.already_refined);
            assert_eq!(repeated.added_nodes(), 0);
            session.apply(repeat).unwrap();
            assert_eq!(
                std::fs::read(root.path().join(path(&work).unwrap())).unwrap(),
                saved
            );
            hold(&work, &session, &resources, child);
            assert!(
                work.load_inspection_hold(root.path(), &child_request, "contract")
                    .unwrap()
                    .is_some()
            );
            assert_eq!(std::fs::read(&manifest).unwrap(), original_manifest);
            assert_eq!(std::fs::read(&paid).unwrap(), original_paid);
        }
    }

    #[test]
    fn queue_refinement_preserves_paid_inspections_and_original_actions() {
        for use_frontier in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (_, resources) = fixture(&session);
            let context = json!({
                "subject":{"kind":"queue", "task_id":"synthesis", "cache_hash":"cache",
                    "target":"wiki/concepts/subject.md", "target_revision":"a".repeat(64)},
                "purpose":{"operation":"queue", "task_kind":"synthesize-concept",
                    "target":{"vault_path":"wiki/concepts/subject.md", "anchor":"## Synthesis", "kind":"concept-synthesis"}}
            });
            let work = Work::create(
                &session,
                &resources,
                "queue-subject",
                context,
                WorkLimits {
                    max_input_bytes: 16000,
                    max_result_bytes: 1200,
                },
            )
            .unwrap();
            let first = &work.plan.parts[0].id;
            work.record(
                &session,
                output(&work, root.path(), &resources, first),
                &resources,
            )
            .unwrap();
            let parent = &work.plan.parts[1].id;
            hold(&work, &session, &resources, parent);
            let originals = [
                work_path(&work.plan.id, "plan.json").unwrap(),
                output_path(&work.plan.id, first).unwrap(),
                work_path(&work.plan.id, "inspection-actions.json").unwrap(),
            ]
            .map(|path| {
                let bytes = std::fs::read(root.path().join(&path)).unwrap();
                (path, bytes)
            });
            let (mutation, preview) = work
                .plan_refinement(root.path(), &resources, parent, 1000, |_| {
                    Ok("contract".into())
                })
                .unwrap();
            assert!(preview.inspection_nodes.len() > 1);
            let added = preview.inspection_nodes.len() + preview.reduction_nodes - 1;
            assert_eq!(preview.workload.added_observation_nodes, added);
            assert_eq!(preview.workload.completed_observation_nodes, 1);
            assert_eq!(
                preview.workload.pending_observation_nodes_after,
                preview.workload.pending_observation_nodes_before + added
            );
            assert_eq!(
                preview.workload.original_inspection.characters,
                characters(&work.plan.parts[1].ranges).unwrap()
            );
            assert!(
                preview.workload.original_canonical_request_bytes.unwrap() <= work.max_input_bytes
            );
            session.apply(mutation).unwrap();
            let sidecar = root.path().join(path(&work).unwrap());
            let saved = std::fs::read(&sidecar).unwrap();
            let mut legacy: Value = serde_json::from_slice(&saved).unwrap();
            assert_eq!(legacy["schema"], QUEUE_SCHEMA);
            legacy["schema"] = SCHEMA.into();
            std::fs::write(&sidecar, serde_json::to_vec(&legacy).unwrap()).unwrap();
            assert!(work.progress(root.path(), &resources).is_err());
            std::fs::write(&sidecar, saved).unwrap();
            let resumed = Work::load(root.path(), &work.plan.id).unwrap();
            assert_eq!(resumed, work);
            loop {
                let progress = resumed.progress(root.path(), &resources).unwrap();
                let inspections = progress
                    .ready
                    .into_iter()
                    .filter(|id| {
                        resumed.input(root.path(), id, &resources).unwrap()["kind"] == "inspect"
                    })
                    .collect::<Vec<_>>();
                if inspections.is_empty() {
                    break;
                }
                for node in inspections {
                    resumed
                        .record(
                            &session,
                            output(&resumed, root.path(), &resources, &node),
                            &resources,
                        )
                        .unwrap();
                }
            }
            let frontier = resumed
                .capture_frontier(root.path(), &resources)
                .unwrap()
                .into_completion()
                .unwrap();
            let completed = if use_frontier {
                frontier
            } else {
                loop {
                    let progress = resumed.progress(root.path(), &resources).unwrap();
                    if progress.complete {
                        break;
                    }
                    for node in progress.ready {
                        resumed
                            .record(
                                &session,
                                output(&resumed, root.path(), &resources, &node),
                                &resources,
                            )
                            .unwrap();
                    }
                }
                resumed.capture_completion(root.path(), &resources).unwrap()
            };
            assert!(completed.result().to_string().contains("unverified"));
            let final_result =
                json!({"synthesis":"A source-scoped statement; deployment is unverified."});
            let mut mutation = MutationPlan::default();
            let before = completed
                .plan_seal(&resumed, &mut mutation, root.path(), &final_result)
                .unwrap();
            mutation
                .publish_expected(
                    root.path(),
                    work_path(&work.plan.id, "final.json").unwrap(),
                    before,
                    encoded(&final_result).unwrap(),
                )
                .unwrap();
            session.apply(mutation).unwrap();
            if use_frontier {
                let seal_path = root
                    .path()
                    .join(work_path(&work.plan.id, "frontier-seal.json").unwrap());
                let seal_raw = std::fs::read(&seal_path).unwrap();
                let mut corrupt: Value = serde_json::from_slice(&seal_raw).unwrap();
                corrupt["proof"]["nodes"][0]["node_id"] = "f".repeat(64).into();
                std::fs::write(&seal_path, serde_json::to_vec(&corrupt).unwrap()).unwrap();
                let observation = root.path().join(output_path(&work.plan.id, first).unwrap());
                let node_raw = std::fs::read(&observation).unwrap();
                std::fs::remove_file(&observation).unwrap();
                let error = resumed
                    .guard_completion(
                        &mut MutationPlan::default(),
                        root.path(),
                        &resources,
                        &final_result,
                    )
                    .unwrap_err();
                assert!(error.downcast_ref::<CompletionRefusal>().is_none());
                std::fs::write(observation, node_raw).unwrap();
                std::fs::write(seal_path, seal_raw).unwrap();
            }
            let mut publication = MutationPlan::default();
            resumed
                .guard_completion(&mut publication, root.path(), &resources, &final_result)
                .unwrap();
            resumed
                .plan_publication(&mut publication, root.path(), &final_result)
                .unwrap();
            session.apply(publication).unwrap();
            let mut changed = output(&resumed, root.path(), &resources, first);
            changed.summary = "Attempted amendment after publication.".into();
            assert!(resumed.record(&session, changed, &resources).is_err());
            for (path, bytes) in originals {
                assert_eq!(bytes, std::fs::read(root.path().join(path)).unwrap());
            }
            assert_eq!(
                prune_published(root.path(), None, i64::MAX)
                    .unwrap()
                    .removed,
                1
            );
        }
    }

    #[test]
    fn audit_refinement_resumes_without_rewriting_paid_state_or_losing_questions() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, resources) = fixture(&session);
        assert!(work.plan.parts.len() > 1);
        let first = work.plan.parts[0].id.clone();
        work.record(
            &session,
            output(&work, root.path(), &resources, &first),
            &resources,
        )
        .unwrap();
        let parent = work.plan.parts[1].id.clone();
        hold(&work, &session, &resources, &parent);
        let retained = [
            work_path(&work.plan.id, "plan.json").unwrap(),
            output_path(&work.plan.id, &first).unwrap(),
            work_path(&work.plan.id, "inspection-actions.json").unwrap(),
        ]
        .map(|path| {
            let raw = std::fs::read(root.path().join(&path)).unwrap();
            (path, raw)
        });
        let (mutation, preview) = work
            .plan_refinement(root.path(), &resources, &parent, 1000, |_| {
                Ok("contract".into())
            })
            .unwrap();
        assert!(!root.path().join(path(&work).unwrap()).exists());
        assert!(preview.inspection_nodes.len() > 1);
        session.apply(mutation).unwrap();
        let sidecar = std::fs::read(root.path().join(path(&work).unwrap())).unwrap();
        let (mutation, preview) = work
            .plan_refinement(root.path(), &resources, &parent, 1000, |_| {
                Ok("contract".into())
            })
            .unwrap();
        assert!(preview.already_refined);
        session.apply(mutation).unwrap();
        assert_eq!(
            sidecar,
            std::fs::read(root.path().join(path(&work).unwrap())).unwrap()
        );
        let child = preview.inspection_nodes[0].clone();
        hold(&work, &session, &resources, &child);
        let (mutation, nested) = work
            .plan_refinement(root.path(), &resources, &child, 400, |_| {
                Ok("contract".into())
            })
            .unwrap();
        session.apply(mutation).unwrap();
        assert!(nested.inspection_nodes.len() > 1);
        let restored = Work::load(root.path(), &work.plan.id).unwrap();
        assert_eq!(restored, work);
        loop {
            let progress = restored.progress(root.path(), &resources).unwrap();
            if progress.complete {
                break;
            }
            for node in progress.ready {
                restored
                    .record(
                        &session,
                        output(&restored, root.path(), &resources, &node),
                        &resources,
                    )
                    .unwrap();
            }
        }
        for (path, raw) in retained {
            assert_eq!(raw, std::fs::read(root.path().join(path)).unwrap());
        }
        let result = work.result(root.path(), &resources).unwrap();
        assert!(result.to_string().contains("unverified"));
        let nodes = work.capture_refinements(root.path()).unwrap().nodes;
        let outputs = nodes
            .iter()
            .map(|node| {
                let raw =
                    read_optional(root.path(), &output_path(&work.plan.id, &node.id).unwrap())
                        .unwrap()
                        .unwrap();
                let stored: StoredOutput = serde_json::from_str(&raw).unwrap();
                if node.refinement.is_some() {
                    assert!(raw.contains("work-output-refinement-v1"));
                }
                (node.id.clone(), stored)
            })
            .collect::<BTreeMap<_, _>>();
        work.verify_stored_dependencies(&outputs, &[nodes.last().unwrap().id.clone()], &nodes)
            .unwrap();
        assert!(
            outputs
                .values()
                .any(|output| output.refinement.is_some() && output.retained.is_some())
        );
        assert!(
            work.reuse_from(&session, &work, &parent, &parent, &resources)
                .is_err()
        );
        let final_result = json!({"body":"Published refined audit fixture"});
        work.seal(&session, &resources, final_result.clone())
            .unwrap();
        let mut publication = MutationPlan::default();
        work.guard_completion(&mut publication, root.path(), &resources, &final_result)
            .unwrap();
        work.plan_publication(&mut publication, root.path(), &final_result)
            .unwrap();
        session.apply(publication).unwrap();
        let retained = outputs
            .values()
            .find(|output| output.refinement.is_some() && output.retained.is_some())
            .unwrap();
        let node_snapshot = root
            .path()
            .join(output_path(&work.plan.id, &retained.output.node_id).unwrap());
        let before = std::fs::read(&node_snapshot).unwrap();
        work.record(&session, retained.output.clone(), &resources)
            .unwrap();
        assert_eq!(std::fs::read(node_snapshot).unwrap(), before);
        let required_child = output_path(&work.plan.id, &nested.inspection_nodes[0]).unwrap();
        let child_raw = std::fs::read(root.path().join(&required_child)).unwrap();
        std::fs::remove_file(root.path().join(&required_child)).unwrap();
        assert!(prune_published(root.path(), None, i64::MAX).is_err());
        std::fs::write(root.path().join(&required_child), "[]").unwrap();
        assert!(prune_published(root.path(), Some(&session), i64::MAX).is_err());
        std::fs::write(root.path().join(&required_child), child_raw).unwrap();
        let actions = root
            .path()
            .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
        let actions_raw = std::fs::read(&actions).unwrap();
        std::fs::write(&actions, "{").unwrap();
        let report = prune_published(root.path(), None, i64::MAX).unwrap();
        assert_eq!(
            report.removed, 0,
            "an unreadable refinement keeps every Work"
        );
        assert_eq!(report.damaged.len(), 1);
        super::super::observations::reconcile_observation_index(root.path(), None).unwrap();
        std::fs::write(&actions, actions_raw).unwrap();
        assert_eq!(
            prune_published(root.path(), None, i64::MAX)
                .unwrap()
                .removed,
            1
        );
        assert!(root.path().join(path(&work).unwrap()).is_file());
        assert_eq!(
            prune_published(root.path(), Some(&session), i64::MAX)
                .unwrap()
                .removed,
            1
        );
        assert!(!root.path().join(path(&work).unwrap()).exists());
        assert!(!root.path().join(required_child).exists());
    }

    #[test]
    fn rejected_refined_observation_keeps_original_action_plan_and_refinement_bytes() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, resources) = fixture(&session);
        let original = &work.plan.parts[0].id;
        hold(&work, &session, &resources, original);
        let (plan, preview) = work
            .plan_refinement(root.path(), &resources, original, 1000, |_| {
                Ok("contract".into())
            })
            .unwrap();
        session.apply(plan).unwrap();
        let originals = [
            work_path(&work.plan.id, "plan.json").unwrap(),
            work_path(&work.plan.id, "inspection-actions.json").unwrap(),
            path(&work).unwrap(),
        ]
        .map(|path| {
            let bytes = std::fs::read(root.path().join(&path)).unwrap();
            (path, bytes)
        });
        let node = &preview.inspection_nodes[0];
        let request = work.input(root.path(), node, &resources).unwrap();
        let mut invalid = output(&work, root.path(), &resources, node);
        invalid.summary = "\u{2003}".into();
        let contract = "a".repeat(64);
        let super::super::ObservationRecordPlan::Rejected { mutation: plan, .. } = work
            .plan_native_observation(
                root.path(),
                &resources,
                &request,
                &contract,
                super::super::ObservationCandidate {
                    output: invalid,
                    text_violation: Some(super::super::ObservationTextError::Summary),
                    response_revision: lk_core::rss_original::digest(b"private refined response"),
                    response_json_bytes: 300,
                },
            )
            .unwrap()
        else {
            panic!("expected an authored text rejection")
        };
        session.apply(plan).unwrap();
        assert!(
            work.load_inspection_hold(root.path(), &request, &contract)
                .unwrap()
                .is_some()
        );
        assert!(!work.progress(root.path(), &resources).unwrap().complete);
        assert!(
            !root
                .path()
                .join(output_path(&work.plan.id, node).unwrap())
                .exists()
        );
        for (path, bytes) in &originals {
            assert_eq!(std::fs::read(root.path().join(path)).unwrap(), *bytes);
        }
        std::fs::write(root.path().join(path(&work).unwrap()), "{}").unwrap();
        assert!(
            work.load_inspection_hold(root.path(), &request, &contract)
                .is_err()
        );
    }

    #[test]
    fn refinement_requires_an_exact_hold_and_refuses_drift_and_invalid_coverage() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, resources) = fixture(&session);
        let node = &work.plan.parts[0].id;
        assert!(
            work.plan_refinement(root.path(), &resources, node, 1000, |_| Ok(
                "contract".into()
            ))
            .is_err()
        );
        hold(&work, &session, &resources, node);
        for bound in [0, usize::MAX] {
            assert!(
                work.plan_refinement(root.path(), &resources, node, bound, |_| Ok(
                    "contract".into()
                ))
                .is_err()
            );
        }
        assert!(
            work.plan_refinement(
                root.path(),
                &resources,
                node,
                1000,
                |_| Ok("changed".into())
            )
            .is_err()
        );
        let (mutation, _) = work
            .plan_refinement(root.path(), &resources, node, 1000, |_| {
                Ok("contract".into())
            })
            .unwrap();
        session.apply(mutation).unwrap();
        let file = root.path().join(path(&work).unwrap());
        let original = std::fs::read_to_string(&file).unwrap();
        let state: Refinements = serde_json::from_str(&original).unwrap();
        let mut invalid = state.clone();
        invalid.entries.get_mut(node).unwrap().parts[0].ranges[0].end -= 1;
        std::fs::write(&file, encoded(&invalid).unwrap()).unwrap();
        assert!(work.progress(root.path(), &resources).is_err());
        std::fs::write(
            &file,
            format!("{{\"schema\":\"{SCHEMA}\",{}", &original[1..]),
        )
        .unwrap();
        assert!(work.progress(root.path(), &resources).is_err());
        std::fs::write(&file, &original).unwrap();
        let legacy = root
            .path()
            .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
        let legacy_raw = std::fs::read(&legacy).unwrap();
        let mut changed_legacy = legacy_raw.clone();
        changed_legacy.push(b' ');
        std::fs::write(&legacy, changed_legacy).unwrap();
        assert!(work.progress(root.path(), &resources).is_err());
        std::fs::write(&legacy, legacy_raw).unwrap();
        let mut changed = resources.clone();
        changed[0].text.push('!');
        assert!(work.progress(root.path(), &changed).is_err());
        let progress = work.progress(root.path(), &resources).unwrap();
        let observation = output(&work, root.path(), &resources, &progress.ready[0]);
        let mutation = work
            .plan_record(&session, observation, &resources, None, Vec::new())
            .unwrap();
        std::fs::write(&file, format!("{original} ")).unwrap();
        assert!(session.apply(mutation).is_err());
    }

    #[test]
    fn refinement_actions_preserve_prior_reduction_bytes_after_a_corrected_child() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, resources) = fixture(&session);
        let parent = work.plan.parts[0].id.clone();
        hold(&work, &session, &resources, &parent);
        let (mutation, preview) = work
            .plan_refinement(root.path(), &resources, &parent, 1000, |_| {
                Ok("contract".into())
            })
            .unwrap();
        session.apply(mutation).unwrap();
        loop {
            let progress = work.progress(root.path(), &resources).unwrap();
            if progress.complete {
                break;
            }
            for node in progress.ready {
                work.record(
                    &session,
                    output(&work, root.path(), &resources, &node),
                    &resources,
                )
                .unwrap();
            }
        }
        let child = &preview.inspection_nodes[0];
        let mut corrected = output(&work, root.path(), &resources, child);
        corrected
            .summary
            .push_str(" Explicit corrected observation.");
        work.record(&session, corrected, &resources).unwrap();
        let progress = work.progress(root.path(), &resources).unwrap();
        let node = &progress.ready[0];
        let path = output_path(&work.plan.id, node).unwrap();
        let original = std::fs::read(root.path().join(&path)).unwrap();
        let request = work.input(root.path(), node, &resources).unwrap();
        assert_eq!(request["kind"], "reduce");
        let before = std::fs::read(root.path().join(super::path(&work).unwrap())).unwrap();
        let mut conflicting = work
            .plan_inspection_action(
                root.path(),
                &resources,
                &request,
                "contract",
                "A fresh exact hold.".into(),
            )
            .unwrap();
        conflicting.require_absent(path.clone());
        assert!(session.apply(conflicting).is_err());
        assert_eq!(
            before,
            std::fs::read(root.path().join(super::path(&work).unwrap())).unwrap()
        );
        hold(&work, &session, &resources, node);
        assert_eq!(original, std::fs::read(root.path().join(&path)).unwrap());
        assert!(
            work.load_inspection_hold(root.path(), &request, "contract")
                .unwrap()
                .is_some()
        );
        assert!(
            work.prepare_inspection_admission(root.path(), &resources, |_| Ok("contract".into()))
                .unwrap()
                .1
                .is_some()
        );
    }

    #[test]
    fn legacy_actions_refuse_a_refinement_created_after_planning() {
        for capacity in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (work, resources) = fixture(&session);
            let parent = &work.plan.parts[0].id;
            let node = &work.plan.parts[1].id;
            hold(&work, &session, &resources, parent);
            let request = work.input(root.path(), node, &resources).unwrap();
            let action_plan = || {
                if capacity {
                    work.plan_inspection_capacity(
                        root.path(),
                        &resources,
                        &request,
                        "contract",
                        inspection::OutputCapacity {
                            actual_bytes: work.plan.max_result_bytes + 1,
                            max_bytes: work.plan.max_result_bytes,
                        },
                        None,
                    )
                } else {
                    work.plan_inspection_action(
                        root.path(),
                        &resources,
                        &request,
                        "contract",
                        "A second exact hold.".into(),
                    )
                }
            };
            let stale = action_plan().unwrap();
            let (refinement, _) = work
                .plan_refinement(root.path(), &resources, parent, 1000, |_| {
                    Ok("contract".into())
                })
                .unwrap();
            session.apply(refinement).unwrap();
            let legacy = root
                .path()
                .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
            let before = std::fs::read(&legacy).unwrap();
            let sidecar = root.path().join(path(&work).unwrap());
            let refinement_before = std::fs::read(&sidecar).unwrap();
            assert!(session.apply(stale).is_err());
            assert_eq!(before, std::fs::read(&legacy).unwrap());
            assert_eq!(refinement_before, std::fs::read(&sidecar).unwrap());
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
            assert!(work.progress(root.path(), &resources).is_ok());
            session.apply(action_plan().unwrap()).unwrap();
            assert_eq!(before, std::fs::read(&legacy).unwrap());
            assert!(
                work.load_inspection_hold(root.path(), &request, "contract")
                    .unwrap()
                    .is_some()
            );
            assert!(work.progress(root.path(), &resources).is_ok());
        }
    }

    #[test]
    fn interrupted_refinement_rechecks_the_original_action_and_resumes_its_own_edit() {
        for edit_receipted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (work, resources) = fixture(&session);
            let node = &work.plan.parts[0].id;
            hold(&work, &session, &resources, node);
            let (plan, _) = work
                .plan_refinement(root.path(), &resources, node, 1000, |_| {
                    Ok("contract".into())
                })
                .unwrap();
            let plan_revision = lk_core::concept::file_revision(&encoded(&plan).unwrap());
            let plan = serde_json::to_value(plan).unwrap();
            let steps = plan["steps"].as_array().unwrap();
            let edit = steps.last().unwrap();
            assert!(
                edit["path"]
                    .as_str()
                    .unwrap()
                    .ends_with("inspection-refinements.json")
            );
            let completed = steps.len() - usize::from(!edit_receipted);
            drop(session);
            let directory = root.path().join(".lorekeeper/mutation");
            std::fs::write(
                directory.join("pending.json"),
                encoded(&json!({"version":1,"plan":plan})).unwrap(),
            )
            .unwrap();
            let sidecar = root.path().join(edit["path"].as_str().unwrap());
            std::fs::write(&sidecar, edit["after"].as_str().unwrap()).unwrap();
            std::fs::write(directory.join("progress.json"),encoded(&json!({"plan_revision":plan_revision,
                "completed":completed,"checksum":lk_core::concept::file_revision(&format!("{plan_revision}:{completed}"))})).unwrap()).unwrap();
            let legacy = root
                .path()
                .join(work_path(&work.plan.id, "inspection-actions.json").unwrap());
            let original = std::fs::read(&legacy).unwrap();
            let mut changed = original.clone();
            changed.push(b' ');
            std::fs::write(&legacy, changed).unwrap();
            assert!(MutationSession::acquire(root.path()).is_err());
            std::fs::write(&legacy, &original).unwrap();
            let _recovered = MutationSession::acquire(root.path()).unwrap();
            assert!(!directory.join("pending.json").exists());
            assert!(work.progress(root.path(), &resources).unwrap().ready.len() > 1);
            assert_eq!(original, std::fs::read(&legacy).unwrap());
        }
    }

    #[test]
    fn native_refinement_recovers_initial_action_and_tree_as_one_guarded_transition() {
        for action_receipted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (legacy, resources) = fixture(&session);
            let work = Work::build_partitioned(
                &resources,
                "native-journal",
                legacy.context.clone(),
                WorkLimits {
                    max_input_bytes: legacy.max_input_bytes,
                    max_result_bytes: legacy.plan.max_result_bytes,
                },
                Partition::Inspection,
            )
            .unwrap()
            .persist(&session, lk_vault::MutationPlan::default())
            .unwrap();
            let original = std::fs::read(
                root.path()
                    .join(work_path(&work.plan.id, "plan.json").unwrap()),
            )
            .unwrap();
            let (_, request) = work.prepare_inspection(root.path(), &resources).unwrap();
            let (plan, _) = work
                .plan_native_refinement(
                    root.path(),
                    &resources,
                    &request.unwrap(),
                    "contract",
                    "Smaller complete reading required.".into(),
                    inspection::RefinementResponse {
                        response_revision: lk_core::rss_original::digest(
                            b"private native response",
                        ),
                        response_json_bytes: 140,
                    },
                )
                .unwrap();
            let plan_revision = lk_core::concept::file_revision(&encoded(&plan).unwrap());
            let plan = serde_json::to_value(plan).unwrap();
            let steps = plan["steps"].as_array().unwrap();
            let index = steps
                .iter()
                .position(|step| {
                    step["path"]
                        .as_str()
                        .unwrap()
                        .ends_with("inspection-actions.json")
                        && step.get("after").is_some()
                })
                .unwrap();
            let action = &steps[index];
            let action_path = root.path().join(action["path"].as_str().unwrap());
            std::fs::write(&action_path, action["after"].as_str().unwrap()).unwrap();
            let completed = index + usize::from(action_receipted);
            drop(session);
            let directory = root.path().join(".lorekeeper/mutation");
            std::fs::write(
                directory.join("pending.json"),
                encoded(&json!({"version":1,"plan":plan})).unwrap(),
            )
            .unwrap();
            std::fs::write(directory.join("progress.json"),encoded(&json!({"plan_revision":plan_revision,"completed":completed,"checksum":lk_core::concept::file_revision(&format!("{plan_revision}:{completed}"))})).unwrap()).unwrap();
            let action_bytes = std::fs::read(&action_path).unwrap();
            let mut changed = action_bytes.clone();
            changed.push(b' ');
            std::fs::write(&action_path, changed).unwrap();
            assert!(MutationSession::acquire(root.path()).is_err());
            std::fs::write(&action_path, &action_bytes).unwrap();
            let _recovered = MutationSession::acquire(root.path()).unwrap();
            assert!(!directory.join("pending.json").exists());
            assert_eq!(std::fs::read(action_path).unwrap(), action_bytes);
            assert_eq!(
                std::fs::read(
                    root.path()
                        .join(work_path(&work.plan.id, "plan.json").unwrap())
                )
                .unwrap(),
                original
            );
            assert!(work.progress(root.path(), &resources).unwrap().ready.len() > 1);
            assert!(root.path().join(path(&work).unwrap()).is_file());
        }
    }

    #[test]
    fn refinement_reserves_large_declared_results_without_allocating_the_allowance() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (ordinary, mut resources) = fixture(&session);
        resources[0].text = "abc🙂def".into();
        let work = Work::create(
            &session,
            &resources,
            "wide-capacity",
            ordinary.context,
            WorkLimits {
                max_input_bytes: usize::MAX,
                max_result_bytes: usize::MAX / 8,
            },
        )
        .unwrap();
        let node = &work.plan.parts[0].id;
        hold(&work, &session, &resources, node);
        let (mutation, preview) = work
            .plan_refinement(root.path(), &resources, node, 2, |_| Ok("contract".into()))
            .unwrap();
        assert!(preview.inspection_nodes.len() > 1);
        session.apply(mutation).unwrap();
        assert!(
            work.prepare_inspections(root.path(), &resources, 4)
                .unwrap()
                .1
                .len()
                > 1
        );
    }
}
