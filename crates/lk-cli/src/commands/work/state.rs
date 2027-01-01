//! Resumable derived work. Structural coverage never certifies semantic truth.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use lk_core::semantic::{
    SemanticInputs, SemanticPartInput, SemanticPlan, SemanticRange, SemanticResource,
    SemanticResourceGuard,
};
use lk_vault::{MutationPlan, MutationSession, Pin, Pinned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod attempts;
mod compaction;
mod evidence;
mod finalization;
mod frontier;
mod inspection;
mod observations;
mod output;
mod presentation;
mod refinement;
mod reobservation;
mod retention;
#[cfg(unix)]
pub(crate) use attempts::AttemptUpdate;
#[cfg(unix)]
pub(in crate::commands) use attempts::pending_holds as pending_inspection_holds;
pub(crate) use attempts::{HostEnd, HostRefusal, InvocationFailure};
pub(in crate::commands) use compaction::MAX_CONDENSATIONS;
pub(crate) use evidence::ObservationEvidenceError;
use evidence::validate_output_evidence;
pub(super) use frontier::FrontierCapture;
pub(in crate::commands) use frontier::FrontierUnavailable;
use frontier::{FrontierProof, FrontierSeal};
pub(crate) use inspection::OutputCapacity;
#[cfg(unix)]
pub(crate) use inspection::RefinementResponse;
pub(crate) use inspection::{ObservationCandidate, ObservationRecordPlan, ObservationViolation};
pub(crate) use observations::reconcile_observation_index;
pub(crate) use output::ObservationTextError;
#[cfg(unix)]
pub(crate) use output::result_bytes as output_result_bytes;
pub(in crate::commands) use presentation::worker_request;
#[cfg(unix)]
pub(in crate::commands) use presentation::{
    ActiveQuestions, Question, Resolution, native_request, native_request_bytes,
};
#[cfg(unix)]
pub(super) use refinement::RefinementPreview;
#[cfg(unix)]
pub(crate) use reobservation::Blockers;
pub(super) use retention::is_empty_work_directory;
pub(crate) use retention::prune_published;

#[derive(Debug)]
pub(super) enum CompletionRefusal {
    IncompleteReduction,
    UnsealedResult,
    ChangedResult,
    /// An observation the seal rests on was recorded again: the evidence changed.
    ChangedObservations,
    /// An observation the seal rests on is gone: the retained Work is damaged.
    MissingObservation,
}

impl std::fmt::Display for CompletionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::IncompleteReduction => "work reduction is incomplete",
            Self::UnsealedResult => "work final result is not sealed",
            Self::ChangedResult => "sealed result or completed reduction changed",
            Self::ChangedObservations => {
                "sealed observations changed; a fresh final result is required"
            }
            Self::MissingObservation => {
                "an observation the completion seal depends on is missing from its Work"
            }
        })
    }
}

impl std::error::Error for CompletionRefusal {}
impl miette::Diagnostic for CompletionRefusal {}

