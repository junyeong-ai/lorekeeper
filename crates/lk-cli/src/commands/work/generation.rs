use lk_queue::{QueueTask, TaskKind};
use miette::IntoDiagnostic;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

use super::action::{Action, GENERATION, REVIEW_REFUSAL, digest};
use super::state::{RequestHold, Standing};
use super::{Prepared, Subject};
mod owners;
pub(super) mod rejection;
pub(super) use owners::Owners;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    status: String,
    value: Option<Value>,
    reason: Option<String>,
}

pub(in crate::commands) enum Outcome {
    Complete(Value),
    NeedsAction(String),
    NeedsDiscovery(super::discovery::recovery::Recovery, String),
    /// A review proposal, its reason, and the synthesis result its reply carries for publication
    /// if Rust refuses the proposal.
    NeedsReview(super::review::ReviewProposal, String, Value),
    ReviewAdmitted(super::review::AdmittedReview),
    /// A review proposal the run's allowance for this target cannot publish now.
    ReviewDeferred(String),
    Rejected(rejection::ProposalRejection),
}

/// Whether a finalization may publish the review it proposes. A run grants each target one
/// review publication, so a finalizer that keeps proposing cannot loop through paid calls, and a
/// further distinct question waits unrecorded for a later run instead of holding its task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::commands) enum ReviewAllowance {
    Available,
    Spent,
}

pub(in crate::commands) enum SelectedFinish {
    /// Staged, with the reason a review proposal was refused when its synthesis published.
    Staged(Option<String>),
    NeedsAction(String),
    ScopeChanged,
    DiscoveryRecorded,
    ReviewRecorded(String),
    ReviewDeferred(String),
    Rejected(String),
}

pub(in crate::commands) fn schema() -> Value {
    let admission = json!({"anyOf":[
        {"type":"object","additionalProperties":false,"properties":{"decision":{"type":"string","enum":["new"]}},"required":["decision"]},
        {"type":"object","additionalProperties":false,"properties":{"decision":{"type":"string","enum":["reuse"]},"owner_ref":{"type":"string"}},"required":["decision","owner_ref"]}
    ]});
    let concept = json!({"type":"object","additionalProperties":false,"properties":{
        "admission":admission,"name":{"type":"string"},"category":{"type":["string","null"]},
        "aliases":{"type":"array","items":{"type":"string"}},"synthesis":{"type":["string","null"]},
        "rss_evidence":{"type":"array","items":{"type":"object","additionalProperties":false,
            "properties":{"event_id":{"type":"string"},"revision":{"type":"string"}},"required":["event_id","revision"]}}},
        "required":["admission","name","category","aliases","synthesis","rss_evidence"]});
    let synthesis = json!({"type":"object","additionalProperties":false,"properties":{"synthesis":{"type":"string"},"related":{"type":["string","null"]},"review_refs":{"type":["array","null"],"items":{"type":"string"}},"gap_claims":{"type":["array","null"],"items":{"type":"string"}}},"required":["synthesis","related","review_refs","gap_claims"]});
    let value = json!({"anyOf":[{"type":"null"},
        {"type":"object","additionalProperties":false,"properties":{"concepts":{"type":"array","items":concept}},"required":["concepts"]},
        synthesis.clone(),
        {"type":"object","additionalProperties":false,"properties":{"queries":{"type":"array","minItems":1,"maxItems":16,"items":{
            "type":"object","additionalProperties":false,"properties":{"query":{"type":"string","minLength":1},"phrase":{"type":"boolean"},"spacing":{"type":"boolean"}},"required":["query","phrase","spacing"]}}},"required":["queries"]},
        review_proposal(synthesis)]});
    json!({"type":"object","additionalProperties":false,"properties":{"results":{"type":"array","items":{
        "type":"object","additionalProperties":false,"properties":{
            "status":{"type":"string","enum":["complete","needs-action","needs-discovery","needs-review"]},"value":value,"reason":{"type":["string","null"]}},
        "required":["status","value","reason"]}}},"required":["results"]})
}

/// A synthesis's review proposal: the review's fields beside the synthesis published if Rust
/// refuses it.
fn review_proposal(synthesis: Value) -> Value {
    let mut properties = super::review::proposal_properties();
    properties.insert("synthesis".into(), synthesis);
    let mut required = super::review::PROPOSAL_FIELDS.to_vec();
    required.push("synthesis");
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}

pub(in crate::commands) fn replies(value: Value, count: usize) -> miette::Result<Vec<Value>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Replies {
        results: Vec<Value>,
    }
    let reply: Replies = serde_json::from_value(value).into_diagnostic()?;
    if reply.results.len() != count {
        return Err(miette::miette!(
            "native result count differs from the exact selected tasks"
        ));
    }
    Ok(reply.results)
}

fn invalid_reply(detail: impl std::fmt::Display) -> miette::Result<Outcome> {
    Ok(Outcome::Rejected(
        rejection::ProposalRejection::invalid_reply(detail),
    ))
}

