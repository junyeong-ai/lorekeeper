use miette::IntoDiagnostic;
use serde_json::{Value, json};

use super::{Prepared, Subject, Work};
use crate::commands::execution::audit::{self, Judgment};

pub(super) fn validate_result_capacity(
    candidate: &lk_graph::audit::AuditCandidate,
    limit: usize,
) -> miette::Result<()> {
    let assessment = lk_graph::audit::AuditAssessment {
        path: candidate.path.clone(),
        file_revision: candidate.file_revision.clone(),
        input_revision: candidate.input_revision.clone(),
        disposition: lk_graph::audit::AuditDisposition::Reviewed,
        reason: String::new(),
        reviews: candidate
            .reviews
            .iter()
            .map(|review| review.path.clone())
            .collect(),
        review_refs: Vec::new(),
        resolutions: Vec::new(),
    };
    let minimum = with_minimum_settlement(assessment, &candidate.reviews)?;
    audit::validate_result_capacity(&[minimum], limit)
}

fn assessment(prepared: &Prepared) -> miette::Result<lk_graph::audit::AuditAssessment> {
    let Subject::Audit {
        path,
        file_revision,
        input_revision,
    } = &prepared.subject
    else {
        return Err(miette::miette!(
            "audit finalization requires an audit subject"
        ));
    };
    Ok(lk_graph::audit::AuditAssessment {
        path: path.clone(),
        file_revision: file_revision.clone(),
        input_revision: input_revision.clone(),
        disposition: lk_graph::audit::AuditDisposition::Reviewed,
        reason: String::new(),
        reviews: serde_json::from_value(prepared.context["purpose"]["review_dependencies"].clone())
            .into_diagnostic()?,
        review_refs: Vec::new(),
        resolutions: Vec::new(),
    })
}

/// A follow-up can reference every current audit publication with less JSON than resolving
/// them. A stale audit publication needs a resolution even in that follow-up.
fn with_minimum_settlement(
    mut assessment: lk_graph::audit::AuditAssessment,
    reviews: &[lk_graph::audit::AuditReviewDependency],
) -> miette::Result<lk_graph::audit::AuditAssessment> {
    use lk_graph::audit::{AuditDisposition, AuditResolution, AuditReviewState};
    for review in super::review::audit_settlement_reviews(reviews)?
        .filter(|review| review.requires_audit_settlement())
    {
        if review.state == AuditReviewState::Open {
            assessment.review_refs.push(review.path.clone());
        } else {
            assessment.resolutions.push(AuditResolution {
                review: review.path.clone(),
                resolution: "x".into(),
            });
        }
    }
    if !assessment.review_refs.is_empty() {
        assessment.disposition = AuditDisposition::FollowUp;
    }
    Ok(assessment)
}

fn minimum_assessment(prepared: &Prepared) -> miette::Result<lk_graph::audit::AuditAssessment> {
    with_minimum_settlement(assessment(prepared)?, prepared.scoped_audit_reviews()?)
}

/// The reviews naming the subject that its assessment can reference or resolve.
fn open_reviews(prepared: &Prepared) -> miette::Result<Vec<Value>> {
    use lk_graph::audit::AuditReviewState;
    Ok(
        super::review::audit_settlement_reviews(prepared.scoped_audit_reviews()?)?
            .map(|review| {
                json!({"review":review.path,
            "audit_published":review.unedited_publisher == Some(lk_vault::ReviewPublisher::Audit),
            "evidence_changed":review.state == AuditReviewState::NeedsReassessment})
            })
            .collect(),
    )
}

/// Shows subject `index` of `request` the open reviews naming it, when there are any.
fn disclose_open_reviews(
    request: &mut Value,
    index: usize,
    prepared: &Prepared,
) -> miette::Result<()> {
    let open = open_reviews(prepared)?;
    if !open.is_empty() {
        request["subjects"][index]["open_reviews"] = open.into();
    }
    Ok(())
}

/// Compact JSON bytes an assessment request gives one subject's context cards.
const CONTEXT_CARD_BYTES: usize = 2048;

const CONTEXT_CARD_AUTHORITY: &str = "These pages matched the discovery queries beyond the pages read in full. Only their address and title are shown: they were not read, support nothing and settle nothing.";

