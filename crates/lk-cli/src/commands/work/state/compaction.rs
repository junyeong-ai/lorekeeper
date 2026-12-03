//! Compaction requests. A node whose complete answer exceeded what its observation may take is
//! asked once more for the same input within that allowance, told what the earlier answer
//! measured. Its consumer decides the allowance: the Work's result bound for an answer the run
//! refused for its size, or the room a bounded finalizer leaves for the root observation it
//! could not take.
//!
//! A refusal for size is itself the request to compact: its capacity rejection names the input,
//! the allowance and what the answer measured. The compaction is stored here once an answer to
//! it is held, so the held request stays the one asked, and for a root a finalizer could not
//! take, which no refusal names.
use super::*;

const SCHEMA: &str = "inspection-compactions-v1";

pub(super) fn path(work: &Work) -> miette::Result<PathBuf> {
    work_path(&work.plan.id, "inspection-compactions.json")
}

/// The next answer to node input `input_revision` must be at least `excess_bytes` shorter than
/// an earlier complete answer that measured `previous_reply_bytes`, both in the unit that
/// measured it. `replaces` names the recorded observation a finalizer could not take, which no
/// longer answers the node; that finalizer embeds the whole observation, inherited questions
/// included, so its replacement must fit `max_observation_bytes` whole. An answer the run
/// refused was never recorded, so it replaces none, and the Work's result bound is its limit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compaction {
    pub input_revision: String,
    pub previous_reply_bytes: usize,
    pub excess_bytes: usize,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "replaced_output"
    )]
    pub replaces: Option<String>,
}

fn replaced_output<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// One stored compaction, read only from its object form.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
struct StoredCompaction(Compaction);

impl<'de> Deserialize<'de> for StoredCompaction {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> serde::de::Visitor<'de> for Fields {
            type Value = StoredCompaction;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a compaction object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                Compaction::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(StoredCompaction)
            }
        }
        deserializer.deserialize_map(Fields)
    }
}

/// The bytes `output` takes whole, as its finalizer embeds it: its own and its inherited
/// questions included, with the stored line ending.
pub(super) fn observation_bytes(output: &WorkOutput) -> miette::Result<usize> {
    Ok(encoded(output)?.len() + 1)
}

/// `request` without the compaction it was asked under: its canonical input.
pub(super) fn without_compaction(request: &Value) -> Value {
    let mut request = request.clone();
    if let Some(object) = request.as_object_mut() {
        object.remove("compaction");
    }
    request
}

impl Compaction {
    /// The compaction a refusal of an answer to input `input_revision` for its size asks.
    pub(super) fn from_capacity(input_revision: &str, capacity: &OutputCapacity) -> Self {
        Self {
            input_revision: input_revision.into(),
            previous_reply_bytes: capacity.actual_bytes,
            excess_bytes: capacity.actual_bytes.saturating_sub(capacity.max_bytes),
            replaces: None,
        }
    }

