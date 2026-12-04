//! The request a worker reads for a node request: a compaction that presents a draft has its
//! worker condense that draft in place of the node's input. A native worker reads it with the
//! keys its reply answers by: inherited questions as keyed tuples, and the draft as the reply
//! body that answered. Both are pure renderings of the canonical request, so the Work decides
//! with them whether a draft reaches its worker within the input bound on every platform.
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::BTreeSet;

#[cfg(unix)]
use lk_core::semantic::SemanticRange;
#[cfg(unix)]
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(unix)]
use super::WorkResolution;
use super::{QuestionKind, WorkOutput, WorkQuestion, inherited_questions};

/// The node input a request that presents a draft leaves to that draft.
const INPUT_FIELDS: [&str; 4] = ["input", "inspection", "children", "evidence"];

fn presented_draft(request: &Value) -> Option<&Value> {
    request
        .get("compaction")
        .and_then(|compaction| compaction.get("draft"))
}

/// The request a worker reads for node request `request`. A compaction that presents a draft
/// asks the worker to condense it, and the draft already carries what the node read, so it
/// stands in for the node's input; Rust judges the answer against that exact input.
pub(in crate::commands) fn worker_request(request: &Value) -> Value {
    let mut worker = request.clone();
    if presented_draft(request).is_some()
        && let Some(fields) = worker.as_object_mut()
    {
        for field in INPUT_FIELDS {
            fields.remove(field);
        }
    }
    worker
}

/// The request JSON a native worker reads: its worker's request without the compaction, which
/// the instruction states.
pub(in crate::commands) fn native_request(request: &Value) -> miette::Result<Value> {
    let questions = ActiveQuestions::from_request(request)?;
    if let Some(draft) = presented_draft(request) {
        let draft = serde_json::from_value::<WorkOutput>(draft.clone())
            .map_err(|_| miette::miette!("compaction request has an invalid draft"))?;
        let mut native = worker_request(request);
        if let Some(fields) = native.as_object_mut() {
            fields.remove("compaction");
        }
        native["draft"] = questions.draft_body(&draft)?;
        return Ok(native);
    }
    let mut native = questions.request(request);
    if let Some(native) = native.as_object_mut() {
        native.remove("compaction");
    }
    if questions.has_inherited() {
        native["question_retention"] = "native-snapshot-v1".into();
    }
    Ok(native)
}

/// The compact JSON bytes of the request a native worker reads for `request`.
pub(in crate::commands) fn native_request_bytes(request: &Value) -> miette::Result<usize> {
    Ok(serde_json::to_vec(&native_request(request)?)
        .expect("request serializes")
        .len())
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::commands) struct Question {
    question: String,
    evidence: Vec<SemanticRange>,
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::commands) struct Resolution {
    question_key: usize,
    reason: String,
    evidence: Vec<SemanticRange>,
}

pub(in crate::commands) struct ActiveQuestions {
    inherited: Vec<(QuestionKind, WorkQuestion)>,
    #[cfg(unix)]
    used_ids: BTreeSet<String>,
}

impl ActiveQuestions {
    pub fn children(request: &Value) -> miette::Result<Vec<WorkOutput>> {
        Ok(match request["kind"].as_str() {
            Some("inspect") => Vec::new(),
            Some("reduce") => request["children"]
                .as_array()
                .filter(|children| !children.is_empty())
                .ok_or_else(|| miette::miette!("reduction requires child observations"))?
                .iter()
                .map(|child| {
                    let output = serde_json::from_value::<WorkOutput>(child["output"].clone())
                        .map_err(|_| miette::miette!("invalid child observation"))?;
                    output.validate_text().map_err(miette::Report::new)?;
                    Ok(output)
                })
                .collect::<miette::Result<Vec<_>>>()?,
            _ => return Err(miette::miette!("unknown evidence request kind")),
        })
    }

    pub fn from_request(request: &Value) -> miette::Result<Self> {
        let children = Self::children(request)?;
        let inherited = inherited_questions(&children.iter().collect::<Vec<_>>())?
            .into_values()
            .map(|(kind, question)| (kind, question.clone()))
            .collect();
        #[cfg(unix)]
        let used_ids = children
            .iter()
            .flat_map(|child| {
                child
                    .source_questions
                    .iter()
                    .chain(&child.unresolved)
                    .map(|question| question.id.clone())
                    .chain(
                        child
                            .resolutions
                            .iter()
                            .map(|resolution| resolution.id.clone()),
                    )
            })
            .collect();
        Ok(Self {
            inherited,
            #[cfg(unix)]
            used_ids,
        })
    }

    pub fn has_inherited(&self) -> bool {
        !self.inherited.is_empty()
    }

    #[cfg(unix)]
    pub fn retention_overhead(&self) -> miette::Result<usize> {
        if !self.has_inherited() {
            return Ok(0);
        }
        let source = self
            .inherited
            .iter()
            .filter(|(kind, _)| *kind == QuestionKind::Source)
            .count();
        super::output::retention_overhead(source, self.inherited.len() - source)
    }