/// Shows subject `index` its context cards in `request`, in roster order while they fit
/// `CONTEXT_CARD_BYTES` and the complete request fits `max_input_bytes`, and counts the rest
/// as omitted. The request already holds the subject's evidence, so cards only take the room
/// it leaves; without room even for the count they are not shown.
fn disclose_context_cards(
    request: &mut Value,
    index: usize,
    cards: &[lk_graph::audit::AuditContextCard],
    max_input_bytes: usize,
) -> miette::Result<()> {
    if cards.is_empty() {
        return Ok(());
    }
    let disclosure = |shown: usize| {
        json!({"authority":CONTEXT_CARD_AUTHORITY, "pages":&cards[..shown],
            "omitted":cards.len() - shown})
    };
    let fits = |request: &mut Value, shown: usize| -> miette::Result<bool> {
        if serde_json::to_vec(&cards[..shown]).into_diagnostic()?.len() > CONTEXT_CARD_BYTES {
            return Ok(false);
        }
        request["subjects"][index]["context_cards"] = disclosure(shown);
        Ok(serde_json::to_vec(request).into_diagnostic()?.len() <= max_input_bytes)
    };
    // The largest fitting prefix: fitting is monotone in the number shown.
    let (mut low, mut high) = (0, cards.len());
    if !fits(request, low)? {
        request["subjects"][index]
            .as_object_mut()
            .expect("an assessment subject is an object")
            .remove("context_cards");
        return Ok(());
    }
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if fits(request, middle)? {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    request["subjects"][index]["context_cards"] = disclosure(low);
    Ok(())
}

/// The assessment request for `completed` before its context cards, which take only the room
/// it leaves.
fn evidence_request(work: &Work, prepared: &Prepared, completed: &Value) -> miette::Result<Value> {
    if completed["work_id"] != work.plan.id || completed["context"] != prepared.context {
        return Err(miette::miette!(
            "audit finalizer differs from completed Work"
        ));
    }
    let mut request = json!({
        "schema":"native-audit-results-v1",
        "subjects":[{"subject_ref":"s0", "work":completed,
            "review_evidence":shown_review_evidence(prepared, completed)}],
        "max_input_bytes":work.max_input_bytes,
        "max_result_bytes":work.plan.max_result_bytes,
        "max_response_bytes":audit::response_limit(&[minimum_assessment(prepared)?], work.plan.max_result_bytes)?,
        "response_schema":response_schema([prepared])?,
        "instructions":audit::instructions(),
        "contracts":audit::contracts()?,
        "contract_revision":contract_revision()?,
    });
    disclose_open_reviews(&mut request, 0, prepared)?;
    Ok(request)
}

/// The subject's `review_evidence` a bounded assessment can cite: the resources among it that
/// its completion's evidence table shows, since the finalizer reads only those.
fn shown_review_evidence(prepared: &Prepared, completed: &Value) -> Vec<usize> {
    let shown = completed["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|guard| guard["resource"].as_u64())
        .collect::<std::collections::BTreeSet<_>>();
    prepared
        .audit_review_evidence
        .iter()
        .copied()
        .filter(|index| shown.contains(&(*index as u64)))
        .collect()
}

/// The reply schema of an assessment request for `subjects`, admitting the open reviews naming
/// them.
fn response_schema<'a>(subjects: impl IntoIterator<Item = &'a Prepared>) -> miette::Result<Value> {
    let mut open = std::collections::BTreeSet::new();
    for prepared in subjects {
        open.extend(
            super::review::audit_settlement_reviews(prepared.scoped_audit_reviews()?)?
                .map(|review| review.path.as_str()),
        );
    }
    Ok(audit::schema(&open))
}

/// The smallest assessment request `work` can send for its subject: either route's request
/// around the smallest completion it carries (`Work::completion_floors`), before context cards.
pub(super) fn floor(work: &Work, prepared: &Prepared) -> miette::Result<usize> {
    work.completion_floors()?
        .iter()
        .try_fold(usize::MAX, |floor, completed| {
            let request = evidence_request(work, prepared, completed)?;
            Ok(floor.min(serde_json::to_vec(&request).into_diagnostic()?.len()))
        })
}

pub(super) fn request(
    work: &Work,
    prepared: &Prepared,
    completed: &Value,
) -> miette::Result<Value> {
    let mut request = evidence_request(work, prepared, completed)?;
    disclose_context_cards(
        &mut request,
        0,
        &prepared.audit_context_cards,
        work.max_input_bytes,
    )?;
    Ok(request)
}

/// The bounded finalizer's judgment of its subject from `completed`, carrying the review its
/// follow-up publishes.
pub(super) fn assemble(
    root: &std::path::Path,
    config: &lk_core::config::Config,
    prepared: &Prepared,
    completed: &Value,
    reply: Value,
) -> miette::Result<super::generation::Outcome> {
    // The one reply answers this subject, so a reply that breaks the contract is its rejection.
    let judgment = match audit::decode(reply, "s0", prepared.scoped_audit_reviews()?) {
        Ok(judgment) => judgment,
        Err(detail) => {
            return Ok(super::generation::Outcome::Rejected(
                super::generation::rejection::ProposalRejection::invalid_reply(detail),
            ));
        }
    };
    Ok(match judgment {
        Judgment::NeedsAction(reason) => super::generation::Outcome::NeedsAction(reason),
        Judgment::Complete {
            disposition,
            reason,
            review_refs,
            resolutions,
            review,
        } => match judge(
            root,
            config,
            prepared,
            &shown_review_evidence(prepared, completed),
            Settlement {
                disposition,
                reason,
                review_refs,
                resolutions,
            },
            review,
        )? {
            Judged::Assessed(assessment, review) => super::generation::Outcome::Complete(
                serde_json::to_value(lk_graph::audit::AuditResults {
                    assessments: vec![assessment],
                    reviews: review.into_iter().collect(),
                })
                .into_diagnostic()?,
            ),
            Judged::NeedsAction(reason) => super::generation::Outcome::NeedsAction(reason),
        },
    })
}

/// A completed judgment of an audit subject: its assessment with the review its follow-up
/// publishes, or the action that holds the subject.
pub(in crate::commands) enum Judged {
    Assessed(
        lk_graph::audit::AuditAssessment,
        Option<lk_vault::ReviewPublication>,
    ),
    NeedsAction(String),
}

/// A complete judgment of an audit subject apart from the review its follow-up proposes: its
/// disposition and reason, the open reviews it rests on and the audits' own it resolves.
pub(in crate::commands) struct Settlement {
    pub disposition: lk_graph::audit::AuditDisposition,
    pub reason: String,
    pub review_refs: Vec<String>,
    pub resolutions: Vec<lk_graph::audit::AuditResolution>,
}

/// Judge `prepared`'s subject complete, with the review a follow-up proposes once Rust admits it
/// on evidence among the `review_evidence` its request showed and the result carrying it fits
/// `max_result_bytes`; its recording places it. A proposal
/// repeating an open scoped review leaves the judgment to that review, which the follow-up then
/// rests on. Any other refused proposal, one repeating a review the judgment resolves, one left
/// without an address or one the recording would not publish included, holds the subject as an
/// action naming the proposed review and the refusal: its finding is recorded nowhere else, so no
/// follow-up records against another open review in its place.
fn judge(
    root: &std::path::Path,
    config: &lk_core::config::Config,
    prepared: &Prepared,
    review_evidence: &[usize],
    settlement: Settlement,
    review: Option<super::ProposedReview>,
) -> miette::Result<Judged> {
    let assessment = lk_graph::audit::AuditAssessment {
        disposition: settlement.disposition,
        reason: settlement.reason,
        review_refs: settlement.review_refs,
        resolutions: settlement.resolutions,
        ..assessment(prepared)?
    };
    let mut result = lk_graph::audit::AuditResults::from(vec![assessment]);
    if let Some(proposal) = &review {
        let refusal =
            match super::review::admit_audit(root, config, prepared, review_evidence, proposal)? {
                Ok(admitted) => {
                    result.reviews.push(admitted.into_publication());
                    None
                }
                Err(super::review::Refusal::Repeats {
                    review: repeated,
                    owner,
                }) => {
                    let scoped = prepared.scoped_audit_reviews()?;
                    let same_owner = |path: &str| {
                        scoped
                            .iter()
                            .find(|review| review.path == path)
                            .is_some_and(|review| review.owner.as_deref() == Some(owner.as_str()))
                    };
                    let assessment = &mut result.assessments[0];
                    if assessment
                        .resolutions
                        .iter()
                        .any(|resolution| same_owner(&resolution.review))
                    {
                        Some(format!(
                            "it repeats {repeated}, which this judgment resolves"
                        ))
                    } else {
                        if !assessment
                            .review_refs
                            .iter()
                            .any(|review| same_owner(review))
                        {
                            assessment.review_refs.push(repeated);
                        }
                        None
                    }
                }
                Err(refusal) => Some(refusal.to_string()),
            };
        if let Some(refusal) = refusal {
            return refused(&result, proposal, &refusal);
        }
    }
    let bytes = serde_json::to_vec(&result).into_diagnostic()?.len();
    let limit = super::limits(config)?.max_result_bytes;
    if bytes > limit {
        if let Some(proposal) = review.as_ref().filter(|_| !result.reviews.is_empty()) {
            return refused(
                &result,
                proposal,
                &format!(
                    "the result carrying it takes {bytes} bytes, above max_result_bytes {limit}"
                ),
            );
        }
        return Ok(Judged::NeedsAction(format!(
            "the assessment result takes {bytes} bytes, above max_result_bytes {limit}"
        )));
    }
    match prepared.validate_audit_result(root, &serde_json::to_value(&result).into_diagnostic()?) {
        Ok(assessment) => Ok(Judged::Assessed(assessment, result.reviews.pop())),
        Err(error) => {
            if let Some(proposal) = &review
                && let Some(refusal) = crate::commands::audit::review_refusal(&error)
            {
                return refused(&result, proposal, &refusal);
            }
            match crate::commands::audit::assessment_blocker(&error) {
                Some(reason) => Ok(Judged::NeedsAction(reason)),
                None => Err(error),
            }
        }
    }
}

/// The action holding a subject whose follow-up proposed a review that was `refusal`ed.
fn refused(
    result: &lk_graph::audit::AuditResults,
    proposal: &super::ProposedReview,
    refusal: &str,
) -> miette::Result<Judged> {
    Ok(Judged::NeedsAction(format!(
        "{}; its proposed {} review \"{}\" was refused: {refusal}",
        result.assessments[0].reason,
        serde_json::to_value(proposal.kind)
            .into_diagnostic()?
            .as_str()
            .unwrap_or_default(),
        proposal.title.trim(),
    )))
}

/// The audit-assessment attempt binding for this prepared subject and its context revision. A
/// bounded assessment passes the `completed` Work its request reads, whose reduced root or
/// frontier proof the binding also names: a hold on one completion never holds another.
pub(super) fn assessment_binding(
    prepared: &Prepared,
    context_revision: &str,
    completed: Option<&Value>,
    request: &Value,
) -> miette::Result<super::preparation::Binding> {
    let Subject::Audit {
        path,
        file_revision,
        ..
    } = &prepared.subject
    else {
        return Err(miette::miette!(
            "audit assessment requires an audit subject"
        ));
    };
    let completion = completed
        .map(|completed| {
            match (
                completed["work_id"].as_str(),
                completed["result_revision"].as_str(),
            ) {
                (Some(work_id), Some(revision)) => {
                    Ok(super::preparation::BoundedCompletion { work_id, revision })
                }
                _ => Err(miette::miette!(
                    "completed Work names no Work or result revision"
                )),
            }
        })
        .transpose()?;
    super::preparation::Binding::audit_assessment(
        path,
        file_revision,
        context_revision,
        completion,
        request,
        &audit::schema(&Default::default()),
    )
}

#[derive(Clone)]
pub(in crate::commands) struct WholeSubject {
    prepared: Prepared,
    pub candidate: lk_graph::audit::AuditCandidate,
    revision: String,
    /// The stored Work that continues this subject, which a whole judgment cannot complete.
    stored_work: Option<String>,
    contract_revision: String,
    action: Option<crate::commands::audit::action::Snapshot>,
    /// The needs-action holding this exact input until its re-judgment comes due.
    action_hold: Option<String>,
    /// The hold of its whole assessment's attempt while its Work has recorded no progress;
    /// recorded progress forces the bounded route, whose requests carry their own holds.
    attempt: Option<String>,
}

impl WholeSubject {
    fn binding(&self) -> crate::commands::audit::action::Binding<'_> {
        crate::commands::audit::action::Binding {
            path: &self.candidate.path,
            context_revision: &self.revision,
            contract_revision: &self.contract_revision,
        }
    }

    pub fn hold(&self) -> Option<&str> {
        self.action_hold.as_deref().or(self.attempt.as_deref())
    }

    pub fn same_input(&self, other: &Self) -> bool {
        self.candidate.path == other.candidate.path
            && self.revision == other.revision
            && self.stored_work == other.stored_work
            && self.contract_revision == other.contract_revision
            && self.prepared.audit_review_evidence == other.prepared.audit_review_evidence
    }

    pub fn guard(&self, mutation: &mut lk_vault::MutationPlan) {
        self.prepared.guard_pages(mutation);
    }

    /// This subject's completed judgment, as `judge` assembles it.
    pub fn judge(
        &self,
        root: &std::path::Path,
        config: &lk_core::config::Config,
        settlement: Settlement,
        review: Option<super::ProposedReview>,
    ) -> miette::Result<Judged> {
        judge(
            root,
            config,
            &self.prepared,
            &self.prepared.audit_review_evidence,
            settlement,
            review,
        )
    }

    /// The reviews scoped to this subject, as its capture read them.
    pub fn scoped_reviews(&self) -> miette::Result<&[lk_graph::audit::AuditReviewDependency]> {
        self.prepared.scoped_audit_reviews()
    }

    pub fn plan_hold(
        &self,
        root: &std::path::Path,
        reason: String,
        mutation: &mut lk_vault::MutationPlan,
    ) -> miette::Result<()> {
        self.guard(mutation);
        crate::commands::audit::action::plan_hold(
            root,
            self.binding(),
            reason,
            self.action.as_ref(),
            mutation,
        )
    }

    /// Holds this exact subject input after its tool-enabled `request` failed to return; the
    /// returned binding reports the hold once `mutation` is applied.
    pub fn plan_failure_hold(
        &self,
        root: &std::path::Path,
        request: &Value,
        failure: super::state::InvocationFailure,
        mutation: &mut lk_vault::MutationPlan,
    ) -> miette::Result<super::preparation::Binding> {
        self.guard(mutation);
        let binding = assessment_binding(&self.prepared, &self.revision, None, request)?;
        mutation.extend(binding.plan_record(
            root,
            super::preparation::Disposition::invocation_failed(failure),
        )?);
        Ok(binding)
    }
}