    /// The compaction `request` asks under, if it is a compaction request.
    pub(super) fn from_request(request: &Value) -> miette::Result<Option<Self>> {
        let Some(compaction) = request.get("compaction") else {
            return Ok(None);
        };
        let bytes = |field: &str| {
            compaction[field]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| fail("invalid compaction request"))
        };
        Ok(Some(Self {
            input_revision: request["input_revision"]
                .as_str()
                .ok_or_else(|| fail("compaction request has no input revision"))?
                .into(),
            previous_reply_bytes: bytes("previous_reply_bytes")?,
            excess_bytes: bytes("excess_bytes")?,
            replaces: None,
        }))
    }

    /// The whole-observation bytes the answer replacing a recorded observation may take.
    pub(super) fn max_observation_bytes(&self) -> Option<usize> {
        self.replaces
            .as_ref()
            .map(|_| self.previous_reply_bytes - self.excess_bytes)
    }

    /// What the node's request carries: the measured answer, how much shorter the next one
    /// must be, and the whole-observation bound of one that replaces a recorded observation.
    pub(super) fn request(&self) -> Value {
        let mut request = json!({
            "previous_reply_bytes": self.previous_reply_bytes,
            "excess_bytes": self.excess_bytes,
        });
        if let Some(bytes) = self.max_observation_bytes() {
            request["max_observation_bytes"] = bytes.into();
        }
        request
    }

    /// What any compaction must hold, whatever its Work.
    fn validate_shape(&self) -> miette::Result<()> {
        require_id(&self.input_revision)?;
        if let Some(output) = &self.replaces {
            require_id(output)?;
        }
        if self.excess_bytes == 0 || self.excess_bytes >= self.previous_reply_bytes {
            return Err(fail("invalid inspection compaction request"));
        }
        Ok(())
    }

    /// What a compaction of `node` in `work`, whose tree is `nodes`, must hold: only the root's
    /// observation feeds a finalizer, and a replacement fits the result bound.
    fn validate(&self, work: &Work, nodes: &[Node], node: &str) -> miette::Result<()> {
        self.validate_shape()?;
        if !nodes.iter().any(|candidate| candidate.id == node)
            || self.replaces.is_some() && nodes.last().is_none_or(|root| root.id != node)
            || self
                .max_observation_bytes()
                .is_some_and(|bytes| bytes > work.plan.max_result_bytes)
        {
            return Err(fail("invalid inspection compaction request"));
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compactions {
    schema: String,
    work_id: String,
    #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
    nodes: BTreeMap<String, StoredCompaction>,
}

/// A node holds at most one compaction of bounded identities and counts.
fn storage_bound(nodes: &[Node]) -> usize {
    nodes.len().saturating_add(1).saturating_mul(1024)
}

/// The recorded observation each stored compaction of Work `work_id` replaces, by node, for a
/// probe scan that loads no Work.
#[cfg(unix)]
pub(super) fn replaced_outputs(
    root: &Path,
    work_id: &str,
) -> miette::Result<BTreeMap<String, String>> {
    let Some(raw) = read_optional(root, &work_path(work_id, "inspection-compactions.json")?)?
    else {
        return Ok(BTreeMap::new());
    };
    Ok(Compactions::decode(&raw, work_id)?
        .nodes
        .into_iter()
        .filter_map(|(node, StoredCompaction(compaction))| {
            compaction.replaces.map(|output| (node, output))
        })
        .collect())
}

impl Compactions {
    fn decode(raw: &str, work_id: &str) -> miette::Result<Self> {
        let stored: Self = super::super::receipt::decode(raw).map_err(fail)?;
        if stored.schema != SCHEMA || stored.work_id != work_id || stored.nodes.is_empty() {
            return Err(fail("invalid inspection compaction identity or schema"));
        }
        for StoredCompaction(compaction) in stored.nodes.values() {
            compaction.validate_shape()?;
        }
        Ok(stored)
    }

    /// The Work's stored compaction requests and their bytes, empty when it holds none.
    pub(super) fn load(
        root: &Path,
        work: &Work,
        nodes: &[Node],
    ) -> miette::Result<(Self, Option<String>)> {
        let Some(raw) = read_optional(root, &path(work)?)? else {
            return Ok((Self::default(), None));
        };
        if raw.len() > storage_bound(nodes) {
            return Err(fail("inspection compactions exceed their storage bound"));
        }
        let stored = Self::decode(&raw, &work.plan.id)?;
        for (node, StoredCompaction(compaction)) in &stored.nodes {
            compaction.validate(work, nodes, node)?;
        }
        Ok((stored, Some(raw)))
    }

    pub(super) fn get(&self, node: &str) -> Option<&Compaction> {
        self.nodes
            .get(node)
            .map(|StoredCompaction(compaction)| compaction)
    }

    /// Publishes `compaction` as `node`'s request, replacing any earlier one, against the bytes
    /// this was loaded from.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_insert(
        mut self,
        work: &Work,
        nodes: &[Node],
        root: &Path,
        before: Option<String>,
        node: &str,
        compaction: Compaction,
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        compaction.validate(work, nodes, node)?;
        self.schema = SCHEMA.into();
        self.work_id.clone_from(&work.plan.id);
        self.nodes.insert(node.into(), StoredCompaction(compaction));
        let raw = encoded(&self)?;
        if raw.len() > storage_bound(nodes) {
            return Err(fail("inspection compactions exceed their storage bound"));
        }
        mutation
            .publish_expected(root, path(work)?, before, raw)
            .map_err(fail)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{context, draft, limits, resources};
    use super::*;

    #[test]
    fn an_answer_refused_for_its_size_is_asked_once_more_compacted_then_held() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
        let request = request.unwrap();
        assert!(request.get("compaction").is_none());
        let max_bytes = work.plan.max_result_bytes;
        let refuse = |request: &Value, actual_bytes| {
            let plan = work
                .plan_inspection_capacity(
                    root.path(),
                    &source,
                    request,
                    "contract",
                    OutputCapacity {
                        actual_bytes,
                        max_bytes,
                    },
                )
                .unwrap();
            session.apply(plan).unwrap();
        };
        refuse(&request, max_bytes + 300);
        let (_, compacted) = work.prepare_inspection(root.path(), &source).unwrap();
        let compacted = compacted.unwrap();
        assert_eq!(compacted["input_revision"], request["input_revision"]);
        assert_eq!(
            compacted["compaction"],
            json!({"previous_reply_bytes": max_bytes + 300, "excess_bytes": 300})
        );
        assert_eq!(
            work.load_inspection_hold(root.path(), &compacted, "contract")
                .unwrap(),
            None
        );

        refuse(&compacted, max_bytes + 10);
        let (_, repeated) = work.prepare_inspection(root.path(), &source).unwrap();
        assert_eq!(repeated.as_ref(), Some(&compacted));
        assert!(
            work.load_inspection_hold(root.path(), &compacted, "contract")
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_root_its_finalizer_cannot_take_is_asked_again_whole_within_the_room_left() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let timeout = || {
            attempts::AttemptUpdate::Failed(InvocationFailure::TimedOut {
                engine: lk_core::execution::AgentEngine::Codex,
                host: Some(HostEnd {
                    profile: "codex".into(),
                    at: jiff::Timestamp::now(),
                    probe_failures: 0,
                }),
            })
        };
        let root_node = work.nodes().unwrap().last().unwrap().id.clone();
        // Each inspection leaves a question its root inherits whole; the root's first request
        // times out before its answer settles it.
        let mut answered = None;
        while let (_, Some(request)) = work.prepare_inspection(root.path(), &source).unwrap() {
            let id = request["node_id"].as_str().unwrap().to_owned();
            if id == root_node {
                let (failed, _) = work
                    .plan_inspection_attempt(root.path(), &source, &request, "contract", timeout())
                    .unwrap();
                session.apply(failed).unwrap();
            }
            let mut output = draft(&work, root.path(), &id, &source);
            if let Some(part) = work.plan.parts.iter().find(|part| part.id == id) {
                output.source_questions.push(WorkQuestion {
                    id: format!("{id}:source:0"),
                    question: "The source does not establish its effective scope.".into(),
                    evidence: vec![part.ranges[0].clone()],
                });
            }
            work.record(&session, output.clone(), &source).unwrap();
            answered = Some(output);
        }
        let answered = answered.unwrap();
        assert!(!answered.source_questions.is_empty());
        assert!(work.progress(root.path(), &source).unwrap().complete);
        let node = answered.node_id.clone();
        assert_eq!(node, root_node);
        let probes = || {
            attempts::pending_holds(root.path())
                .unwrap()
                .into_iter()
                .filter(|hold| {
                    matches!(&hold.identity, crate::commands::work::host::HoldIdentity::Inspection { node_id, .. } if node_id == &node)
                })
                .count()
        };
        let excess = 20;
        let plan = work
            .plan_root_compaction(root.path(), &source, 3000 + excess, 3000)
            .unwrap()
            .unwrap();
        session.apply(plan).unwrap();
        assert!(!work.progress(root.path(), &source).unwrap().complete);
        let request = work.input(root.path(), &node, &source).unwrap();
        let previous = observation_bytes(&answered).unwrap();
        assert_eq!(
            request["compaction"],
            json!({"previous_reply_bytes": previous, "excess_bytes": excess,
                "max_observation_bytes": previous - excess})
        );

        // The settled timeout of the replaced answer is no probe; one of the compaction request
        // stays a probe candidate beside the observation it replaces.
        assert_eq!(probes(), 0);
        let (failed, _) = work
            .plan_inspection_attempt(root.path(), &source, &request, "contract", timeout())
            .unwrap();
        session.apply(failed).unwrap();
        assert_eq!(probes(), 1);

        // The same answer again does not fit: the questions it inherits count.
        let Err(refused) = work.plan_observation(&session, answered.clone(), &source) else {
            panic!("the observation a finalizer could not take answers its node again");
        };
        assert!(
            refused.downcast_ref::<OutputCapacity>().is_some(),
            "{refused}"
        );
        let mut compact = answered;
        compact.summary = "Read.".into();
        session
            .apply(work.plan_observation(&session, compact, &source).unwrap())
            .unwrap();
        assert!(work.progress(root.path(), &source).unwrap().complete);
        assert_eq!(
            work.request_standing(root.path(), &source, &request)
                .unwrap(),
            Standing::Answered,
            "a writer's answer settles the compaction request it answered"
        );
        assert!(
            work.input(root.path(), &node, &source)
                .unwrap()
                .get("compaction")
                .is_none()
        );
        assert_eq!(probes(), 0);
        assert!(
            work.plan_root_compaction(root.path(), &source, 3000 + 100_000, 3000)
                .unwrap()
                .is_none()
        );
    }
}