    /// `draft`, an observation answering this request, as the reply body that answers it: its
    /// own content with every finding field the reply schema requires, its new questions without
    /// Rust's ids, and its resolutions by the key of the inherited question each resolves.
    pub fn draft_body(&self, draft: &WorkOutput) -> miette::Result<Value> {
        let keys = self
            .inherited
            .iter()
            .enumerate()
            .map(|(key, (_, question))| (question.id.as_str(), key))
            .collect::<BTreeMap<_, _>>();
        let new = |questions: &[WorkQuestion]| {
            questions
                .iter()
                .filter(|question| !keys.contains_key(question.id.as_str()))
                .map(|question| json!({"question": question.question, "evidence": question.evidence}))
                .collect::<Vec<_>>()
        };
        let resolutions = draft
            .resolutions
            .iter()
            .map(|resolution| {
                keys.get(resolution.id.as_str())
                    .map(|key| {
                        json!({"question_key": key, "reason": resolution.reason,
                            "evidence": resolution.evidence})
                    })
                    .ok_or_else(|| miette::miette!("draft resolves no inherited question"))
            })
            .collect::<miette::Result<Vec<_>>>()?;
        Ok(json!({
            "summary": draft.summary,
            "findings": draft.findings.iter().map(|finding| json!({
                "statement": finding.statement, "scope": finding.scope,
                "effective_time": finding.effective_time, "attribution": finding.attribution,
                "evidence": finding.evidence,
            })).collect::<Vec<_>>(),
            "source_questions": new(&draft.source_questions),
            "unresolved": new(&draft.unresolved),
            "resolutions": resolutions,
        }))
    }

    pub fn request(&self, request: &Value) -> Value {
        let keys = self
            .inherited
            .iter()
            .enumerate()
            .map(|(key, (_, question))| (question.id.as_str(), key))
            .collect::<BTreeMap<_, _>>();
        let mut request = request.clone();
        if let Some(children) = request.get_mut("children").and_then(Value::as_array_mut) {
            for child in children {
                let child = child.as_object_mut().expect("validated child");
                child.remove("result_revision");
                let output = child["output"].as_object_mut().expect("validated output");
                for field in ["work_id", "node_id", "input_revision"] {
                    output.remove(field);
                }
                if let Some(history) = output.remove("resolutions") {
                    let history = history
                        .as_array()
                        .expect("validated resolutions")
                        .iter()
                        .map(|resolution| {
                            let key = keys
                                .get(resolution["id"].as_str().expect("validated resolution id"));
                            json!([
                                resolution["id"],
                                key,
                                resolution["reason"],
                                resolution["evidence"]
                            ])
                        })
                        .collect::<Vec<_>>();
                    output.insert("resolved_history".into(), history.into());
                }
                for field in ["source_questions", "unresolved"] {
                    if let Some(questions) = output.get_mut(field).and_then(Value::as_array_mut) {
                        for question in questions {
                            let key = keys[question["id"].as_str().expect("validated question id")];
                            *question = json!([key, question["question"], question["evidence"]]);
                        }
                    }
                }
            }
        }
        request
    }

    #[cfg(unix)]
    pub fn apply(
        self,
        output: &mut WorkOutput,
        source_questions: Vec<Question>,
        unresolved: Vec<Question>,
        resolutions: Vec<Resolution>,
    ) -> miette::Result<()> {
        let mut resolved = BTreeSet::new();
        for resolution in resolutions {
            let (_, question) = self.inherited.get(resolution.question_key).ok_or_else(|| {
                miette::miette!("resolution refers to an unknown active question")
            })?;
            if !resolved.insert(resolution.question_key) {
                return Err(miette::miette!("duplicate active question resolution"));
            }
            output.resolutions.push(WorkResolution {
                id: question.id.clone(),
                reason: resolution.reason,
                evidence: resolution.evidence,
            });
        }
        let mut used = self.used_ids;
        for (key, (kind, question)) in self.inherited.into_iter().enumerate() {
            if !resolved.contains(&key) {
                match kind {
                    QuestionKind::Source => output.source_questions.push(question),
                    QuestionKind::Processing => output.unresolved.push(question),
                }
            }
        }
        for (kind, questions, target) in [
            ("source", source_questions, &mut output.source_questions),
            ("processing", unresolved, &mut output.unresolved),
        ] {
            let mut ordinal = 0;
            for question in questions {
                let id = loop {
                    let id = format!("{}:{kind}:{ordinal}", output.node_id);
                    ordinal += 1;
                    if used.insert(id.clone()) {
                        break id;
                    }
                };
                target.push(WorkQuestion {
                    id,
                    question: question.question,
                    evidence: question.evidence,
                });
            }
        }
        Ok(())
    }
}