pub(in crate::commands) fn capture_controlled(
    root: &std::path::Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    candidate: &lk_graph::audit::AuditCandidate,
    read: &lk_vault::ReadControl,
) -> miette::Result<WholeSubject> {
    let mut prepared = super::resources::audit_candidate_controlled(root, config, candidate, read)?;
    let work = super::expected(root, &mut prepared, config, config_revision)?;
    capture_prepared(root, config_revision, candidate, prepared, &work)
}

/// `prepared` as a whole subject; `work` is the Work it continues (`expected()`).
pub(super) fn capture_prepared(
    root: &std::path::Path,
    config_revision: &str,
    candidate: &lk_graph::audit::AuditCandidate,
    prepared: Prepared,
    work: &super::Work,
) -> miette::Result<WholeSubject> {
    let revision = prepared.revision(config_revision)?;
    let stored_work = work
        .has_recorded_progress(root)?
        .then(|| work.plan.id.clone());
    let attempt = match stored_work {
        Some(_) => None,
        None => assessment_binding(&prepared, &revision, None, &json!({}))?.held(root)?,
    };
    let contract_revision = contract_revision()?;
    let (action, action_hold) = match crate::commands::audit::action::read(root, &candidate.path) {
        Ok(action) => {
            let hold = action.as_ref().and_then(|action| {
                action.standing(&crate::commands::audit::action::Binding {
                    path: &candidate.path,
                    context_revision: &revision,
                    contract_revision: &contract_revision,
                })
            });
            (action, hold)
        }
        Err(error) => (
            None,
            Some(super::host::DamagedHold::reason(&error).ok_or(error)?),
        ),
    };
    Ok(WholeSubject {
        attempt,
        revision,
        stored_work,
        prepared,
        candidate: candidate.clone(),
        contract_revision,
        action,
        action_hold,
    })
}