#[derive(Clone, Copy)]
pub(crate) struct WorkLimits {
    pub max_input_bytes: usize,
    pub max_result_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Work {
    pub plan: SemanticPlan,
    #[serde(deserialize_with = "lk_core::json::deserialize_value")]
    pub context: Value,
    pub max_input_bytes: usize,
    #[serde(default, skip_serializing_if = "ReductionPolicy::is_binary")]
    reduction: ReductionPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ReductionPolicy {
    #[default]
    BinaryV1,
    ByteBudgetedV1,
}

impl ReductionPolicy {
    fn is_binary(&self) -> bool {
        *self == Self::BinaryV1
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkFinding {
    pub statement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    pub evidence: Vec<SemanticRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkQuestion {
    pub id: String,
    pub question: String,
    pub evidence: Vec<SemanticRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkResolution {
    pub id: String,
    pub reason: String,
    pub evidence: Vec<SemanticRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkOutput {
    pub work_id: String,
    pub node_id: String,
    pub input_revision: String,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<WorkFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_questions: Vec<WorkQuestion>,
    #[serde(default)]
    pub unresolved: Vec<WorkQuestion>,
    #[serde(default)]
    pub resolutions: Vec<WorkResolution>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum QuestionKind {
    Source,
    Processing,
}

impl WorkOutput {
    fn questions(&self) -> impl Iterator<Item = (QuestionKind, &WorkQuestion)> {
        self.source_questions
            .iter()
            .map(|question| (QuestionKind::Source, question))
            .chain(
                self.unresolved
                    .iter()
                    .map(|question| (QuestionKind::Processing, question)),
            )
    }
}

#[derive(Serialize)]
pub(crate) struct WorkProgress {
    pub root_node: String,
    pub ready: Vec<String>,
    pub completed: usize,
    pub total: usize,
    pub complete: bool,
    pub ready_workload: BTreeMap<String, super::workload::ObservationWorkload>,
}

#[derive(Clone)]
enum NodeKind {
    Inspect { part_id: String },
    Reduce { children: Vec<String> },
}

#[derive(Clone)]
struct Node {
    id: String,
    kind: NodeKind,
    ranges: Vec<SemanticRange>,
    refinement: Option<String>,
}

#[derive(Clone)]
struct StoredOutput {
    output: WorkOutput,
    output_revision: String,
    reused_from: Option<Reuse>,
    retained: Option<output::RetainedQuestions>,
    refinement: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reuse {
    work_id: String,
    node_id: String,
    output_revision: String,
    content_revision: String,
}

impl Reuse {
    fn validate(&self) -> miette::Result<()> {
        for (field, value) in [
            ("work_id", &self.work_id),
            ("node_id", &self.node_id),
            ("output_revision", &self.output_revision),
            ("content_revision", &self.content_revision),
        ] {
            require_id(value).map_err(|error| fail(format!("invalid reuse {field}: {error}")))?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Seal {
    work_id: String,
    root_node: String,
    root_output_revision: String,
    final_result_revision: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    work_id: String,
    final_result_revision: String,
    published_at: jiff::Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Consumption {
    work_id: String,
    root_node: String,
    root_output_revision: String,
    task_id: String,
    cache_hash: String,
    target: String,
    target_revision: String,
    result_revision: String,
    consumed_at: jiff::Timestamp,
}

impl Consumption {
    fn verify_captured(
        &self,
        work: &Work,
        outputs: &BTreeMap<String, StoredOutput>,
        nodes: &[Node],
    ) -> miette::Result<()> {
        let subject: super::resources::Subject =
            serde_json::from_value(work.context["subject"].clone()).map_err(fail)?;
        let super::resources::Subject::Queue {
            task_id,
            cache_hash,
            target,
            target_revision,
        } = subject
        else {
            return Err(fail("consumed source work has no queue subject"));
        };
        let node = nodes.last().expect("nonempty work tree");
        work.verify_stored_dependencies(outputs, std::slice::from_ref(&node.id), nodes)?;
        let output = &outputs[&node.id];
        if work.context["purpose"]["extraction_scope"]["policy"] != "source-proposals-v1"
            || work.context["purpose"]["task_kind"] != "extract-concepts"
            || self.work_id != work.plan.id
            || self.root_node != node.id
            || self.root_output_revision != output.output_revision
            || self.task_id != task_id
            || self.cache_hash != cache_hash
            || self.target != target
            || self.target_revision != target_revision
            || !output.output.unresolved.is_empty()
        {
            return Err(fail(
                "source consumption receipt or completed observation differs",
            ));
        }
        require_id(&self.result_revision)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinalizationAction {
    schema: String,
    work_id: String,
    root_node: String,
    completion_revision: String,
    request_revision: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judged: Option<crate::commands::work::rejudgment::Judged>,
}

impl FinalizationAction {
    fn decode(raw: &str, work: &Work) -> miette::Result<Self> {
        let action: Self = crate::commands::work::receipt::decode(raw).map_err(fail)?;
        let root = work.nodes()?.last().expect("nonempty work tree").id.clone();
        if !matches!(
            action.schema.as_str(),
            "section-finalization-action-v1"
                | "bounded-finalization-action-v1"
                | "frontier-finalization-action-v1"
        ) || action.work_id != work.plan.id
            || action.root_node != root
            || action.reason.trim().is_empty()
        {
            return Err(fail(
                "invalid finalization action receipt identity or schema",
            ));
        }
        require_id(&action.completion_revision)?;
        require_id(&action.request_revision)?;
        Ok(action)
    }
}

struct Evaluation<'a> {
    inputs: SemanticInputs<'a>,
    resources: &'a [SemanticResourceGuard],
    nodes: Vec<Node>,
    current: BTreeMap<String, StoredOutput>,
    /// Every Work file the evaluation read, by what it pins: the manifest, outputs and
    /// refinement sidecars are retained, the observation-rejection holds are editable.
    raw: BTreeMap<PathBuf, Pinned>,
    ready: Vec<String>,
    refinements: Option<refinement::Refinements>,
    compactions: compaction::Compactions,
    /// The stored compaction requests' bytes, which their writer replaces.
    compactions_raw: Option<String>,
    /// The compaction each refusal for size asks, by node, behind a stored one.
    refusals: BTreeMap<String, Vec<compaction::Compaction>>,
    /// The recorded observation a stored compaction replaces, by node: its draft.
    replaced: BTreeMap<String, WorkOutput>,
    reobservations: reobservation::Reobservations,
    /// The stored re-observations' bytes, which the answer settling one replaces.
    reobservations_raw: Option<String>,
}

/// How a request prepared earlier stands now, judged under a claim that keeps every other writer
/// out: one may have settled it before its call was reserved or while its host ran.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing<T = ()> {
    /// It still needs its answer, which is recorded against what this carries.
    Open(T),
    /// Another writer recorded its answer, which no reply replaces or holds.
    Answered,
    /// What it asks about moved on.
    Changed,
}

#[cfg(unix)]
impl<T> Standing<T> {
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open(_))
    }

    pub fn without_capture(&self) -> Standing {
        match self {
            Self::Open(_) => Standing::Open(()),
            Self::Answered => Standing::Answered,
            Self::Changed => Standing::Changed,
        }
    }
}

/// What became of a request that completed nothing: its host failed, or its reply breaks the
/// request's contract.
#[cfg(unix)]
pub enum RequestHold {
    /// Held for its exact current input, for this reason.
    Held(String),
    /// Another writer answered it meanwhile (`Standing`); nothing is held.
    Answered,
    /// Its inputs moved on; nothing is held.
    Changed,
}

pub(super) struct CompletedWork {
    work_id: String,
    root_node: String,
    authority: CompletionAuthority,
    result: Value,
    guards: BTreeMap<PathBuf, Pinned>,
    absent: BTreeSet<PathBuf>,
    nodes: Vec<Node>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionKind {
    Root,
    Frontier,
}

/// What a Work's completion settled beyond its tree's progress.
pub(super) struct Closure {
    /// The completion its seal records; `None` while unsealed.
    pub sealed: Option<CompletionKind>,
    /// Whether publication or source consumption closed it to further observations.
    pub closed: bool,
}

#[derive(PartialEq, Eq)]
enum CompletionAuthority {
    Root(String),
    Frontier(FrontierProof),
}

struct CompletionSeal {
    path: PathBuf,
    raw: String,
    authority: CompletionAuthority,
    result_revision: String,
}

impl CompletionSeal {
    fn load(root: &Path, work: &Work, nodes: &[Node]) -> miette::Result<Option<Self>> {
        Self::decode(
            work,
            nodes,
            read_optional(root, &work_path(&work.plan.id, "seal.json")?)?,
            read_optional(root, &work_path(&work.plan.id, "frontier-seal.json")?)?,
        )
    }

    fn decode(
        work: &Work,
        nodes: &[Node],
        root_raw: Option<String>,
        frontier_raw: Option<String>,
    ) -> miette::Result<Option<Self>> {
        let root_path = work_path(&work.plan.id, "seal.json")?;
        let frontier_path = work_path(&work.plan.id, "frontier-seal.json")?;
        match (root_raw, frontier_raw) {
            (Some(_), Some(_)) => Err(fail("work has conflicting completion seals")),
            (Some(raw), None) => {
                let seal: Seal = crate::commands::work::receipt::decode(&raw).map_err(fail)?;
                if seal.work_id != work.plan.id
                    || seal.root_node != nodes.last().expect("nonempty work tree").id
                {
                    return Err(fail("invalid root seal identity"));
                }
                require_id(&seal.root_output_revision)?;
                require_id(&seal.final_result_revision)?;
                Ok(Some(Self {
                    path: root_path,
                    raw,
                    authority: CompletionAuthority::Root(seal.root_output_revision),
                    result_revision: seal.final_result_revision,
                }))
            }
            (None, Some(raw)) => {
                let seal = FrontierSeal::decode(&raw, work, nodes)?;
                Ok(Some(Self {
                    path: frontier_path,
                    raw,
                    authority: CompletionAuthority::Frontier(seal.proof),
                    result_revision: seal.final_result_revision,
                }))
            }
            (None, None) => Ok(None),
        }
    }

    fn verify_captured(
        &self,
        work: &Work,
        outputs: &BTreeMap<String, StoredOutput>,
        nodes: &[Node],
    ) -> miette::Result<()> {
        match &self.authority {
            CompletionAuthority::Root(revision) => {
                let node = nodes.last().expect("nonempty work tree");
                work.verify_stored_dependencies(outputs, std::slice::from_ref(&node.id), nodes)?;
                if outputs[&node.id].output_revision != *revision {
                    return Err(fail(
                        "published work root observation differs from its seal",
                    ));
                }
                Ok(())
            }
            CompletionAuthority::Frontier(proof) => proof.verify_captured(work, outputs, nodes),
        }
    }
}

impl CompletedWork {
    pub fn result(&self) -> &Value {
        &self.result
    }

    pub fn plan_read_guards(self, mutation: &mut MutationPlan) {
        for (path, raw) in self.guards {
            mutation.require_pinned(path, raw);
        }
        for path in self.absent {
            mutation.require_absent(path);
        }
    }

    fn kind(&self) -> CompletionKind {
        match self.authority {
            CompletionAuthority::Root(_) => CompletionKind::Root,
            CompletionAuthority::Frontier(_) => CompletionKind::Frontier,
        }
    }

    fn completion_revision(&self) -> miette::Result<String> {
        match &self.authority {
            CompletionAuthority::Root(revision) => Ok(revision.clone()),
            CompletionAuthority::Frontier(proof) => revision(proof),
        }
    }

    pub fn plan_seal(
        self,
        work: &Work,
        mutation: &mut MutationPlan,
        root: &Path,
        final_result: &Value,
    ) -> miette::Result<Option<String>> {
        if work.plan.id != self.work_id {
            return Err(fail("completion belongs to another work"));
        }
        let prior_final = read_optional(root, &work_path(&self.work_id, "final.json")?)?;
        let prior_value = prior_final
            .as_deref()
            .map(|raw| lk_core::json::decode_object(raw.as_bytes()).map_err(fail))
            .transpose()?;
        let prior_seal = CompletionSeal::load(root, work, &self.nodes)?;
        match (&prior_seal, &prior_value) {
            (Some(seal), Some(value)) if seal.result_revision == revision(value)? => {}
            (None, None) => {}
            _ => {
                return Err(fail(
                    "prior completion seal and final result differ or are missing",
                ));
            }
        }
        let result_revision = revision(final_result)?;
        let unchanged = prior_seal.as_ref().is_some_and(|seal| {
            seal.authority == self.authority && seal.result_revision == result_revision
        });
        let publication_path = work_path(&self.work_id, "publication.json")?;
        if let Some(raw) = read_optional(root, &publication_path)? {
            let publication: Publication =
                crate::commands::work::receipt::decode(&raw).map_err(fail)?;
            if publication.work_id != self.work_id
                || prior_seal.as_ref().map(|seal| &seal.result_revision)
                    != Some(&publication.final_result_revision)
            {
                return Err(fail(
                    "publication receipt differs from its prior completion",
                ));
            }
            if !unchanged {
                return Err(fail(
                    "published completion authority and result cannot be replaced",
                ));
            }
            mutation.require(publication_path, raw, lk_vault::Pin::Retained);
        } else {
            mutation.require_absent(publication_path);
        }
        let (name, other, after) = match &self.authority {
            CompletionAuthority::Root(root_output_revision) => (
                "seal.json",
                "frontier-seal.json",
                encoded(&Seal {
                    work_id: self.work_id.clone(),
                    root_node: self.root_node.clone(),
                    root_output_revision: root_output_revision.clone(),
                    final_result_revision: result_revision,
                })?,
            ),
            CompletionAuthority::Frontier(proof) => (
                "frontier-seal.json",
                "seal.json",
                encoded(&FrontierSeal {
                    schema: "work-frontier-seal-v1".into(),
                    proof: proof.clone(),
                    final_result_revision: result_revision,
                })?,
            ),
        };
        let path = work_path(&self.work_id, name)?;
        let other_path = work_path(&self.work_id, other)?;
        let before = match prior_seal {
            Some(prior) if prior.path == path => {
                mutation.require_absent(other_path);
                Some(prior.raw)
            }
            Some(prior) => {
                mutation.remove(prior.path, prior.raw);
                None
            }
            None => {
                mutation.require_absent(other_path);
                None
            }
        };
        for path in self.absent {
            mutation.require_absent(path);
        }
        for (path, raw) in self.guards {
            mutation.require_pinned(path, raw);
        }
        // An exact retry keeps the seal's bytes: it is a retained dependency, not a write.
        if unchanged {
            mutation.require(
                path,
                before.expect("unchanged seal was captured"),
                lk_vault::Pin::Retained,
            );
        } else {
            mutation
                .publish_expected(root, path, before, after)
                .map_err(fail)?;
        }
        Ok(prior_final)
    }
}

impl Evaluation<'_> {
    fn progress(&self) -> miette::Result<WorkProgress> {
        let root_node = self.nodes.last().expect("nonempty tree").id.clone();
        let ready = self.ready.iter().collect::<BTreeSet<_>>();
        let ready_workload = self
            .nodes
            .iter()
            .filter(|node| ready.contains(&node.id))
            .map(|node| {
                use super::workload::{InspectionWorkload, ObservationWorkload};
                let workload = match &node.kind {
                    NodeKind::Inspect { .. } => ObservationWorkload::Inspect {
                        assigned: InspectionWorkload::build(&node.ranges, self.resources)?,
                    },
                    NodeKind::Reduce { children } => ObservationWorkload::Reduce {
                        child_observations: children.len(),
                    },
                };
                Ok((node.id.clone(), workload))
            })
            .collect::<miette::Result<_>>()?;
        Ok(WorkProgress {
            complete: self.current.contains_key(&root_node),
            root_node,
            ready: self.ready.clone(),
            completed: self.current.len(),
            total: self.nodes.len(),
            ready_workload,
        })
    }
}

#[derive(Debug)]
pub(crate) struct InputCapacity {
    pub actual_bytes: usize,
    pub max_bytes: usize,
}

impl std::fmt::Display for InputCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "complete worker input requires {} bytes, above its {} byte allowance",
            self.actual_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for InputCapacity {}
impl miette::Diagnostic for InputCapacity {}

#[derive(Debug)]
pub(crate) struct PlanningCapacity {
    pub minimum_bytes: usize,
    pub max_bytes: usize,
}

impl std::fmt::Display for PlanningCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "work planning requires at least {} input bytes, above its {} byte allowance; complete input retained",
            self.minimum_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for PlanningCapacity {}
impl miette::Diagnostic for PlanningCapacity {}

/// The smallest finalizer request a Work can send, built around the smallest completion it
/// carries (`Work::completion_floors`), reaches its input bound, so no request of it completes.
#[derive(Debug)]
pub(crate) struct FinalizerFloor {
    pub floor_bytes: usize,
    pub max_bytes: usize,
}

impl std::fmt::Display for FinalizerFloor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the smallest finalizer request this Work can send takes {} bytes before any observation, at or above max_input_bytes {}, so none can complete it; no call is spent on it",
            self.floor_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for FinalizerFloor {}
impl miette::Diagnostic for FinalizerFloor {}

pub(crate) fn is_input_capacity(error: &miette::Report) -> bool {
    error.downcast_ref::<InputCapacity>().is_some()
        || error.downcast_ref::<PlanningCapacity>().is_some()
        || error.downcast_ref::<FinalizerFloor>().is_some()
}

fn planning_capacity(overhead: usize, input: usize, max_bytes: usize) -> miette::Report {
    match overhead.checked_add(input) {
        Some(minimum_bytes) => miette::Report::new(PlanningCapacity {
            minimum_bytes,
            max_bytes,
        }),
        None => fail("work planning byte count overflow"),
    }
}

enum NodeInputError {
    Bound(InputCapacity),
    Other(miette::Report),
}

impl NodeInputError {
    fn report(self) -> miette::Report {
        match self {
            Self::Bound(capacity) => capacity.into(),
            Self::Other(error) => error,
        }
    }
}

impl From<miette::Report> for NodeInputError {
    fn from(error: miette::Report) -> Self {
        Self::Other(error)
    }
}

fn fail(message: impl std::fmt::Display) -> miette::Report {
    miette::miette!("{message}")
}

fn encoded(value: &impl Serialize) -> miette::Result<String> {
    serde_json::to_string(value).map_err(fail)
}

/// Removes the resource inventory a Work purpose records beside what it reads for.
fn without_inventory(purpose: &mut Value) {
    let Some(purpose) = purpose.as_object_mut() else {
        return;
    };
    for field in [
        "discovery_queries",
        "review_dependencies",
        "open_reviews",
        "audit_selection",
    ] {
        purpose.remove(field);
    }
    if let Some(scope) = purpose
        .get_mut("extraction_scope")
        .and_then(Value::as_object_mut)
    {
        scope.remove("selected");
    }
}

fn revision(value: &impl Serialize) -> miette::Result<String> {
    let value = serde_json::to_value(value).map_err(fail)?;
    fn sort(value: Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, value)| (key, sort(value)))
                    .collect::<BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            ),
            Value::Array(values) => Value::Array(values.into_iter().map(sort).collect()),
            other => other,
        }
    }
    let bytes = serde_json::to_vec(&sort(value)).map_err(fail)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn require_id(id: &str) -> miette::Result<()> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(fail(
            "work/node id must be 64 lowercase hexadecimal characters",
        ));
    }
    Ok(())
}

fn work_path(id: &str, suffix: &str) -> miette::Result<PathBuf> {
    require_id(id)?;
    Ok(PathBuf::from(".lorekeeper/work").join(id).join(suffix))
}

fn output_path(work: &str, node: &str) -> miette::Result<PathBuf> {
    require_id(node)?;
    work_path(work, &format!("nodes/{node}.json"))
}

pub(super) fn read_optional(root: &Path, path: &Path) -> miette::Result<Option<String>> {
    let full = lk_vault::page_path(root, path).map_err(fail)?;
    match lk_core::fs::symlink_metadata(&full) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(fail("work artifact must be a direct regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(fail(error)),
    }
    std::fs::read_to_string(full).map(Some).map_err(fail)
}

/// A hold record of a Work (`host::read_record`).
pub(super) fn read_hold(root: &Path, path: &Path) -> miette::Result<Option<String>> {
    super::host::read_record(root, path, None)
}

pub(super) fn load_result(root: &Path, path: &Path) -> miette::Result<Option<(String, Value)>> {
    read_optional(root, path)?
        .map(|raw| {
            let value = lk_core::json::decode_object(raw.as_bytes()).map_err(fail)?;
            Ok((raw, value))
        })
        .transpose()
}

fn require_settled(root: &Path) -> miette::Result<()> {
    match lk_core::fs::symlink_metadata(root.join(".lorekeeper/mutation/pending.json")) {
        Ok(_) => Err(fail(
            "pending mutation journal; read-only work inspection never recovers",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(fail(error)),
    }
}

fn nonblank(value: &str) -> miette::Result<()> {
    if value.trim().is_empty() {
        return Err(fail(
            "work observations require nonblank statements and identifiers",
        ));
    }
    Ok(())
}

fn context_overhead(
    context: &Value,
    max_part_characters: Option<std::num::NonZeroUsize>,
) -> miette::Result<usize> {
    if !context.is_object() || context.get("purpose").is_none_or(Value::is_null) {
        return Err(fail(
            "work context requires an object with an explicit semantic purpose",
        ));
    }
    let placeholder = "0".repeat(64);
    let mut envelope = json!({
        "work_id": placeholder, "node_id": placeholder, "kind": "inspect",
        "context": context, "input": null, "input_revision": placeholder,
    });
    if let Some(characters) = max_part_characters {
        envelope["inspection"] = json!({"max_characters":characters,"can_refine":false});
    }
    Ok(encoded(&envelope)?.len() - 4)
}

/// The smallest context reserve, which every ordinary context fits.
const CONTEXT_RESERVE_FLOOR: usize = 4096;

/// The bytes reserved for a context of `overhead` bytes within `max_input_bytes`: its size
/// rounded up to a power of two, so a context that changes within its size class leaves the part
/// layout, and with it every inspection a successor Work reuses, as it was. A class that would
/// take half the bound or more costs more parts than the layout saves, so such a context
/// reserves its exact size.
fn size_class_reserve(max_input_bytes: usize, overhead: usize) -> usize {
    overhead
        .max(CONTEXT_RESERVE_FLOOR)
        .checked_next_power_of_two()
        .filter(|reserve| {
            reserve
                .checked_mul(2)
                .is_some_and(|twice| twice < max_input_bytes)
        })
        .unwrap_or(overhead)
}

pub(crate) fn inherited_questions<'a>(
    children: &[&'a WorkOutput],
) -> miette::Result<BTreeMap<&'a str, (QuestionKind, &'a WorkQuestion)>> {
    let mut inherited = BTreeMap::new();
    for child in children {
        for (kind, question) in child.questions() {
            if let Some(prior) = inherited.insert(question.id.as_str(), (kind, question))
                && prior != (kind, question)
            {
                return Err(fail(
                    "child question ids collide; preserve distinct namespaced ids",
                ));
            }
        }
    }
    Ok(inherited)
}

fn validate_output(
    output: &WorkOutput,
    node: &Node,
    children: &[&WorkOutput],
) -> miette::Result<()> {
    output.validate_text().map_err(fail)?;
    validate_output_structure(output, node, children)
}

fn validate_output_structure(
    output: &WorkOutput,
    node: &Node,
    children: &[&WorkOutput],
) -> miette::Result<()> {
    validate_output_questions(output, children)?;
    validate_output_evidence(output, node).map_err(fail)
}

fn validate_output_questions(output: &WorkOutput, children: &[&WorkOutput]) -> miette::Result<()> {
    let mut open = BTreeSet::new();
    for (_, question) in output.questions() {
        nonblank(&question.id)?;
        if !open.insert(question.id.as_str()) {
            return Err(fail("duplicate open question id"));
        }
    }
    let mut resolved = BTreeSet::new();
    for resolution in &output.resolutions {
        nonblank(&resolution.id)?;
        if !resolved.insert(resolution.id.as_str()) || open.contains(resolution.id.as_str()) {
            return Err(fail(
                "question ids must have one open or resolved disposition",
            ));
        }
    }
    let inherited = inherited_questions(children)?;
    for (id, prior) in &inherited {
        if let Some(current) = output.questions().find(|(_, question)| question.id == *id) {
            if current != *prior {
                return Err(fail(
                    "an inherited open question and its kind must remain unchanged or be explicitly resolved",
                ));
            }
        } else if !resolved.contains(id) {
            return Err(fail("reduction omitted an inherited open question"));
        }
    }
    if !children.is_empty() && resolved.iter().any(|id| !inherited.contains_key(id)) {
        return Err(fail("reduction resolves an unknown inherited concern"));
    }
    if children.is_empty() && !output.resolutions.is_empty() {
        return Err(fail("inspection cannot resolve concerns from another part"));
    }
    Ok(())
}

/// How a Work's plan partitions its resources into parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Partition {
    /// Byte-bounded parts (`lk_core::semantic::SEMANTIC_POLICY`).
    Bytes,
    /// Page-aligned inspection parts (`lk_core::semantic::INSPECTION_POLICY`) beside a context
    /// reserved by its size class, or exactly where the class leaves no room for a part.
    Inspection,
    /// Page-aligned inspection parts beside a context reserved at its exact size, which a Work
    /// planned before context size classes keeps.
    ExactInspection,
    /// Byte-filled inspection parts (`lk_core::semantic::LEGACY_INSPECTION_POLICY`), which a
    /// Work planned before page alignment keeps.
    LegacyInspection,
}

impl Partition {
    fn max_part_characters(self) -> Option<std::num::NonZeroUsize> {
        match self {
            Self::Bytes => None,
            Self::Inspection | Self::ExactInspection | Self::LegacyInspection => {
                Some(lk_core::semantic::INSPECTION_CHARACTERS)
            }
        }
    }
}

impl Work {
    #[cfg(test)]
    pub fn build(
        resources: &[SemanticResource],
        subject_revision: &str,
        context: Value,
        limits: WorkLimits,
    ) -> miette::Result<Self> {
        Self::build_partitioned(
            resources,
            subject_revision,
            context,
            limits,
            Partition::Bytes,
        )
    }

    pub fn build_partitioned(
        resources: &[SemanticResource],
        subject_revision: &str,
        context: Value,
        limits: WorkLimits,
        partition: Partition,
    ) -> miette::Result<Self> {
        let overhead = context_overhead(&context, partition.max_part_characters())?;
        let characters = lk_core::semantic::INSPECTION_CHARACTERS;
        let plan_beside = |reserve: usize| {
            let inner_limit = limits
                .max_input_bytes
                .checked_sub(reserve)
                .filter(|bytes| *bytes > 0)
                .ok_or_else(|| planning_capacity(overhead, 1, limits.max_input_bytes))?;
            match partition {
                Partition::Bytes => SemanticPlan::build(
                    subject_revision,
                    resources,
                    inner_limit,
                    limits.max_result_bytes,
                ),
                Partition::Inspection | Partition::ExactInspection => {
                    SemanticPlan::build_inspection(
                        subject_revision,
                        resources,
                        inner_limit,
                        limits.max_result_bytes,
                        characters,
                    )
                }
                Partition::LegacyInspection => SemanticPlan::build_legacy_inspection(
                    subject_revision,
                    resources,
                    inner_limit,
                    limits.max_result_bytes,
                    characters,
                ),
            }
            .map_err(|error| match error {
                lk_core::semantic::SemanticError::InputCapacity { required_bytes, .. } => {
                    planning_capacity(overhead, required_bytes, limits.max_input_bytes)
                }
                error => fail(error),
            })
        };
        let plan = match partition {
            Partition::Inspection => {
                let reserve = size_class_reserve(limits.max_input_bytes, overhead);
                match plan_beside(reserve) {
                    Err(error)
                        if reserve != overhead
                            && error.downcast_ref::<PlanningCapacity>().is_some() =>
                    {
                        plan_beside(overhead)
                    }
                    plan => plan,
                }
            }
            Partition::Bytes | Partition::ExactInspection | Partition::LegacyInspection => {
                plan_beside(overhead)
            }
        }?;
        Ok(Self {
            plan,
            context,
            max_input_bytes: limits.max_input_bytes,
            reduction: ReductionPolicy::ByteBudgetedV1,
        })
    }

    #[cfg(test)]
    pub fn create(
        session: &MutationSession,
        resources: &[SemanticResource],
        subject_revision: &str,
        context: Value,
        limits: WorkLimits,
    ) -> miette::Result<Self> {
        let work = Self::build(resources, subject_revision, context, limits)?
            .with_saved_policy(session.root())?;
        work.persist(session, MutationPlan::default())
    }

    /// Persists this Work and `companion`, the records that describe it, in one journal;
    /// an already stored Work journals only `companion`.
    pub fn persist(
        self,
        session: &MutationSession,
        companion: MutationPlan,
    ) -> miette::Result<Self> {
        require_settled(session.root())?;
        let path = work_path(&self.plan.id, "plan.json")?;
        let before = read_optional(session.root(), &path)?;
        let after = encoded(&self)?;
        if let Some(prior) = &before
            && prior != &after
        {
            return Err(fail(
                "work id is occupied by a different manifest or context",
            ));
        }
        let mut mutation = MutationPlan::default();
        if before.is_none() {
            mutation
                .publish_expected(session.root(), path, before, after)
                .map_err(fail)?;
        }
        mutation.extend(companion);
        if mutation.has_changes() {
            session.apply(mutation).map_err(fail)?;
        }
        Ok(self)
    }

    pub fn with_saved_policy(mut self, root: &Path) -> miette::Result<Self> {
        require_settled(root)?;
        let Some(raw) = read_optional(root, &work_path(&self.plan.id, "plan.json")?)? else {
            return Ok(self);
        };
        let saved = Self::decode(&raw)?;
        self.reduction = saved.reduction;
        if self != saved {
            return Err(fail(
                "work id is occupied by a different manifest or context",
            ));
        }
        saved.verify_context()?;
        Ok(saved)
    }

    pub fn load(root: &Path, id: &str) -> miette::Result<Self> {
        require_settled(root)?;
        let path = work_path(id, "plan.json")?;
        let raw = read_optional(root, &path)?.ok_or_else(|| fail("work manifest is missing"))?;
        let work = Self::decode(&raw)?;
        if work.plan.id != id {
            return Err(fail("work manifest id differs from its address"));
        }
        work.verify_context()?;
        Ok(work)
    }

    pub fn is_planned(&self, root: &Path) -> miette::Result<bool> {
        require_settled(root)?;
        let Some(raw) = read_optional(root, &work_path(&self.plan.id, "plan.json")?)? else {
            return Ok(false);
        };
        let current = Self::decode(&raw)?;
        if current != *self {
            return Err(fail("work manifest changed"));
        }
        Ok(true)
    }

    /// Whether this Work is stored and recorded something beyond its plan: an observation, an
    /// attempt or action, a seal or a result. A manifest alone has carried no request.
    pub fn has_recorded_progress(&self, root: &Path) -> miette::Result<bool> {
        if !self.is_planned(root)? {
            return Ok(false);
        }
        let directory = root.join(".lorekeeper/work").join(&self.plan.id);
        for entry in std::fs::read_dir(directory).map_err(fail)? {
            let entry = entry.map_err(fail)?;
            let name = entry.file_name();
            if name == "plan.json" {
                continue;
            }
            if name == "nodes" && entry.file_type().map_err(fail)?.is_dir() {
                if std::fs::read_dir(entry.path())
                    .map_err(fail)?
                    .next()
                    .is_some()
                {
                    return Ok(true);
                }
                continue;
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn decode(raw: &str) -> miette::Result<Self> {
        crate::commands::work::receipt::decode(raw).map_err(fail)
    }

    /// Every request of this Work, its context beside a part within the part bound, fits its
    /// input bound.
    fn verify_context(&self) -> miette::Result<()> {
        let overhead = context_overhead(&self.context, self.plan.max_part_characters)?;
        if self.plan.max_input_bytes == 0
            || self
                .plan
                .max_input_bytes
                .checked_add(overhead)
                .is_none_or(|bytes| bytes > self.max_input_bytes)
        {
            return Err(fail("work context wrapper or input bound changed"));
        }
        Ok(())
    }

    /// What this Work reads its evidence for: its context without the subject and without the
    /// inventory of other resources it holds (the queries that found them, selected owners, the
    /// scoped and open reviews, the audit screening state). An inspection reads only its assigned
    /// ranges, which its part binds exactly, so the inventory around it does not change what it
    /// observes.
    fn semantic_purpose(&self) -> miette::Result<Value> {
        let mut context = self
            .context
            .as_object()
            .cloned()
            .ok_or_else(|| fail("invalid work context"))?;
        let purpose = context
            .get_mut("purpose")
            .ok_or_else(|| fail("work has no semantic purpose"))?;
        without_inventory(purpose);
        for nested in ["/parameters", "/parameters/knowledge_scope"] {
            if let Some(purpose) = purpose.pointer_mut(nested) {
                without_inventory(purpose);
            }
        }
        context.remove("subject");
        Ok(Value::Object(context))
    }

    /// Whether `prior`'s inspections answer this Work's: the same semantic purpose under the same
    /// result allowance, which every request states and the content revision does not.
    fn shares_output_contract(&self, prior: &Work) -> miette::Result<bool> {
        Ok(self.plan.max_result_bytes == prior.plan.max_result_bytes
            && self.semantic_purpose()? == prior.semantic_purpose()?)
    }

    /// Address of one inspection's exact evidence under this Work's semantic purpose and
    /// partition policy; equal addresses are the condition for attributed reuse.
    fn content_revision(&self, part_id: &str) -> miette::Result<String> {
        let purpose = encoded(&self.semantic_purpose()?)?;
        self.plan
            .part_content_revision(part_id, &purpose)
            .map_err(fail)
    }

    fn manifest(&self, root: &Path) -> miette::Result<(PathBuf, String)> {
        let path = work_path(&self.plan.id, "plan.json")?;
        let raw = read_optional(root, &path)?.ok_or_else(|| fail("work manifest disappeared"))?;
        let current = Self::decode(&raw)?;
        if &current != self {
            return Err(fail("work manifest changed"));
        }
        Ok((path, raw))
    }

    fn nodes(&self) -> miette::Result<Vec<Node>> {
        if self.reduction == ReductionPolicy::ByteBudgetedV1 {
            return self.budgeted_nodes(self.max_input_bytes);
        }
        fn collect(
            work: &Work,
            parts: &[lk_core::semantic::SemanticPart],
            nodes: &mut Vec<Node>,
        ) -> miette::Result<String> {
            if parts.len() == 1 {
                let part = &parts[0];
                nodes.push(Node {
                    id: part.id.clone(),
                    kind: NodeKind::Inspect {
                        part_id: part.id.clone(),
                    },
                    ranges: part.ranges.clone(),
                    refinement: None,
                });
                return Ok(part.id.clone());
            }
            let middle = parts.len() / 2;
            let left = collect(work, &parts[..middle], nodes)?;
            let right = collect(work, &parts[middle..], nodes)?;
            let id = revision(&json!(["reduce", work.plan.id, left, right]))?;
            nodes.push(Node {
                id: id.clone(),
                kind: NodeKind::Reduce {
                    children: vec![left, right],
                },
                ranges: parts
                    .iter()
                    .flat_map(|part| part.ranges.iter().cloned())
                    .collect(),
                refinement: None,
            });
            Ok(id)
        }
        if self.plan.parts.is_empty() {
            return Err(fail("work plan has no inspect parts"));
        }
        let mut nodes = Vec::new();
        collect(self, &self.plan.parts, &mut nodes)?;
        let unique: BTreeSet<_> = nodes.iter().map(|node| &node.id).collect();
        if unique.len() != nodes.len() {
            return Err(fail("work tree contains duplicate node ids"));
        }
        Ok(nodes)
    }

    fn budgeted_nodes(&self, max_input_bytes: usize) -> miette::Result<Vec<Node>> {
        if self.plan.parts.is_empty() {
            return Err(fail("work plan has no inspect parts"));
        }
        let nodes = self
            .plan
            .parts
            .iter()
            .map(|part| Node {
                id: part.id.clone(),
                kind: NodeKind::Inspect {
                    part_id: part.id.clone(),
                },
                ranges: part.ranges.clone(),
                refinement: None,
            })
            .collect::<Vec<_>>();
        self.reduce_nodes(nodes, max_input_bytes, None, |children| {
            revision(&json!(["reduce-byte-budgeted-v1", self.plan.id, children]))
        })
    }

    fn reduce_nodes(
        &self,
        mut nodes: Vec<Node>,
        max_input_bytes: usize,
        refinement: Option<&str>,
        identity: impl Fn(&[String]) -> miette::Result<String>,
    ) -> miette::Result<Vec<Node>> {
        let mut level = nodes.clone();
        while level.len() > 1 {
            let mut next = Vec::new();
            let mut at = 0;
            while at < level.len() {
                if at + 1 == level.len() {
                    next.push(level[at].clone());
                    break;
                }
                let mut count = 2;
                while at + count < level.len()
                    && self.reserved_reduce_bytes(&level[at..at + count + 1])? <= max_input_bytes
                {
                    count += 1;
                }
                let group = &level[at..at + count];
                let children = group.iter().map(|node| node.id.clone()).collect::<Vec<_>>();
                let node = Node {
                    id: identity(&children)?,
                    kind: NodeKind::Reduce { children },
                    ranges: group.iter().flat_map(|node| node.ranges.clone()).collect(),
                    refinement: refinement.map(str::to_owned),
                };
                nodes.push(node.clone());
                next.push(node);
                at += count;
            }
            level = next;
        }
        let unique: BTreeSet<_> = nodes.iter().map(|node| &node.id).collect();
        if unique.len() != nodes.len() {
            return Err(fail("work tree contains duplicate node ids"));
        }
        Ok(nodes)
    }

    /// Verify captured historical observations without requiring live source freshness.
    fn verify_stored_dependencies(
        &self,
        outputs: &BTreeMap<String, StoredOutput>,
        required: &[String],
        nodes: &[Node],
    ) -> miette::Result<()> {
        fn verify_node(
            work: &Work,
            outputs: &BTreeMap<String, StoredOutput>,
            nodes: &[Node],
            id: &str,
            verified: &mut BTreeSet<String>,
        ) -> miette::Result<()> {
            if verified.contains(id) {
                return Ok(());
            }
            let node = nodes
                .iter()
                .find(|node| node.id == id)
                .ok_or_else(|| fail("unknown stored work node"))?;
            let stored = outputs
                .get(id)
                .ok_or_else(|| fail("stored work dependency is missing"))?;
            if stored.output.work_id != work.plan.id
                || stored.output.node_id != id
                || revision(&stored.output)? != stored.output_revision
                || stored.refinement != node.refinement
            {
                return Err(fail("invalid stored work dependency identity or checksum"));
            }
            stored.validate_bounds(work)?;
            require_id(&stored.output.input_revision)?;
            let children = match &node.kind {
                NodeKind::Inspect { .. } => Vec::new(),
                NodeKind::Reduce { children } => {
                    for child in children {
                        verify_node(work, outputs, nodes, child, verified)?;
                    }
                    children
                        .iter()
                        .map(|id| &outputs[id].output)
                        .collect::<Vec<_>>()
                }
            };
            validate_output(&stored.output, node, &children)?;
            stored.validate_inheritance(&children)?;
            if let NodeKind::Reduce { children: ids } = &node.kind {
                let children_json = ids.iter().map(|id| json!({"node_id":id,"result_revision":outputs[id].output_revision,"output":outputs[id].output})).collect();
                let request =
                    work.reduction_request(id, children_json, work.evidence_guards(&children)?);
                if revision(&request)? != stored.output.input_revision {
                    return Err(fail("stored work reduction dependency changed"));
                }
            }
            verified.insert(id.into());
            Ok(())
        }
        let mut verified = BTreeSet::new();
        for id in required {
            verify_node(self, outputs, nodes, id, &mut verified)?;
        }
        Ok(())
    }
    fn reduction_request(
        &self,
        node_id: &str,
        children: Vec<Value>,
        evidence: Vec<Value>,
    ) -> Value {
        json!({
            "work_id": self.plan.id,
            "node_id": node_id,
            "kind": "reduce",
            "max_result_bytes": self.plan.max_result_bytes,
            "context": self.context,
            "children": children,
            "evidence": evidence,
        })
    }

    fn reserved_reduce_bytes(&self, children: &[Node]) -> miette::Result<usize> {
        let placeholder = "0".repeat(64);
        let evidence = self.resource_guards(
            children
                .iter()
                .flat_map(|node| node.ranges.iter().map(|range| range.resource)),
        )?;
        let mut request = self.reduction_request(
            &placeholder,
            children
                .iter()
                .map(|child| {
                    json!({"node_id": child.id, "result_revision": placeholder, "output": null})
                })
                .collect(),
            evidence,
        );
        request["input_revision"] = placeholder.into();
        encoded(&request)?
            .len()
            .checked_sub(
                children
                    .len()
                    .checked_mul(4)
                    .ok_or_else(|| fail("reduction size overflow"))?,
            )
            .and_then(|overhead| {
                children
                    .len()
                    .checked_mul(self.plan.max_result_bytes)
                    .and_then(|outputs| overhead.checked_add(outputs))
            })
            .ok_or_else(|| fail("reduction size overflow"))
    }

    fn node_input(
        &self,
        node: &Node,
        inputs: &SemanticInputs<'_>,
        outputs: &BTreeMap<String, StoredOutput>,
    ) -> Result<Value, NodeInputError> {
        let mut input = match &node.kind {
            NodeKind::Inspect { part_id } => {
                let part = if node.refinement.is_some() {
                    inputs.input_for_ranges(part_id, &node.ranges)
                } else {
                    inputs.part_input(part_id)
                }
                .map_err(fail)?;
                return self.inspect_input(&node.id, part);
            }
            NodeKind::Reduce { children } => {
                let outputs = children
                    .iter()
                    .map(|id| {
                        outputs
                            .get(id)
                            .ok_or_else(|| fail("reduction has an incomplete or stale child"))
                    })
                    .collect::<miette::Result<Vec<_>>>()?;
                let evidence = self.evidence_guards(
                    &outputs
                        .iter()
                        .map(|stored| &stored.output)
                        .collect::<Vec<_>>(),
                )?;
                let children = children.iter().zip(outputs).map(|(id, child)| {
                    json!({"node_id": id, "result_revision": child.output_revision, "output": child.output})
                }).collect::<Vec<_>>();
                self.reduction_request(&node.id, children, evidence)
            }
        };
        let input_revision = revision(&input)?;
        input
            .as_object_mut()
            .expect("input object")
            .insert("input_revision".into(), input_revision.into());
        let actual_bytes = encoded(&input)?.len();
        if actual_bytes > self.max_input_bytes {
            return Err(NodeInputError::Bound(InputCapacity {
                actual_bytes,
                max_bytes: self.max_input_bytes,
            }));
        }
        Ok(input)
    }

    /// The request a node is asked: its canonical input, carrying the compaction an earlier
    /// answer to that exact input calls for. That compaction instructs the worker and bounds its
    /// answer; it is no input, so neither the input revision nor the input bound counts it.
    fn node_request(
        &self,
        node: &Node,
        evaluated: &Evaluation<'_>,
    ) -> Result<Value, NodeInputError> {
        let mut request = self.node_input(node, &evaluated.inputs, &evaluated.current)?;
        let input_revision = request["input_revision"].as_str().unwrap_or_default();
        if let Some(compaction) = Self::compaction_for(node, input_revision, evaluated) {
            // The draft stands in for the input it answered while its condensation fits one request.
            let draft = match &compaction.replaces {
                Some(_) => evaluated.replaced.get(&node.id),
                None => compaction.draft.as_ref(),
            };
            request["compaction"] = compaction.request(draft);
            if draft.is_some()
                && !self
                    .presents_draft(&request)
                    .map_err(NodeInputError::Other)?
            {
                request["compaction"] = compaction.request(None);
            }
        }
        Ok(request)
    }

    /// Whether `request` presents its compaction's draft: the request its worker reads in place
    /// of the input fits the input bound, both as `work read` gives it and as a native worker
    /// reads it.
    fn presents_draft(&self, request: &Value) -> miette::Result<bool> {
        Ok(
            encoded(&presentation::worker_request(request))?.len() <= self.max_input_bytes
                && presentation::native_request_bytes(request)? <= self.max_input_bytes,
        )
    }

    /// The compaction `node`'s next answer to input `input_revision` is asked under: one stored
    /// for that exact input, or else the one a refusal of an answer to that input for its size
    /// asks. A node that holds an answer is asked nothing: the answer ends the compaction that
    /// asked it.
    fn compaction_for<'e>(
        node: &Node,
        input_revision: &str,
        evaluated: &'e Evaluation<'_>,
    ) -> Option<&'e compaction::Compaction> {
        Self::stored_compaction(node, input_revision, evaluated).or_else(|| {
            evaluated
                .refusals
                .get(&node.id)?
                .iter()
                .find(|compaction| compaction.input_revision == input_revision)
                .filter(|_| !evaluated.current.contains_key(&node.id))
        })
    }

    fn stored_compaction<'e>(
        node: &Node,
        input_revision: &str,
        evaluated: &'e Evaluation<'_>,
    ) -> Option<&'e compaction::Compaction> {
        evaluated.compactions.get(&node.id).filter(|compaction| {
            compaction.input_revision == input_revision && !evaluated.current.contains_key(&node.id)
        })
    }

    /// Whether the compaction `request` asks is the one stored for its node.
    fn stores_compaction_for(node: &Node, request: &Value, evaluated: &Evaluation<'_>) -> bool {
        request["input_revision"]
            .as_str()
            .is_some_and(|input| Self::stored_compaction(node, input, evaluated).is_some())
    }

    /// Stores the compaction `request` was asked under beside what holds it, unless a stored
    /// compaction asked it: a refusal for size derived it, and the held request must stay the
    /// one asked, whatever refusal a later answer records.
    fn plan_held_compaction(
        &self,
        root: &Path,
        node: &Node,
        request: &Value,
        evaluated: &Evaluation<'_>,
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        let Some(compaction) = compaction::Compaction::from_request(request)? else {
            return Ok(());
        };
        if Self::stores_compaction_for(node, request, evaluated) {
            // The held request reads the stored compaction it leaves as it is.
            mutation.require(
                compaction::path(self)?,
                evaluated
                    .compactions_raw
                    .clone()
                    .ok_or_else(|| fail("a stored compaction has no stored bytes"))?,
                Pin::Editable,
            );
            return Ok(());
        }
        evaluated.compactions.clone().plan_insert(
            self,
            &evaluated.nodes,
            root,
            evaluated.compactions_raw.clone(),
            &node.id,
            compaction,
            mutation,
        )
    }

    fn evidence_guards(&self, outputs: &[&WorkOutput]) -> miette::Result<Vec<Value>> {
        let indices = outputs.iter().flat_map(|output| {
            output
                .findings
                .iter()
                .flat_map(|finding| &finding.evidence)
                .chain(
                    output
                        .questions()
                        .flat_map(|(_, question)| &question.evidence),
                )
                .chain(
                    output
                        .resolutions
                        .iter()
                        .flat_map(|resolution| &resolution.evidence),
                )
                .map(|range| range.resource)
        });
        self.resource_guards(indices)
    }

    pub(super) fn inspection_guards(&self) -> miette::Result<Vec<Value>> {
        self.resource_guards(0..self.plan.resources.len())
    }

    /// The planned resources as a finalizer is shown them. Their digests and byte counts stay out:
    /// Rust checks them, and a model given one compares it with a checksum of its own, which never
    /// matches, and holds sound work.
    pub(super) fn inspected_resources(&self) -> Vec<Value> {
        self.plan
            .resources
            .iter()
            .enumerate()
            .map(|(index, guard)| {
                json!({"resource":index, "address":guard.address, "authority":guard.authority,
                    "characters":guard.characters})
            })
            .collect()
    }

    fn resource_guards(
        &self,
        indices: impl IntoIterator<Item = usize>,
    ) -> miette::Result<Vec<Value>> {
        let indices = indices.into_iter().collect::<BTreeSet<_>>();
        indices
            .into_iter()
            .map(|index| {
                let guard = self
                    .plan
                    .resources
                    .get(index)
                    .ok_or_else(|| fail("work range names an unknown resource"))?;
                Ok(json!({"resource": index, "guard": guard}))
            })
            .collect()
    }

    fn inspect_input(
        &self,
        node_id: &str,
        part: SemanticPartInput,
    ) -> Result<Value, NodeInputError> {
        let mut input = json!({
            "work_id": self.plan.id, "node_id": node_id, "kind": "inspect",
            "context": self.context, "input": part,
        });
        if let Some(characters) = self.plan.max_part_characters {
            let can_refine = match self.plan.parts.iter().find(|part| part.id == node_id) {
                Some(part) => {
                    lk_core::semantic::assigned_characters(&part.ranges).map_err(fail)? > 1
                }
                None => false,
            };
            input["inspection"] = json!({"max_characters":characters,
                "can_refine":can_refine});
        }
        let input_revision = revision(&input)?;
        input
            .as_object_mut()
            .expect("input object")
            .insert("input_revision".into(), input_revision.into());
        let actual_bytes = encoded(&input)?.len();
        if actual_bytes > self.max_input_bytes {
            return Err(NodeInputError::Bound(InputCapacity {
                actual_bytes,
                max_bytes: self.max_input_bytes,
            }));
        }
        Ok(input)
    }

    fn evaluate<'a>(
        &'a self,
        root: &Path,
        resources: &'a [SemanticResource],
    ) -> miette::Result<Evaluation<'a>> {
        require_settled(root)?;
        self.verify_context()?;
        let manifest = self.manifest(root)?;
        let inputs = self.plan.build_inputs(resources).map_err(fail)?;
        let captured = self.capture_refinements(root)?;
        let nodes = captured.nodes;
        let refinements = captured.state;
        if let Some(refinements) = &refinements {
            refinements.validate_inputs(self, &inputs, &nodes)?;
        }
        let mut current: BTreeMap<String, StoredOutput> = BTreeMap::new();
        let (manifest_path, manifest_raw) = manifest;
        let mut raw = BTreeMap::from([(manifest_path, Pinned::new(manifest_raw, Pin::Retained))]);
        raw.extend(captured.files);
        if let Some((path, text, _)) = inspection::ObservationRejections::load(root, self, &nodes)?
        {
            raw.insert(path, Pinned::new(text, Pin::Editable));
        }
        let (compactions, compactions_raw) = compaction::Compactions::load(root, self, &nodes)?;
        let (reobservations, reobservations_raw) =
            reobservation::Reobservations::load(root, self, &nodes)?;
        let mut refusals: BTreeMap<String, Vec<compaction::Compaction>> = BTreeMap::new();
        let actions = inspection::InspectionActions::load(root, self)?;
        for (node, compaction) in actions
            .iter()
            .flat_map(inspection::InspectionActions::compactions)
            .chain(
                refinements
                    .iter()
                    .flat_map(refinement::Refinements::compactions),
            )
        {
            refusals.entry(node.into()).or_default().push(compaction);
        }
        let mut ready = Vec::new();
        let mut replaced = BTreeMap::new();
        for node in &nodes {
            let path = output_path(&self.plan.id, &node.id)?;
            let stored_raw = read_optional(root, &path)?;
            let stored = stored_raw
                .as_ref()
                .map(|text| serde_json::from_str::<StoredOutput>(text))
                .transpose()
                .map_err(fail)?;
            if let (Some(stored_raw), Some(stored)) = (&stored_raw, &stored) {
                if stored.output.work_id != self.plan.id
                    || stored.output.node_id != node.id
                    || revision(&stored.output)? != stored.output_revision
                    || stored.refinement != node.refinement
                {
                    return Err(fail(
                        "stored work output identity, checksum, refinement or bound is invalid",
                    ));
                }
                stored.validate_bounds(self)?;
                raw.insert(path, Pinned::new(stored_raw.clone(), Pin::Retained));
            }
            let children = match &node.kind {
                NodeKind::Inspect { .. } => Some(Vec::new()),
                NodeKind::Reduce { children } => children
                    .iter()
                    .map(|id| current.get(id))
                    .collect::<Option<Vec<_>>>(),
            };
            let Some(children) = children else { continue };
            let Some(stored) = stored else {
                ready.push(node.id.clone());
                continue;
            };
            let input = match self.node_input(node, &inputs, &current) {
                Ok(input) => input,
                Err(NodeInputError::Bound(_)) => {
                    ready.push(node.id.clone());
                    continue;
                }
                Err(error) => return Err(error.report()),
            };
            // An observation a finalizer could not take no longer answers its node, which is asked
            // again within the room that finalizer leaves.
            let is_replaced = compactions.get(&node.id).is_some_and(|compaction| {
                compaction.input_revision == stored.output.input_revision
                    && compaction.replaces.as_ref() == Some(&stored.output_revision)
            });
            if input["input_revision"].as_str() != Some(stored.output.input_revision.as_str()) {
                ready.push(node.id.clone());
            } else if is_replaced {
                replaced.insert(node.id.clone(), stored.output);
                ready.push(node.id.clone());
            } else if reobservations.replaces(&node.id, &stored) {
                ready.push(node.id.clone());
            } else {
                let child_outputs = children
                    .iter()
                    .map(|child| &child.output)
                    .collect::<Vec<_>>();
                validate_output(&stored.output, node, &child_outputs)?;
                stored.validate_inheritance(&child_outputs)?;
                current.insert(node.id.clone(), stored);
            }
        }
        Ok(Evaluation {
            inputs,
            resources: &self.plan.resources,
            nodes,
            current,
            raw,
            ready,
            refinements,
            compactions,
            compactions_raw,
            refusals,
            replaced,
            reobservations,
            reobservations_raw,
        })
    }

    pub fn progress(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<WorkProgress> {
        self.evaluate(root, resources)?.progress()
    }

    /// How the evidence `request`, prepared earlier, stands against the Work now: another writer
    /// may have observed its node, changed what it reads or closed the Work since.
    #[cfg(unix)]
    pub fn request_standing(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
    ) -> miette::Result<Standing> {
        let evaluated = self.evaluate(root, resources)?;
        let Some(node) = evaluated
            .nodes
            .iter()
            .find(|node| request["node_id"].as_str() == Some(node.id.as_str()))
        else {
            return Ok(Standing::Changed);
        };
        let answered = evaluated.current.contains_key(&node.id);
        if !answered && !evaluated.ready.contains(&node.id) {
            return Ok(Standing::Changed);
        }
        // A node a writer answered is judged by its canonical input: the compaction that asked it
        // ends with that answer.
        let current = if answered {
            self.node_input(node, &evaluated.inputs, &evaluated.current)
                .map(|input| (input, compaction::without_compaction(request)))
        } else {
            self.node_request(node, &evaluated)
                .map(|input| (input, request.clone()))
        };
        match current {
            Ok((input, request)) if input == request => {}
            Ok(_) | Err(NodeInputError::Bound(_)) => return Ok(Standing::Changed),
            Err(error) => return Err(error.report()),
        }
        if answered {
            return Ok(Standing::Answered);
        }
        let closed =
            self.guard_closed_observations(root, &evaluated, &mut MutationPlan::default())?;
        Ok(if closed {
            Standing::Changed
        } else {
            Standing::Open(())
        })
    }

    /// The completion this Work sealed and whether it is closed, validated as recording
    /// validates them before it refuses a closed Work's observation.
    pub(super) fn closure(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<Closure> {
        self.evaluated_closure(root, &self.evaluate(root, resources)?)
    }

    /// The tree's progress and the Work's closure from one evaluation.
    pub(super) fn status(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<(WorkProgress, Closure)> {
        let evaluated = self.evaluate(root, resources)?;
        Ok((
            evaluated.progress()?,
            self.evaluated_closure(root, &evaluated)?,
        ))
    }

    fn evaluated_closure(
        &self,
        root: &Path,
        evaluated: &Evaluation<'_>,
    ) -> miette::Result<Closure> {
        let closed =
            self.guard_closed_observations(root, evaluated, &mut MutationPlan::default())?;
        let sealed =
            CompletionSeal::load(root, self, &evaluated.nodes)?.map(|seal| match seal.authority {
                CompletionAuthority::Root(_) => CompletionKind::Root,
                CompletionAuthority::Frontier(_) => CompletionKind::Frontier,
            });
        Ok(Closure { sealed, closed })
    }

    #[cfg(unix)]
    /// Plans the compaction of the root observation its bounded finalizer could not take: that
    /// request needed `request_bytes`, above `max_input_bytes`. The root is asked again within
    /// its recorded size less that excess, which a finalizer around its next answer fits unless
    /// that answer cites more resources; a further excess asks it within less again. None when
    /// the root holds no current observation or the excess leaves it no room.
    #[cfg(unix)]
    pub(super) fn plan_root_compaction(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request_bytes: usize,
        max_input_bytes: usize,
    ) -> miette::Result<Option<MutationPlan>> {
        let evaluated = self.evaluate(root, resources)?;
        let node = evaluated.nodes.last().expect("nonempty work tree");
        let Some(stored) = evaluated.current.get(&node.id) else {
            return Ok(None);
        };
        let children = match &node.kind {
            NodeKind::Inspect { .. } => Vec::new(),
            NodeKind::Reduce { children } => children
                .iter()
                .map(|id| &evaluated.current[id].output)
                .collect(),
        };
        // The finalizer embeds the whole observation, so the excess comes off its whole bytes,
        // and the questions it inherits stay: an answer without its own content is the floor.
        let previous_reply_bytes = compaction::observation_bytes(&stored.output)?;
        let inherited = inherited_questions(&children)?;
        let of_kind = |kind| {
            inherited
                .values()
                .filter(|(question_kind, _)| *question_kind == kind)
                .map(|(_, question)| (*question).clone())
                .collect()
        };
        let floor = WorkOutput {
            summary: String::new(),
            findings: Vec::new(),
            source_questions: of_kind(QuestionKind::Source),
            unresolved: of_kind(QuestionKind::Processing),
            resolutions: Vec::new(),
            ..stored.output.clone()
        };
        let floor_bytes = compaction::observation_bytes(&floor)?;
        let Some(max_observation_bytes) = request_bytes
            .checked_sub(max_input_bytes)
            .and_then(|excess| previous_reply_bytes.checked_sub(excess))
            .filter(|bytes| *bytes > floor_bytes)
        else {
            return Ok(None);
        };
        let compaction = compaction::Compaction {
            input_revision: stored.output.input_revision.clone(),
            previous_reply_bytes,
            excess_bytes: previous_reply_bytes - max_observation_bytes,
            replaces: Some(stored.output_revision.clone()),
            draft: None,
            condensations: 0,
        };
        let mut plan = MutationPlan::default();
        let (compactions, before) = (
            evaluated.compactions.clone(),
            evaluated.compactions_raw.clone(),
        );
        let node_id = node.id.clone();
        for (path, raw) in evaluated.raw {
            plan.require_pinned(path, raw);
        }
        compactions.plan_insert(
            self,
            &evaluated.nodes,
            root,
            before,
            &node_id,
            compaction,
            &mut plan,
        )?;
        // The observation this replaces settled the node's earlier attempt, and the finalizer
        // request a hold kept back read it: the compaction request starts free of both.
        attempts::InspectionAttempts::plan_retire(
            self,
            root,
            &evaluated.nodes,
            &[node_id.as_str()],
            &mut plan,
        )?;
        super::host::plan_supersede(root, self, &mut plan)?;
        Ok(Some(plan))
    }

    pub(super) fn has_root_output(&self, root: &Path) -> miette::Result<bool> {
        let nodes = self.capture_refinements(root)?.nodes;
        let node = nodes.last().expect("nonempty work tree");
        Ok(read_optional(root, &output_path(&self.plan.id, &node.id)?)?.is_some())
    }

    pub fn prepare_inspection(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<(WorkProgress, Option<Value>)> {
        let (progress, mut inputs) = self.prepare_inspections(root, resources, 1)?;
        Ok((progress, inputs.pop()))
    }

    pub fn prepare_inspections(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        limit: usize,
    ) -> miette::Result<(WorkProgress, Vec<Value>)> {
        debug_assert!(limit > 0);
        let evaluated = self.evaluate(root, resources)?;
        let progress = evaluated.progress()?;
        let mut inputs = Vec::new();
        if !progress.complete {
            let limit = match &evaluated.refinements {
                Some(refinements) => limit.min(refinements.available_slots(self)?),
                None => limit,
            };
            let timeouts = attempts::InspectionAttempts::load(root, self, &evaluated.nodes)?;
            let answers = crate::commands::work::host::HostAnswers::load(root)?;
            let ready = attempts::probe_first(&progress.ready, timeouts.as_ref(), &answers);
            for id in ready.iter().take(limit) {
                let node = evaluated
                    .nodes
                    .iter()
                    .find(|node| &node.id == id)
                    .expect("ready node belongs to the evaluated tree");
                match self.node_request(node, &evaluated) {
                    Ok(input) => inputs.push(input),
                    Err(NodeInputError::Bound(_)) if !inputs.is_empty() => break,
                    Err(error) => return Err(error.report()),
                }
            }
        }
        Ok((progress, inputs))
    }

    pub fn input(
        &self,
        root: &Path,
        node_id: &str,
        resources: &[SemanticResource],
    ) -> miette::Result<Value> {
        require_id(node_id)?;
        let evaluated = self.evaluate(root, resources)?;
        let node = evaluated
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .ok_or_else(|| fail("unknown work node"))?;
        self.node_request(node, &evaluated)
            .map_err(NodeInputError::report)
    }

    pub fn whole_input_bytes(&self, resources: &[SemanticResource]) -> miette::Result<usize> {
        if self.plan.parts.len() != 1 {
            return Err(fail("whole input requires one inspection part"));
        }
        let part = &self.plan.parts[0];
        let input = self
            .plan
            .part_input_for_assigned_resources(&part.id, resources)
            .map_err(fail)?;
        let request = self
            .inspect_input(&part.id, input)
            .map_err(NodeInputError::report)?;
        Ok(encoded(&request)?.len())
    }

    pub fn result(&self, root: &Path, resources: &[SemanticResource]) -> miette::Result<Value> {
        self.result_with_guards(root, resources)
            .map(|(result, _)| result)
    }

    pub fn result_with_guards(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<(Value, BTreeMap<PathBuf, Pinned>)> {
        let completed = self.capture_completion(root, resources)?;
        Ok((completed.result, completed.guards))
    }

    pub(super) fn result_if_complete_with_guards(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<Option<(Value, BTreeMap<PathBuf, Pinned>)>> {
        let evaluated = self.evaluate(root, resources)?;
        if !evaluated.progress()?.complete {
            return Ok(None);
        }
        let result = self.build_finalizer_result(&evaluated)?;
        Ok(Some((result, evaluated.raw)))
    }

    pub(super) fn capture_completion(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<CompletedWork> {
        self.capture_evaluated_completion(self.evaluate(root, resources)?)
    }

    fn capture_evaluated_completion(
        &self,
        evaluated: Evaluation<'_>,
    ) -> miette::Result<CompletedWork> {
        let result = self.build_finalizer_result(&evaluated)?;
        let node = evaluated.nodes.last().expect("nonempty tree");
        let output = evaluated
            .current
            .get(&node.id)
            .expect("finalizer result requires a complete root");
        Ok(CompletedWork {
            work_id: self.plan.id.clone(),
            root_node: node.id.clone(),
            authority: CompletionAuthority::Root(output.output_revision.clone()),
            result,
            guards: evaluated.raw,
            absent: if evaluated.refinements.is_none() {
                BTreeSet::from([refinement::path(self)?])
            } else {
                BTreeSet::new()
            },
            nodes: evaluated.nodes,
        })
    }

    fn build_finalizer_result(&self, evaluated: &Evaluation<'_>) -> miette::Result<Value> {
        let node = evaluated.nodes.last().expect("nonempty tree");
        let output = evaluated
            .current
            .get(&node.id)
            .ok_or_else(|| miette::Report::new(CompletionRefusal::IncompleteReduction))?;
        let result = self.root_transport(&node.id, &output.output_revision, &output.output)?;
        let actual_bytes = encoded(&result)?.len();
        if actual_bytes > self.max_input_bytes {
            return Err(InputCapacity {
                actual_bytes,
                max_bytes: self.max_input_bytes,
            }
            .into());
        }
        Ok(result)
    }

    /// The root finalizer transport of this Work: its root observation `output`, recorded for
    /// node `node_id` as `output_revision`.
    fn root_transport(
        &self,
        node_id: &str,
        output_revision: &str,
        output: &WorkOutput,
    ) -> miette::Result<Value> {
        let mut result = json!({
            "kind": "finalize", "work_id": self.plan.id, "node_id": node_id,
            "max_result_bytes": self.plan.max_result_bytes,
            "context": self.context, "result_revision": output_revision,
            "output": output, "evidence": self.evidence_guards(&[output])?,
        });
        result["input_revision"] = revision(&result)?.into();
        Ok(result)
    }

    #[cfg(test)]
    pub fn record(
        &self,
        session: &MutationSession,
        output: WorkOutput,
        resources: &[SemanticResource],
    ) -> miette::Result<WorkProgress> {
        let mutation = self.plan_observation(session, output, resources)?;
        session.apply(mutation).map_err(fail)?;
        self.progress(session.root(), resources)
    }

    pub fn plan_observation(
        &self,
        session: &MutationSession,
        output: WorkOutput,
        resources: &[SemanticResource],
    ) -> miette::Result<MutationPlan> {
        self.plan_record(session, output, resources, None, Vec::new())
    }

    fn plan_record(
        &self,
        session: &MutationSession,
        output: WorkOutput,
        resources: &[SemanticResource],
        reused_from: Option<Reuse>,
        additional_guards: Vec<(PathBuf, String)>,
    ) -> miette::Result<MutationPlan> {
        let evaluated = self.evaluate(session.root(), resources)?;
        self.plan_evaluated_record(
            session.root(),
            output,
            evaluated,
            reused_from,
            additional_guards,
        )
    }

    fn validate_output_node<'a>(
        &self,
        output: &WorkOutput,
        evaluated: &'a Evaluation<'_>,
    ) -> miette::Result<&'a Node> {
        if output.work_id != self.plan.id {
            return Err(fail("output belongs to another work"));
        }
        require_id(&output.node_id)?;
        let node = evaluated
            .nodes
            .iter()
            .find(|node| node.id == output.node_id)
            .ok_or_else(|| fail("unknown output node"))?;
        let input = self
            .node_input(node, &evaluated.inputs, &evaluated.current)
            .map_err(NodeInputError::report)?;
        if input["input_revision"].as_str() != Some(output.input_revision.as_str()) {
            return Err(fail("output was written from stale or different inputs"));
        }
        Ok(node)
    }

    fn plan_evaluated_record(
        &self,
        root: &Path,
        output: WorkOutput,
        evaluated: Evaluation<'_>,
        reused_from: Option<Reuse>,
        additional_guards: Vec<(PathBuf, String)>,
    ) -> miette::Result<MutationPlan> {
        let node = self.validate_output_node(&output, &evaluated)?;
        let children = match &node.kind {
            NodeKind::Inspect { .. } => Vec::new(),
            NodeKind::Reduce { children } => children
                .iter()
                .map(|id| &evaluated.current[id].output)
                .collect(),
        };
        validate_output(&output, node, &children)?;
        // A replacement bounds every observation of the input it names, answered or not, so the
        // observation it replaced cannot answer the node again.
        let bound = evaluated
            .compactions
            .get(&node.id)
            .filter(|compaction| compaction.input_revision == output.input_revision)
            .and_then(compaction::Compaction::max_observation_bytes);
        if let Some(max_bytes) = bound {
            let actual_bytes = compaction::observation_bytes(&output)?;
            if actual_bytes > max_bytes {
                return Err(OutputCapacity {
                    actual_bytes,
                    max_bytes,
                }
                .into());
            }
        }
        let mut stored =
            StoredOutput::build(output, &children, self.plan.max_result_bytes, reused_from)?;
        stored.refinement = node.refinement.clone();
        stored.validate_bounds(self)?;
        stored.validate_inheritance(&children)?;
        let path = output_path(&self.plan.id, &node.id)?;
        let before = evaluated.raw.get(&path).map(|pinned| pinned.raw.clone());
        let mut mutation = MutationPlan::default();
        // A whole-observation bound comes from the stored compaction that replaced the node's
        // observation; the record answers it only while it stands.
        if bound.is_some() {
            mutation.require(
                compaction::path(self)?,
                evaluated
                    .compactions_raw
                    .clone()
                    .ok_or_else(|| fail("a stored compaction bound has no stored bytes"))?,
                Pin::Editable,
            );
        }
        let closed = self.guard_closed_observations(root, &evaluated, &mut mutation)?;
        let unchanged = evaluated.current.get(&node.id).is_some_and(|prior| {
            prior.output == stored.output
                && prior.reused_from == stored.reused_from
                && prior.refinement == stored.refinement
        });
        // The completion a finalizer reads changes with an observation or its refinement, never
        // with provenance alone.
        #[cfg(unix)]
        let moves_completion = evaluated.current.get(&node.id).is_none_or(|prior| {
            prior.output != stored.output || prior.refinement != stored.refinement
        });
        if closed && !unchanged {
            return Err(fail(
                "published or consumed work observations cannot be replaced",
            ));
        }
        if !unchanged && stored.reused_from.is_none() {
            self.plan_observation_origin(root, node, &mut mutation)?;
        }
        evaluated.reobservations.plan_observation(
            self,
            root,
            evaluated.reobservations_raw.clone(),
            &stored.output,
            evaluated.current.get(&node.id).map(|prior| &prior.output),
            &children,
            &mut mutation,
        )?;
        let rejected = inspection::rejection_path(self)?;
        if !evaluated.raw.contains_key(&rejected) {
            mutation.require_absent(rejected);
        }
        if evaluated.refinements.is_none() {
            mutation.require_absent(refinement::path(self)?);
        }
        // The node edit owns its before/after guard. A separate unchanged guard
        // would reject our own replacement when an interrupted journal resumes.
        for (dependency, raw) in evaluated.raw {
            if dependency != path {
                mutation.require_pinned(dependency, raw);
            }
        }
        for (dependency, raw) in additional_guards {
            if dependency != path {
                mutation.require(dependency, raw, lk_vault::Pin::Retained);
            }
        }
        // An exact retry keeps the observation's bytes: a retained dependency, not a write.
        if unchanged {
            mutation.require(
                path,
                before.ok_or_else(|| fail("recorded observation snapshot is missing"))?,
                lk_vault::Pin::Retained,
            );
        } else {
            mutation
                .publish_expected(root, path, before, encoded(&stored)?)
                .map_err(fail)?;
            #[cfg(unix)]
            if moves_completion {
                super::host::plan_supersede(root, self, &mut mutation)?;
            }
        }
        Ok(mutation)
    }

    fn guard_closed_observations(
        &self,
        root: &Path,
        evaluated: &Evaluation<'_>,
        mutation: &mut MutationPlan,
    ) -> miette::Result<bool> {
        let publication_path = work_path(&self.plan.id, "publication.json")?;
        let consumption_path = work_path(&self.plan.id, "consumption.json")?;
        match (
            read_optional(root, &publication_path)?,
            read_optional(root, &consumption_path)?,
        ) {
            (Some(_), Some(_)) => Err(fail(
                "work cannot be both published and consumed source observations",
            )),
            (Some(raw), None) => {
                let receipt: Publication = super::receipt::decode(&raw).map_err(fail)?;
                let final_path = work_path(&self.plan.id, "final.json")?;
                let (final_raw, result) = load_result(root, &final_path)?
                    .ok_or_else(|| fail("published work result is missing"))?;
                let seal = CompletionSeal::load(root, self, &evaluated.nodes)?
                    .ok_or_else(|| fail("published work completion seal is missing"))?;
                seal.verify_captured(self, &evaluated.current, &evaluated.nodes)?;
                if receipt.work_id != self.plan.id
                    || receipt.final_result_revision != seal.result_revision
                    || revision(&result)? != seal.result_revision
                {
                    return Err(fail("published work receipt, seal or result differs"));
                }
                let other = match seal.authority {
                    CompletionAuthority::Root(_) => "frontier-seal.json",
                    CompletionAuthority::Frontier(_) => "seal.json",
                };
                mutation.require_absent(work_path(&self.plan.id, other)?);
                mutation.require(seal.path, seal.raw, lk_vault::Pin::Retained);
                mutation.require(final_path, final_raw, lk_vault::Pin::Retained);
                mutation.require(publication_path, raw, lk_vault::Pin::Retained);
                mutation.require_absent(consumption_path);
                Ok(true)
            }
            (None, Some(raw)) => {
                let receipt: Consumption = super::receipt::decode(&raw).map_err(fail)?;
                receipt.verify_captured(self, &evaluated.current, &evaluated.nodes)?;
                let frontier = work_path(&self.plan.id, "frontier-seal.json")?;
                if read_optional(root, &frontier)?.is_some() {
                    return Err(fail("source consumption cannot use a frontier seal"));
                }
                mutation.require_absent(frontier);
                mutation.require_absent(publication_path);
                mutation.require(consumption_path, raw, lk_vault::Pin::Retained);
                Ok(true)
            }
            (None, None) => {
                mutation.require_absent(publication_path);
                mutation.require_absent(consumption_path);
                Ok(false)
            }
        }
    }

    #[cfg(test)]
    pub fn reuse_from(
        &self,
        session: &MutationSession,
        prior: &Work,
        old_node_id: &str,
        new_node_id: &str,
        resources: &[SemanticResource],
    ) -> miette::Result<WorkProgress> {
        let mutation = self.plan_reuse(session, prior, old_node_id, new_node_id, resources)?;
        session.apply(mutation).map_err(fail)?;
        self.progress(session.root(), resources)
    }

    pub fn plan_reuse(
        &self,
        session: &MutationSession,
        prior: &Work,
        old_node_id: &str,
        new_node_id: &str,
        resources: &[SemanticResource],
    ) -> miette::Result<MutationPlan> {
        prior.verify_context()?;
        if !self.shares_output_contract(prior)? {
            return Err(fail(
                "prior observation has a different semantic purpose or output contract",
            ));
        }
        let evaluated = self.evaluate(session.root(), resources)?;
        let destination = evaluated
            .nodes
            .iter()
            .find(|node| node.id == new_node_id)
            .ok_or_else(|| fail("unknown destination node"))?;
        let prior_captured = prior.capture_refinements(session.root())?;
        let old_node = prior_captured
            .nodes
            .iter()
            .find(|node| node.id == old_node_id)
            .ok_or_else(|| fail("unknown prior node"))?;
        if destination.refinement.is_some()
            || old_node.refinement.is_some()
            || !matches!(destination.kind, NodeKind::Inspect { .. })
            || !matches!(old_node.kind, NodeKind::Inspect { .. })
        {
            return Err(fail(
                "refined observations require their complete refinement closure and cannot be reused",
            ));
        }
        let content_revision = self.content_revision(new_node_id)?;
        if content_revision != prior.content_revision(old_node_id)? {
            return Err(fail("prior leaf has different assigned exact evidence"));
        }
        let NodeKind::Inspect { part_id } = &old_node.kind else {
            return Err(fail("only local inspection observations can be reused"));
        };
        let old_input = prior
            .inspect_input(
                old_node_id,
                prior
                    .plan
                    .part_input_for_assigned_resources(part_id, resources)
                    .map_err(fail)?,
            )
            .map_err(NodeInputError::report)?;
        let old_path = output_path(&prior.plan.id, old_node_id)?;
        let old_raw = read_optional(session.root(), &old_path)?
            .ok_or_else(|| fail("prior leaf observation is missing"))?;
        let old: StoredOutput = serde_json::from_str(&old_raw).map_err(fail)?;
        if old.output.work_id != prior.plan.id
            || old.output.node_id != old_node_id
            || old.refinement.is_some()
            || old_input["input_revision"].as_str() != Some(old.output.input_revision.as_str())
            || revision(&old.output)? != old.output_revision
        {
            return Err(fail(
                "prior leaf observation is not a verified matching output",
            ));
        }
        old.validate_bounds(prior)?;
        old.validate_inheritance(&[])?;
        validate_output(&old.output, old_node, &[])?;
        let mut output = old.output.clone();
        output.work_id = self.plan.id.clone();
        output.node_id = new_node_id.into();
        let new_node = evaluated
            .nodes
            .iter()
            .find(|node| node.id == new_node_id)
            .ok_or_else(|| fail("unknown work node"))?;
        let new_input = self
            .node_input(new_node, &evaluated.inputs, &evaluated.current)
            .map_err(NodeInputError::report)?;
        output.input_revision = new_input["input_revision"]
            .as_str()
            .ok_or_else(|| fail("missing input revision"))?
            .into();
        let remap = |ranges: &mut Vec<SemanticRange>| -> miette::Result<()> {
            for range in ranges {
                let guard = prior
                    .plan
                    .resources
                    .get(range.resource)
                    .ok_or_else(|| fail("invalid prior resource"))?;
                range.resource = self
                    .plan
                    .resources
                    .iter()
                    .position(|resource| resource == guard)
                    .ok_or_else(|| fail("prior evidence owner is absent from current work"))?;
            }
            Ok(())
        };
        for finding in &mut output.findings {
            remap(&mut finding.evidence)?;
        }
        for question in output
            .source_questions
            .iter_mut()
            .chain(&mut output.unresolved)
        {
            remap(&mut question.evidence)?;
        }
        let (manifest_path, manifest_raw) = prior.manifest(session.root())?;
        let mut mutation = self.plan_evaluated_record(
            session.root(),
            output,
            evaluated,
            Some(Reuse {
                work_id: prior.plan.id.clone(),
                node_id: old_node_id.into(),
                output_revision: old.output_revision,
                content_revision,
            }),
            vec![(manifest_path, manifest_raw), (old_path, old_raw)],
        )?;
        if prior_captured.state.is_none() {
            mutation.require_absent(refinement::path(prior)?);
        }
        for (path, raw) in prior_captured.files {
            mutation.require_pinned(path, raw);
        }
        Ok(mutation)
    }

    #[cfg(test)]
    pub fn seal(
        &self,
        session: &MutationSession,
        resources: &[SemanticResource],
        final_result: Value,
    ) -> miette::Result<()> {
        let mut mutation = MutationPlan::default();
        let before = self
            .capture_completion(session.root(), resources)?
            .plan_seal(self, &mut mutation, session.root(), &final_result)?;
        mutation
            .publish_expected(
                session.root(),
                work_path(&self.plan.id, "final.json")?,
                before,
                encoded(&final_result)?,
            )
            .map_err(fail)?;
        session.apply(mutation).map_err(fail)
    }

    pub fn guard_completion(
        &self,
        mutation: &mut MutationPlan,
        root: &Path,
        resources: &[SemanticResource],
        final_result: &Value,
    ) -> miette::Result<()> {
        if let Some(raw) = read_optional(root, &work_path(&self.plan.id, "frontier-seal.json")?)? {
            if read_optional(root, &work_path(&self.plan.id, "seal.json")?)?.is_some() {
                return Err(fail("work has conflicting completion seals"));
            }
            return self.guard_frontier_completion(mutation, root, resources, final_result, raw);
        }
        let evaluated = self.evaluate(root, resources)?;
        if evaluated.refinements.is_none() {
            mutation.require_absent(refinement::path(self)?);
        }
        let node = evaluated.nodes.last().expect("nonempty tree");
        let seal_path = work_path(&self.plan.id, "seal.json")?;
        let Some(raw) = read_optional(root, &seal_path)? else {
            return Err(miette::Report::new(
                if evaluated.current.contains_key(&node.id) {
                    CompletionRefusal::UnsealedResult
                } else {
                    CompletionRefusal::IncompleteReduction
                },
            ));
        };
        let seal: Seal = serde_json::from_str(&raw).map_err(fail)?;
        if require_id(&seal.root_output_revision).is_err()
            || seal.work_id != self.plan.id
            || seal.root_node != node.id
            || seal.final_result_revision != revision(final_result)?
        {
            return Err(miette::Report::new(CompletionRefusal::ChangedResult));
        }
        // A completed tree has every output: one that is gone is lost evidence, which no writer's
        // re-recording explains, while a root that is stale or recorded again was amended.
        for node in &evaluated.nodes {
            if !evaluated
                .raw
                .contains_key(&output_path(&self.plan.id, &node.id)?)
            {
                return Err(miette::Report::new(CompletionRefusal::MissingObservation));
            }
        }
        if evaluated
            .current
            .get(&node.id)
            .is_none_or(|output| output.output_revision != seal.root_output_revision)
        {
            // Published or consumed observations are never amended.
            self.guard_closed_observations(root, &evaluated, &mut MutationPlan::default())?;
            return Err(miette::Report::new(CompletionRefusal::ChangedObservations));
        }
        for (path, raw) in evaluated.raw {
            mutation.require_pinned(path, raw);
        }
        mutation.require(seal_path, raw, lk_vault::Pin::Retained);
        mutation.require_absent(work_path(&self.plan.id, "frontier-seal.json")?);
        Ok(())
    }

    pub fn plan_publication(
        &self,
        mutation: &mut MutationPlan,
        root: &Path,
        result: &Value,
    ) -> miette::Result<()> {
        let path = work_path(&self.plan.id, "publication.json")?;
        let digest = revision(result)?;
        if let Some(raw) = read_optional(root, &path)? {
            let receipt: Publication = serde_json::from_str(&raw).map_err(fail)?;
            if receipt.work_id != self.plan.id || receipt.final_result_revision != digest {
                return Err(fail(
                    "work publication receipt differs from the sealed result",
                ));
            }
            mutation.require(path, raw, lk_vault::Pin::Retained);
        } else {
            let receipt = Publication {
                work_id: self.plan.id.clone(),
                final_result_revision: digest,
                published_at: jiff::Timestamp::now(),
            };
            mutation
                .publish_expected(root, path, None, encoded(&receipt)?)
                .map_err(fail)?;
        }
        Ok(())
    }

    pub fn plan_consumption(
        &self,
        mutation: &mut MutationPlan,
        root: &Path,
        resources: &[SemanticResource],
        result: &lk_queue::TaskResult,
    ) -> miette::Result<()> {
        if self.context["purpose"]["extraction_scope"]["policy"] != "source-proposals-v1"
            || self.context["purpose"]["task_kind"] != "extract-concepts"
            || result.selection.is_none()
            || !matches!(
                result.target.kind,
                lk_queue::TargetKind::DailyConcepts | lk_queue::TargetKind::DocumentConcepts
            )
        {
            return Err(fail("only progressive source observations can be consumed"));
        }
        let subject: super::resources::Subject = serde_json::from_value(
            self.context
                .get("subject")
                .cloned()
                .ok_or_else(|| fail("source observations have no queue subject"))?,
        )
        .map_err(fail)?;
        let super::resources::Subject::Queue {
            task_id,
            cache_hash,
            target,
            target_revision,
        } = subject
        else {
            return Err(fail("source observations require a queue subject"));
        };
        if result.task_id != task_id
            || result.cache_hash != cache_hash
            || result.target.vault_path != target
            || result.target_revision != target_revision
        {
            return Err(fail("source observations belong to another extraction"));
        }
        let evaluated = self.evaluate(root, resources)?;
        let node = evaluated.nodes.last().expect("nonempty tree");
        let output = evaluated
            .current
            .get(&node.id)
            .ok_or_else(|| fail("source observations are incomplete"))?;
        if !output.output.unresolved.is_empty() {
            return Err(fail("source observations retain processing blockers"));
        }
        let result_revision = revision(&serde_json::to_value(result).map_err(fail)?)?;
        let path = work_path(&self.plan.id, "consumption.json")?;
        let receipt = Consumption {
            work_id: self.plan.id.clone(),
            root_node: node.id.clone(),
            root_output_revision: output.output_revision.clone(),
            task_id,
            cache_hash,
            target,
            target_revision,
            result_revision,
            consumed_at: jiff::Timestamp::now(),
        };
        for (path, raw) in evaluated.raw {
            mutation.require_pinned(path, raw);
        }
        if let Some(raw) = read_optional(root, &path)? {
            let prior: Consumption = serde_json::from_str(&raw).map_err(fail)?;
            if prior.work_id != receipt.work_id
                || prior.root_node != receipt.root_node
                || prior.root_output_revision != receipt.root_output_revision
                || prior.task_id != receipt.task_id
                || prior.cache_hash != receipt.cache_hash
                || prior.target != receipt.target
                || prior.target_revision != receipt.target_revision
                || prior.result_revision != receipt.result_revision
            {
                return Err(fail(
                    "source observation consumption differs from the extraction",
                ));
            }
            mutation.require(path, raw, lk_vault::Pin::Retained);
        } else {
            mutation
                .publish_expected(root, path, None, encoded(&receipt)?)
                .map_err(fail)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lk_core::semantic::SemanticAuthority;

    pub(super) fn resources() -> Vec<SemanticResource> {
        vec![SemanticResource {
            address: "wiki/documents/source.md".into(),
            revision: "source-revision".into(),
            authority: SemanticAuthority::Page,
            text: "source paragraph ".repeat(350),
        }]
    }

    pub(super) fn context(subject: &str) -> Value {
        let subject = super::super::resources::Subject::Queue {
            task_id: subject.into(),
            cache_hash: "a".repeat(32),
            target: format!("wiki/concepts/{subject}.md"),
            target_revision: "captured-target".into(),
        };
        json!({"subject": subject, "purpose": {"kind": "synthesis", "locale": "ko"}, "output_contract": "synthesis"})
    }

    pub(super) fn limits() -> WorkLimits {
        WorkLimits {
            max_input_bytes: 3000,
            max_result_bytes: 1500,
        }
    }

    pub(super) fn draft(
        work: &Work,
        root: &Path,
        id: &str,
        resources: &[SemanticResource],
    ) -> WorkOutput {
        let input = work.input(root, id, resources).unwrap();
        let children: Vec<WorkOutput> = input
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|child| serde_json::from_value(child["output"].clone()).unwrap())
            .collect();
        let source_questions = children
            .iter()
            .flat_map(|child| child.source_questions.clone())
            .collect();
        let unresolved = children
            .into_iter()
            .flat_map(|child| child.unresolved)
            .collect();
        WorkOutput {
            work_id: work.plan.id.clone(),
            node_id: id.into(),
            input_revision: input["input_revision"].as_str().unwrap().into(),
            summary: "Read the assigned range; source-scoped observation.".into(),
            findings: Vec::new(),
            source_questions,
            unresolved,
            resolutions: Vec::new(),
        }
    }

    pub(super) fn finish(work: &Work, session: &MutationSession, resources: &[SemanticResource]) {
        loop {
            let progress = work.progress(session.root(), resources).unwrap();
            if progress.complete {
                return;
            }
            assert!(!progress.ready.is_empty());
            for id in progress.ready {
                work.record(
                    session,
                    draft(work, session.root(), &id, resources),
                    resources,
                )
                .unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_changed_observation_supersedes_its_works_generation_receipt() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        let node = work.progress(root.path(), &source).unwrap().ready[0].clone();
        let output = draft(&work, root.path(), &node, &source);
        work.record(&session, output.clone(), &source).unwrap();
        let receipt = root
            .path()
            .join(super::super::generation::rejection::identity_path(
                "one",
                &"a".repeat(32),
            ));
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        std::fs::write(&receipt, json!({
            "schema":"native-generation-rejection-v2", "task_id":"one", "cache_hash":"a".repeat(32),
            "input":{"kind":"work","work_id":work.plan.id,"completion":"f".repeat(64)},
            "input_revision":"b".repeat(64), "request_revision":"c".repeat(64),
            "cause":{"kind":"invocation","failure":{"kind":"exited","engine":"codex","code":7}},
        }).to_string()).unwrap();
        work.record(&session, output.clone(), &source).unwrap();
        assert!(
            receipt.exists(),
            "an unchanged observation keeps the held request"
        );
        let mut revised = output;
        revised.summary = "A revised reading of the same assigned range.".into();
        work.record(&session, revised, &source).unwrap();
        assert!(
            !receipt.exists(),
            "a changed observation moves the completion it read"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_changed_observation_supersedes_only_the_assessment_attempt_its_work_left() {
        use super::super::preparation::{Binding, BoundedCompletion, Disposition};
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let path = "wiki/concepts/subject.md";
        let subject = super::super::resources::Subject::Audit {
            path: path.into(),
            file_revision: "d".repeat(64),
            input_revision: "e".repeat(64),
        };
        let audit = json!({"subject": subject, "purpose": {"kind": "synthesis", "locale": "ko"}, "output_contract": "synthesis"});
        let work = Work::create(&session, &source, "subject", audit, limits()).unwrap();
        let node = work.progress(root.path(), &source).unwrap().ready[0].clone();
        let output = draft(&work, root.path(), &node, &source);
        work.record(&session, output.clone(), &source).unwrap();
        let attempts = root.path().join(".lorekeeper/audit-preparation-attempts");
        let mut revision = 0;
        let mut hold = |work_id: Option<&str>| {
            revision += 1;
            let binding = Binding::audit_assessment(
                path,
                &"d".repeat(64),
                &format!("context-{revision}"),
                work_id.map(|work_id| BoundedCompletion {
                    work_id,
                    revision: "f",
                }),
                &json!({}),
                &json!({}),
            )
            .unwrap();
            let failure = InvocationFailure::Exited {
                engine: lk_core::execution::AgentEngine::Codex,
                code: 7,
                host: None,
            };
            session
                .apply(
                    binding
                        .plan_record(root.path(), Disposition::invocation_failed(failure))
                        .unwrap(),
                )
                .unwrap();
        };
        let held = || std::fs::read_dir(&attempts).unwrap().count();
        let mut revised = output;
        for bound in [Some("0".repeat(64)), None] {
            hold(bound.as_deref());
            revised.summary = format!("{} Again.", revised.summary);
            work.record(&session, revised.clone(), &source).unwrap();
            assert_eq!(
                held(),
                1,
                "another Work's assessment and a whole one keep their holds"
            );
        }
        hold(Some(&work.plan.id));
        work.record(&session, revised.clone(), &source).unwrap();
        assert_eq!(held(), 1, "an unchanged observation keeps the held request");
        revised.summary = format!("{} Revised.", revised.summary);
        work.record(&session, revised, &source).unwrap();
        assert_eq!(
            held(),
            0,
            "a changed observation of its Work moves the completion it read"
        );
    }

    #[test]
    fn a_manifest_alone_records_no_progress_and_any_other_record_does() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut source = resources();
        source[0].text = "One guarded source observation.".into();
        let unplanned = Work::build(&source, "subject", context("subject"), limits()).unwrap();
        assert!(!unplanned.has_recorded_progress(root.path()).unwrap());
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        assert!(!work.has_recorded_progress(root.path()).unwrap());
        let directory = root.path().join(".lorekeeper/work").join(&work.plan.id);
        // A seal left without its observations is a record, so the Work still proves its
        // completion (and refuses as damaged) rather than passing for an untouched plan.
        std::fs::write(directory.join("seal.json"), "{}").unwrap();
        assert!(work.has_recorded_progress(root.path()).unwrap());
        std::fs::remove_file(directory.join("seal.json")).unwrap();
        finish(&work, &session, &source);
        assert!(work.has_recorded_progress(root.path()).unwrap());
    }

    #[test]
    fn finalization_actions_bind_the_exact_request_and_refuse_corrupt_receipts() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut source = resources();
        source[0].text = "One guarded source observation.".into();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        finish(&work, &session, &source);
        let completed = work.result(root.path(), &source).unwrap();
        let request = json!({"work":completed,"instructions":"exact current generation rules"});
        let plan = work
            .plan_finalization_action(
                root.path(),
                &source,
                &completed,
                &request,
                "Record a scoped review first.".into(),
            )
            .unwrap();
        session.apply(plan).unwrap();
        assert_eq!(
            work.load_finalization_action(root.path(), &request)
                .unwrap()
                .as_deref(),
            Some("Record a scoped review first.")
        );
        let mut changed = request.clone();
        changed["instructions"] = json!("changed generation rules");
        assert!(
            work.load_finalization_action(root.path(), &changed)
                .unwrap()
                .is_none()
        );
        let path = root
            .path()
            .join(work_path(&work.plan.id, "finalization-action.json").unwrap());
        let original = std::fs::read(&path).unwrap();
        let raw =
            serde_json::to_string(&serde_json::from_slice::<Value>(&original).unwrap()).unwrap();
        let needle = "\"reason\":\"Record a scoped review first.\"";
        assert!(raw.contains(needle));
        let duplicate = raw.replacen(needle, &format!("\"reason\":null,{needle}"), 1);
        std::fs::write(&path, &duplicate).unwrap();
        assert!(
            work.load_finalization_action(root.path(), &request)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), duplicate);
        std::fs::write(&path, &original).unwrap();
        for corrupt in [b"{}".as_slice(), b"[]".as_slice()] {
            std::fs::write(&path, corrupt).unwrap();
            assert!(
                work.load_finalization_action(root.path(), &changed)
                    .is_err()
            );
            assert!(
                work.plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &changed,
                    "Still needs review.".into()
                )
                .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        }
        std::fs::write(&path, original).unwrap();
    }

    #[test]
    fn finalization_action_publication_guards_the_completed_observation_and_manifest() {
        for changed_artifact in ["plan.json", "observation"] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut source = resources();
            source[0].text = "One guarded source observation.".into();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            finish(&work, &session, &source);
            let completed = work.result(root.path(), &source).unwrap();
            let request = json!({"work":completed});
            let mutation = work
                .plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &request,
                    "Review required.".into(),
                )
                .unwrap();
            let path = if changed_artifact == "observation" {
                output_path(&work.plan.id, &work.plan.parts[0].id).unwrap()
            } else {
                work_path(&work.plan.id, changed_artifact).unwrap()
            };
            let path = root.path().join(path);
            let before = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{before}\n")).unwrap();
            assert!(session.apply(mutation).is_err());
            assert!(
                !root
                    .path()
                    .join(work_path(&work.plan.id, "finalization-action.json").unwrap())
                    .exists()
            );
        }
    }

    #[test]
    fn interrupted_finalization_actions_recover_only_with_unchanged_dependencies() {
        for edit_receipted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut source = resources();
            source[0].text = "One guarded source observation.".into();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            finish(&work, &session, &source);
            let completed = work.result(root.path(), &source).unwrap();
            let request = json!({"work":completed});
            let plan = work
                .plan_finalization_action(
                    root.path(),
                    &source,
                    &completed,
                    &request,
                    "Review required.".into(),
                )
                .unwrap();
            let plan_revision = lk_core::concept::file_revision(&encoded(&plan).unwrap());
            let plan = serde_json::to_value(plan).unwrap();
            let steps = plan["steps"].as_array().unwrap();
            let edit = steps.last().unwrap();
            let action = root.path().join(edit["path"].as_str().unwrap());
            let completed = steps.len() - usize::from(!edit_receipted);
            drop(session);
            let directory = root.path().join(".lorekeeper/mutation");
            let pending = directory.join("pending.json");
            let progress = directory.join("progress.json");
            let journal = encoded(&json!({"version":1,"plan":plan})).unwrap();
            std::fs::write(&pending, &journal).unwrap();
            std::fs::write(&action, edit["after"].as_str().unwrap()).unwrap();
            std::fs::write(&progress, encoded(&json!({
                "plan_revision":plan_revision,"completed":completed,
                "checksum":lk_core::concept::file_revision(&format!("{plan_revision}:{completed}")),
            })).unwrap()).unwrap();
            assert!(work.result(root.path(), &source).is_err());
            assert_eq!(std::fs::read_to_string(&pending).unwrap(), journal);
            let dependency = root
                .path()
                .join(output_path(&work.plan.id, &work.plan.parts[0].id).unwrap());
            let original = std::fs::read(&dependency).unwrap();
            std::fs::write(&dependency, "external edit").unwrap();
            assert!(MutationSession::acquire(root.path()).is_err());
            assert_eq!(std::fs::read_to_string(&pending).unwrap(), journal);
            std::fs::write(&dependency, original).unwrap();
            let _session = MutationSession::acquire(root.path()).unwrap();
            assert!(!pending.exists());
            assert!(!progress.exists());
            assert_eq!(
                work.load_finalization_action(root.path(), &request)
                    .unwrap()
                    .as_deref(),
                Some("Review required.")
            );
        }
    }

    fn evidence_pages(count: usize, repetitions: usize) -> Vec<SemanticResource> {
        (0..count)
            .map(|index| SemanticResource {
                address: format!("wiki/documents/evidence-{index}.md"),
                revision: format!("revision-{index}"),
                authority: SemanticAuthority::Page,
                text: "evidence ".repeat(repetitions),
            })
            .collect()
    }

    /// A context that changes within its size class keeps the part layout a successor Work
    /// reuses inspections through; one that leaves it plans again. A Work planned beside an
    /// exactly reserved context still verifies, since verification checks that every request
    /// fits, whatever reserve planned it.
    #[test]
    fn a_context_changing_within_its_size_class_keeps_the_part_layout() {
        let source = evidence_pages(40, 120);
        let limits = WorkLimits {
            max_input_bytes: 65536,
            max_result_bytes: 1024,
        };
        let planned = |note: &str, partition| {
            let mut context = context("one");
            context["purpose"]["note"] = json!(note);
            Work::build_partitioned(&source, "subject", context, limits, partition).unwrap()
        };
        let parts = |work: &Work| {
            work.plan
                .parts
                .iter()
                .map(|part| part.id.clone())
                .collect::<Vec<_>>()
        };
        let small = planned("a", Partition::Inspection);
        let grown = planned(&"b".repeat(200), Partition::Inspection);
        assert_eq!(small.plan.max_input_bytes, grown.plan.max_input_bytes);
        assert_eq!(parts(&small), parts(&grown));
        let crossed = planned(&"c".repeat(5000), Partition::Inspection);
        assert!(crossed.plan.max_input_bytes < small.plan.max_input_bytes);
        let exact = planned("a", Partition::ExactInspection);
        assert!(exact.plan.max_input_bytes > small.plan.max_input_bytes);
        for work in [&small, &grown, &crossed, &exact] {
            work.verify_context().unwrap();
        }
        let mut exceeding = exact.clone();
        exceeding.context["purpose"]["note"] = json!("d".repeat(100));
        assert!(exceeding.verify_context().is_err());
        assert_eq!(size_class_reserve(8193, 100), 4096);
        assert_eq!(size_class_reserve(8192, 100), 100);
    }

    /// A size class that leaves no room for the smallest part plans beside the exact context, the
    /// same plan an exactly reserved Work holds, so neither a new plan nor a stored one is refused
    /// for room the context does not use.
    #[test]
    fn a_size_class_leaving_no_room_for_a_part_plans_beside_the_exact_context() {
        let source = vec![SemanticResource {
            address: format!("wiki/documents/{}.md", "a".repeat(13000)),
            revision: "revision".into(),
            authority: SemanticAuthority::Page,
            text: "evidence".into(),
        }];
        let limits = WorkLimits {
            max_input_bytes: 16384,
            max_result_bytes: 1024,
        };
        let planned = |partition| {
            Work::build_partitioned(&source, "subject", context("one"), limits, partition)
        };
        let current = planned(Partition::Inspection).unwrap();
        let exact = planned(Partition::ExactInspection).unwrap();
        assert!(current.plan.max_input_bytes > limits.max_input_bytes - 4096);
        assert_eq!(current.plan.id, exact.plan.id);
        let tighter = WorkLimits {
            max_input_bytes: 13000,
            ..limits
        };
        let error = Work::build_partitioned(
            &source,
            "subject",
            context("one"),
            tighter,
            Partition::Inspection,
        )
        .unwrap_err();
        let capacity = error.downcast_ref::<PlanningCapacity>().unwrap();
        assert!(capacity.minimum_bytes > tighter.max_input_bytes);
    }

    #[test]
    fn built_work_reconstructs_exact_unicode_and_empty_resources() {
        let root = tempfile::tempdir().unwrap();
        let source = vec![
            SemanticResource {
                address: "wiki/documents/원본.md".into(),
                revision: "source-revision".into(),
                authority: SemanticAuthority::Page,
                text: "## 범위\r\n\r\n한글🙂 \"quoted\" \\\t\n\n".repeat(130),
            },
            SemanticResource {
                address: "wiki/documents/empty.md".into(),
                revision: "empty-revision".into(),
                authority: SemanticAuthority::Review,
                text: String::new(),
            },
        ];
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        let loaded = Work::load(root.path(), &work.plan.id).unwrap();
        assert_eq!(encoded(&work).unwrap(), encoded(&loaded).unwrap());
        let mut reconstructed = vec![String::new(); source.len()];
        let mut empty_ranges = 0;
        for part in &work.plan.parts {
            let fresh = work.input(root.path(), &part.id, &source).unwrap();
            let restored = loaded.input(root.path(), &part.id, &source).unwrap();
            assert_eq!(fresh, restored);
            assert!(encoded(&fresh).unwrap().len() <= work.max_input_bytes);
            for range in fresh["input"]["ranges"].as_array().unwrap() {
                let resource = range["range"]["resource"].as_u64().unwrap() as usize;
                let text = range["text"].as_str().unwrap();
                reconstructed[resource].push_str(text);
                empty_ranges += usize::from(text.is_empty());
            }
        }
        assert_eq!(
            reconstructed,
            source
                .iter()
                .map(|resource| resource.text.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(empty_ranges, 1);
        let mut changed = source.clone();
        changed[0].text.push('!');
        assert!(loaded.progress(root.path(), &changed).is_err());
    }

    #[test]
    fn budgeted_topology_covers_every_leaf_once_without_unary_reductions() {
        for count in [1, 3, 5, 8] {
            let source = evidence_pages(count, 1100);
            let work = Work::build(
                &source,
                "subject",
                context("one"),
                WorkLimits {
                    max_input_bytes: 12_000,
                    max_result_bytes: 1024,
                },
            )
            .unwrap();
            assert_eq!(work.plan.parts.len(), count);
            let nodes = work.nodes().unwrap();
            let mut children = BTreeSet::new();
            for node in &nodes {
                if let NodeKind::Reduce { children: ids } = &node.kind {
                    assert!(ids.len() >= 2);
                    for id in ids {
                        assert!(children.insert(id));
                    }
                }
            }
            assert_eq!(children.len(), nodes.len() - 1);
            assert!(!children.contains(&nodes.last().unwrap().id));
            assert_eq!(
                nodes
                    .iter()
                    .filter(|node| matches!(node.kind, NodeKind::Inspect { .. }))
                    .count(),
                count
            );
            if count > 2 {
                assert!(nodes.iter().any(
                    |node| matches!(&node.kind, NodeKind::Reduce { children } if children.len() > 2)
                ));
            }
        }
    }

    #[test]
    fn reduction_reservation_counts_exact_envelope_and_full_child_bounds() {
        let source = evidence_pages(3, 1100);
        let mut purpose = context("one");
        purpose["purpose"]["notes"] = "quoted \" value\n\\".repeat(20).into();
        let mut work = Work::build(
            &source,
            "subject",
            purpose,
            WorkLimits {
                max_input_bytes: 12_000,
                max_result_bytes: 1024,
            },
        )
        .unwrap();
        let leaves = work
            .nodes()
            .unwrap()
            .into_iter()
            .filter(|node| matches!(node.kind, NodeKind::Inspect { .. }))
            .collect::<Vec<_>>();
        assert_eq!(leaves.len(), 3);
        let reserved = work.reserved_reduce_bytes(&leaves).unwrap();
        let placeholder = "0".repeat(64);
        let outputs = leaves
            .iter()
            .map(|node| {
                let range = &node.ranges[0];
                let mut output = WorkOutput {
                    work_id: work.plan.id.clone(),
                    node_id: node.id.clone(),
                    input_revision: placeholder.clone(),
                    summary: String::new(),
                    findings: vec![WorkFinding {
                        statement: "A source-scoped observation".into(),
                        scope: None,
                        effective_time: None,
                        attribution: None,
                        evidence: vec![SemanticRange {
                            resource: range.resource,
                            start: range.start,
                            end: range.start + 1,
                        }],
                    }],
                    source_questions: vec![],
                    unresolved: vec![],
                    resolutions: vec![],
                };
                output.summary =
                    "x".repeat(work.plan.max_result_bytes - encoded(&output).unwrap().len());
                assert_eq!(encoded(&output).unwrap().len(), work.plan.max_result_bytes);
                output
            })
            .collect::<Vec<_>>();
        let mut request = work.reduction_request(&placeholder,
            outputs.iter().map(|output| json!({"node_id": output.node_id, "result_revision": placeholder, "output": output})).collect(),
            work.evidence_guards(&outputs.iter().collect::<Vec<_>>()).unwrap(),
        );
        request["input_revision"] = placeholder.into();
        assert_eq!(encoded(&request).unwrap().len(), reserved);
        assert_eq!(work.budgeted_nodes(reserved).unwrap().len(), 4);
        let below = work.budgeted_nodes(reserved - 1).unwrap();
        assert_eq!(below.len(), 5);
        assert!(below.iter().all(
            |node| !matches!(&node.kind, NodeKind::Reduce { children } if children.len() > 2)
        ));
        work.plan.max_result_bytes = usize::MAX;
        assert!(work.reserved_reduce_bytes(&leaves).is_err());
    }

    #[test]
    fn legacy_manifest_retains_binary_nodes_seal_and_exact_bytes() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut legacy = Work::build(&source, "subject", context("one"), limits()).unwrap();
        legacy.reduction = ReductionPolicy::BinaryV1;
        let raw = encoded(&legacy).unwrap();
        assert!(
            !serde_json::from_str::<Value>(&raw)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("reduction")
        );
        let path = work_path(&legacy.plan.id, "plan.json").unwrap();
        let mut mutation = MutationPlan::default();
        mutation
            .publish_expected(root.path(), &path, None, raw.clone())
            .unwrap();
        session.apply(mutation).unwrap();
        let first = legacy.plan.parts[0].id.clone();
        legacy
            .record(
                &session,
                draft(&legacy, root.path(), &first, &source),
                &source,
            )
            .unwrap();
        let resumed = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        assert_eq!(resumed, legacy);
        assert_eq!(
            std::fs::read_to_string(root.path().join(&path)).unwrap(),
            raw
        );
        assert_eq!(
            resumed.progress(root.path(), &source).unwrap().total,
            resumed.plan.parts.len() * 2 - 1
        );
        finish(&resumed, &session, &source);
        let result = json!({"task_id":"task", "body":"sealed legacy result"});
        resumed.seal(&session, &source, result.clone()).unwrap();
        let expected = Work::build(&source, "subject", context("one"), limits())
            .unwrap()
            .with_saved_policy(root.path())
            .unwrap();
        expected
            .guard_completion(&mut MutationPlan::default(), root.path(), &source, &result)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join(&path)).unwrap(),
            raw
        );
        let mut unknown: Value = serde_json::from_str(&raw).unwrap();
        unknown["reduction"] = "unknown-policy".into();
        std::fs::write(root.path().join(&path), encoded(&unknown).unwrap()).unwrap();
        assert!(Work::load(root.path(), &legacy.plan.id).is_err());
        assert!(
            Work::build(&source, "subject", context("one"), limits())
                .unwrap()
                .with_saved_policy(root.path())
                .is_err()
        );
    }

    #[test]
    fn five_inspections_reduce_once_and_preserve_all_source_questions() {
        let root = tempfile::tempdir().unwrap();
        let source = evidence_pages(5, 25_000);
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(
            &session,
            &source,
            "subject",
            context("one"),
            WorkLimits {
                max_input_bytes: 262_144,
                max_result_bytes: 32_768,
            },
        )
        .unwrap();
        assert_eq!(work.plan.parts.len(), 5);
        assert_eq!(work.nodes().unwrap().len(), 6);
        let mut questions = Vec::new();
        for (index, part) in work.plan.parts.iter().enumerate() {
            let mut output = draft(&work, root.path(), &part.id, &source);
            let range = &part.ranges[0];
            for question in 0..if index == 0 { 10 } else { 8 } {
                output.source_questions.push(WorkQuestion {
                    id: format!("{}:{question}", part.id),
                    question: "The source leaves its authority and effective scope unconfirmed. "
                        .repeat(4),
                    evidence: vec![SemanticRange {
                        resource: range.resource,
                        start: range.start,
                        end: range.start + 1,
                    }],
                });
            }
            questions.extend(output.source_questions.clone());
            work.record(&session, output, &source).unwrap();
        }
        let progress = work.progress(root.path(), &source).unwrap();
        assert_eq!(progress.completed, 5);
        assert_eq!(progress.ready.len(), 1);
        let request = work
            .input(root.path(), &progress.root_node, &source)
            .unwrap();
        assert_eq!(request["children"].as_array().unwrap().len(), 5);
        assert!(encoded(&request).unwrap().len() <= work.max_input_bytes);
        let output = draft(&work, root.path(), &progress.root_node, &source);
        assert_eq!(output.source_questions, questions);
        assert_eq!(questions.len(), 42);
        let mut omitted = output.clone();
        omitted.source_questions.pop();
        assert!(work.record(&session, omitted, &source).is_err());
        let mut oversized = output.clone();
        oversized.summary = "x".repeat(work.plan.max_result_bytes);
        assert!(work.record(&session, oversized, &source).is_err());
        assert!(!work.progress(root.path(), &source).unwrap().complete);
        work.record(&session, output, &source).unwrap();
        assert!(work.progress(root.path(), &source).unwrap().complete);
    }

    #[test]
    fn prepared_inspection_and_record_progress_match_the_revision_pinned_read_contract() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        let mut kinds = BTreeSet::new();
        loop {
            let (before, input) = work.prepare_inspection(root.path(), &source).unwrap();
            assert_eq!(
                serde_json::to_value(&before).unwrap(),
                serde_json::to_value(work.progress(root.path(), &source).unwrap()).unwrap(),
            );
            if before.complete {
                assert!(input.is_none());
                break;
            }
            let node = before.ready.first().unwrap();
            let input = input.unwrap();
            assert_eq!(input, work.input(root.path(), node, &source).unwrap());
            assert_eq!(input["node_id"].as_str(), Some(node.as_str()));
            kinds.insert(input["kind"].as_str().unwrap().to_owned());
            let after = work
                .record(&session, draft(&work, root.path(), node, &source), &source)
                .unwrap();
            assert!(after.completed > before.completed);
            assert!(!after.ready.contains(node));
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                serde_json::to_value(work.progress(root.path(), &source).unwrap()).unwrap(),
            );
        }
        assert_eq!(kinds, BTreeSet::from(["inspect".into(), "reduce".into()]));
    }

    #[test]
    fn prepared_inspections_preserve_ready_order_and_exclude_dependent_nodes() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        let (before, requests) = work.prepare_inspections(root.path(), &source, 3).unwrap();
        assert!(before.ready.len() > 1);
        assert_eq!(requests.len(), before.ready.len().min(3));
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(work.progress(root.path(), &source).unwrap()).unwrap()
        );
        let (_, single) = work.prepare_inspection(root.path(), &source).unwrap();
        assert_eq!(single.as_ref(), requests.first());
        let ready = before
            .ready
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        for (request, id) in requests.iter().zip(&before.ready) {
            assert_eq!(request["node_id"].as_str(), Some(id.as_str()));
            assert_eq!(request, &work.input(root.path(), id, &source).unwrap());
            for child in request["children"].as_array().into_iter().flatten() {
                assert!(!ready.contains(child["node_id"].as_str().unwrap()));
            }
        }
        let first = &before.ready[0];
        work.record(&session, draft(&work, root.path(), first, &source), &source)
            .unwrap();
        let (after, _) = work.prepare_inspections(root.path(), &source, 3).unwrap();
        assert_eq!(after.completed, 1);
        assert!(!after.ready.contains(first));
        let parent = work
            .nodes()
            .unwrap()
            .into_iter()
            .find(|node| matches!(&node.kind, NodeKind::Reduce { children } if children.contains(first)))
            .unwrap();
        assert!(!after.ready.contains(&parent.id));
        finish(&work, &session, &source);
        let (complete, requests) = work.prepare_inspections(root.path(), &source, 3).unwrap();
        assert!(complete.complete);
        assert!(requests.is_empty());
    }

    #[test]
    fn prepared_inspections_keep_fitting_prefix_before_capacity_and_refuse_corruption() {
        let root = tempfile::tempdir().unwrap();
        let source = evidence_pages(16, 350);
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(
            &session,
            &source,
            "subject",
            context("one"),
            WorkLimits {
                max_input_bytes: 4096,
                max_result_bytes: 1024,
            },
        )
        .unwrap();
        assert!(work.plan.parts.len() >= 16);
        for part in work.plan.parts.iter().take(work.plan.parts.len() - 1) {
            let mut output = draft(&work, root.path(), &part.id, &source);
            output.source_questions.push(WorkQuestion {
                id: format!("{}:source:0", part.id),
                question: "The source does not establish effective scope. ".repeat(9),
                evidence: vec![part.ranges[0].clone()],
            });
            work.record(&session, output, &source).unwrap();
        }
        loop {
            let ready = work.progress(root.path(), &source).unwrap().ready;
            let mut recorded = false;
            for id in ready {
                let input = match work.input(root.path(), &id, &source) {
                    Ok(input) => input,
                    Err(error) if error.downcast_ref::<InputCapacity>().is_some() => continue,
                    Err(error) => panic!("{error:?}"),
                };
                if input["kind"] == "reduce" {
                    work.record(&session, draft(&work, root.path(), &id, &source), &source)
                        .unwrap();
                    recorded = true;
                }
            }
            if !recorded {
                break;
            }
        }
        let (before, single) = work.prepare_inspection(root.path(), &source).unwrap();
        assert!(before.ready.len() >= 2);
        let single = single.unwrap();
        assert_eq!(single["kind"], "inspect");
        assert!(
            work.input(root.path(), &before.ready[1], &source)
                .unwrap_err()
                .downcast_ref::<InputCapacity>()
                .is_some()
        );
        let (_, requests) = work.prepare_inspections(root.path(), &source, 2).unwrap();
        assert_eq!(requests, vec![single]);
        let path = root
            .path()
            .join(output_path(&work.plan.id, &work.plan.parts[0].id).unwrap());
        let raw = std::fs::read(&path).unwrap();
        let mut corrupt: Value = serde_json::from_slice(&raw).unwrap();
        corrupt["output"]["summary"] = "Changed without matching checksum.".into();
        std::fs::write(&path, encoded(&corrupt).unwrap()).unwrap();
        let error = work
            .prepare_inspections(root.path(), &source, 2)
            .err()
            .unwrap();
        assert!(error.downcast_ref::<InputCapacity>().is_none());
        std::fs::write(path, raw).unwrap();
        let mut deferred = false;
        for _ in 0..before.total {
            match work.prepare_inspection(root.path(), &source) {
                Ok((_, Some(request))) => {
                    let id = request["node_id"].as_str().unwrap();
                    work.record(&session, draft(&work, root.path(), id, &source), &source)
                        .unwrap();
                }
                Ok(_) => panic!("oversized reduction must remain incomplete"),
                Err(error) => {
                    assert!(error.downcast_ref::<InputCapacity>().is_some());
                    deferred = true;
                    break;
                }
            }
        }
        assert!(deferred);
    }

    #[test]
    fn completed_observation_result_keeps_exact_derived_read_guards_without_a_seal() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        assert!(work.result_with_guards(root.path(), &source).is_err());
        assert!(
            work.result_if_complete_with_guards(root.path(), &source)
                .unwrap()
                .is_none()
        );
        let first = &work.plan.parts[0].id;
        work.record(&session, draft(&work, root.path(), first, &source), &source)
            .unwrap();
        assert!(
            work.result_if_complete_with_guards(root.path(), &source)
                .unwrap()
                .is_none()
        );
        finish(&work, &session, &source);
        let (result, guards) = work.result_with_guards(root.path(), &source).unwrap();
        assert_eq!(
            work.result_if_complete_with_guards(root.path(), &source)
                .unwrap(),
            Some((result.clone(), guards.clone()))
        );
        assert_eq!(result, work.result(root.path(), &source).unwrap());
        assert_eq!(
            guards.len(),
            work.progress(root.path(), &source).unwrap().total + 1
        );
        let manifest = work_path(&work.plan.id, "plan.json").unwrap();
        let node = output_path(&work.plan.id, &work.plan.parts[0].id).unwrap();
        assert!(guards.contains_key(&manifest));
        assert!(guards.contains_key(&node));
        assert!(
            !root
                .path()
                .join(work_path(&work.plan.id, "seal.json").unwrap())
                .exists()
        );

        let guarded = || {
            let mut mutation = MutationPlan::default();
            for (path, pinned) in &guards {
                mutation.require_pinned(path, pinned.clone());
            }
            mutation
        };
        session.apply(guarded()).unwrap();
        for path in [&node, &manifest] {
            let raw = &guards.get(path).unwrap().raw;
            std::fs::write(root.path().join(path), format!("{raw}\n")).unwrap();
            let mut mutation = guarded();
            mutation.create("guarded-publication.md", "must not publish".into());
            assert!(
                matches!(
                    session.apply(mutation),
                    Err(lk_vault::VaultError::RetainedCaptureChanged(changed)) if changed == *path
                ),
                "a Work's manifest and observations are retained captures"
            );
            assert!(!root.path().join("guarded-publication.md").exists());
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                format!("{raw}\n")
            );
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
            std::fs::write(root.path().join(path), raw).unwrap();
        }
    }

    #[test]
    fn complete_inspection_reduction_and_exact_sealed_publication() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        assert!(work.plan.parts.len() > 1);
        assert_eq!(work, Work::load(root.path(), &work.plan.id).unwrap());
        let initial = work.progress(root.path(), &source).unwrap();
        assert_eq!(initial.completed, 0);
        assert_eq!(initial.total, work.plan.parts.len() * 2 - 1);
        let final_result = json!({"task_id": "task", "body": "final typed body"});
        assert!(work.seal(&session, &source, final_result.clone()).is_err());
        assert!(work.result(root.path(), &source).is_err());
        finish(&work, &session, &source);
        let finalizer = work.result(root.path(), &source).unwrap();
        assert_eq!(finalizer["kind"], "finalize");
        assert!(encoded(&finalizer).unwrap().len() <= work.max_input_bytes);
        assert_eq!(finalizer["context"], work.context);
        work.seal(&session, &source, final_result.clone()).unwrap();
        let mut mutation = MutationPlan::default();
        work.guard_completion(&mut mutation, root.path(), &source, &final_result)
            .unwrap();
        session.apply(mutation).unwrap();
        assert!(
            work.guard_completion(
                &mut MutationPlan::default(),
                root.path(),
                &source,
                &json!({"body": "different"})
            )
            .is_err()
        );
        let seal_path = root
            .path()
            .join(work_path(&work.plan.id, "seal.json").unwrap());
        let seal_before = std::fs::read_to_string(&seal_path).unwrap();
        let mut retry = MutationPlan::default();
        work.capture_completion(root.path(), &source)
            .unwrap()
            .plan_seal(&work, &mut retry, root.path(), &final_result)
            .unwrap();
        retry.create("retry-publication.md", "must not publish".into());
        std::fs::write(&seal_path, format!("{seal_before}\n")).unwrap();
        assert!(session.apply(retry).is_err());
        assert!(!root.path().join("retry-publication.md").exists());
        assert!(
            !root
                .path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
        std::fs::write(seal_path, seal_before).unwrap();
    }

    #[test]
    fn incomplete_or_out_of_range_or_forged_outputs_never_complete_a_part() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        let id = work.plan.parts[0].id.clone();
        let original = draft(&work, root.path(), &id, &source);
        let mut forged = original.clone();
        forged.input_revision = "0".repeat(64);
        assert!(work.record(&session, forged, &source).is_err());
        forged = original.clone();
        forged.findings.push(WorkFinding {
            statement: "Unsupported range".into(),
            scope: None,
            effective_time: None,
            attribution: None,
            evidence: vec![SemanticRange {
                resource: 0,
                start: 0,
                end: source[0].text.chars().count(),
            }],
        });
        assert!(work.record(&session, forged, &source).is_err());
        forged = original;
        forged.summary = "x".repeat(limits().max_result_bytes);
        assert!(work.record(&session, forged, &source).is_err());
        assert_eq!(work.progress(root.path(), &source).unwrap().completed, 0);
        assert!(work.input(root.path(), "../escape", &source).is_err());
        assert!(
            Work::build(
                &source,
                "subject",
                json!({"purpose": "x".repeat(4000)}),
                limits()
            )
            .is_err()
        );
    }

