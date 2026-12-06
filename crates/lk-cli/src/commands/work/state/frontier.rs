use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(in crate::commands) enum FrontierUnavailable {
    UnsupportedPurpose,
    CompleteRoot,
    IncompleteCoverage,
    ProcessingConcern,
    ObservationsCapacity {
        actual_bytes: usize,
        max_bytes: usize,
    },
    InputCapacity {
        actual_bytes: usize,
        max_bytes: usize,
    },
}

pub(in crate::commands::work) enum FrontierCapture {
    Ready(Box<CompletedWork>),
    Unavailable(FrontierUnavailable),
}

impl FrontierCapture {
    pub(in crate::commands::work) fn into_completion(self) -> Option<CompletedWork> {
        match self {
            Self::Ready(completed) => Some(*completed),
            Self::Unavailable(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontierNode {
    node_id: String,
    output_revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FrontierProof {
    schema: String,
    work_id: String,
    root_node: String,
    nodes: Vec<FrontierNode>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FrontierSeal {
    pub schema: String,
    pub proof: FrontierProof,
    pub final_result_revision: String,
}

fn parts(node: &Node, nodes: &[Node], covered: &mut BTreeSet<String>) -> miette::Result<()> {
    match &node.kind {
        NodeKind::Inspect { part_id } => {
            if !covered.insert(part_id.clone()) {
                return Err(fail("frontier observations overlap"));
            }
        }
        NodeKind::Reduce { children } => {
            for child in children {
                let node = nodes
                    .iter()
                    .find(|node| &node.id == child)
                    .ok_or_else(|| fail("frontier has an unknown child"))?;
                parts(node, nodes, covered)?;
            }
        }
    }
    Ok(())
}

impl FrontierProof {
    pub(super) fn verify_captured(
        &self,
        work: &Work,
        outputs: &BTreeMap<String, StoredOutput>,
        nodes: &[Node],
    ) -> miette::Result<()> {
        let required = self
            .nodes
            .iter()
            .map(|reference| reference.node_id.clone())
            .collect::<Vec<_>>();
        work.verify_stored_dependencies(outputs, &required, nodes)?;
        self.verify(work, outputs, nodes)?;
        Ok(())
    }

    fn verify_structure(&self, work: &Work, nodes: &[Node]) -> miette::Result<()> {
        if self.schema != "work-frontier-v1"
            || self.work_id != work.plan.id
            || self.root_node != nodes.last().expect("nonempty work tree").id
            || self.nodes.is_empty()
        {
            return Err(fail("invalid frontier proof identity"));
        }
        let mut covered = BTreeSet::new();
        for reference in &self.nodes {
            require_id(&reference.node_id)?;
            require_id(&reference.output_revision)?;
            let node = nodes
                .iter()
                .find(|node| node.id == reference.node_id)
                .ok_or_else(|| fail("frontier names an unknown node"))?;
            parts(node, nodes, &mut covered)?;
        }
        let expected = nodes
            .iter()
            .filter_map(|node| match &node.kind {
                NodeKind::Inspect { part_id } => Some(part_id.clone()),
                NodeKind::Reduce { .. } => None,
            })
            .collect();
        if covered != expected {
            return Err(fail(
                "frontier does not cover every planned inspection exactly once",
            ));
        }
        Ok(())
    }

    fn verify<'a>(
        &self,
        work: &Work,
        outputs: &'a BTreeMap<String, StoredOutput>,
        nodes: &[Node],
    ) -> miette::Result<Vec<&'a WorkOutput>> {
        self.verify_structure(work, nodes)?;
        let mut result = Vec::new();
        let mut inherited = BTreeMap::new();
        for reference in &self.nodes {
            let node = nodes
                .iter()
                .find(|node| node.id == reference.node_id)
                .expect("verified frontier node");
            let output = outputs
                .get(&reference.node_id)
                .ok_or_else(|| fail("frontier observation is missing"))?;
            if output.output_revision != reference.output_revision
                || revision(&output.output)? != reference.output_revision
                || output.output.work_id != work.plan.id
                || output.output.node_id != node.id
                || !output.output.unresolved.is_empty()
            {
                return Err(fail(
                    "frontier observation identity, bound or processing concerns differ",
                ));
            }
            output.validate_bounds(work)?;
            for (kind, question) in output.output.questions() {
                if let Some(prior) = inherited.insert(question.id.as_str(), (kind, question))
                    && prior != (kind, question)
                {
                    return Err(fail("frontier question identities collide"));
                }
            }
            result.push(&output.output);
        }
        Ok(result)
    }
}

impl FrontierSeal {
    pub(super) fn decode(raw: &str, work: &Work, nodes: &[Node]) -> miette::Result<Self> {
        let seal: Self = serde_json::from_str(raw).map_err(fail)?;
        if seal.schema != "work-frontier-seal-v1"
            || seal.proof.work_id != work.plan.id
            || !work.supports_frontier()?
        {
            return Err(fail("invalid frontier seal identity or schema"));
        }
        seal.proof.verify_structure(work, nodes)?;
        require_id(&seal.final_result_revision)?;
        Ok(seal)
    }
}

impl Work {
    /// Whether this Work's consumer can finalize a complete frontier in place of its root. Source
    /// observations cannot: screening and evidence read their source through one root.
    fn supports_frontier(&self) -> miette::Result<bool> {
        let subject: super::super::resources::Subject =
            serde_json::from_value(self.context["subject"].clone()).map_err(fail)?;
        if matches!(subject, super::super::resources::Subject::Audit { .. }) {
            return Ok(true);
        }
        let kind: lk_queue::TaskKind =
            serde_json::from_value(self.context["purpose"]["task_kind"].clone()).map_err(fail)?;
        Ok(match kind {
            lk_queue::TaskKind::ExtractConcepts | lk_queue::TaskKind::SynthesizeConcept => {
                self.context["purpose"]["extraction_scope"]["policy"] != "source-proposals-v1"
            }
            lk_queue::TaskKind::Summarize
            | lk_queue::TaskKind::IdentifyThemes
            | lk_queue::TaskKind::RefineEvents => true,
        })
    }

    /// The frontier finalizer transport of this Work: `proof` and the observation of each node
    /// it names, `outputs` in proof order.
    fn frontier_transport(
        &self,
        proof: &FrontierProof,
        outputs: &[&WorkOutput],
    ) -> miette::Result<Value> {
        let observations = proof
            .nodes
            .iter()
            .zip(outputs)
            .map(|(node, output)| {
                json!({
                    "node_id":node.node_id,"result_revision":node.output_revision,"output":output,
                })
            })
            .collect::<Vec<_>>();
        let mut result = json!({
            "kind":"finalize-frontier", "work_id":self.plan.id, "root_node":proof.root_node,
            "max_result_bytes":self.plan.max_result_bytes, "context":self.context,
            "proof":proof, "result_revision":revision(proof)?, "observations":observations,
            "evidence":self.evidence_guards(outputs)?,
        });
        result["input_revision"] = revision(&result)?.into();
        Ok(result)
    }

    /// The smallest completion each bounded route of this Work carries, root then frontier: the
    /// route's own transport around one observation without content, whose identities are
    /// placeholders of their real width. Every completion the Work records carries at least
    /// these fields, so a request built around one is no larger than any request of its route.
    #[cfg(unix)]
    pub(in crate::commands::work) fn completion_floors(&self) -> miette::Result<[Value; 2]> {
        let identity = "0".repeat(64);
        let output = WorkOutput {
            work_id: self.plan.id.clone(),
            node_id: identity.clone(),
            input_revision: identity.clone(),
            summary: String::new(),
            findings: Vec::new(),
            source_questions: Vec::new(),
            unresolved: Vec::new(),
            resolutions: Vec::new(),
        };
        let proof = FrontierProof {
            schema: "work-frontier-v1".into(),
            work_id: self.plan.id.clone(),
            root_node: identity.clone(),
            nodes: vec![FrontierNode {
                node_id: identity.clone(),
                output_revision: identity.clone(),
            }],
        };
        Ok([
            self.root_transport(&identity, &identity, &output)?,
            self.frontier_transport(&proof, &[&output])?,
        ])
    }

    pub(in crate::commands::work) fn capture_frontier(
        &self,
        root: &Path,
        resources: &[SemanticResource],
    ) -> miette::Result<FrontierCapture> {
        if !self.supports_frontier()? {
            return Ok(FrontierCapture::Unavailable(
                FrontierUnavailable::UnsupportedPurpose,
            ));
        }
        let evaluated = self.evaluate(root, resources)?;
        self.capture_evaluated_frontier(evaluated)
    }

    fn capture_evaluated_frontier(
        &self,
        evaluated: Evaluation<'_>,
    ) -> miette::Result<FrontierCapture> {
        if evaluated.progress()?.complete {
            return Ok(FrontierCapture::Unavailable(
                FrontierUnavailable::CompleteRoot,
            ));
        }
        fn collect(
            node: &Node,
            evaluated: &Evaluation<'_>,
            result: &mut Vec<FrontierNode>,
        ) -> bool {
            if let Some(stored) = evaluated.current.get(&node.id) {
                result.push(FrontierNode {
                    node_id: node.id.clone(),
                    output_revision: stored.output_revision.clone(),
                });
                return true;
            }
            match &node.kind {
                NodeKind::Inspect { .. } => false,
                NodeKind::Reduce { children } => children.iter().all(|id| {
                    collect(
                        evaluated
                            .nodes
                            .iter()
                            .find(|node| &node.id == id)
                            .expect("known tree node"),
                        evaluated,
                        result,
                    )
                }),
            }
        }
        let node = evaluated.nodes.last().expect("nonempty work tree");
        let mut nodes = Vec::new();
        if !collect(node, &evaluated, &mut nodes) {
            return Ok(FrontierCapture::Unavailable(
                FrontierUnavailable::IncompleteCoverage,
            ));
        }
        if nodes.iter().any(|node| {
            !evaluated.current[&node.node_id]
                .output
                .unresolved
                .is_empty()
        }) {
            return Ok(FrontierCapture::Unavailable(
                FrontierUnavailable::ProcessingConcern,
            ));
        }
        let proof = FrontierProof {
            schema: "work-frontier-v1".into(),
            work_id: self.plan.id.clone(),
            root_node: node.id.clone(),
            nodes,
        };
        let outputs = proof.verify(self, &evaluated.current, &evaluated.nodes)?;
        let bytes = outputs.iter().try_fold(0usize, |size, output| {
            size.checked_add(encoded(*output)?.len())
                .ok_or_else(|| fail("frontier size overflow"))
        })?;
        if bytes > self.max_input_bytes {
            return Ok(FrontierCapture::Unavailable(
                FrontierUnavailable::ObservationsCapacity {
                    actual_bytes: bytes,
                    max_bytes: self.max_input_bytes,
                },
            ));
        }
        let result = self.frontier_transport(&proof, &outputs)?;
        let actual_bytes = encoded(&result)?.len();
        if actual_bytes > self.max_input_bytes {
            return Ok(FrontierCapture::Unavailable(
                FrontierUnavailable::InputCapacity {
                    actual_bytes,
                    max_bytes: self.max_input_bytes,
                },
            ));
        }
        let absent = evaluated
            .nodes
            .iter()
            .map(|node| output_path(&self.plan.id, &node.id))
            .collect::<miette::Result<Vec<_>>>()?
            .into_iter()
            .filter(|path| !evaluated.raw.contains_key(path))
            .collect();
        Ok(FrontierCapture::Ready(Box::new(CompletedWork {
            work_id: self.plan.id.clone(),
            root_node: node.id.clone(),
            authority: CompletionAuthority::Frontier(proof),
            result,
            guards: evaluated.raw,
            absent,
            nodes: evaluated.nodes,
        })))
    }

    /// The completion of `kind` this Work holds now: its reduced root, or a complete current
    /// frontier. `None` when it holds none, as after a writer recorded the root or changed an
    /// observation a prepared request was built from.
    pub(in crate::commands::work) fn find_native_completion(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        kind: CompletionKind,
    ) -> miette::Result<Option<CompletedWork>> {
        match kind {
            CompletionKind::Root => {
                let evaluated = self.evaluate(root, resources)?;
                if !evaluated.progress()?.complete {
                    return Ok(None);
                }
                self.capture_evaluated_completion(evaluated).map(Some)
            }
            CompletionKind::Frontier => {
                Ok(self.capture_frontier(root, resources)?.into_completion())
            }
        }
    }

    pub(in crate::commands::work) fn capture_native_completion(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        kind: CompletionKind,
    ) -> miette::Result<CompletedWork> {
        self.find_native_completion(root, resources, kind)?
            .ok_or_else(|| {
                fail("the Work no longer holds the completion its request was built from")
            })
    }

    pub(super) fn guard_frontier_completion(
        &self,
        mutation: &mut MutationPlan,
        root: &Path,
        resources: &[SemanticResource],
        final_result: &Value,
        raw: String,
    ) -> miette::Result<()> {
        let evaluated = self.evaluate(root, resources)?;
        let seal = FrontierSeal::decode(&raw, self, &evaluated.nodes)?;
        if seal.final_result_revision != revision(final_result)? {
            return Err(miette::Report::new(CompletionRefusal::ChangedResult));
        }
        // A sealed node, or a node beneath one, whose output is gone is lost evidence, which no
        // writer's re-recording explains; one recorded again reads as changed observations below.
        let mut sealed = seal
            .proof
            .nodes
            .iter()
            .map(|node| node.node_id.as_str())
            .collect::<Vec<_>>();
        while let Some(id) = sealed.pop() {
            if !evaluated.raw.contains_key(&output_path(&self.plan.id, id)?) {
                return Err(miette::Report::new(CompletionRefusal::MissingObservation));
            }
            if let Some(NodeKind::Reduce { children }) = evaluated
                .nodes
                .iter()
                .find(|node| node.id == id)
                .map(|node| &node.kind)
            {
                sealed.extend(children.iter().map(String::as_str));
            }
        }
        let completed = self
            .capture_evaluated_frontier(evaluated)?
            .into_completion()
            .ok_or_else(|| miette::Report::new(CompletionRefusal::ChangedObservations))?;
        let CompletionAuthority::Frontier(proof) = completed.authority else {
            unreachable!("frontier capture")
        };
        if seal.proof != proof {
            return Err(miette::Report::new(CompletionRefusal::ChangedObservations));
        }
        for (path, raw) in completed.guards {
            mutation.require_pinned(path, raw);
        }
        for path in completed.absent {
            mutation.require_absent(path);
        }
        mutation.require_absent(work_path(&self.plan.id, "seal.json")?);
        mutation.require(
            work_path(&self.plan.id, "frontier-seal.json")?,
            raw,
            lk_vault::Pin::Retained,
        );
        Ok(())
    }
}