fn contract_revision() -> miette::Result<String> {
    hash_contracts(&audit::contracts()?, &audit::repair_procedures()?)
}

fn hash_contracts(supplied: &[Value], repair_procedures: &[Value]) -> miette::Result<String> {
    Ok(lk_core::rss_original::digest(
        &serde_json::to_vec(&(
            audit::schema(&Default::default()),
            audit::instructions(),
            supplied,
            repair_procedures,
        ))
        .into_diagnostic()?,
    ))
}

/// The hold on this subject that its Work's own requests do not decide: a semantic action on
/// its context under the assessment rules, which holds every route, and, while `work` has
/// recorded no progress, the attempt of its whole assessment. Recorded progress forces the
/// bounded route, whose requests carry their own holds.
pub(super) fn processing_hold(
    root: &std::path::Path,
    config_revision: &str,
    candidate: &lk_graph::audit::AuditCandidate,
    prepared: &Prepared,
    work: &super::Work,
) -> miette::Result<Option<String>> {
    let revision = prepared.revision(config_revision)?;
    let action = match crate::commands::audit::action::read(root, &candidate.path) {
        Ok(action) => action,
        Err(error) => {
            return super::host::DamagedHold::reason(&error)
                .map(Some)
                .ok_or(error);
        }
    };
    if let Some(action) = action
        && let Some(reason) = action.standing(&crate::commands::audit::action::Binding {
            path: &candidate.path,
            context_revision: &revision,
            contract_revision: &contract_revision()?,
        })
    {
        return Ok(Some(reason));
    }
    if work.has_recorded_progress(root)? {
        return Ok(None);
    }
    assessment_binding(prepared, &revision, None, &json!({}))?.held(root)
}

