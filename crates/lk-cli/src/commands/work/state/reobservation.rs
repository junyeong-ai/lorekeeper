//! Re-observations. A recorded observation that reports processing blockers of its own
//! (`unresolved` items no child handed it) keeps a queue task from using its Work's completion,
//! and is one judgment of its node's input, judged in this store by the plan that records it
//! (`work::rejudgment`). Once that re-judgment comes due its node is asked again: the
//! observation is stored here as the one a new answer replaces, and stays its node's record
//! until that answer is recorded.
use super::*;
use crate::commands::work::rejudgment::Judged;

const SCHEMA: &str = "inspection-reobservations-v1";

pub(super) fn path(work: &Work) -> miette::Result<PathBuf> {
    work_path(&work.plan.id, "inspection-reobservations.json")
}

/// The recorded observation of node input `input_revision` that a new answer replaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reobservation {
    pub input_revision: String,
    pub replaces: String,
}

/// The judgment of a recorded observation of node input `input_revision` that reports processing
/// blockers of its own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Blocker {
    pub input_revision: String,
    pub judged: Judged,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reobservations {
    schema: String,
    work_id: String,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::commands::work::receipt::unique_entries"
    )]
    nodes: BTreeMap<String, Reobservation>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::commands::work::receipt::unique_entries"
    )]
    blockers: BTreeMap<String, Blocker>,
}

impl Reobservations {
    /// The Work's stored re-observations and their bytes, empty when it holds none; a record that
    /// does not decode is a `DamagedHold`.
    pub(super) fn load(
        root: &Path,
        work: &Work,
        nodes: &[Node],
    ) -> miette::Result<(Self, Option<String>)> {
        let path = path(work)?;
        let Some(raw) = read_hold(root, &path)? else {
            return Ok((Self::default(), None));
        };
        let stored = Self::decode(&raw, work, nodes)
            .map_err(|error| crate::commands::work::host::DamagedHold::report(&path, error))?;
        Ok((stored, Some(raw)))
    }

    pub(super) fn decode(raw: &str, work: &Work, nodes: &[Node]) -> miette::Result<Self> {
        let stored: Self = crate::commands::work::receipt::decode(raw).map_err(fail)?;
        if stored.schema != SCHEMA
            || stored.work_id != work.plan.id
            || stored.nodes.is_empty() && stored.blockers.is_empty()
        {
            return Err(fail("invalid inspection re-observation identity or schema"));
        }
        let known = |node: &String| nodes.iter().any(|candidate| &candidate.id == node);
        for (node, reobservation) in &stored.nodes {
            if !known(node) {
                return Err(fail("inspection re-observation names an unknown work node"));
            }
            require_id(&reobservation.input_revision)?;
            require_id(&reobservation.replaces)?;
        }
        for (node, blocker) in &stored.blockers {
            if !known(node) {
                return Err(fail(
                    "inspection blocker judgment names an unknown work node",
                ));
            }
            require_id(&blocker.input_revision)?;
        }
        Ok(stored)
    }

    /// Whether `stored` is the observation a new answer to its node replaces.
    pub(super) fn replaces(&self, node: &str, stored: &StoredOutput) -> bool {
        self.nodes.get(node).is_some_and(|reobservation| {
            reobservation.input_revision == stored.output.input_revision
                && reobservation.replaces == stored.output_revision
        })
    }

    /// Publishes `asked` as observations new answers replace, against the bytes this was loaded
    /// from.
    pub(super) fn plan_insert(
        mut self,
        work: &Work,
        root: &Path,
        before: Option<String>,
        asked: impl IntoIterator<Item = (String, Reobservation)>,
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        self.schema = SCHEMA.into();
        self.work_id.clone_from(&work.plan.id);
        self.nodes.extend(asked);
        mutation
            .publish_expected(root, path(work)?, before, encoded(&self)?)
            .map_err(fail)
    }