pub(super) fn assemble(
    task: &QueueTask,
    subject: &Subject,
    binding: &super::resources::ResultBinding,
    context_revision: &str,
    owners: &Owners,
    reply: Value,
    max_result_bytes: usize,
) -> miette::Result<Outcome> {
    // The reply is already attributed to this task, so a reply that breaks the result contract
    // is this task's rejection; only a reply the run cannot attribute stops it.
    for key in ["status", "value", "reason"] {
        if reply.get(key).is_none() {
            return invalid_reply(format!("missing native result field: {key}"));
        }
    }
    let reply: Reply = match serde_json::from_value(reply) {
        Ok(reply) => reply,
        Err(error) => return invalid_reply(error),
    };
    let semantic = match (reply.status.as_str(), reply.value, reply.reason) {
        ("needs-action", None, Some(reason)) if !reason.trim().is_empty() => {
            return Ok(Outcome::NeedsAction(reason));
        }
        ("needs-discovery", Some(value), Some(reason))
            if task.kind == TaskKind::ExtractConcepts && !reason.trim().is_empty() =>
        {
            let recovery: super::discovery::recovery::Recovery = match serde_json::from_value(value)
            {
                Ok(recovery) => recovery,
                Err(error) => return invalid_reply(error),
            };
            return match recovery.validate() {
                Ok(recovery) => Ok(Outcome::NeedsDiscovery(recovery, reason)),
                Err(error) => invalid_reply(error),
            };
        }
        ("needs-review", Some(value), Some(reason))
            if task.kind == TaskKind::SynthesizeConcept && !reason.trim().is_empty() =>
        {
            let proposal = match super::review::ReviewProposal::from_value(value) {
                Ok(proposal) => proposal,
                Err(error) => return invalid_reply(error),
            };
            // The synthesis a proposal carries answers to the contract of a complete reply, so
            // one that contract refuses refuses the whole reply the same way.
            let synthesis = match assemble(
                task,
                subject,
                binding,
                context_revision,
                owners,
                json!({"status":"complete","value":proposal.synthesis,"reason":null}),
                max_result_bytes,
            )? {
                Outcome::Complete(synthesis) => synthesis,
                refused @ (Outcome::Rejected(_) | Outcome::NeedsAction(_)) => return Ok(refused),
                _ => {
                    return Err(miette::miette!(
                        "a complete synthesis assembles only to a result, a rejection or an action"
                    ));
                }
            };
            return Ok(Outcome::NeedsReview(proposal, reason, synthesis));
        }
        ("complete", Some(value), None) if value.is_object() => value,
        _ => return invalid_reply("native result has conflicting or unknown states"),
    };
    let Subject::Queue {
        task_id,
        cache_hash,
        target,
        target_revision,
    } = subject
    else {
        return Err(miette::miette!(
            "native generation requires a queue subject"
        ));
    };
    if task.task_id != *task_id
        || task.cache_hash != *cache_hash
        || task.target.vault_path != *target
    {
        return Err(miette::miette!(
            "native result task differs from prepared scope"
        ));
    }
    let (result, body_error) = match task.kind {
        TaskKind::ExtractConcepts => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Extraction {
                concepts: Vec<NativeConcept>,
            }
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct NativeConcept {
                admission: owners::Admission,
                name: String,
                category: Option<String>,
                aliases: Vec<String>,
                synthesis: Option<String>,
                rss_evidence: Vec<lk_core::rss_evidence::RssEventSelection>,
            }
            let value: Extraction = match serde_json::from_value(semantic) {
                Ok(value) => value,
                Err(error) => return invalid_reply(error),
            };
            let concepts = value
                .concepts
                .into_iter()
                .map(|concept| {
                    Ok(lk_queue::ReportedConcept {
                        admission: owners.resolve(concept.admission)?,
                        concept: lk_core::concept::ExtractedConcept {
                            name: concept.name,
                            category: concept.category,
                            aliases: concept.aliases,
                        },
                        synthesis: concept.synthesis,
                        rss_evidence: concept.rss_evidence,
                    })
                })
                .collect::<Result<Vec<_>, rejection::ProposalRejection>>();
            let concepts = match concepts {
                Ok(concepts) => concepts,
                Err(reason) => return Ok(Outcome::Rejected(reason)),
            };
            let body_error = concepts
                .iter()
                .filter_map(|concept| concept.synthesis.as_deref())
                .find_map(|body| lk_core::markdown::validate_generated_body(body).err())
                .map(|error| error.to_string());
            let result = serde_json::to_value(lk_queue::TaskResult {
                concept_policy: serde_json::from_value(task.input["concept_policy"].clone())
                    .into_diagnostic()?,
                task_id: task_id.clone(),
                cache_hash: cache_hash.clone(),
                target_revision: target_revision.clone(),
                context_revision: context_revision.into(),
                discovery: binding.discovery.clone(),
                selection: binding.selection.clone(),
                target: task.target.clone(),
                date: serde_json::from_value(task.input["date"].clone()).into_diagnostic()?,
                concepts,
            })
            .into_diagnostic()?;
            (result, body_error)
        }
        TaskKind::SynthesizeConcept => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Synthesis {
                synthesis: String,
                related: Option<String>,
                #[serde(default)]
                review_refs: Option<Vec<String>>,
                #[serde(default)]
                gap_claims: Option<Vec<String>>,
            }
            if semantic.get("related").is_none() {
                return invalid_reply("native synthesis requires explicit related body or null");
            }
            let mut value: Synthesis = match serde_json::from_value(semantic) {
                Ok(value) => value,
                Err(error) => return invalid_reply(error),
            };
            if let Some(refs) = &mut value.review_refs {
                refs.sort();
            }
            let body_error = super::open_review::check_reply(
                &binding.open_reviews,
                value.review_refs.as_deref(),
                value.gap_claims.as_deref(),
            )
            .err()
            .or_else(|| {
                std::iter::once(value.synthesis.as_str())
                    .chain(value.related.as_deref())
                    .find_map(|body| lk_core::markdown::validate_generated_body(body).err())
                    .map(|error| error.to_string())
            });
            let result = serde_json::to_value(lk_queue::SynthesisResult {
                task_id: task_id.clone(),
                cache_hash: cache_hash.clone(),
                target_revision: target_revision.clone(),
                context_revision: context_revision.into(),
                synthesis: value.synthesis,
                related: value.related,
                review_refs: value.review_refs,
                gap_claims: value.gap_claims,
            })
            .into_diagnostic()?;
            (result, body_error)
        }
        _ => return Err(miette::miette!("task uses the section generation contract")),
    };
    if serde_json::to_vec(&result).into_diagnostic()?.len() > max_result_bytes {
        return invalid_reply("assembled native result exceeds max_result_bytes");
    }
    if let Some(error) = body_error {
        return Ok(Outcome::NeedsAction(format!(
            "invalid section body: {error}"
        )));
    }
    Ok(Outcome::Complete(result))
}