pub(in crate::commands) fn whole_request(
    config: &lk_core::config::Config,
    subjects: &[WholeSubject],
) -> miette::Result<Value> {
    let bounds = super::limits(config)?;
    let assessments = subjects
        .iter()
        .map(|subject| minimum_assessment(&subject.prepared))
        .collect::<miette::Result<Vec<_>>>()?;
    let mut response_limit = audit::response_limit(&assessments, bounds.max_result_bytes)?;
    for subject in subjects {
        response_limit = response_limit.min(crate::commands::audit::action::response_limit(
            &subject.binding(),
        )?);
    }
    let mut request = json!({
        "schema":"native-audit-results-v1",
        "subjects":subjects.iter().enumerate().map(|(index, subject)| json!({
            "subject_ref":format!("s{index}"), "context":subject.prepared.context,
            "resources":subject.prepared.resources,
            "review_evidence":subject.prepared.audit_review_evidence,
        })).collect::<Vec<_>>(),
        "max_input_bytes":bounds.max_input_bytes,
        "max_result_bytes":bounds.max_result_bytes,
        "max_response_bytes":response_limit,
        "response_schema":response_schema(subjects.iter().map(|subject| &subject.prepared))?,
        "instructions":audit::instructions(),
        "contracts":audit::contracts()?,
        "contract_revision":contract_revision()?,
    });
    for (index, subject) in subjects.iter().enumerate() {
        disclose_open_reviews(&mut request, index, &subject.prepared)?;
        disclose_context_cards(
            &mut request,
            index,
            &subject.prepared.audit_context_cards,
            bounds.max_input_bytes,
        )?;
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUDIT_SUBJECT: &str = "wiki/documents/subject.md";
    const REVIEW_OWNER: &str = "wiki/explorations/finding.md";
    const REVIEW_ALIAS: &str = "wiki/explorations/finding-alias.md";
    const REVIEW_BODY: &str = "The subject omits the conditions of the finding.";

    fn audit_with_aliased_review(
        review_path: &str,
        pointer: &str,
        reviewed_subject: &str,
    ) -> (tempfile::TempDir, lk_core::config::Config, Prepared) {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.yaml");
        std::fs::write(&config_path,
            "vault: {root: vault, locale: en}\nidentity: {name: Tester, email: tester@example.com}\nsources:\n  notes: {type: manual, params: {inbox_dir: inbox}}\n",
        ).unwrap();
        let mut config = lk_core::config::Config::load(&config_path).unwrap();
        std::fs::create_dir_all(config.vault.root.join("wiki/documents")).unwrap();
        std::fs::create_dir_all(config.vault.root.join("wiki/explorations")).unwrap();
        config.vault.root = config.vault.root.canonicalize().unwrap();
        let root = &config.vault.root;
        let subject =
            format!("---\ntype: document\nknowledge_review: {pointer}\n---\nA finding.\n");
        std::fs::write(root.join(AUDIT_SUBJECT), &subject).unwrap();
        let revision = lk_core::concept::source_revision(&lk_vault::parse_page(&subject).unwrap());
        let mut review = json!({"status":"open","kind":"conflict","subjects":[reviewed_subject],
            "evidence":[{"path":AUDIT_SUBJECT,"revision":revision}],"resolution":null});
        let render = |review: &Value| {
            format!(
                "---\ntype: exploration\ntitle: Finding\nreview: {review}\n---\n{REVIEW_BODY}\n"
            )
        };
        review["publication_digest"] = json!(lk_vault::publication_digest(
            &lk_vault::parse_page(&render(&review)).unwrap()
        ));
        std::fs::write(root.join(review_path), render(&review)).unwrap();
        std::os::unix::fs::symlink(root.join(review_path), root.join(REVIEW_ALIAS)).unwrap();
        let scanned = lk_graph::scan::scan_vault(root, false).unwrap();
        let plan = lk_graph::audit::plan_selected(
            root,
            &config.vault.dirs,
            (&config.graph.audit).into(),
            &scanned,
            1,
            &[AUDIT_SUBJECT.into()],
            u64::MAX,
        )
        .unwrap();
        let prepared =
            super::super::resources::audit_candidate(root, &config, &plan.candidates[0]).unwrap();
        (directory, config, prepared)
    }

    #[test]
    fn audit_request_lists_one_settlement_row_per_review_owner() {
        let owner = "wiki/explorations/longer-finding-address.md";
        let (_directory, _config, prepared) =
            audit_with_aliased_review(owner, REVIEW_ALIAS, AUDIT_SUBJECT);
        assert_eq!(
            assessment(&prepared).unwrap().reviews,
            [REVIEW_ALIAS, owner]
        );
        let open = open_reviews(&prepared).unwrap();
        assert_eq!(
            open,
            [json!({"review":REVIEW_ALIAS,"audit_published":true,"evidence_changed":false})]
        );
        assert_eq!(
            minimum_assessment(&prepared).unwrap().review_refs,
            [REVIEW_ALIAS]
        );
        let resolution = json!({"subject_ref":"s0","status":"complete","disposition":"reviewed",
            "reason":"The finding was settled.","review_refs":[],"review":null,
            "resolutions":[{"review":open[0]["review"],"resolution":"The conditions are explicit."}]});
        assert!(audit::decode(resolution, "s0", prepared.scoped_audit_reviews().unwrap()).is_ok());

        let review = &prepared.scoped_audit_reviews().unwrap()[0];
        let aliases =
            ["z.md", "\".md", "a.md"].map(|path| lk_graph::audit::AuditReviewDependency {
                path: path.into(),
                ..review.clone()
            });
        let mut selected = super::super::review::audit_settlement_reviews(&aliases).unwrap();
        assert_eq!(selected.next().unwrap().path, "a.md");
        assert!(selected.next().is_none());
    }

    #[test]
    fn audit_repeat_matches_the_owner_of_a_referenced_or_resolved_review() {
        use lk_graph::audit::{AuditDisposition, AuditResolution};
        let (_directory, config, prepared) =
            audit_with_aliased_review(REVIEW_OWNER, REVIEW_ALIAS, AUDIT_SUBJECT);
        let evidence = prepared
            .resources
            .iter()
            .position(|resource| resource.address == AUDIT_SUBJECT)
            .unwrap();
        let judge_repeat = |review_refs, resolutions| {
            judge(
                &config.vault.root,
                &config,
                &prepared,
                &prepared.audit_review_evidence,
                Settlement {
                    disposition: AuditDisposition::FollowUp,
                    reason: "The finding still applies.".into(),
                    review_refs,
                    resolutions,
                },
                Some(super::super::ProposedReview {
                    kind: lk_vault::ReviewKind::Conflict,
                    title: "Finding".into(),
                    body: REVIEW_BODY.into(),
                    evidence: vec![evidence],
                    distinct_from: vec![],
                }),
            )
        };
        let referenced = judge_repeat(vec![REVIEW_ALIAS.into()], vec![]).unwrap();
        assert!(
            matches!(referenced, Judged::Assessed(assessment, None) if assessment.review_refs == [REVIEW_ALIAS])
        );

        let resolved = judge_repeat(
            vec![],
            vec![AuditResolution {
                review: REVIEW_ALIAS.into(),
                resolution: "The conditions are explicit.".into(),
            }],
        )
        .unwrap();
        assert!(matches!(resolved, Judged::NeedsAction(reason)
            if reason.contains(&format!("it repeats {REVIEW_OWNER}, which this judgment resolves"))));
    }

    #[test]
    fn audit_proposal_accepts_the_shown_review_address_under_an_inventory_alias() {
        let owner = "wiki/finding.md";
        let (_directory, config, prepared) = audit_with_aliased_review(owner, owner, AUDIT_SUBJECT);
        let inventory =
            lk_vault::ReviewInventory::load(&config.vault.root, &config.vault.dirs).unwrap();
        assert_eq!(inventory.paths().collect::<Vec<_>>(), [REVIEW_ALIAS]);
        let open = open_reviews(&prepared).unwrap();
        let shown = open[0]["review"].as_str().unwrap();
        assert_eq!(shown, owner);
        let proposal = serde_json::from_value(json!({
            "kind":"conflict","title":"A distinct finding","body":"The finding also overstates the certainty.",
            "evidence":prepared.audit_review_evidence,
            "distinct_from":[{"review":shown,"difference":"This finding concerns certainty rather than conditions."}]
        })).unwrap();
        let admitted = super::super::review::admit_audit(
            &config.vault.root,
            &config,
            &prepared,
            &prepared.audit_review_evidence,
            &proposal,
        )
        .unwrap();
        assert!(admitted.is_ok(), "{:?}", admitted.err());
    }

    #[test]
    fn audit_repeat_without_an_effectively_open_scoped_review_is_refused() {
        let (_directory, config, prepared) =
            audit_with_aliased_review(REVIEW_OWNER, REVIEW_ALIAS, "wiki/documents//subject.md");
        let scoped = prepared.scoped_audit_reviews().unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].path, REVIEW_ALIAS);
        assert_eq!(scoped[0].state, lk_graph::audit::AuditReviewState::Invalid);

        let judged = judge(
            &config.vault.root,
            &config,
            &prepared,
            &prepared.audit_review_evidence,
            Settlement {
                disposition: lk_graph::audit::AuditDisposition::FollowUp,
                reason: "The finding still applies.".into(),
                review_refs: vec![],
                resolutions: vec![],
            },
            Some(super::super::ProposedReview {
                kind: lk_vault::ReviewKind::Conflict,
                title: "Finding".into(),
                body: REVIEW_BODY.into(),
                evidence: prepared.audit_review_evidence.clone(),
                distinct_from: vec![],
            }),
        )
        .unwrap();
        assert!(matches!(judged, Judged::NeedsAction(reason)
            if reason.contains(REVIEW_OWNER) && reason.contains("not an effectively open review in the audit scope")));
    }

    #[test]
    fn result_capacity_counts_the_smallest_required_settlement() {
        use lk_graph::audit::{
            AuditDisposition, AuditResolution, AuditReviewDependency, AuditReviewState,
        };
        let root = tempfile::tempdir().unwrap();
        let path = "wiki/documents/subject.md";
        let review = "wiki/explorations/finding.md";
        std::fs::create_dir_all(root.path().join("wiki/documents")).unwrap();
        std::fs::write(
            root.path().join(path),
            "---\ntype: document\n---\nA finding.\n",
        )
        .unwrap();
        let dirs = lk_core::config::VaultDirs::default();
        let graph = lk_core::config::GraphConfig::default();
        let scanned = lk_graph::scan::scan_vault(root.path(), false).unwrap();
        let mut candidate = lk_graph::audit::plan_selected(
            root.path(),
            &dirs,
            (&graph.audit).into(),
            &scanned,
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap()
        .candidates
        .remove(0);
        candidate.reviews.push(AuditReviewDependency {
            path: review.into(),
            owner: Some(review.into()),
            file_revision: None,
            source_revision: None,
            state: AuditReviewState::Open,
            errors: vec![],
            evidence: vec![],
            unedited_publisher: Some(lk_vault::ReviewPublisher::Audit),
        });
        let mut result = lk_graph::audit::AuditAssessment {
            path: path.into(),
            file_revision: candidate.file_revision.clone(),
            input_revision: candidate.input_revision.clone(),
            disposition: AuditDisposition::FollowUp,
            reason: "x".into(),
            reviews: vec![review.into()],
            review_refs: vec![review.into()],
            resolutions: vec![],
        };
        let size = |assessment| {
            serde_json::to_vec(&lk_graph::audit::AuditResults::from(vec![assessment]))
                .unwrap()
                .len()
        };
        let open_floor = size(result.clone()) + r#","resolutions":[]"#.len();
        assert!(validate_result_capacity(&candidate, open_floor - 1).is_err());
        validate_result_capacity(&candidate, open_floor).unwrap();

        candidate.reviews[0].state = AuditReviewState::NeedsReassessment;
        result.disposition = AuditDisposition::Reviewed;
        result.review_refs.clear();
        result.resolutions.push(AuditResolution {
            review: review.into(),
            resolution: "x".into(),
        });
        let resolution_floor = size(result) + r#","review_refs":[]"#.len();
        assert!(resolution_floor > open_floor);
        let error = validate_result_capacity(&candidate, resolution_floor - 1).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<super::super::generation::ResultCapacity>()
                .unwrap()
                .minimum_bytes,
            resolution_floor
        );
        validate_result_capacity(&candidate, resolution_floor).unwrap();
    }

    #[test]
    fn judgment_holds_an_oversized_assessment_without_a_proposal() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.yaml");
        std::fs::write(&config_path,
            "vault: {root: vault, locale: en}\nidentity: {name: Tester, email: tester@example.com}\nsources:\n  notes: {type: manual, params: {inbox_dir: inbox}}\nexecution:\n  work: {max_result_bytes: 1024}\n",
        ).unwrap();
        let config = lk_core::config::Config::load(&config_path).unwrap();
        let root = config.vault.root.clone();
        let path = "wiki/documents/subject.md";
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join(path), "---\ntype: document\n---\nA finding.\n").unwrap();
        let scanned = lk_graph::scan::scan_vault(&root, false).unwrap();
        let plan = lk_graph::audit::plan_selected(
            &root,
            &config.vault.dirs,
            (&config.graph.audit).into(),
            &scanned,
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        let prepared =
            super::super::resources::audit_candidate(&root, &config, &plan.candidates[0]).unwrap();
        let judge_reason = |reason: String| {
            judge(
                &root,
                &config,
                &prepared,
                &[],
                Settlement {
                    disposition: lk_graph::audit::AuditDisposition::Reviewed,
                    reason,
                    review_refs: vec![],
                    resolutions: vec![],
                },
                None,
            )
            .unwrap()
        };
        assert!(matches!(
            judge_reason("Read the subject.".into()),
            Judged::Assessed(_, None)
        ));
        assert!(
            matches!(judge_reason("x".repeat(1024)), Judged::NeedsAction(reason)
            if reason.contains("above max_result_bytes 1024"))
        );
    }

    fn context_cards(count: usize) -> Vec<lk_graph::audit::AuditContextCard> {
        (0..count)
            .map(|index| lk_graph::audit::AuditContextCard {
                path: format!("wiki/documents/match-{index:02}.md"),
                title: format!("Match {index} {}", "with a long declared title ".repeat(4)),
            })
            .collect()
    }

    #[test]
    fn context_cards_take_only_the_room_their_allowance_and_the_request_leave() {
        let evidence = json!({"subjects":[{"subject_ref":"s0", "resources":["evidence"]}]});
        let cards = context_cards(40);
        let shown = |request: &Value| {
            request["subjects"][0]["context_cards"]["pages"]
                .as_array()
                .unwrap()
                .len()
        };
        let bytes = |value: &Value| serde_json::to_vec(value).unwrap().len();

        let mut request = evidence.clone();
        disclose_context_cards(&mut request, 0, &cards, usize::MAX).unwrap();
        let allowed = shown(&request);
        assert!(bytes(&request["subjects"][0]["context_cards"]["pages"]) <= CONTEXT_CARD_BYTES);
        assert!(serde_json::to_vec(&cards[..=allowed]).unwrap().len() > CONTEXT_CARD_BYTES);
        assert_eq!(
            request["subjects"][0]["context_cards"]["omitted"],
            cards.len() - allowed
        );

        // Near the input bound the cards give way, and the request still fits.
        let bound = bytes(&request) - 1;
        let mut tight = evidence.clone();
        disclose_context_cards(&mut tight, 0, &cards, bound).unwrap();
        assert!(bytes(&tight) <= bound);
        assert!(shown(&tight) < allowed);
        assert_eq!(
            tight["subjects"][0]["context_cards"]["omitted"],
            cards.len() - shown(&tight)
        );

        // Without room even for the count, the evidence stands alone.
        let mut full = evidence.clone();
        disclose_context_cards(&mut full, 0, &cards, bytes(&evidence)).unwrap();
        assert_eq!(full, evidence);
    }

    #[test]
    fn repair_procedure_changes_reopen_the_contract_without_expanding_its_payload() {
        let supplied = audit::contracts().unwrap();
        let repairs = audit::repair_procedures().unwrap();
        let mut changed = repairs.clone();
        changed[0]["body"] = json!("Read both guarded revisions.");
        assert_ne!(
            hash_contracts(&supplied, &repairs).unwrap(),
            hash_contracts(&supplied, &changed).unwrap(),
        );
    }
}