    /// Plans what recording `output` as its node's observation leaves of this store, against
    /// the bytes it was loaded from: the node's re-observation settled, and the judgment of the
    /// processing blockers `output` reports beside its `children`'s. That judgment renews the
    /// node's judgment of the same input: the one kept here, or, for an observation that reported
    /// blockers before judgments were kept here, one without its time (the observation re-asked
    /// in its place, or `current`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_observation(
        &self,
        work: &Work,
        root: &Path,
        before: Option<String>,
        output: &WorkOutput,
        current: Option<&WorkOutput>,
        children: &[&WorkOutput],
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        let blocker = if own_blockers(output, children)?.is_empty() {
            None
        } else {
            let prior = match self.blockers.get(&output.node_id) {
                Some(blocker) if blocker.input_revision == output.input_revision => {
                    Some(Some(blocker.judged))
                }
                _ if self
                    .nodes
                    .get(&output.node_id)
                    .is_some_and(|asked| asked.input_revision == output.input_revision) =>
                {
                    Some(None)
                }
                _ => match current {
                    Some(current)
                        if current.input_revision == output.input_revision
                            && !own_blockers(current, children)?.is_empty() =>
                    {
                        Some(None)
                    }
                    _ => None,
                },
            };
            Some(Blocker {
                input_revision: output.input_revision.clone(),
                judged: Judged::recorded(prior),
            })
        };
        self.plan_record(work, root, before, &output.node_id, blocker, mutation)
    }

    /// Plans the store once refinement replaced `node`'s observation with its parts': nothing of
    /// that observation is asked again or judged.
    pub(super) fn plan_replaced(
        &self,
        work: &Work,
        root: &Path,
        before: Option<String>,
        node: &str,
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        self.plan_record(work, root, before, node, None, mutation)
    }

    fn plan_record(
        &self,
        work: &Work,
        root: &Path,
        before: Option<String>,
        node: &str,
        blocker: Option<Blocker>,
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        let mut after = self.clone();
        after.nodes.remove(node);
        match blocker {
            Some(blocker) => after.blockers.insert(node.into(), blocker),
            None => after.blockers.remove(node),
        };
        if &after == self {
            return Ok(());
        }
        let path = path(work)?;
        if after.nodes.is_empty() && after.blockers.is_empty() {
            mutation.remove(
                path,
                before.ok_or_else(|| fail("stored re-observations have no stored bytes"))?,
            );
            return Ok(());
        }
        after.schema = SCHEMA.into();
        after.work_id.clone_from(&work.plan.id);
        mutation
            .publish_expected(root, path, before, encoded(&after)?)
            .map_err(fail)
    }
}

/// The processing blockers `output` reports that none of `children` handed it, by id.
fn own_blockers<'a>(
    output: &'a WorkOutput,
    children: &[&WorkOutput],
) -> miette::Result<Vec<&'a str>> {
    let inherited = inherited_questions(children)?;
    Ok(output
        .unresolved
        .iter()
        .map(|question| question.id.as_str())
        .filter(|id| !inherited.contains_key(id))
        .collect())
}

/// The recorded observation each stored re-observation of Work `work_id` replaces, by node, for
/// a probe scan that loads no Work.
#[cfg(unix)]
pub(super) fn replaced_outputs(
    root: &Path,
    work_id: &str,
) -> miette::Result<BTreeMap<String, String>> {
    let path = work_path(work_id, "inspection-reobservations.json")?;
    let Some(raw) = read_hold(root, &path)? else {
        return Ok(BTreeMap::new());
    };
    let stored = crate::commands::work::receipt::decode::<Reobservations>(&raw)
        .map_err(fail)
        .and_then(|stored| {
            if stored.schema != SCHEMA || stored.work_id != work_id {
                return Err(fail("invalid inspection re-observation identity or schema"));
            }
            Ok(stored)
        })
        .map_err(|error| crate::commands::work::host::DamagedHold::report(&path, error))?;
    Ok(stored
        .nodes
        .into_iter()
        .map(|(node, reobservation)| (node, reobservation.replaces))
        .collect())
}