/// Assembles a queue finalization's reply and decides its review proposal. Alongside the
/// outcome, a refused proposal's reason, naming its target, is returned for the run report: the
/// synthesis its reply carries publishes, and the refusal never reaches a vault page.
pub(super) fn assemble_prepared(
    root: &Path,
    config: &lk_core::config::Config,
    task: &QueueTask,
    prepared: &Prepared,
    work: &super::Work,
    reply: Value,
    review: ReviewAllowance,
) -> miette::Result<(Outcome, Option<String>)> {
    let outcome = assemble(
        task,
        &prepared.subject,
        &prepared.result_binding()?,
        &work.plan.subject_revision,
        &Owners::build(config, prepared)?,
        reply,
        work.plan.max_result_bytes,
    )?;
    // A refused proposal never holds the synthesis: its reply's synthesis is published and
    // only the proposal is dropped. Once the target spent its review in this run, only an
    // admissible proposal waits for a later run.
    Ok(match outcome {
        Outcome::NeedsReview(proposal, reason, synthesis) => {
            match super::review::admit(root, config, task, prepared, &proposal.review)? {
                Ok(_) if review == ReviewAllowance::Spent => (
                    Outcome::ReviewDeferred(format!(
                        "{reason} (this target already published a review in this run; the proposal waits for a later run)"
                    )),
                    None,
                ),
                Ok(review) => (Outcome::ReviewAdmitted(review), None),
                Err(refusal) => (
                    Outcome::Complete(synthesis),
                    Some(format!("{}: {refusal}", task.target.vault_path)),
                ),
            }
        }
        outcome => (outcome, None),
    })
}

#[derive(Debug)]
pub(in crate::commands) struct ResultCapacity {
    pub(in crate::commands) minimum_bytes: usize,
    pub(in crate::commands) max_result_bytes: usize,
}

impl std::fmt::Display for ResultCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the smallest complete native result takes {} bytes, above max_result_bytes {}; retained for explicit capacity adjustment",
            self.minimum_bytes, self.max_result_bytes
        )
    }
}
impl std::error::Error for ResultCapacity {}
impl miette::Diagnostic for ResultCapacity {}

pub(super) fn response_limit(
    task: &QueueTask,
    subject: &Subject,
    binding: &super::resources::ResultBinding,
    revision: &str,
    owners: &Owners,
    limit: usize,
) -> miette::Result<usize> {
    let reply = minimum_reply(task, &binding.open_reviews)?;
    let Outcome::Complete(result) = assemble(
        task,
        subject,
        binding,
        revision,
        owners,
        reply.clone(),
        usize::MAX,
    )?
    else {
        unreachable!("minimum complete result")
    };
    let reply_bytes = serde_json::to_vec(&reply).into_diagnostic()?.len();
    let metadata = serde_json::to_vec(&result)
        .into_diagnostic()?
        .len()
        .saturating_sub(reply_bytes);
    let minimum_bytes = metadata
        + serde_json::to_vec(&json!({"results":[reply]}))
            .into_diagnostic()?
            .len();
    if minimum_bytes > limit {
        return Err(ResultCapacity {
            minimum_bytes,
            max_result_bytes: limit,
        }
        .into());
    }
    if task.kind == TaskKind::ExtractConcepts {
        owners.response_limit(limit - metadata, reply_bytes)
    } else {
        Ok(limit - metadata)
    }
}

