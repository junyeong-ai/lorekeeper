//! Compaction requests. A node whose complete answer exceeded what its observation may take is
//! asked once more for the same input within that allowance, told what the earlier answer
//! measured. Its consumer decides the allowance: the Work's result bound for an answer the run
//! refused for its size, or the room a bounded finalizer leaves for the root observation it
//! could not take.
//!
//! A refusal for size is itself the request to compact: its capacity rejection names the input,
//! the allowance and what the answer measured. The refused answer, when it was a complete
//! observation that would record but for its size, is the draft the compaction request presents
//! to condense in place of the input it answered, since a worker shortens its own text far more
//! reliably than it regenerates a shorter one; it is stored here with its compaction while the
//! request that presents it fits the input bound. A condensation refused for its size that still
//! shrank becomes the next draft, up to [`MAX_CONDENSATIONS`]. A compaction a refusal asks without a draft
//! is stored once an answer to it is held, so the held request stays the one asked. A root a
//! finalizer could not take stores the compaction that replaces its recorded observation, which
//! stays its node's record and is that compaction's draft.
use super::*;

const SCHEMA: &str = "inspection-compactions-v1";

/// The most condensation requests one node input is asked. Each presents the latest answer
/// refused for its size, so a node is asked again only while its answers shrink.
pub(in crate::commands) const MAX_CONDENSATIONS: u32 = 3;

pub(super) fn path(work: &Work) -> miette::Result<PathBuf> {
    work_path(&work.plan.id, "inspection-compactions.json")
}