    #[test]
    fn manual_reduction_at_the_result_limit_keeps_short_inherited_questions() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(
            &session,
            &source,
            "subject",
            context("one"),
            WorkLimits {
                max_input_bytes: 4096,
                max_result_bytes: 1024,
            },
        )
        .unwrap();
        assert!(work.plan.parts.len() > 1);
        for (index, part) in work.plan.parts.iter().enumerate() {
            let mut output = draft(&work, root.path(), &part.id, &source);
            if index == 0 {
                let range = &part.ranges[0];
                output.unresolved.push(WorkQuestion {
                    id: "legacy:q".into(),
                    question: "Why?".into(),
                    evidence: vec![SemanticRange {
                        resource: range.resource,
                        start: range.start,
                        end: range.start + 1,
                    }],
                });
            }
            work.record(&session, output, &source).unwrap();
        }
        let before = work.progress(root.path(), &source).unwrap();
        let mut output = before
            .ready
            .iter()
            .map(|node| draft(&work, root.path(), node, &source))
            .find(|output| !output.unresolved.is_empty())
            .unwrap();
        output.summary.clear();
        output.summary = "s".repeat(work.plan.max_result_bytes - encoded(&output).unwrap().len());
        assert_eq!(encoded(&output).unwrap().len(), work.plan.max_result_bytes);
        let node = output.node_id.clone();
        let expected = output.clone();
        let after = work.record(&session, output, &source).unwrap();
        assert_eq!(after.completed, before.completed + 1);
        let raw = read_optional(root.path(), &output_path(&work.plan.id, &node).unwrap())
            .unwrap()
            .unwrap();
        let stored: StoredOutput = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored.output, expected);
        assert!(stored.retained.is_none());
    }

    #[test]
    fn reductions_preserve_or_explicitly_resolve_inherited_open_concerns() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        for (index, part) in work.plan.parts.iter().enumerate() {
            let mut output = draft(&work, root.path(), &part.id, &source);
            if index == 0 {
                output.unresolved.push(WorkQuestion {
                    id: "scope:source:count".into(),
                    question: "The source count is inconsistent.".into(),
                    evidence: vec![part.ranges[0].clone()],
                });
            }
            work.record(&session, output, &source).unwrap();
        }
        let id = work.progress(root.path(), &source).unwrap().ready[0].clone();
        let mut output = draft(&work, root.path(), &id, &source);
        if output.unresolved.is_empty() {
            work.record(&session, output, &source).unwrap();
            let id = work.progress(root.path(), &source).unwrap().ready[0].clone();
            output = draft(&work, root.path(), &id, &source);
        }
        assert!(!output.unresolved.is_empty());
        let concern = output.unresolved.remove(0);
        assert!(work.record(&session, output.clone(), &source).is_err());
        output.resolutions.push(WorkResolution {
            id: concern.id,
            reason: "The source explicitly supplies the missing denominator.".into(),
            evidence: concern.evidence,
        });
        work.record(&session, output, &source).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_reduction_resumes_legacy_closed_history_without_rewriting_paid_nodes() {
        use crate::commands::execution::observation::{ObservationResponse, decode_observation};
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut work = Work::build(&source, "subject", context("one"), limits()).unwrap();
        work.reduction = ReductionPolicy::BinaryV1;
        assert!(work.plan.parts.len() >= 3);
        let path = work_path(&work.plan.id, "plan.json").unwrap();
        let mut plan = MutationPlan::default();
        plan.publish_expected(root.path(), &path, None, encoded(&work).unwrap())
            .unwrap();
        session.apply(plan).unwrap();
        for (index, part) in work.plan.parts.iter().enumerate() {
            let mut output = draft(&work, root.path(), &part.id, &source);
            if index + 1 == work.plan.parts.len() {
                output.source_questions.push(WorkQuestion {
                    id: format!("{}:legacy-question", part.id),
                    question: "Was the release actually verified?".into(),
                    evidence: vec![part.ranges[0].clone()],
                });
            }
            work.record(&session, output, &source).unwrap();
        }
        let mut saved =
            BTreeMap::from([(path.clone(), std::fs::read(root.path().join(path)).unwrap())]);
        let root_children = match &work.nodes().unwrap().last().unwrap().kind {
            NodeKind::Reduce { children } => children.clone(),
            NodeKind::Inspect { .. } => panic!("expected a reduction"),
        };
        let mut closed = None;
        loop {
            let progress = work.progress(root.path(), &source).unwrap();
            if progress.ready == [progress.root_node.clone()] {
                break;
            }
            for id in progress.ready {
                let mut output = draft(&work, root.path(), &id, &source);
                if root_children.contains(&id) && !output.source_questions.is_empty() {
                    let question = output.source_questions.remove(0);
                    let resolution = WorkResolution {
                        id: question.id,
                        reason: "The cited release record supplies verification.".into(),
                        evidence: question.evidence,
                    };
                    closed = Some(resolution.clone());
                    output.resolutions.push(resolution);
                }
                work.record(&session, output, &source).unwrap();
            }
        }
        let progress = work.progress(root.path(), &source).unwrap();
        for node in work
            .nodes()
            .unwrap()
            .into_iter()
            .filter(|node| node.id != progress.root_node)
        {
            let path = output_path(&work.plan.id, &node.id).unwrap();
            saved.insert(path.clone(), std::fs::read(root.path().join(path)).unwrap());
        }
        let request = work
            .input(root.path(), &progress.root_node, &source)
            .unwrap();
        assert!(request["children"].as_array().unwrap().iter().any(|child| {
            !child["output"]["resolutions"]
                .as_array()
                .unwrap()
                .is_empty()
        }));
        let mut rejected = draft(&work, root.path(), &progress.root_node, &source);
        rejected.resolutions.push(closed.unwrap());
        assert!(
            work.record(&session, rejected, &source)
                .err()
                .unwrap()
                .to_string()
                .contains("unknown inherited concern")
        );
        let canonical = encoded(&request).unwrap();
        let reply = json!({"result":{"status":"complete","observation":{"summary":"All child observations inspected; closed history is retained in the children.","findings":[],"source_questions":[],"unresolved":[],"resolutions":[]}}});
        let ObservationResponse::Complete(output) =
            decode_observation(reply, &request, work.plan.max_result_bytes).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            encoded(
                &work
                    .input(root.path(), &progress.root_node, &source)
                    .unwrap()
            )
            .unwrap(),
            canonical
        );
        work.record(&session, output, &source).unwrap();
        assert!(work.progress(root.path(), &source).unwrap().complete);
        for (path, before) in saved {
            assert_eq!(std::fs::read(root.path().join(path)).unwrap(), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn inherited_questions_survive_intermediate_and_root_capacity_without_rewriting_paid_nodes() {
        use crate::commands::execution::observation::{ObservationResponse, decode_observation};
        let root = tempfile::tempdir().unwrap();
        let source = evidence_pages(8, 1100);
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut purpose = context("one");
        purpose["subject"] = json!(crate::commands::work::resources::Subject::Queue {
            task_id: "task".into(),
            cache_hash: "cache".into(),
            target: "wiki/concepts/subject.md".into(),
            target_revision: "target-revision".into(),
        });
        purpose["purpose"]["task_kind"] = json!(lk_queue::TaskKind::SynthesizeConcept);
        let work = Work::create(
            &session,
            &source,
            "subject",
            purpose,
            WorkLimits {
                max_input_bytes: 12_000,
                max_result_bytes: 1500,
            },
        )
        .unwrap();
        assert!(work.plan.parts.len() >= 8);
        for part in &work.plan.parts {
            let mut output = draft(&work, root.path(), &part.id, &source);
            output.source_questions.push(WorkQuestion {
                id: format!("{}:source:0", part.id),
                question: "Which source supplies the missing scope? ".repeat(15),
                evidence: vec![part.ranges[0].clone()],
            });
            assert!(encoded(&output).unwrap().len() < work.plan.max_result_bytes);
            work.record(&session, output, &source).unwrap();
        }
        let manifest = work_path(&work.plan.id, "plan.json").unwrap();
        let saved = std::iter::once(manifest)
            .chain(
                work.plan
                    .parts
                    .iter()
                    .map(|part| output_path(&work.plan.id, &part.id).unwrap()),
            )
            .map(|path| (path.clone(), std::fs::read(root.path().join(path)).unwrap()))
            .collect::<BTreeMap<_, _>>();
        let root_id = work.progress(root.path(), &source).unwrap().root_node;
        let mut packed = BTreeSet::new();
        let mut frontier_verified = false;
        loop {
            let progress = work.progress(root.path(), &source).unwrap();
            if progress.complete {
                break;
            }
            if progress.ready == [root_id.clone()] {
                let completed = work
                    .capture_frontier(root.path(), &source)
                    .unwrap()
                    .into_completion()
                    .unwrap();
                let CompletionAuthority::Frontier(proof) = completed.authority else {
                    panic!()
                };
                let proof_value = serde_json::to_value(&proof).unwrap();
                assert!(
                    proof_value["nodes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|node| packed.contains(node["node_id"].as_str().unwrap()))
                );
                let seal = FrontierSeal {
                    schema: "work-frontier-seal-v1".into(),
                    proof,
                    final_result_revision: "0".repeat(64),
                };
                let seal =
                    FrontierSeal::decode(&encoded(&seal).unwrap(), &work, &work.nodes().unwrap())
                        .unwrap();
                let outputs = work
                    .nodes()
                    .unwrap()
                    .into_iter()
                    .filter_map(|node| {
                        let raw = read_optional(
                            root.path(),
                            &output_path(&work.plan.id, &node.id).unwrap(),
                        )
                        .unwrap()?;
                        Some((node.id, serde_json::from_str(&raw).unwrap()))
                    })
                    .collect();
                seal.proof
                    .verify_captured(&work, &outputs, &work.nodes().unwrap())
                    .unwrap();
                frontier_verified = true;
            }
            for id in progress.ready {
                let request = work.input(root.path(), &id, &source).unwrap();
                assert!(encoded(&request).unwrap().len() <= work.max_input_bytes);
                let ObservationResponse::Complete(output) = decode_observation(json!({
                    "result":{"status":"complete", "observation":{"summary":"Every child and its evidence mapping were inspected; source unknowns remain open.","findings":[],"source_questions":[],"unresolved":[],"resolutions":[]}}
                }), &request, work.plan.max_result_bytes).unwrap() else { panic!() };
                let full = output.clone();
                if encoded(&output).unwrap().len() > work.plan.max_result_bytes {
                    packed.insert(id.clone());
                }
                work.record(&session, output, &source).unwrap();
                let raw = std::fs::read_to_string(
                    root.path().join(output_path(&work.plan.id, &id).unwrap()),
                )
                .unwrap();
                let stored: StoredOutput = serde_json::from_str(&raw).unwrap();
                assert_eq!(stored.output, full);
                assert_eq!(stored.output_revision, revision(&full).unwrap());
                stored.validate_bounds(&work).unwrap();
                if packed.contains(&id) {
                    let wire: Value = serde_json::from_str(&raw).unwrap();
                    assert_eq!(wire["schema"], "work-output-retained-questions-v1");
                    assert_eq!(wire["output"]["source_questions"], Value::Null);
                    assert_eq!(
                        wire["retained_questions"]["source_questions"]
                            .as_array()
                            .unwrap()
                            .len(),
                        full.source_questions.len()
                    );
                    #[derive(Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct OldReader {
                        #[serde(rename = "output")]
                        _output: WorkOutput,
                        #[serde(rename = "output_revision")]
                        _revision: String,
                    }
                    assert!(serde_json::from_str::<OldReader>(&raw).is_err());
                }
            }
        }
        assert!(packed.contains(&root_id));
        assert!(packed.iter().any(|id| id != &root_id));
        assert!(frontier_verified);
        let result = work.result(root.path(), &source).unwrap();
        assert_eq!(
            result["output"]["source_questions"]
                .as_array()
                .unwrap()
                .len(),
            work.plan.parts.len()
        );
        let final_result = json!({"body":"Source uncertainties remain explicitly attributed."});
        work.seal(&session, &source, final_result.clone()).unwrap();
        for (path, before) in saved {
            assert_eq!(std::fs::read(root.path().join(path)).unwrap(), before);
        }
        let mut publication = MutationPlan::default();
        work.guard_completion(&mut publication, root.path(), &source, &final_result)
            .unwrap();
        work.plan_publication(&mut publication, root.path(), &final_result)
            .unwrap();
        session.apply(publication).unwrap();
        for node in &packed {
            let path = root.path().join(output_path(&work.plan.id, node).unwrap());
            let before = std::fs::read(&path).unwrap();
            let stored: StoredOutput = serde_json::from_slice(&before).unwrap();
            work.record(&session, stored.output, &source).unwrap();
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
        assert_eq!(
            prune_published(root.path(), None, i64::MAX)
                .unwrap()
                .removed,
            1
        );
        assert!(
            root.path()
                .join(work_path(&work.plan.id, "plan.json").unwrap())
                .exists()
        );
        assert_eq!(
            prune_published(root.path(), Some(&session), i64::MAX)
                .unwrap()
                .removed,
            1
        );
        assert!(
            !root
                .path()
                .join(work_path(&work.plan.id, "").unwrap())
                .exists()
        );
    }

    #[test]
    fn source_questions_keep_their_kind_and_evidence_through_reduction() {
        let range = SemanticRange {
            resource: 0,
            start: 0,
            end: 10,
        };
        let node = Node {
            id: "parent".into(),
            kind: NodeKind::Reduce {
                children: vec!["a".into(), "b".into()],
            },
            ranges: vec![range.clone()],
            refinement: None,
        };
        let question = WorkQuestion {
            id: "a:authority".into(),
            question: "Which policy is approved?".into(),
            evidence: vec![range.clone()],
        };
        let child: WorkOutput = serde_json::from_value(json!({
            "work_id":"w", "node_id":"a", "input_revision":"r", "summary":"Sources disagree; no deciding authority is supplied.",
            "findings":[], "source_questions":[question], "unresolved":[], "resolutions":[]
        })).unwrap();
        let mut parent = child.clone();
        parent.node_id = "parent".into();
        assert!(validate_output(&parent, &node, &[&child]).is_ok());
        parent.source_questions.clear();
        assert!(validate_output(&parent, &node, &[&child]).is_err());
        parent.unresolved.push(question.clone());
        assert!(validate_output(&parent, &node, &[&child]).is_err());
        let blocker = parent.clone();
        parent.unresolved.clear();
        parent.source_questions.push(question.clone());
        assert!(validate_output(&parent, &node, &[&blocker]).is_err());
        parent.unresolved.push(question.clone());
        assert!(validate_output(&parent, &node, &[]).is_err());
        parent.unresolved.clear();
        parent.source_questions[0].evidence[0].end += 1;
        assert!(validate_output(&parent, &node, &[]).is_err());
        parent.source_questions.clear();
        parent.resolutions.push(WorkResolution {
            id: question.id,
            reason: "The signed decision explicitly supersedes both drafts.".into(),
            evidence: vec![range],
        });
        assert!(validate_output(&parent, &node, &[&child]).is_ok());
    }

    #[test]
    fn adding_source_questions_preserves_existing_observation_revisions() {
        let encoded = r#"{"work_id":"w","node_id":"n","input_revision":"r","summary":"s","findings":[],"unresolved":[],"resolutions":[]}"#;
        let output: WorkOutput = serde_json::from_str(encoded).unwrap();
        assert!(output.source_questions.is_empty());
        assert_eq!(serde_json::to_string(&output).unwrap(), encoded);
    }

    #[test]
    fn revised_leaf_invalidates_ancestors_and_seal_without_deleting_history() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        finish(&work, &session, &source);
        let final_result = json!({"body": "result"});
        work.seal(&session, &source, final_result.clone()).unwrap();
        let id = work.plan.parts[0].id.clone();
        let mut output = draft(&work, root.path(), &id, &source);
        output.summary = "Corrected source-scoped observation.".into();
        work.record(&session, output, &source).unwrap();
        assert!(!work.progress(root.path(), &source).unwrap().complete);
        let refusal = |result: &Value| {
            work.guard_completion(&mut MutationPlan::default(), root.path(), &source, result)
                .unwrap_err()
                .downcast::<CompletionRefusal>()
                .unwrap()
        };
        assert!(matches!(
            refusal(&final_result),
            CompletionRefusal::ChangedObservations
        ));
        finish(&work, &session, &source);
        assert!(matches!(
            refusal(&final_result),
            CompletionRefusal::ChangedObservations
        ));
        assert!(matches!(
            refusal(&json!({"body": "changed without a seal"})),
            CompletionRefusal::ChangedResult
        ));
        work.seal(&session, &source, final_result.clone()).unwrap();
        std::fs::remove_file(root.path().join(output_path(&work.plan.id, &id).unwrap())).unwrap();
        assert!(matches!(
            refusal(&final_result),
            CompletionRefusal::MissingObservation
        ));
    }

    #[test]
    fn a_damaged_root_seal_or_a_changed_published_observation_is_never_changed_evidence() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        finish(&work, &session, &source);
        let result = json!({"body": "result"});
        work.seal(&session, &source, result.clone()).unwrap();
        let refused = || {
            work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &result)
                .unwrap_err()
        };
        let seal = root
            .path()
            .join(work_path(&work.plan.id, "seal.json").unwrap());
        let sealed = std::fs::read_to_string(&seal).unwrap();
        let mut damaged: Value = serde_json::from_str(&sealed).unwrap();
        damaged["root_output_revision"] = json!("no digest");
        std::fs::write(&seal, damaged.to_string()).unwrap();
        assert!(matches!(
            refused().downcast_ref::<CompletionRefusal>(),
            Some(CompletionRefusal::ChangedResult)
        ));
        std::fs::write(&seal, sealed).unwrap();
        let mut plan = MutationPlan::default();
        work.plan_publication(&mut plan, root.path(), &result)
            .unwrap();
        session.apply(plan).unwrap();
        let node = work.progress(root.path(), &source).unwrap().root_node;
        let path = root.path().join(output_path(&work.plan.id, &node).unwrap());
        let mut stored: StoredOutput =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        stored.output.summary = "Replaced after publication.".into();
        stored.output_revision = revision(&stored.output).unwrap();
        std::fs::write(&path, serde_json::to_string(&stored).unwrap()).unwrap();
        assert_eq!(
            refused().to_string(),
            "published work root observation differs from its seal"
        );
    }

    #[test]
    fn observation_amendment_refuses_publication_after_preparation() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        finish(&work, &session, &source);
        let result = json!({"body":"Published result."});
        work.seal(&session, &source, result.clone()).unwrap();
        let part = &work.plan.parts[0];
        let mut amended = draft(&work, root.path(), &part.id, &source);
        amended.summary.push_str(" An unpublished correction.");
        let mutation = work
            .plan_record(&session, amended, &source, None, Vec::new())
            .unwrap();
        let mut publication = MutationPlan::default();
        work.plan_publication(&mut publication, root.path(), &result)
            .unwrap();
        session.apply(publication).unwrap();
        let path = root
            .path()
            .join(output_path(&work.plan.id, &part.id).unwrap());
        let before = std::fs::read(&path).unwrap();
        assert!(session.apply(mutation).is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(work.progress(root.path(), &source).unwrap().complete);
    }

    #[test]
    fn identical_observation_retries_preserve_raw_bytes_and_guard_their_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let node = &work.plan.parts[0].id;
        let output = draft(&work, root.path(), node, &source);
        work.record(&session, output.clone(), &source).unwrap();
        let path = root.path().join(output_path(&work.plan.id, node).unwrap());
        let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let before = serde_json::to_string_pretty(&stored).unwrap();
        std::fs::write(&path, &before).unwrap();
        work.record(&session, output.clone(), &source).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let mutation = work
            .plan_record(&session, output, &source, None, Vec::new())
            .unwrap();
        std::fs::write(&path, format!("{before}\n")).unwrap();
        let relative = output_path(&work.plan.id, node).unwrap();
        assert!(
            matches!(
                session.apply(mutation),
                Err(lk_vault::VaultError::RetainedCaptureChanged(changed)) if changed == relative
            ),
            "an exact retry pins the observation it keeps as retained"
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("{before}\n")
        );
    }

    #[test]
    fn published_observation_retries_refuse_corrupt_completion_without_repair() {
        for artifact in [
            "publication.json",
            "seal.json",
            "final.json",
            "consumption.json",
        ] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let source = resources();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            finish(&work, &session, &source);
            let result = json!({"body":"Published result."});
            work.seal(&session, &source, result.clone()).unwrap();
            let mut publication = MutationPlan::default();
            work.plan_publication(&mut publication, root.path(), &result)
                .unwrap();
            session.apply(publication).unwrap();
            let path = root
                .path()
                .join(work_path(&work.plan.id, artifact).unwrap());
            std::fs::write(&path, "{}").unwrap();
            let node = &work.plan.parts[0].id;
            let node_path = root.path().join(output_path(&work.plan.id, node).unwrap());
            let before = std::fs::read(&node_path).unwrap();
            let stored: StoredOutput = serde_json::from_slice(&before).unwrap();
            assert!(
                work.record(&session, stored.output, &source).is_err(),
                "{artifact}"
            );
            assert_eq!(std::fs::read(node_path).unwrap(), before);
            assert_eq!(std::fs::read_to_string(path).unwrap(), "{}");
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    #[test]
    fn published_reuse_preserves_its_exact_origin_and_refuses_provenance_replacement() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut source = resources();
        source[0].text = "Exact source evidence.".into();
        let prior = Work::create(&session, &source, "prior", context("prior"), limits()).unwrap();
        let node = &prior.plan.parts[0].id;
        prior
            .record(&session, draft(&prior, root.path(), node, &source), &source)
            .unwrap();
        let current =
            Work::create(&session, &source, "current", context("current"), limits()).unwrap();
        let destination = &current.plan.parts[0].id;
        current
            .reuse_from(&session, &prior, node, destination, &source)
            .unwrap();
        assert!(current.progress(root.path(), &source).unwrap().complete);
        let result = json!({"body":"Published attributed result."});
        current.seal(&session, &source, result.clone()).unwrap();
        let mut publication = MutationPlan::default();
        current
            .plan_publication(&mut publication, root.path(), &result)
            .unwrap();
        session.apply(publication).unwrap();
        let path = root
            .path()
            .join(output_path(&current.plan.id, destination).unwrap());
        let raw = std::fs::read_to_string(&path).unwrap();
        let stored: StoredOutput = serde_json::from_str(&raw).unwrap();
        current
            .reuse_from(&session, &prior, node, destination, &source)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        assert!(current.record(&session, stored.output, &source).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        let mut changed = draft(&prior, root.path(), node, &source);
        changed
            .summary
            .push_str(" A later unpublished interpretation.");
        prior.record(&session, changed, &source).unwrap();
        assert!(
            current
                .reuse_from(&session, &prior, node, destination, &source)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
        assert!(current.progress(root.path(), &source).unwrap().complete);
    }

    #[test]
    fn revised_observation_recovery_accepts_own_edit_and_preserves_other_guards() {
        for additional_own_guard in [false, true] {
            for edit_receipted in [false, true] {
                for damaged_dependency in [false, true] {
                    let root = tempfile::tempdir().unwrap();
                    let source = resources();
                    let session = MutationSession::acquire(root.path()).unwrap();
                    let work = Work::create(&session, &source, "subject", context("one"), limits())
                        .unwrap();
                    assert!(work.plan.parts.len() > 1);
                    let id = &work.plan.parts[0].id;
                    let other = &work.plan.parts[1].id;
                    for node in [id, other] {
                        work.record(&session, draft(&work, root.path(), node, &source), &source)
                            .unwrap();
                    }
                    let own_path = output_path(&work.plan.id, id).unwrap();
                    let other_path = output_path(&work.plan.id, other).unwrap();
                    let other_raw = read_optional(root.path(), &other_path).unwrap().unwrap();
                    let additional = if additional_own_guard {
                        vec![(
                            own_path.clone(),
                            read_optional(root.path(), &own_path).unwrap().unwrap(),
                        )]
                    } else {
                        Vec::new()
                    };
                    let mut replacement = draft(&work, root.path(), id, &source);
                    replacement.summary =
                        "Corrected observation after rereading the assigned evidence.".into();
                    let plan = work
                        .plan_record(&session, replacement.clone(), &source, None, additional)
                        .unwrap();
                    let plan_revision = lk_core::concept::file_revision(&encoded(&plan).unwrap());
                    let plan_value = serde_json::to_value(&plan).unwrap();
                    let steps = plan_value["steps"].as_array().unwrap();
                    let edit = steps.last().unwrap();
                    assert_eq!(edit["path"], own_path.to_str().unwrap());
                    assert_ne!(edit["before"], edit["after"]);
                    let after = edit["after"].as_str().unwrap().to_owned();
                    let completed = steps.len() - usize::from(!edit_receipted);
                    drop(session);

                    // Native journal/progress wire shapes from lk-vault::mutation.
                    // Simulate interruption after the node write, on either side
                    // of its progress receipt, without a timing race.
                    let directory = root.path().join(".lorekeeper/mutation");
                    let pending = directory.join("pending.json");
                    let progress = directory.join("progress.json");
                    let journal = encoded(&json!({"version":1,"plan":plan_value})).unwrap();
                    std::fs::write(&pending, &journal).unwrap();
                    std::fs::write(root.path().join(&own_path), &after).unwrap();
                    std::fs::write(&progress, encoded(&json!({
                        "plan_revision":plan_revision,
                        "completed":completed,
                        "checksum":lk_core::concept::file_revision(&format!("{plan_revision}:{completed}")),
                    })).unwrap()).unwrap();
                    if damaged_dependency {
                        std::fs::write(root.path().join(&other_path), "external dependency edit")
                            .unwrap();
                        assert!(MutationSession::acquire(root.path()).is_err());
                        assert_eq!(std::fs::read_to_string(&pending).unwrap(), journal);
                        assert_eq!(
                            std::fs::read_to_string(root.path().join(&own_path)).unwrap(),
                            after
                        );
                        std::fs::write(root.path().join(&other_path), &other_raw).unwrap();
                    }
                    let _recovered = MutationSession::acquire(root.path()).unwrap();
                    assert!(!pending.exists());
                    assert!(!progress.exists());
                    let stored: StoredOutput = serde_json::from_str(
                        &read_optional(root.path(), &own_path).unwrap().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(stored.output, replacement);
                    assert_eq!(work.progress(root.path(), &source).unwrap().completed, 2);
                }
            }
        }
    }

    #[test]
    fn corruption_pending_journal_and_changed_sources_remain_explicit() {
        let root = tempfile::tempdir().unwrap();
        let source = resources();
        let session = MutationSession::acquire(root.path()).unwrap();
        let work = Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
        let id = work.plan.parts[0].id.clone();
        work.record(&session, draft(&work, root.path(), &id, &source), &source)
            .unwrap();
        let path = root.path().join(output_path(&work.plan.id, &id).unwrap());
        let original = std::fs::read_to_string(&path).unwrap();
        let mut corrupt: Value = serde_json::from_str(&original).unwrap();
        corrupt["output"]["summary"] = "unverified edit".into();
        std::fs::write(&path, encoded(&corrupt).unwrap()).unwrap();
        assert!(work.progress(root.path(), &source).is_err());
        assert!(
            work.result_if_complete_with_guards(root.path(), &source)
                .is_err()
        );
        std::fs::write(&path, original).unwrap();
        let mut changed = source.clone();
        changed[0].text.push('!');
        assert!(work.progress(root.path(), &changed).is_err());
        assert!(
            work.result_if_complete_with_guards(root.path(), &changed)
                .is_err()
        );
        let journal = root.path().join(".lorekeeper/mutation/pending.json");
        std::fs::write(&journal, "{}").unwrap();
        assert!(work.progress(root.path(), &source).is_err());
        assert!(
            work.result_if_complete_with_guards(root.path(), &source)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), "{}");
        std::fs::remove_file(journal).unwrap();
        assert_eq!(work.progress(root.path(), &source).unwrap().completed, 1);
    }

    #[test]
    fn captured_record_matches_fresh_planning_and_refuses_changed_artifacts() {
        for artifact in [
            "observation",
            "absent-observation",
            "other-observation",
            "manifest",
        ] {
            let root = tempfile::tempdir().unwrap();
            let source = resources();
            let session = MutationSession::acquire(root.path()).unwrap();
            let work =
                Work::create(&session, &source, "subject", context("one"), limits()).unwrap();
            let id = &work.plan.parts[0].id;
            let other = &work.plan.parts[1].id;
            for node in [id, other] {
                if artifact != "absent-observation" || node != id {
                    work.record(&session, draft(&work, root.path(), node, &source), &source)
                        .unwrap();
                }
            }
            let mut output = draft(&work, root.path(), id, &source);
            output.summary = "A corrected observation from the exact assigned source.".into();
            let fresh = work
                .plan_record(&session, output.clone(), &source, None, Vec::new())
                .unwrap();
            let captured = work.evaluate(root.path(), &source).unwrap();
            let equivalent = work
                .plan_evaluated_record(root.path(), output.clone(), captured, None, Vec::new())
                .unwrap();
            assert_eq!(encoded(&fresh).unwrap(), encoded(&equivalent).unwrap());

            let captured = work.evaluate(root.path(), &source).unwrap();
            let changed = match artifact {
                "manifest" => work_path(&work.plan.id, "plan.json").unwrap(),
                "other-observation" => output_path(&work.plan.id, other).unwrap(),
                _ => output_path(&work.plan.id, id).unwrap(),
            };
            let before = read_optional(root.path(), &changed).unwrap();
            let after = format!("{}\n", before.as_deref().unwrap_or("external observation"));
            std::fs::write(root.path().join(&changed), &after).unwrap();
            if let Ok(mutation) =
                work.plan_evaluated_record(root.path(), output, captured, None, Vec::new())
            {
                assert!(session.apply(mutation).is_err());
            }
            assert_eq!(
                read_optional(root.path(), &changed).unwrap().as_deref(),
                Some(after.as_str())
            );
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    #[test]
    fn reuse_provenance_validates_reads_without_renewing_historical_source_results() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut source = resources();
        source[0].text = "Exact retained evidence.".into();
        let old = Work::create(&session, &source, "old", context("old"), limits()).unwrap();
        let old_node = &old.plan.parts[0].id;
        let output = draft(&old, root.path(), old_node, &source);
        let summary = output.summary.clone();
        old.record(&session, output, &source).unwrap();
        let current = Work::create(&session, &source, "new", context("new"), limits()).unwrap();
        let node = &current.plan.parts[0].id;
        current
            .reuse_from(&session, &old, old_node, node, &source)
            .unwrap();
        let path = root
            .path()
            .join(output_path(&current.plan.id, node).unwrap());
        let original = std::fs::read(&path).unwrap();
        let wire: Value = serde_json::from_slice(&original).unwrap();
        let mut changed = draft(&old, root.path(), old_node, &source);
        changed.summary.push_str(" Later interpretation.");
        old.record(&session, changed, &source).unwrap();
        assert!(current.progress(root.path(), &source).unwrap().complete);
        assert_eq!(
            current.result(root.path(), &source).unwrap()["output"]["summary"],
            summary
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        for field in ["work_id", "node_id", "output_revision", "content_revision"] {
            let mut corrupt = wire.clone();
            corrupt["reused_from"][field] = "invalid-provenance".into();
            let corrupt = serde_json::to_vec(&corrupt).unwrap();
            std::fs::write(&path, &corrupt).unwrap();
            assert!(current.progress(root.path(), &source).is_err(), "{field}");
            assert!(current.result(root.path(), &source).is_err(), "{field}");
            assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        }
        std::fs::write(&path, &original).unwrap();
        assert!(current.progress(root.path(), &source).unwrap().complete);
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[test]
    fn reuse_rebinds_only_exact_local_evidence_and_records_provenance() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut source = resources();
        source.insert(
            0,
            SemanticResource {
                address: "other".into(),
                revision: "other".into(),
                authority: SemanticAuthority::Page,
                text: "unrelated paragraph ".repeat(300),
            },
        );
        let old = Work::create(&session, &source, "old-subject", context("old"), limits()).unwrap();
        let part = old
            .plan
            .parts
            .iter()
            .find(|part| part.ranges.iter().all(|range| range.resource == 1))
            .unwrap();
        let mut output = draft(&old, root.path(), &part.id, &source);
        output.findings.push(WorkFinding {
            statement: "The stable source states this scoped claim.".into(),
            scope: Some("one source".into()),
            effective_time: None,
            attribution: Some("authored report".into()),
            evidence: vec![part.ranges[0].clone()],
        });
        output.source_questions.push(WorkQuestion {
            id: format!("{}:authority", part.id),
            question: "Who approved the scoped claim?".into(),
            evidence: vec![part.ranges[0].clone()],
        });
        old.record(&session, output, &source).unwrap();
        let mut changed = source.clone();
        changed[0].text.push('!');
        changed.insert(
            0,
            SemanticResource {
                address: "added".into(),
                revision: "added".into(),
                authority: SemanticAuthority::Review,
                text: "added context ".repeat(300),
            },
        );
        let new =
            Work::create(&session, &changed, "new-subject", context("new"), limits()).unwrap();
        let new_part = new
            .plan
            .parts
            .iter()
            .find(|candidate| candidate.id == part.id)
            .unwrap();
        let reused = new
            .reuse_from(&session, &old, &part.id, &new_part.id, &changed)
            .unwrap();
        assert_eq!(
            serde_json::to_value(reused).unwrap(),
            serde_json::to_value(new.progress(root.path(), &changed).unwrap()).unwrap(),
        );
        let raw = read_optional(
            root.path(),
            &output_path(&new.plan.id, &new_part.id).unwrap(),
        )
        .unwrap()
        .unwrap();
        let stored: StoredOutput = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored.output.findings[0].evidence[0].resource, 2);
        assert_eq!(stored.output.source_questions[0].evidence[0].resource, 2);
        assert_eq!(stored.reused_from.unwrap().work_id, old.plan.id);
        let different = Work::create(
            &session,
            &changed,
            "new-purpose",
            json!({"subject": "new", "purpose": "extraction"}),
            limits(),
        )
        .unwrap();
        assert!(
            different
                .reuse_from(&session, &old, &part.id, &new_part.id, &changed)
                .is_err()
        );

        let other = &new
            .plan
            .parts
            .iter()
            .find(|candidate| candidate.id != new_part.id)
            .unwrap()
            .id;
        new.record(
            &session,
            draft(&new, root.path(), other, &changed),
            &changed,
        )
        .unwrap();
        let other_path = output_path(&new.plan.id, other).unwrap();
        let mut corrupt: Value =
            serde_json::from_str(&read_optional(root.path(), &other_path).unwrap().unwrap())
                .unwrap();
        corrupt["output"]["summary"] = "An unverified external replacement.".into();
        std::fs::write(root.path().join(other_path), encoded(&corrupt).unwrap()).unwrap();
        let before = read_optional(
            root.path(),
            &output_path(&new.plan.id, &new_part.id).unwrap(),
        )
        .unwrap();
        assert!(
            new.reuse_from(&session, &old, &part.id, &new_part.id, &changed)
                .is_err()
        );
        assert_eq!(
            read_optional(
                root.path(),
                &output_path(&new.plan.id, &new_part.id).unwrap()
            )
            .unwrap(),
            before
        );
    }
    #[test]
    fn finalizer_guard_metadata_is_counted_in_the_actual_envelope_bound() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = vec![SemanticResource {
            address: format!("wiki/documents/{}.md", "x".repeat(1000)),
            revision: "source-revision".into(),
            authority: SemanticAuthority::Page,
            text: "tiny source".into(),
        }];
        let work = Work::create(
            &session,
            &source,
            "subject",
            context("one"),
            WorkLimits {
                max_input_bytes: 3000,
                max_result_bytes: 2500,
            },
        )
        .unwrap();
        assert_eq!(work.plan.parts.len(), 1);
        let part = &work.plan.parts[0];
        let mut output = draft(&work, root.path(), &part.id, &source);
        output.findings.push(WorkFinding {
            statement: "f".repeat(1500),
            scope: None,
            effective_time: None,
            attribution: None,
            evidence: part.ranges.clone(),
        });
        work.record(&session, output, &source).unwrap();
        assert!(work.progress(root.path(), &source).unwrap().complete);
        assert!(work.result(root.path(), &source).is_err());
    }
    #[test]
    fn oversized_reducer_remains_read_blocked_but_leaf_can_be_revised() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let context = json!({"subject":context("one")["subject"], "purpose":{"kind":"synthesis", "padding":"p".repeat(2000)}});
        let work = Work::create(
            &session,
            &source,
            "subject",
            context,
            WorkLimits {
                max_input_bytes: 4096,
                max_result_bytes: 1024,
            },
        )
        .unwrap();
        assert!(work.plan.parts.len() > 1);
        finish(&work, &session, &source);
        assert!(work.progress(root.path(), &source).unwrap().complete);
        for part in &work.plan.parts {
            let mut output = draft(&work, root.path(), &part.id, &source);
            output.summary = "n".repeat(430);
            output.findings.push(WorkFinding {
                statement: "Source-scoped observation.".into(),
                scope: None,
                effective_time: None,
                attribution: None,
                evidence: part.ranges.clone(),
            });
            assert!(encoded(&output).unwrap().len() <= work.plan.max_result_bytes);
            work.record(&session, output, &source).unwrap();
        }
        let status = work.progress(root.path(), &source).unwrap();
        assert!(!status.complete);
        assert!(!status.ready.is_empty());
        assert!(work.input(root.path(), &status.ready[0], &source).is_err());
        for part in &work.plan.parts {
            let replacement = draft(&work, root.path(), &part.id, &source);
            work.record(&session, replacement, &source).unwrap();
        }
        finish(&work, &session, &source);
        assert!(work.progress(root.path(), &source).unwrap().complete);
    }
    fn frontier_fixture(session: &MutationSession) -> (Work, Vec<SemanticResource>) {
        let source = evidence_pages(5, 25_000);
        let context = json!({"subject":{"kind":"queue","task_id":"task","cache_hash":"hash","target":"wiki/concepts/test.md","target_revision":"target"},
            "purpose":{"task_kind":"synthesize-concept","target":{"vault_path":"wiki/concepts/test.md","kind":"concept-synthesis","anchor":"## Synthesis"}}});
        let work = Work::create(
            session,
            &source,
            "subject",
            context,
            WorkLimits {
                max_input_bytes: 262144,
                max_result_bytes: 32768,
            },
        )
        .unwrap();
        assert_eq!(work.plan.parts.len(), 5);
        (work, source)
    }

    fn inspect_frontier(work: &Work, session: &MutationSession, source: &[SemanticResource]) {
        for part in &work.plan.parts {
            let mut output = draft(work, session.root(), &part.id, source);
            output.source_questions.push(WorkQuestion {
                id: format!("{}:source", part.id),
                question: "Whether the source's claim was verified remains unknown.".into(),
                evidence: vec![part.ranges[0].clone()],
            });
            work.record(session, output, source).unwrap();
        }
    }

    fn seal_frontier(
        work: &Work,
        session: &MutationSession,
        source: &[SemanticResource],
        result: &Value,
    ) {
        let mut plan = MutationPlan::default();
        let prior = work
            .capture_frontier(session.root(), source)
            .unwrap()
            .into_completion()
            .unwrap()
            .plan_seal(work, &mut plan, session.root(), result)
            .unwrap();
        let path = work_path(&work.plan.id, "final.json").unwrap();
        plan.publish_expected(session.root(), path, prior, encoded(result).unwrap())
            .unwrap();
        session.apply(plan).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_completion_floor_carries_every_field_and_no_more_than_any_completion_of_its_route() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, source) = frontier_fixture(&session);
        let [root_floor, frontier_floor] = work.completion_floors().unwrap();
        let shape = |value: &Value| {
            value
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        let bytes = |value: &Value| encoded(value).unwrap().len();
        inspect_frontier(&work, &session, &source);
        let frontier = work
            .capture_frontier(root.path(), &source)
            .unwrap()
            .into_completion()
            .unwrap();
        assert_eq!(shape(&frontier_floor), shape(frontier.result()));
        assert!(bytes(&frontier_floor) < bytes(frontier.result()));
        finish(&work, &session, &source);
        let completed = work.result(root.path(), &source).unwrap();
        assert_eq!(shape(&root_floor), shape(&completed));
        assert!(bytes(&root_floor) < bytes(&completed));
    }

    #[test]
    fn frontier_requires_current_complete_nonoverlapping_observations_without_blockers() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, source) = frontier_fixture(&session);
        assert!(matches!(
            work.capture_frontier(root.path(), &source).unwrap(),
            FrontierCapture::Unavailable(FrontierUnavailable::IncompleteCoverage)
        ));
        inspect_frontier(&work, &session, &source);
        let completed = work
            .capture_frontier(root.path(), &source)
            .unwrap()
            .into_completion()
            .unwrap();
        assert_eq!(
            completed.result()["observations"].as_array().unwrap().len(),
            5
        );
        assert!(!work.progress(root.path(), &source).unwrap().complete);
        let mut proof: FrontierProof =
            serde_json::from_value(completed.result()["proof"].clone()).unwrap();
        let mut value = serde_json::to_value(&proof).unwrap();
        let duplicate = value["nodes"][0].clone();
        value["nodes"].as_array_mut().unwrap().push(duplicate);
        proof = serde_json::from_value(value).unwrap();
        let mut bad = serde_json::to_value(&proof).unwrap();
        bad["work_id"] = json!("f".repeat(64));
        let seal = json!({"schema":"work-frontier-seal-v1","proof":bad,"final_result_revision":"a".repeat(64)});
        assert!(
            FrontierSeal::decode(&encoded(&seal).unwrap(), &work, &work.nodes().unwrap()).is_err()
        );
        let part = &work.plan.parts[0];
        let mut blocked = draft(&work, root.path(), &part.id, &source);
        blocked.unresolved.push(WorkQuestion {
            id: format!("{}:blocker", part.id),
            question: "Required processing input is missing.".into(),
            evidence: vec![part.ranges[0].clone()],
        });
        work.record(&session, blocked, &source).unwrap();
        assert!(matches!(
            work.capture_frontier(root.path(), &source).unwrap(),
            FrontierCapture::Unavailable(FrontierUnavailable::ProcessingConcern)
        ));
        let mut changed = source.clone();
        changed[0].revision = "changed".into();
        assert!(work.capture_frontier(root.path(), &changed).is_err());
    }

    #[test]
    fn frontier_seals_refuse_changed_nodes_and_allow_fresh_resealing_and_root_transition() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, source) = frontier_fixture(&session);
        inspect_frontier(&work, &session, &source);
        let first = json!({"synthesis":"Source claim; unknown deployment."});
        seal_frontier(&work, &session, &source, &first);
        work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &first)
            .unwrap();
        let part = &work.plan.parts[0];
        let mut corrected = draft(&work, root.path(), &part.id, &source);
        corrected.summary = "Corrected source attribution.".into();
        work.record(&session, corrected, &source).unwrap();
        let error = work
            .guard_completion(&mut MutationPlan::default(), root.path(), &source, &first)
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CompletionRefusal>(),
            Some(CompletionRefusal::ChangedObservations)
        ));
        let second = json!({"synthesis":"Fresh result after corrected source observation."});
        seal_frontier(&work, &session, &source, &second);
        work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &second)
            .unwrap();
        let sealed_output = root
            .path()
            .join(output_path(&work.plan.id, &part.id).unwrap());
        let sealed_raw = std::fs::read_to_string(&sealed_output).unwrap();
        std::fs::remove_file(&sealed_output).unwrap();
        assert!(
            matches!(
                work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &second)
                    .unwrap_err()
                    .downcast_ref::<CompletionRefusal>(),
                Some(CompletionRefusal::MissingObservation)
            ),
            "a sealed observation that is gone is damage, not a re-recorded observation"
        );
        std::fs::write(&sealed_output, sealed_raw).unwrap();
        let mut forged = second.clone();
        forged["synthesis"] = json!("changed without a seal");
        assert!(matches!(
            work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &forged)
                .unwrap_err()
                .downcast_ref::<CompletionRefusal>(),
            Some(CompletionRefusal::ChangedResult)
        ));
        finish(&work, &session, &source);
        let seal_path = root
            .path()
            .join(work_path(&work.plan.id, "frontier-seal.json").unwrap());
        let original = std::fs::read_to_string(&seal_path).unwrap();
        for field in ["schema", "nodes", "revision"] {
            let mut corrupted: Value = serde_json::from_str(&original).unwrap();
            match field {
                "schema" => corrupted["proof"]["schema"] = json!("unknown"),
                "nodes" => corrupted["proof"]["nodes"] = json!([]),
                _ => corrupted["proof"]["nodes"][0]["output_revision"] = json!("not-a-revision"),
            }
            std::fs::write(&seal_path, encoded(&corrupted).unwrap()).unwrap();
            assert!(
                work.capture_completion(root.path(), &source)
                    .unwrap()
                    .plan_seal(&work, &mut MutationPlan::default(), root.path(), &second)
                    .is_err()
            );
            assert_eq!(
                std::fs::read_to_string(&seal_path).unwrap(),
                encoded(&corrupted).unwrap()
            );
        }
        std::fs::write(&seal_path, original).unwrap();
        let mut mutation = MutationPlan::default();
        work.capture_completion(root.path(), &source)
            .unwrap()
            .plan_seal(&work, &mut mutation, root.path(), &second)
            .unwrap();
        session.apply(mutation).unwrap();
        assert!(
            !root
                .path()
                .join(work_path(&work.plan.id, "frontier-seal.json").unwrap())
                .exists()
        );
        work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &second)
            .unwrap();
    }

    #[test]
    fn a_frontier_reduction_that_lost_a_child_observation_is_damage_not_changed_scope() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = evidence_pages(8, 1100);
        let context = json!({"subject":{"kind":"queue","task_id":"task","cache_hash":"hash","target":"wiki/concepts/test.md","target_revision":"target"},
            "purpose":{"task_kind":"synthesize-concept","target":{"vault_path":"wiki/concepts/test.md","kind":"concept-synthesis","anchor":"## Synthesis"}}});
        let work = Work::create(
            &session,
            &source,
            "subject",
            context,
            WorkLimits {
                max_input_bytes: 12_000,
                max_result_bytes: 1500,
            },
        )
        .unwrap();
        for part in &work.plan.parts {
            work.record(
                &session,
                draft(&work, root.path(), &part.id, &source),
                &source,
            )
            .unwrap();
        }
        let root_node = work.nodes().unwrap().last().unwrap().id.clone();
        let reduction = work
            .progress(root.path(), &source)
            .unwrap()
            .ready
            .into_iter()
            .find(|id| id != &root_node)
            .expect("an intermediate reduction is ready once every inspection is recorded");
        work.record(
            &session,
            draft(&work, root.path(), &reduction, &source),
            &source,
        )
        .unwrap();
        let completed = work
            .capture_frontier(root.path(), &source)
            .unwrap()
            .into_completion()
            .unwrap();
        assert!(
            completed.result()["proof"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|node| node["node_id"] == reduction.as_str())
        );
        let result = json!({"synthesis":"Result over an intermediate reduction."});
        seal_frontier(&work, &session, &source, &result);
        let nodes = work.nodes().unwrap();
        let Some(NodeKind::Reduce { children }) = nodes
            .iter()
            .find(|node| node.id == reduction)
            .map(|node| &node.kind)
        else {
            panic!("a ready node above the inspections is a reduction");
        };
        std::fs::remove_file(
            root.path()
                .join(output_path(&work.plan.id, &children[0]).unwrap()),
        )
        .unwrap();
        assert!(matches!(
            work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &result)
                .unwrap_err()
                .downcast_ref::<CompletionRefusal>(),
            Some(CompletionRefusal::MissingObservation)
        ));
    }

    #[test]
    fn frontier_capture_guards_missing_nodes_and_all_paid_observations_before_sealing() {
        for change in ["node", "root"] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (work, source) = frontier_fixture(&session);
            inspect_frontier(&work, &session, &source);
            let mut mutation = MutationPlan::default();
            work.capture_frontier(root.path(), &source)
                .unwrap()
                .into_completion()
                .unwrap()
                .plan_seal(
                    &work,
                    &mut mutation,
                    root.path(),
                    &json!({"synthesis":"source"}),
                )
                .unwrap();
            let id = if change == "node" {
                work.plan.parts[0].id.clone()
            } else {
                work.progress(root.path(), &source).unwrap().root_node
            };
            let mut output = draft(&work, root.path(), &id, &source);
            output.summary = "Changed after capture.".into();
            work.record(&session, output, &source).unwrap();
            assert!(session.apply(mutation).is_err());
            assert!(
                !root
                    .path()
                    .join(work_path(&work.plan.id, "frontier-seal.json").unwrap())
                    .exists()
            );
        }
    }

    #[test]
    fn published_frontier_retention_validates_dependencies_before_removing_expired_work() {
        for corrupt in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (work, source) = frontier_fixture(&session);
            inspect_frontier(&work, &session, &source);
            let result = json!({"synthesis":"Guarded source claim."});
            seal_frontier(&work, &session, &source, &result);
            let mut mutation = MutationPlan::default();
            work.plan_publication(&mut mutation, root.path(), &result)
                .unwrap();
            session.apply(mutation).unwrap();
            if corrupt {
                let path = output_path(&work.plan.id, &work.plan.parts[0].id).unwrap();
                std::fs::write(root.path().join(path), "{}").unwrap();
                assert!(prune_published(root.path(), None, i64::MAX).is_err());
            } else {
                let report = prune_published(root.path(), Some(&session), i64::MAX).unwrap();
                assert_eq!(report.removed, 1);
                assert!(
                    !root
                        .path()
                        .join(work_path(&work.plan.id, "plan.json").unwrap())
                        .exists()
                );
            }
        }
    }
    #[test]
    fn frontier_authority_transition_refuses_conflicting_seals_and_late_publication() {
        for changed in ["dual", "publication"] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (work, source) = frontier_fixture(&session);
            inspect_frontier(&work, &session, &source);
            let result = json!({"synthesis":"Guarded source claim."});
            seal_frontier(&work, &session, &source, &result);
            finish(&work, &session, &source);
            if changed == "dual" {
                let seal = Seal {
                    work_id: work.plan.id.clone(),
                    root_node: work.progress(root.path(), &source).unwrap().root_node,
                    root_output_revision: "a".repeat(64),
                    final_result_revision: revision(&result).unwrap(),
                };
                std::fs::write(
                    root.path()
                        .join(work_path(&work.plan.id, "seal.json").unwrap()),
                    encoded(&seal).unwrap(),
                )
                .unwrap();
                assert!(
                    work.capture_completion(root.path(), &source)
                        .unwrap()
                        .plan_seal(&work, &mut MutationPlan::default(), root.path(), &result)
                        .is_err()
                );
            } else {
                let mut mutation = MutationPlan::default();
                work.capture_completion(root.path(), &source)
                    .unwrap()
                    .plan_seal(&work, &mut mutation, root.path(), &result)
                    .unwrap();
                let mut publication = MutationPlan::default();
                work.plan_publication(&mut publication, root.path(), &result)
                    .unwrap();
                session.apply(publication).unwrap();
                assert!(session.apply(mutation).is_err());
                assert!(
                    root.path()
                        .join(work_path(&work.plan.id, "frontier-seal.json").unwrap())
                        .exists()
                );
            }
        }
    }

    #[test]
    fn published_frontier_requires_the_same_result_and_observation_proof() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, source) = frontier_fixture(&session);
        inspect_frontier(&work, &session, &source);
        let result = json!({"synthesis":"Guarded source claim."});
        seal_frontier(&work, &session, &source, &result);
        let mut publication = MutationPlan::default();
        work.plan_publication(&mut publication, root.path(), &result)
            .unwrap();
        session.apply(publication).unwrap();
        let snapshot = || {
            walkdir::WalkDir::new(root.path().join(work_path(&work.plan.id, "").unwrap()))
                .into_iter()
                .map(Result::unwrap)
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| {
                    (
                        entry.path().to_owned(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        let before = snapshot();
        seal_frontier(&work, &session, &source, &result);
        assert_eq!(snapshot(), before);
        let changed = json!({"synthesis":"A different published claim."});
        assert!(
            work.capture_frontier(root.path(), &source)
                .unwrap()
                .into_completion()
                .unwrap()
                .plan_seal(&work, &mut MutationPlan::default(), root.path(), &changed)
                .is_err()
        );
        assert_eq!(snapshot(), before);
        let part = &work.plan.parts[0];
        let mut corrected = draft(&work, root.path(), &part.id, &source);
        corrected.summary = "Corrected source attribution.".into();
        assert!(work.record(&session, corrected.clone(), &source).is_err());
        assert_eq!(snapshot(), before);
        let stored = StoredOutput::build(corrected, &[], work.plan.max_result_bytes, None).unwrap();
        std::fs::write(
            root.path()
                .join(output_path(&work.plan.id, &part.id).unwrap()),
            encoded(&stored).unwrap(),
        )
        .unwrap();
        let before = snapshot();
        assert!(
            work.capture_frontier(root.path(), &source)
                .unwrap()
                .into_completion()
                .unwrap()
                .plan_seal(&work, &mut MutationPlan::default(), root.path(), &result)
                .is_err()
        );
        assert_eq!(snapshot(), before);
    }

    #[test]
    fn published_frontier_refuses_new_native_nodes_and_keeps_independent_work_recordable() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, source) = frontier_fixture(&session);
        inspect_frontier(&work, &session, &source);
        let result = json!({"synthesis":"Published complete frontier."});
        seal_frontier(&work, &session, &source, &result);
        let mut publication = MutationPlan::default();
        work.plan_publication(&mut publication, root.path(), &result)
            .unwrap();
        session.apply(publication).unwrap();
        let node = work.progress(root.path(), &source).unwrap().ready[0].clone();
        let request = work.input(root.path(), &node, &source).unwrap();
        let candidate = |work: &Work, node: &str, source: &[SemanticResource]| {
            let output = draft(work, root.path(), node, source);
            ObservationCandidate {
                response_json_bytes: encoded(&output).unwrap().len(),
                response_revision: revision(&output).unwrap(),
                output,
                text_violation: None,
            }
        };
        assert!(
            work.plan_native_observation(
                root.path(),
                &source,
                &request,
                &"c".repeat(64),
                candidate(&work, &node, &source)
            )
            .is_err()
        );
        assert!(
            !root
                .path()
                .join(output_path(&work.plan.id, &node).unwrap())
                .exists()
        );
        work.guard_completion(&mut MutationPlan::default(), root.path(), &source, &result)
            .unwrap();
        let independent = Work::create(
            &session,
            &source,
            "independent",
            context("independent"),
            limits(),
        )
        .unwrap();
        let node = &independent.plan.parts[0].id;
        let request = independent.input(root.path(), node, &source).unwrap();
        let ObservationRecordPlan::Accepted(mutation) = independent
            .plan_native_observation(
                root.path(),
                &source,
                &request,
                &"c".repeat(64),
                candidate(&independent, node, &source),
            )
            .unwrap()
        else {
            panic!("independent valid observation must remain recordable");
        };
        session.apply(mutation).unwrap();
        assert_eq!(
            independent
                .progress(root.path(), &source)
                .unwrap()
                .completed,
            1
        );
    }

    #[test]
    fn oversized_frontiers_keep_normal_reduction_and_exclude_source_only_work() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = evidence_pages(4, 1000);
        let context = json!({"subject":{"kind":"queue","task_id":"task","cache_hash":"hash","target":"wiki/concepts/test.md","target_revision":"target"},"purpose":{"task_kind":"synthesize-concept"}});
        let work = Work::create(
            &session,
            &source,
            "subject",
            context,
            WorkLimits {
                max_input_bytes: 5000,
                max_result_bytes: 1500,
            },
        )
        .unwrap();
        for part in &work.plan.parts {
            let mut output = draft(&work, root.path(), &part.id, &source);
            output.summary = "Exact assigned observation. ".repeat(20);
            work.record(&session, output, &source).unwrap();
        }
        let capacity = work.capture_frontier(root.path(), &source).unwrap();
        match capacity {
            FrontierCapture::Unavailable(
                FrontierUnavailable::ObservationsCapacity {
                    actual_bytes,
                    max_bytes,
                }
                | FrontierUnavailable::InputCapacity {
                    actual_bytes,
                    max_bytes,
                },
            ) => {
                assert!(actual_bytes > max_bytes);
                assert_eq!(max_bytes, work.max_input_bytes);
            }
            _ => panic!("the complete frontier must retain its actual capacity refusal"),
        }
        assert!(
            !work
                .progress(root.path(), &source)
                .unwrap()
                .ready
                .is_empty()
        );
        let mut unsupported = work.clone();
        unsupported.context["purpose"]["task_kind"] = json!("extract-concepts");
        unsupported.context["purpose"]["extraction_scope"] =
            json!({"policy":"source-proposals-v1"});
        assert!(matches!(
            unsupported.capture_frontier(root.path(), &source).unwrap(),
            FrontierCapture::Unavailable(FrontierUnavailable::UnsupportedPurpose)
        ));
    }
    #[test]
    fn frontier_authority_replacement_uses_one_prior_final_read() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (work, source) = frontier_fixture(&session);
        inspect_frontier(&work, &session, &source);
        let original = json!({"synthesis":"Original guarded source claim."});
        seal_frontier(&work, &session, &source, &original);
        finish(&work, &session, &source);
        let next = json!({"synthesis":"A newly generated complete root result."});
        let mut mutation = MutationPlan::default();
        let before = work
            .capture_completion(root.path(), &source)
            .unwrap()
            .plan_seal(&work, &mut mutation, root.path(), &next)
            .unwrap();
        assert_eq!(
            before.as_deref(),
            Some(encoded(&original).unwrap().as_str())
        );
        let path = work_path(&work.plan.id, "final.json").unwrap();
        std::fs::write(
            root.path().join(&path),
            encoded(&json!({"synthesis":"External changed final result."})).unwrap(),
        )
        .unwrap();
        mutation
            .publish_expected(root.path(), path, before, encoded(&next).unwrap())
            .unwrap();
        assert!(session.apply(mutation).is_err());
        assert!(
            root.path()
                .join(work_path(&work.plan.id, "frontier-seal.json").unwrap())
                .exists()
        );
    }
}