/// Appended to a finalizer's instructions when its request discloses a candidate roster.
pub(super) const ROSTER_INSTRUCTION: &str = "discovery lists each recorded query with the pages it matched and how many of them the ranked candidate roster carried. Pages beyond that roster were never examined: neither the roster nor the owners list is the complete related knowledge, and needs-discovery remains the way to widen the search.";

pub(super) fn minimum_reply(
    task: &QueueTask,
    reviews: &[super::open_review::OpenReview],
) -> miette::Result<Value> {
    let value = match task.kind {
        TaskKind::ExtractConcepts => json!({"concepts":[]}),
        TaskKind::SynthesizeConcept => json!({
            "synthesis":"x",
            "related":(task.anchors().len() == 2).then_some(""),
            "review_refs":(!reviews.is_empty()).then(|| {
                reviews
                    .iter()
                    .map(|review| review.path.as_str())
                    .collect::<Vec<_>>()
            }),
            "gap_claims":reviews
                .iter()
                .any(|review| review.kind == Some(lk_vault::ReviewKind::EvidenceGap))
                .then(|| json!(["x"])),
        }),
        _ => return Err(miette::miette!("task uses section response bounds")),
    };
    Ok(json!({"status":"complete","value":value,"reason":null}))
}

/// The extraction-only reply that asks for new lexical discovery.
const DISCOVERY_REPLY: &str = "Extraction alone may return {status: needs-discovery, value: {queries: [{query: explicit_query, phrase: boolean, spacing: boolean}]}, reason: nonblank} when new lexical discovery is needed. Supply 1..16 explicit queries, never paths, task IDs or revisions. These queries replace the entire current discovery query list; they are not appended. Supply the complete intended search scope, including current queries still needed for this extraction. Omitted queries will not be carried forward. Rust validates the resulting scope afresh; changed queries alone do not establish that the missing semantic evidence has been obtained. This records an incomplete recovery request; it grants no semantic approval or completion.";

/// The synthesis-only reply that proposes the durable review its contract requires.
const REVIEW_REPLY: &str = "Synthesis alone may return {status: needs-review, value: {kind: conflict|evidence-gap, title: string, body: string, evidence: [resource_index], distinct_from: [{review: path, difference: string}], synthesis: synthesis_value}, reason: nonblank} when its contract requires a durable review for a material disagreement or evidence gap that no review in open_reviews already records; when one records the same issue, complete the synthesis and list it in review_refs instead. distinct_from states, for each open review of the proposal's kind naming this concept, how this question differs; Rust refuses a list that omits one, and any review while the only inputs changed since a synthesis of this concept published an open review are such unedited reviews. synthesis is the complete value you would return without the review, referencing only existing reviews: Rust publishes it if it refuses the proposal. body is the review's Markdown judgment under the Knowledge reviews contract and never links a concept page; evidence indexes inspected_resources (a selected task's resources) it rests on. Rust publishes an admitted review and replans; the next finalization drafts the synthesis against it. Dropping a prior claim the citations do not support completes the synthesis, never needs-action.";

const REVIEW_REFS_REPLY: &str = "When context.purpose.parameters.open_reviews names open reviews of this concept, a complete synthesis lists in review_refs, by exact path, each one whose question it leaves open, and states that question's status in its prose; an empty list answers that the citations now settle every one. A review recorded with citations_changed: false was judged against these exact citations, so it stays listed. For each listed evidence-gap review, return the defining claims it names that the citations still do not support, one line each, in gap_claims; otherwise gap_claims is null. Rust appends the callouts referencing every listed review and records them, so never write those callouts in synthesis. Without open_reviews, review_refs and gap_claims are null.";