/// How the processing blockers a Work's completion reports stand.
#[cfg(unix)]
pub(crate) enum Blockers {
    /// Its completion reports none, or is not one a re-observation may replace.
    Clear,
    /// Every observation that reports blockers of its own stands until its re-judgment, the
    /// first of them until this time.
    Standing(jiff::Timestamp),
    /// The observations whose re-judgment came due are asked again once `plan` publishes.
    Due(MutationPlan),
}

#[cfg(unix)]
impl Work {
    /// Asks again the observations that report a processing blocker the completion still
    /// carries once their re-judgment is due, so that completion is reached afresh; a blocker a
    /// reduction above resolved keeps nothing back.
    pub fn plan_blocker_rejudgment(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<Blockers> {
        let nodes = self.capture_refinements(root)?.nodes;
        let top = &nodes.last().expect("nonempty work tree").id;
        let Some(raw) = read_optional(root, &output_path(&self.plan.id, top)?)? else {
            return Ok(Blockers::Clear);
        };
        let completion: StoredOutput = serde_json::from_str(&raw).map_err(fail)?;
        if completion.output.unresolved.is_empty() {
            return Ok(Blockers::Clear);
        }
        let evaluated = self.evaluate(root, resources)?;
        if !evaluated.current.contains_key(top)
            || self.guard_closed_observations(root, &evaluated, &mut MutationPlan::default())?
        {
            return Ok(Blockers::Clear);
        }
        let active = evaluated.current[top]
            .output
            .unresolved
            .iter()
            .map(|question| question.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut standing: Option<jiff::Timestamp> = None;
        let mut asked = Vec::new();
        for node in &evaluated.nodes {
            let Some(stored) = evaluated.current.get(&node.id) else {
                continue;
            };
            let children = match &node.kind {
                NodeKind::Inspect { .. } => Vec::new(),
                NodeKind::Reduce { children } => children
                    .iter()
                    .map(|id| &evaluated.current[id].output)
                    .collect(),
            };
            if !own_blockers(&stored.output, &children)?
                .iter()
                .any(|id| active.contains(id))
            {
                continue;
            }
            let judged = evaluated
                .reobservations
                .blockers
                .get(&node.id)
                .filter(|blocker| blocker.input_revision == stored.output.input_revision)
                .map(|blocker| blocker.judged);
            if let Some(due) = crate::commands::work::rejudgment::held_until(judged) {
                standing = standing.into_iter().chain([due]).min();
                continue;
            }
            asked.push((
                node.id.clone(),
                Reobservation {
                    input_revision: stored.output.input_revision.clone(),
                    replaces: stored.output_revision.clone(),
                },
            ));
        }
        if asked.is_empty() {
            return Ok(standing.map_or(Blockers::Clear, Blockers::Standing));
        }
        let mut plan = MutationPlan::default();
        super::attempts::InspectionAttempts::plan_retire(
            self,
            root,
            &evaluated.nodes,
            &asked
                .iter()
                .map(|(node, _)| node.as_str())
                .collect::<Vec<_>>(),
            &mut plan,
        )?;
        super::super::host::plan_supersede(root, self, &mut plan)?;
        let (stored, before) = (
            evaluated.reobservations.clone(),
            evaluated.reobservations_raw.clone(),
        );
        for (path, raw) in evaluated.raw {
            plan.require_pinned(path, raw);
        }
        stored.plan_insert(self, root, before, asked, &mut plan)?;
        Ok(Blockers::Due(plan))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::{context, draft, limits, resources};
    use super::*;

    fn answer(
        work: &Work,
        root: &Path,
        source: &[SemanticResource],
        node: &str,
        blocked: bool,
    ) -> WorkOutput {
        let mut output = draft(work, root, node, source);
        let part = &work.plan.parts[0];
        if blocked && node == part.id {
            output.unresolved.push(WorkQuestion {
                id: format!("{node}:blocker"),
                question: "Required processing input is missing.".into(),
                evidence: vec![part.ranges[0].clone()],
            });
        }
        output
    }

    fn complete(
        work: &Work,
        session: &MutationSession,
        source: &[SemanticResource],
        blocked: bool,
    ) {
        loop {
            let progress = work.progress(session.root(), source).unwrap();
            if progress.complete {
                return;
            }
            for node in progress.ready {
                let output = answer(work, session.root(), source, &node, blocked);
                work.record(session, output, source).unwrap();
            }
        }
    }

    fn ask_again(work: &Work, session: &MutationSession, source: &[SemanticResource]) {
        let Blockers::Due(plan) = work
            .plan_blocker_rejudgment(session.root(), source)
            .unwrap()
        else {
            panic!("expected a due re-judgment");
        };
        session.apply(plan).unwrap();
    }

    fn standing(work: &Work, root: &Path, source: &[SemanticResource]) -> jiff::Timestamp {
        let Blockers::Standing(due) = work.plan_blocker_rejudgment(root, source).unwrap() else {
            panic!("expected a standing re-judgment");
        };
        due
    }

    #[test]
    fn a_blocking_observation_is_asked_again_when_due_and_its_answer_replaces_it() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let blocking = work.plan.parts[0].id.clone();
        complete(&work, &session, &source, true);
        let observation = root
            .path()
            .join(output_path(&work.plan.id, &blocking).unwrap());
        let paid = std::fs::read(&observation).unwrap();
        let hour = jiff::SignedDuration::from_hours(1);
        assert!(
            standing(&work, root.path(), &source) > jiff::Timestamp::now() + hour * 23,
            "a blocking observation stands for a day after it is recorded"
        );
        let judgments = root.path().join(path(&work).unwrap());
        crate::commands::work::rejudgment::age(&judgments, hour * 24);
        ask_again(&work, &session, &source);
        assert_eq!(
            work.progress(root.path(), &source).unwrap().ready,
            std::slice::from_ref(&blocking)
        );
        assert_eq!(
            std::fs::read(&observation).unwrap(),
            paid,
            "the observation stays its node's record until a new answer replaces it"
        );
        assert!(matches!(
            work.plan_blocker_rejudgment(root.path(), &source).unwrap(),
            Blockers::Clear
        ));
        complete(&work, &session, &source, true);
        assert!(
            !std::fs::read_to_string(&judgments)
                .unwrap()
                .contains("\"nodes\""),
            "the new answer settles the re-observation"
        );
        assert!(
            standing(&work, root.path(), &source) > jiff::Timestamp::now() + hour * 47,
            "the same blocking answer again stands for two days"
        );
        crate::commands::work::rejudgment::age(&judgments, hour * 48);
        ask_again(&work, &session, &source);
        complete(&work, &session, &source, false);
        assert!(matches!(
            work.plan_blocker_rejudgment(root.path(), &source).unwrap(),
            Blockers::Clear
        ));
        assert_ne!(std::fs::read(&observation).unwrap(), paid);
        assert!(
            !judgments.exists(),
            "an answer without blockers leaves nothing to judge"
        );
    }

    #[test]
    fn a_blocking_observation_recorded_without_its_judgment_is_asked_again_once() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        complete(&work, &session, &source, true);
        std::fs::remove_file(root.path().join(path(&work).unwrap())).unwrap();
        ask_again(&work, &session, &source);
        complete(&work, &session, &source, true);
        assert!(
            standing(&work, root.path(), &source)
                > jiff::Timestamp::now() + jiff::SignedDuration::from_hours(47),
            "the same blocking answer renews the untimed judgment as a re-judgment"
        );
    }
}