/// The next answer to node input `input_revision` must be at least `excess_bytes` shorter than
/// an earlier complete answer that measured `previous_reply_bytes`, both in the unit that
/// measured it. `replaces` names the recorded observation a finalizer could not take, which no
/// longer answers the node; that finalizer embeds the whole observation, inherited questions
/// included, so its replacement must fit `max_observation_bytes` whole. An answer the run
/// refused was never recorded, so it replaces none, and the Work's result bound is its limit.
/// `draft` is that earlier answer, which the request presents to condense; a replacement stores
/// none, since its draft is the observation it replaces. `condensations` counts the
/// condensation requests whose refused answers led to `draft`: none for a draft an answer to
/// the uncondensed input left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compaction {
    pub input_revision: String,
    pub previous_reply_bytes: usize,
    pub excess_bytes: usize,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub replaces: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub draft: Option<WorkOutput>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub condensations: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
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
            draft: None,
            condensations: 0,
        }
    }

    /// The compaction presenting `answer`, refused for its size at `capacity`, as the draft of
    /// node input `input_revision`, which `stored` asked under. An answer to a request without a
    /// draft is the first; an answer to a condensation is the next while it is a shorter
    /// observation than the draft it condensed and [`MAX_CONDENSATIONS`] allows another request.
    /// The refusals measure what their consumers take, which differs between them, so the drafts
    /// themselves are compared. A replacement keeps its root's bound and condenses no refused
    /// answer.
    pub(super) fn next_draft(
        stored: Option<&Self>,
        input_revision: &str,
        capacity: &OutputCapacity,
        answer: WorkOutput,
    ) -> miette::Result<Option<Self>> {
        let condensations = match stored {
            Some(stored) if stored.replaces.is_some() => return Ok(None),
            Some(Self {
                draft: Some(previous),
                condensations,
                ..
            }) => {
                let next = condensations + 1;
                if next >= MAX_CONDENSATIONS
                    || observation_bytes(&answer)? >= observation_bytes(previous)?
                {
                    return Ok(None);
                }
                next
            }
            _ => 0,
        };
        Ok(Some(Self {
            draft: Some(answer),
            condensations,
            ..Self::from_capacity(input_revision, capacity)
        }))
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
            draft: compaction
                .get("draft")
                .map(|draft| serde_json::from_value(draft.clone()))
                .transpose()
                .map_err(|_| fail("invalid compaction draft"))?,
            condensations: 0,
        }))
    }

    /// The whole-observation bytes the answer replacing a recorded observation may take.
    pub(super) fn max_observation_bytes(&self) -> Option<usize> {
        self.replaces
            .as_ref()
            .map(|_| self.previous_reply_bytes - self.excess_bytes)
    }

    /// What the node's request carries: the measured answer, how much shorter the next one
    /// must be, the whole-observation bound of one that replaces a recorded observation, and
    /// the `draft` it presents to condense.
    pub(super) fn request(&self, draft: Option<&WorkOutput>) -> Value {
        let mut request = json!({
            "previous_reply_bytes": self.previous_reply_bytes,
            "excess_bytes": self.excess_bytes,
        });
        if let Some(bytes) = self.max_observation_bytes() {
            request["max_observation_bytes"] = bytes.into();
        }
        if let Some(output) = draft {
            request["draft"] = json!(output);
        }
        request
    }

    /// What any compaction must hold, whatever its Work.
    fn validate_shape(&self) -> miette::Result<()> {
        require_id(&self.input_revision)?;
        if let Some(output) = &self.replaces {
            require_id(output)?;
        }
        if self.excess_bytes == 0
            || self.excess_bytes >= self.previous_reply_bytes
            || self.replaces.is_some() && self.draft.is_some()
            || self.condensations >= MAX_CONDENSATIONS
            || self.condensations > 0 && self.draft.is_none()
        {
            return Err(fail("invalid inspection compaction request"));
        }
        Ok(())
    }

    /// What a compaction of `node` in `work`, whose tree is `nodes`, must hold: its draft
    /// answers that node's input, and only the root's observation feeds a finalizer.
    fn validate(&self, work: &Work, nodes: &[Node], node: &str) -> miette::Result<()> {
        self.validate_shape()?;
        if self.draft.as_ref().is_some_and(|draft| {
            draft.work_id != work.plan.id
                || draft.node_id != node
                || draft.input_revision != self.input_revision
        }) || !nodes.iter().any(|candidate| candidate.id == node)
            || self.replaces.is_some() && nodes.last().is_none_or(|root| root.id != node)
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

/// A node holds at most one compaction: bounded identities and counts, and a draft no larger
/// than one request.
fn storage_bound(work: &Work, nodes: &[Node]) -> usize {
    nodes
        .len()
        .saturating_add(1)
        .saturating_mul(work.max_input_bytes.saturating_add(1024))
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
        if raw.len() > storage_bound(work, nodes) {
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
        if raw.len() > storage_bound(work, nodes) {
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
    fn a_refused_answer_is_the_draft_its_compaction_presents() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let request = loop {
            let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
            let request = request.unwrap();
            if request["kind"] == "reduce" {
                break request;
            }
            let id = request["node_id"].as_str().unwrap();
            work.record(&session, draft(&work, root.path(), id, &source), &source)
                .unwrap();
        };
        let node = request["node_id"].as_str().unwrap().to_owned();
        let answer = |summary: &str| WorkOutput {
            summary: summary.into(),
            ..draft(&work, root.path(), &node, &source)
        };
        let max_bytes = work.plan.max_result_bytes;
        let refuse = |request: &Value, actual_bytes, answer: Option<WorkOutput>| {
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
                    answer,
                )
                .unwrap()
                .0;
            session.apply(plan).unwrap();
        };
        let next = || {
            let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
            request.unwrap()
        };
        let held = |request: &Value| {
            work.load_inspection_hold(root.path(), request, "contract")
                .unwrap()
                .is_some()
        };

        // A refused answer that would not record, like a refusal earlier releases recorded
        // without one, asks once more without a draft; the answer that refuses records the
        // draft the next request condenses.
        refuse(&request, max_bytes + 300, Some(answer(" ")));
        let feedback = next();
        assert_eq!(
            feedback["compaction"],
            json!({"previous_reply_bytes": max_bytes + 300, "excess_bytes": 300})
        );
        assert!(!held(&feedback));
        let refused = answer("A first answer the run refused for its size.");
        refuse(&feedback, max_bytes + 200, Some(refused.clone()));
        let condense = next();
        assert_eq!(
            condense["compaction"],
            json!({"previous_reply_bytes": max_bytes + 200, "excess_bytes": 200,
                "draft": refused})
        );
        assert_eq!(condense["input_revision"], request["input_revision"]);
        assert!(!held(&condense));

        // A condensation still over the bound that shrank is the draft of the next one, guarded
        // by the stored compaction that asked it.
        let refusal = |request: &Value, actual_bytes, summary: &str| {
            work.plan_inspection_capacity(
                root.path(),
                &source,
                request,
                "contract",
                OutputCapacity {
                    actual_bytes,
                    max_bytes,
                },
                Some(answer(summary)),
            )
            .unwrap()
            .0
        };
        let compactions = root.path().join(path(&work).unwrap());
        let stored = std::fs::read(&compactions).unwrap();
        let stale = refusal(&condense, max_bytes + 10, "A shorter answer.");
        let mut changed: Value = serde_json::from_slice(&stored).unwrap();
        changed["nodes"][node.as_str()]["excess_bytes"] = json!(201);
        std::fs::write(&compactions, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(session.apply(stale).is_err());
        std::fs::write(&compactions, &stored).unwrap();
        session
            .apply(refusal(&condense, max_bytes + 10, "A shorter answer."))
            .unwrap();
        let again = next();
        assert_eq!(
            again["compaction"],
            json!({"previous_reply_bytes": max_bytes + 10, "excess_bytes": 10,
                "draft": answer("A shorter answer.")})
        );
        assert!(!held(&again));

        // One that did not shrink holds the request that asked it.
        session
            .apply(refusal(&again, max_bytes + 10, "An unchanged answer."))
            .unwrap();
        assert_eq!(next(), again);
        assert!(held(&again));
    }

    /// Each condensation presents the latest refused answer while they shrink, and the last
    /// one the bound allows holds when refused.
    #[test]
    fn condensations_that_shrink_continue_until_their_bound() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let next = || {
            let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
            request.unwrap()
        };
        let first = next();
        let node = first["node_id"].as_str().unwrap().to_owned();
        let max_bytes = work.plan.max_result_bytes;
        let refuse = |request: &Value, summary: usize, excess: usize| {
            let answer = WorkOutput {
                summary: "x".repeat(summary),
                ..draft(&work, root.path(), &node, &source)
            };
            session
                .apply(
                    work.plan_inspection_capacity(
                        root.path(),
                        &source,
                        request,
                        "contract",
                        OutputCapacity {
                            actual_bytes: max_bytes + excess,
                            max_bytes,
                        },
                        Some(answer),
                    )
                    .unwrap()
                    .0,
                )
                .unwrap();
            next()
        };
        let first = refuse(&first, 400, 400);
        // A refusal can measure what another consumer takes and report more bytes for a shorter
        // draft: the drafts decide.
        let second = refuse(&first, 300, 500);
        assert_eq!(second["compaction"]["excess_bytes"], 500);
        let last = refuse(&second, 200, 200);
        assert_eq!(last["compaction"]["excess_bytes"], 200);
        assert_eq!(
            [&first, &second, &last]
                .iter()
                .filter(|request| request["compaction"].get("draft").is_some())
                .count(),
            MAX_CONDENSATIONS as usize
        );
        assert_eq!(refuse(&last, 100, 100), last);
        assert!(
            work.load_inspection_hold(root.path(), &last, "contract")
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replacement_presents_the_observation_it_replaces_and_bounds_every_record() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let limits = WorkLimits {
            max_input_bytes: 30_000,
            ..limits()
        };
        let work = Work::create(&session, &source, "subject", context("subject"), limits).unwrap();
        let mut answered = None;
        while let (_, Some(request)) = work.prepare_inspection(root.path(), &source).unwrap() {
            let output = draft(
                &work,
                root.path(),
                request["node_id"].as_str().unwrap(),
                &source,
            );
            work.record(&session, output.clone(), &source).unwrap();
            answered = Some(output);
        }
        let answered = answered.unwrap();
        let node = answered.node_id.clone();
        let excess = 4;
        let plan = work
            .plan_root_compaction(root.path(), &source, 30_000 + excess, 30_000)
            .unwrap()
            .unwrap();
        session.apply(plan).unwrap();
        let request = work.input(root.path(), &node, &source).unwrap();
        assert_eq!(request["compaction"]["draft"], json!(answered));

        // An answer to it refused for its size leaves the replacement, its bound and its draft.
        let compactions = root.path().join(path(&work).unwrap());
        let stored = std::fs::read(&compactions).unwrap();
        let previous = observation_bytes(&answered).unwrap();
        let refusal = work
            .plan_inspection_capacity(
                root.path(),
                &source,
                &request,
                "contract",
                OutputCapacity {
                    actual_bytes: previous,
                    max_bytes: previous - excess,
                },
                Some(WorkOutput {
                    summary: "A longer answer than the room left.".into(),
                    ..answered.clone()
                }),
            )
            .unwrap()
            .0;
        session.apply(refusal).unwrap();
        assert_eq!(std::fs::read(&compactions).unwrap(), stored);
        assert_eq!(work.input(root.path(), &node, &source).unwrap(), request);

        let mut compact = answered.clone();
        compact.summary = "Read.".into();
        session
            .apply(work.plan_observation(&session, compact, &source).unwrap())
            .unwrap();
        let Err(refused) = work.plan_observation(&session, answered, &source) else {
            panic!("the observation a replacement replaced answers its node again");
        };
        assert!(
            refused.downcast_ref::<OutputCapacity>().is_some(),
            "{refused}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replacement_drafts_only_the_input_it_replaced() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let limits = WorkLimits {
            max_input_bytes: 6000,
            ..limits()
        };
        let work = Work::create(&session, &source, "subject", context("subject"), limits).unwrap();
        let mut recorded = Vec::new();
        while let (_, Some(request)) = work.prepare_inspection(root.path(), &source).unwrap() {
            let output = draft(
                &work,
                root.path(),
                request["node_id"].as_str().unwrap(),
                &source,
            );
            work.record(&session, output.clone(), &source).unwrap();
            recorded.push(output);
        }
        let node = recorded.last().unwrap().node_id.clone();
        assert_eq!(
            work.input(root.path(), &node, &source).unwrap()["kind"],
            "reduce"
        );
        let plan = work
            .plan_root_compaction(root.path(), &source, 6004, 6000)
            .unwrap()
            .unwrap();
        session.apply(plan).unwrap();
        assert!(
            work.input(root.path(), &node, &source).unwrap()["compaction"]
                .get("draft")
                .is_some()
        );

        // An amended child changes the root's input: the replaced observation answered the
        // earlier one and drafts nothing for a compaction of this one.
        session
            .apply(
                work.plan_observation(
                    &session,
                    WorkOutput {
                        summary: "The amended child observation.".into(),
                        ..recorded[0].clone()
                    },
                    &source,
                )
                .unwrap(),
            )
            .unwrap();
        let changed = work.input(root.path(), &node, &source).unwrap();
        assert!(changed.get("compaction").is_none());
        let refusal = work
            .plan_inspection_capacity(
                root.path(),
                &source,
                &changed,
                "contract",
                OutputCapacity {
                    actual_bytes: work.plan.max_result_bytes + 1,
                    max_bytes: work.plan.max_result_bytes,
                },
                None,
            )
            .unwrap()
            .0;
        session.apply(refusal).unwrap();
        let asked = work.input(root.path(), &node, &source).unwrap();
        assert_eq!(asked["input_revision"], changed["input_revision"]);
        assert!(asked["compaction"].get("draft").is_none(), "{asked}");
    }

    #[test]
    fn a_draft_is_condensed_without_the_input_it_answered() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let bound = 6000;
        let limits = WorkLimits {
            max_input_bytes: bound,
            ..limits()
        };
        let work = Work::create(&session, &source, "subject", context("subject"), limits).unwrap();
        let (_, request) = work.prepare_inspection(root.path(), &source).unwrap();
        let request = request.unwrap();
        assert_eq!(request["kind"], "inspect");
        let node = request["node_id"].as_str().unwrap().to_owned();
        let range: SemanticRange =
            serde_json::from_value(request["input"]["ranges"][0]["range"].clone()).unwrap();
        let answer = |summary: String| WorkOutput {
            summary,
            findings: vec![WorkFinding {
                statement: "The source states a claim.".into(),
                scope: None,
                effective_time: None,
                attribution: None,
                evidence: vec![range.clone()],
            }],
            ..draft(&work, root.path(), &node, &source)
        };
        let refuse = |request: &Value, answer: WorkOutput| {
            let plan = work
                .plan_inspection_capacity(
                    root.path(),
                    &source,
                    request,
                    "contract",
                    OutputCapacity {
                        actual_bytes: work.plan.max_result_bytes + 1,
                        max_bytes: work.plan.max_result_bytes,
                    },
                    Some(answer),
                )
                .unwrap()
                .0;
            session.apply(plan).unwrap();
        };
        let next = || work.input(root.path(), &node, &source).unwrap();

        // A draft whose condensation alone exceeds the bound is not kept: the measurement asks.
        refuse(&request, answer("x".repeat(bound)));
        let measured = next();
        assert!(measured["compaction"].get("draft").is_none(), "{measured}");

        // Its refused answer is the draft beside an input near the bound, which the request the
        // worker reads leaves out.
        let refused = answer("A refused answer. ".repeat(bound / 54));
        refuse(&measured, refused.clone());
        let condense = next();
        assert_eq!(condense["compaction"]["draft"], json!(refused));
        assert!(encoded(&condense).unwrap().len() > bound);
        let read = super::super::presentation::worker_request(&condense);
        assert!(read.get("input").is_none(), "{read}");
        assert_eq!(read["compaction"]["draft"], json!(refused));
        assert!(encoded(&read).unwrap().len() <= bound);
        let native = super::super::presentation::native_request(&condense).unwrap();
        assert!(native.get("input").is_none(), "{native}");
        assert_eq!(native["draft"]["summary"], refused.summary);
        assert!(serde_json::to_vec(&native).unwrap().len() <= bound);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_whose_inherited_questions_exceed_the_result_bound_is_replaced_within_the_room_left() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let limits = WorkLimits {
            max_input_bytes: 6000,
            max_result_bytes: 700,
        };
        let work = Work::create(&session, &source, "subject", context("subject"), limits).unwrap();
        let mut answered = None;
        while let (_, Some(request)) = work.prepare_inspection(root.path(), &source).unwrap() {
            let id = request["node_id"].as_str().unwrap().to_owned();
            let mut output = draft(&work, root.path(), &id, &source);
            if let Some(part) = work.plan.parts.iter().find(|part| part.id == id) {
                output.source_questions.push(WorkQuestion {
                    id: format!("{id}:source:0"),
                    question: "The source does not establish the scope it applies to. ".repeat(3),
                    evidence: vec![part.ranges[0].clone()],
                });
            }
            work.record(&session, output.clone(), &source).unwrap();
            answered = Some(output);
        }
        let answered = answered.unwrap();
        let previous = observation_bytes(&answered).unwrap();
        assert!(previous > work.plan.max_result_bytes);

        // The finalizer's room counts the inherited questions the result bound does not.
        let excess = 4;
        let plan = work
            .plan_root_compaction(root.path(), &source, 6000 + excess, 6000)
            .unwrap()
            .unwrap();
        session.apply(plan).unwrap();
        let request = work.input(root.path(), &answered.node_id, &source).unwrap();
        assert_eq!(
            request["compaction"]["max_observation_bytes"],
            previous - excess
        );
        // An answer over that room is refused under it, though it exceeds the result bound.
        let _refused = work
            .plan_inspection_capacity(
                root.path(),
                &source,
                &request,
                "contract",
                OutputCapacity {
                    actual_bytes: previous,
                    max_bytes: previous - excess,
                },
                None,
            )
            .unwrap();
        let compact = WorkOutput {
            summary: "Read.".into(),
            ..answered
        };
        session
            .apply(work.plan_observation(&session, compact, &source).unwrap())
            .unwrap();
        assert!(work.progress(root.path(), &source).unwrap().complete);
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
                    rejudgments: 0,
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

        // A replacement's draft is the observation it replaces, never a stored copy of it.
        let compactions = root.path().join(path(&work).unwrap());
        let stored = std::fs::read(&compactions).unwrap();
        let mut corrupt: Value = serde_json::from_slice(&stored).unwrap();
        assert!(corrupt["nodes"][node.as_str()].get("draft").is_none());
        corrupt["nodes"][node.as_str()]["draft"] = json!(answered);
        std::fs::write(&compactions, serde_json::to_vec(&corrupt).unwrap()).unwrap();
        assert!(work.input(root.path(), &node, &source).is_err());
        std::fs::write(&compactions, &stored).unwrap();
        let previous = observation_bytes(&answered).unwrap();
        assert_eq!(
            request["compaction"],
            json!({"previous_reply_bytes": previous, "excess_bytes": excess,
                "max_observation_bytes": previous - excess, "draft": answered})
        );

        // The settled timeout of the replaced answer is no probe; one of the compaction request
        // stays a probe candidate beside the observation it replaces, as long as the compaction
        // that asked it stands.
        assert_eq!(probes(), 0);
        let failed = || {
            work.plan_inspection_attempt(root.path(), &source, &request, "contract", timeout())
                .unwrap()
                .0
        };
        let stale = failed();
        let mut changed: Value = serde_json::from_slice(&stored).unwrap();
        changed["nodes"][node.as_str()]["excess_bytes"] = json!(excess + 1);
        std::fs::write(&compactions, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(session.apply(stale).is_err());
        std::fs::write(&compactions, &stored).unwrap();
        session.apply(failed()).unwrap();
        assert_eq!(probes(), 1);

        // A refused answer to the replacement neither replaces its draft nor drops the root's
        // bound.
        let refusal = work
            .plan_inspection_capacity(
                root.path(),
                &source,
                &request,
                "contract",
                OutputCapacity {
                    actual_bytes: previous,
                    max_bytes: previous - excess,
                },
                Some(WorkOutput {
                    summary: "A shorter answer.".into(),
                    ..answered.clone()
                }),
            )
            .unwrap()
            .0;
        session.apply(refusal).unwrap();
        assert_eq!(std::fs::read(&compactions).unwrap(), stored);
        assert_eq!(work.input(root.path(), &node, &source).unwrap(), request);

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