pub(super) fn instruction(kinds: impl IntoIterator<Item = TaskKind>) -> String {
    let kinds = kinds.into_iter().collect::<Vec<_>>();
    let mut instruction = format!(
        "Return one results entry for each supplied task, in exact supplied order (one entry for a completed Work). Each entry is {{status: complete, value: semantic_object, reason: null}}, or {{status: needs-action, value: null, reason: nonblank}}. Extraction semantic_object contains concepts with semantic name/category/aliases/synthesis/rss_evidence fields and admission {{decision: new}} or {{decision: reuse, owner_ref: exact_reference}}. Each task or completed Work supplies its own owners roster. Reuse only a reference from that exact roster after the required identity comparison. Never return owner paths or revisions; Rust expands the selected reference into the unchanged canonical ReportedConcept owner. An empty owners roster permits no reuse; synthesis contains only synthesis, related, review_refs and gap_claims. Rust supplies all TaskResult/SynthesisResult task/cache/target/context/date/discovery/selection metadata and owns result-file serialization, finish, seals, staging and publication. Never return metadata, source_questions fields or extra keys. {} After completing the required reads and admission judgments, an empty extraction is valid when no concept satisfies the admission policy, even when the evidence leaves source questions open. Never invent a concept to carry unrelated questions. An inspection roster establishes read coverage, not semantic support or approval to reuse an owner. Evidence mappings identify cited resources, not every inspected resource. If a required identity judgment or supporting evidence is absent from the observations, perform the permitted targeted read or return needs-action; neither roster membership nor omission from the citation mapping settles that judgment. Read the supplied scope/contracts completely. Exact owner/name/alias checks, targeted missing reads and review/repair capabilities remain available when necessary. Do not repeat setup/queue enumeration or reconstruct guards. Native revisions are opaque and domain-specific: compare only the same named field from native output, never a raw checksum or another revision field. Rust validates captured revisions. Other scope changes require needs-action for fresh readiness; never attach new hashes to an old answer. Unknown semantic support is not approval. Processing blockers, missing required reads or actions require needs-action. Honor max_response_bytes, which reserves the native result envelope inside max_result_bytes. Do not drop task-relevant evidence or uncertainty to fit; return needs-action instead. Native guards revalidate the complete current scope after the host and again at publication.",
        crate::commands::execution::finalization::publication_rules()
    );
    if kinds.contains(&TaskKind::ExtractConcepts) {
        instruction = format!("{instruction} {DISCOVERY_REPLY}");
    }
    if kinds.contains(&TaskKind::SynthesizeConcept) {
        instruction = format!("{instruction} {REVIEW_REPLY} {REVIEW_REFS_REPLY}");
    }
    instruction
}

pub(super) enum Admission {
    Batch,
    Single,
    Deferred(String),
}

pub(super) fn admission(
    root: &Path,
    config: &lk_core::config::Config,
    input: &Value,
) -> miette::Result<Admission> {
    let task: QueueTask = crate::commands::queue::current_task(
        root,
        input["task"]["task_id"]
            .as_str()
            .ok_or_else(|| miette::miette!("missing selected task"))?,
    )?;
    let request = super::native::selected_request(config, std::slice::from_ref(input))?;
    let request_revision = digest(&request)?;
    // The request states its context, so an action of that request under another context is a
    // record its store never writes.
    let action = match GENERATION
        .read(root, &task.task_id, &task.cache_hash)
        .and_then(|action| match action {
            Some((_, action))
                if action.request_revision == request_revision
                    && Some(action.context_revision.as_str())
                        != input["context_revision"].as_str() =>
            {
                Err(super::host::DamagedHold::report(
                    &GENERATION.path(&task.task_id, &task.cache_hash),
                    "native action context differs from its request",
                ))
            }
            action => Ok(action),
        }) {
        Ok(action) => action,
        Err(error) => {
            return super::host::DamagedHold::reason(&error)
                .map(Admission::Deferred)
                .ok_or(error);
        }
    };
    let revision = input["context_revision"]
        .as_str()
        .ok_or_else(|| miette::miette!("missing native generation input revision"))?;
    let rejection = rejection::held(root, &task, revision, None)?;
    let history = match super::discovery::recovery::admission(root, &task, &request)? {
        super::discovery::recovery::Admission::Blocked(reason) => {
            return Ok(Admission::Deferred(reason));
        }
        super::discovery::recovery::Admission::Changed => true,
        super::discovery::recovery::Admission::New => false,
    };
    if let Some(reason) = rejection {
        return Ok(Admission::Deferred(reason));
    }
    let Some((_, action)) = action else {
        return Ok(if history {
            Admission::Single
        } else {
            Admission::Batch
        });
    };
    if action.request_revision != request_revision {
        return Ok(Admission::Single);
    }
    Ok(
        match super::rejudgment::standing(action.judged, action.reason) {
            Some(reason) => Admission::Deferred(reason),
            None => Admission::Single,
        },
    )
}

pub(in crate::commands) fn plan_prune(
    root: &Path,
    pending: &std::collections::BTreeSet<(String, String)>,
    plan: &mut lk_vault::MutationPlan,
    damaged: &mut super::host::DamagedRecords,
) -> miette::Result<usize> {
    // Review refusal records of the superseded reconsideration hold nothing now; pruning
    // retires those written before it was replaced.
    Ok(GENERATION.plan_prune(root, pending, plan, damaged)?
        + REVIEW_REFUSAL.plan_prune(root, pending, plan, damaged)?
        + rejection::plan_prune(root, pending, plan, damaged)?)
}

/// The recipes a selected extraction input was prepared under: its disclosed roster
/// coverage when screened, its context's own recipes otherwise.
fn input_queries(input: &Value) -> miette::Result<Vec<lk_core::discovery::DiscoveryQuery>> {
    match input.get("discovery").and_then(Value::as_array) {
        Some(coverage) => coverage
            .iter()
            .map(|row| serde_json::from_value(row["query"].clone()).into_diagnostic())
            .collect(),
        None => serde_json::from_value(input["context"]["purpose"]["discovery"]["queries"].clone())
            .into_diagnostic(),
    }
}

/// The selected task's fresh inputs, or `None` when its discovery, candidate roster or captured
/// scope changed after `input` was prepared; a changed scope never relabels an answer to the old
/// input.
pub(super) fn current_selected(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    input: &Value,
    read: &lk_vault::ReadControl,
) -> miette::Result<Option<(QueueTask, Prepared, super::Work)>> {
    let task_id = input["task"]["task_id"]
        .as_str()
        .ok_or_else(|| miette::miette!("missing selected task"))?;
    let task = match crate::commands::queue::current_task_controlled(root, task_id, read) {
        Ok(task) => task,
        Err(error) if super::is_work_input_changed(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if task.kind == TaskKind::ExtractConcepts {
        let queries = input_queries(input)?;
        if super::discovery::is_request_replaced(root, config, &task, &input["context"], &queries)?
        {
            return Ok(None);
        }
    }
    let prepared = match super::resources::refresh_controlled(
        root,
        config,
        config_revision,
        &input["context"],
        read,
    ) {
        Ok(prepared) => prepared,
        Err(error) if super::is_work_input_changed(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut prepared =
        match super::with_current_roster(root, config, config_revision, &prepared, read)? {
            super::RosterAdmission::Bound(bound) => (*bound).into_owned(),
            super::RosterAdmission::Changed(_) => return Ok(None),
        };
    let work = super::expected(root, &mut prepared, config, config_revision)?;
    // A selected request reads whole input, so a task now continuing stored or partitioned
    // Work has a changed scope.
    if work.plan.parts.len() != 1 || work.is_planned(root)? {
        return Ok(None);
    }
    let owner =
        lk_vault::resolve_page_owner(root, Path::new(&task.target.vault_path)).into_diagnostic()?;
    let current = super::native::selected_task(config, &task, &prepared, &work, &owner)?;
    Ok((current == *input).then_some((task, prepared, work)))
}

/// How one task's part of a selected request stands now.
pub(in crate::commands) fn selected_standing(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    input: &Value,
    read: &lk_vault::ReadControl,
) -> miette::Result<Standing> {
    let current = current_selected(session.root(), config, config_revision, input, read)?;
    Ok(current.map_or(Standing::Changed, |_| Standing::Open(())))
}

/// Holds one task of a selected request whose tool-enabled host failed.
pub(in crate::commands) fn hold_selected_controlled(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    request: &Value,
    input: &Value,
    failure: super::state::InvocationFailure,
    read: &lk_vault::ReadControl,
) -> miette::Result<RequestHold> {
    let root = session.root();
    let Some((task, prepared, work)) =
        current_selected(root, config, config_revision, input, read)?
    else {
        return Ok(RequestHold::Changed);
    };
    let mut plan = lk_vault::MutationPlan::default();
    prepared.guard_pages(&mut plan);
    let reason = rejection::plan_record(
        root,
        rejection::Binding {
            task: &task,
            work: &work,
            input: rejection::Input::Selected,
            request,
        },
        rejection::Cause::invocation(failure),
        &mut plan,
    )?;
    session.apply(plan).map_err(crate::commands::typed_error)?;
    Ok(RequestHold::Held(format!("{}: {reason}", task.task_id)))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::commands) fn finish_selected_controlled(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    request: &Value,
    input: &Value,
    reply: Value,
    review: ReviewAllowance,
    read: &lk_vault::ReadControl,
) -> miette::Result<SelectedFinish> {
    let root = session.root();
    let Some((task, prepared, work)) =
        current_selected(root, config, config_revision, input, read)?
    else {
        return Ok(SelectedFinish::ScopeChanged);
    };
    let (before, prior) = GENERATION
        .read(root, &task.task_id, &task.cache_hash)?
        .unzip();
    let path = GENERATION.path(&task.task_id, &task.cache_hash);
    let mut plan = lk_vault::MutationPlan::default();
    let (outcome, refused_review) =
        assemble_prepared(root, config, &task, &prepared, &work, reply.clone(), review)?;
    let reason = match outcome {
        Outcome::Rejected(reason) => {
            prepared.guard_pages(&mut plan);
            let reason = rejection::plan_record(
                root,
                rejection::Binding {
                    task: &task,
                    work: &work,
                    input: rejection::Input::Selected,
                    request,
                },
                rejection::Cause::proposal(reply, reason)?,
                &mut plan,
            )?;
            SelectedFinish::Rejected(reason)
        }
        Outcome::NeedsDiscovery(recovery, reason) => {
            super::discovery::recovery::record(
                session,
                super::discovery::recovery::Binding {
                    task: &task,
                    prepared: &prepared,
                    request,
                    context_revision: &work.plan.subject_revision,
                    work_id: &work.plan.id,
                },
                recovery,
                reason,
                plan,
            )?;
            return Ok(SelectedFinish::DiscoveryRecorded);
        }
        Outcome::NeedsReview(..) => {
            unreachable!("assemble_prepared admits or refuses every review")
        }
        Outcome::ReviewAdmitted(review) => {
            let path = super::review::record(session, &task, &prepared, review, plan)?;
            return Ok(SelectedFinish::ReviewRecorded(path));
        }
        Outcome::ReviewDeferred(reason) => return Ok(SelectedFinish::ReviewDeferred(reason)),
        Outcome::NeedsAction(reason) => {
            prepared.guard_pages(&mut plan);
            let mut action = Action {
                schema: GENERATION.schema.into(),
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
                context_revision: work.plan.subject_revision.clone(),
                request_revision: digest(request)?,
                reason: reason.clone(),
                exhausted: false,
                judged: None,
            };
            action.judged = Some(action.judgment_after(prior.as_ref()));
            plan.publish_expected(
                root,
                path,
                before,
                serde_json::to_string(&action).into_diagnostic()?,
            )
            .into_diagnostic()?;
            SelectedFinish::NeedsAction(reason)
        }
        Outcome::Complete(result) => {
            prepared.guard_pages(&mut plan);
            let mut guards = lk_vault::MutationPlan::default();
            if let Err(error) = super::guard_queue_controlled(
                root,
                config,
                config_revision,
                &task.task_id,
                result.clone(),
                prepared.roster.as_ref().map(|roster| &roster.seal),
                &mut guards,
                prepared.read_control(),
            ) {
                if crate::commands::queue::application::is_citations_changed(&error)
                    || error
                        .downcast_ref::<crate::commands::queue::SynthesisHeld>()
                        .is_some()
                {
                    return Ok(SelectedFinish::ScopeChanged);
                }
                // Damaged retained state is the operator's to repair, never a held proposal.
                let Some(refusal) = error
                    .downcast_ref::<crate::commands::queue::application::PublicationRejection>()
                    .filter(|refusal| {
                        refusal.kind.cause()
                            != crate::commands::queue::application::RejectionCause::Integrity
                    })
                else {
                    return Err(error);
                };
                let rejection = rejection::ProposalRejection::PublicationGuard {
                    kind: refusal.kind,
                    detail: refusal.detail.clone(),
                };
                let reason = rejection::plan_record(
                    root,
                    rejection::Binding {
                        task: &task,
                        work: &work,
                        input: rejection::Input::Selected,
                        request,
                    },
                    rejection::Cause::proposal(reply, rejection)?,
                    &mut plan,
                )?;
                session.apply(plan).map_err(crate::commands::typed_error)?;
                return Ok(SelectedFinish::Rejected(reason));
            }
            plan.extend(guards);
            let destination = super::queue_result_path(task.kind, &result)?;
            let raw = serde_json::to_string(&result).into_diagnostic()?;
            let prior = match std::fs::read_to_string(root.join(&destination)) {
                Ok(raw) => Some(raw),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error).into_diagnostic(),
            };
            if prior.as_ref().is_some_and(|prior| prior != &raw) {
                return Err(miette::miette!(
                    "competing native result already exists; retained without overwrite"
                ));
            }
            plan.publish_expected(root, destination, prior, raw)
                .into_diagnostic()?;
            if let Some(before) = before {
                plan.remove(path, before);
            }
            SelectedFinish::Staged(refused_review)
        }
    };
    session.apply(plan).map_err(crate::commands::typed_error)?;
    Ok(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_an_unsupported_claim_outranks_needs_action_only_for_synthesis() {
        let precedence = "Dropping a prior claim the citations do not support completes the synthesis, never needs-action.";
        let synthesis = instruction([TaskKind::SynthesizeConcept]);
        let needs_action = synthesis.find("require needs-action").unwrap();
        let removal = synthesis.find(precedence).unwrap();
        assert!(
            needs_action < removal,
            "the precedence follows the rules it outranks"
        );
        assert!(!instruction([TaskKind::ExtractConcepts]).contains(precedence));
    }

    #[test]
    fn native_semantic_body_guards_preserve_bounds_and_valid_markdown() {
        for field in ["synthesis", "related", "grounding"] {
            let kind = if field == "grounding" {
                TaskKind::ExtractConcepts
            } else {
                TaskKind::SynthesizeConcept
            };
            let task: QueueTask = serde_json::from_value(json!({
                "task_id":"task", "created_at":"2026-10-24T00:00:00Z", "kind":kind, "cache_hash":"a".repeat(32),
                "target":{"vault_path":"wiki/concepts/subject.md","kind":if field == "grounding" {"document-concepts"} else {"concept-synthesis"},"anchor":"## Synthesis"},
                "input":{"concept_policy":"supported-new","date":"2026-10-24"}
            })).unwrap();
            let subject = Subject::Queue {
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
                target: task.target.vault_path.clone(),
                target_revision: "b".repeat(64),
            };
            let binding = super::super::resources::ResultBinding {
                discovery: Vec::new(),
                selection: None,
                open_reviews: Vec::new(),
            };
            for (body, valid) in [
                ("## Sibling\nBody.", false),
                ("Parent\n======\nBody.", false),
                ("<!-- Unclosed block", false),
                ("```md\nUnclosed fence", false),
                ("", true),
                ("### Child\nBody.", true),
                ("> ## Quoted heading\n", true),
                ("- ## Nested heading\n", true),
                ("```md\n## Example\n```\n", true),
                ("    ## Indented example\n", true),
            ] {
                let mut value = json!({"synthesis":"Evidence.","related":null});
                if field == "grounding" {
                    value = json!({"concepts":[{"name":"Subject","aliases":[],"category":null,"admission":{"decision":"new"},"synthesis":body,"rss_evidence":[]}]});
                } else {
                    value[field] = json!(body);
                }
                let reply = json!({"status":"complete","value":value,"reason":null});
                let result = assemble(
                    &task,
                    &subject,
                    &binding,
                    &"c".repeat(64),
                    &Owners::default(),
                    reply.clone(),
                    4096,
                )
                .unwrap();
                assert_eq!(
                    matches!(result, Outcome::Complete(_)),
                    valid,
                    "{field}/{body:?}"
                );
                assert!(
                    valid || matches!(result, Outcome::NeedsAction(_)),
                    "{field}/{body:?}"
                );
                assert!(matches!(
                    assemble(
                        &task,
                        &subject,
                        &binding,
                        &"c".repeat(64),
                        &Owners::default(),
                        reply,
                        1
                    ),
                    Ok(Outcome::Rejected(
                        rejection::ProposalRejection::InvalidReply { .. }
                    ))
                ));
            }
        }
    }

    #[test]
    fn response_allowance_reserves_native_identity_and_preserves_explicit_evidence() {
        let task: QueueTask = serde_json::from_value(json!({
            "task_id":"task", "created_at":"2026-10-24T00:00:00Z", "kind":"extract-concepts", "cache_hash":"a".repeat(32),
            "target":{"vault_path":"wiki/documents/source.md","kind":"document-concepts","anchor":"## Related Concepts"},
            "input":{"concept_policy":"supported-new","date":"2026-10-24"}
        })).unwrap();
        let subject = Subject::Queue {
            task_id: task.task_id.clone(),
            cache_hash: task.cache_hash.clone(),
            target: task.target.vault_path.clone(),
            target_revision: "b".repeat(64),
        };
        let selection = json!({"policy":"independent-screening-v1","inventory_revision":"c".repeat(64),"decisions_revision":"d".repeat(64)});
        let binding = super::super::resources::ResultBinding {
            discovery: vec![lk_core::discovery::DiscoveryQuery {
                query: "Protocol".into(),
                phrase: true,
                spacing: false,
            }],
            selection: Some(serde_json::from_value(selection.clone()).unwrap()),
            open_reviews: Vec::new(),
        };
        let revision = "e".repeat(64);
        let owners = Owners(vec![lk_queue::ConceptOwner {
            path: "wiki/concepts/protocol.md".into(),
            revision: "f".repeat(64),
        }]);
        let limit = response_limit(&task, &subject, &binding, &revision, &owners, 4096).unwrap();
        assert!(limit < 4096);
        let mut reply = json!({"status":"complete","reason":null,"value":{"concepts":[{
            "name":"Protocol — 좁은 범위", "aliases":[],"category":null,"admission":{"decision":"reuse","owner_ref":"o0"},
            "synthesis":"A source question remains unknown.","rss_evidence":[{"event_id":"rss:exact","revision":"1".repeat(64)}]
        }]}});
        let base = serde_json::to_vec(&reply).unwrap().len();
        reply["value"]["concepts"][0]["synthesis"] = json!("x".repeat(limit - base));
        assert!(serde_json::to_vec(&reply).unwrap().len() <= limit);
        let Outcome::Complete(result) = assemble(
            &task,
            &subject,
            &binding,
            &revision,
            &owners,
            reply.clone(),
            4096,
        )
        .unwrap() else {
            panic!("complete")
        };
        assert_eq!(result["selection"], selection);
        assert_eq!(result["discovery"][0]["query"], "Protocol");
        assert_eq!(
            result["concepts"][0]["rss_evidence"],
            reply["value"]["concepts"][0]["rss_evidence"]
        );
        assert_eq!(
            result["target"],
            serde_json::to_value(&task.target).unwrap()
        );
        assert!(serde_json::to_vec(&result).unwrap().len() <= 4096);
        reply["value"]["task_id"] = json!("forged");
        assert!(matches!(
            assemble(&task, &subject, &binding, &revision, &owners, reply, 4096),
            Ok(Outcome::Rejected(
                rejection::ProposalRejection::InvalidReply { .. }
            ))
        ));
        assert!(response_limit(&task, &subject, &binding, &revision, &owners, 10).is_err());
    }
}
