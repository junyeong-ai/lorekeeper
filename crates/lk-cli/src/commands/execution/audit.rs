use lk_graph::audit::{AuditAssessment, AuditDisposition, AuditResolution, AuditReviewDependency};
use miette::IntoDiagnostic;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Breach, reply};
use crate::commands::work::{ProposedReview, proposal_properties};

pub(in crate::commands) enum Judgment {
    Complete {
        disposition: AuditDisposition,
        reason: String,
        /// The open scoped reviews whose question the subject still leaves open.
        review_refs: Vec<String>,
        /// The audits' own open reviews whose question the subject no longer leaves open.
        resolutions: Vec<AuditResolution>,
        /// The open review a follow-up publishes for a finding no scoped review records.
        review: Option<ProposedReview>,
    },
    NeedsAction(String),
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case", deny_unknown_fields)]
enum Response {
    Complete {
        subject_ref: String,
        disposition: AuditDisposition,
        reason: String,
        /// Named only where open reviews are, and by a follow-up.
        #[serde(default)]
        review_refs: Vec<String>,
        #[serde(default)]
        resolutions: Vec<AuditResolution>,
        #[serde(default)]
        review: Option<ProposedReview>,
    },
    NeedsAction {
        subject_ref: String,
        reason: String,
    },
}

/// The reply schema of an assessment whose subjects the reviews at `open` name. It admits no other
/// review address, so a reply cannot rest on another subject's review or misspell its own.
pub(in crate::commands) fn schema(open: &std::collections::BTreeSet<&str>) -> Value {
    let address = if open.is_empty() {
        json!({"type":"string"})
    } else {
        json!({"type":"string","enum":open})
    };
    let list = |items: Value| json!({"type":"array","items":items});
    let mut proposal = proposal_properties();
    proposal["distinct_from"]["items"]["properties"]["review"] = address.clone();
    if open.is_empty() {
        proposal["distinct_from"]["maxItems"] = 0.into();
    }
    let answer = |status: &str, fields: Value| {
        let mut answer = json!({"subject_ref":{"type":"string"},"reason":reply::reason()});
        for (field, value) in fields.as_object().expect("answer fields are an object") {
            answer[field] = value.clone();
        }
        reply::answer(status, answer)
    };
    let mut reviewed = json!({"disposition":{"type":"string","enum":["reviewed"]}});
    let mut proposing = json!({"disposition":{"type":"string","enum":["follow-up"]},
        "review":reply::object(proposal.into())});
    let mut answers = vec![answer("needs-action", json!({}))];
    if !open.is_empty() {
        let resolutions = list(reply::object(
            json!({"review":address.clone(),"resolution":{"type":"string","minLength":1}}),
        ));
        reviewed["resolutions"] = resolutions.clone();
        proposing["resolutions"] = resolutions;
        proposing["review_refs"] = list(address);
        // A follow-up rests on an open review it names, or on the one it proposes.
        let mut resting = proposing.clone();
        resting
            .as_object_mut()
            .expect("answer fields are an object")
            .remove("review");
        resting["review_refs"]["minItems"] = 1.into();
        answers.push(answer("complete", resting));
    }
    answers.extend([answer("complete", reviewed), answer("complete", proposing)]);
    reply::each("results", answers, None)
}

/// The judgment `value` gives the subject `subject_ref`, whose capture read the reviews `scoped`
/// (`lk_graph::audit::check_review_settlement`).
pub(in crate::commands) fn decode(
    value: Value,
    subject_ref: &str,
    scoped: &[AuditReviewDependency],
) -> miette::Result<Judgment> {
    let response: Response = serde_json::from_value(value)
        .map_err(|_| miette::miette!("invalid native audit response"))?;
    let (Response::Complete {
        subject_ref: answered,
        reason,
        ..
    }
    | Response::NeedsAction {
        subject_ref: answered,
        reason,
    }) = &response;
    if answered != subject_ref {
        return Err(miette::miette!(
            "audit response differs from its subject_ref"
        ));
    }
    if reason.trim().is_empty() {
        return Err(miette::miette!("audit response requires a nonblank reason"));
    }
    let (disposition, reason, review_refs, resolutions, review) = match response {
        Response::NeedsAction { reason, .. } => return Ok(Judgment::NeedsAction(reason)),
        Response::Complete {
            disposition: AuditDisposition::Reviewed,
            review: Some(_),
            ..
        } => {
            return Err(miette::miette!(
                "a reviewed subject leaves no finding to propose"
            ));
        }
        Response::Complete {
            disposition,
            reason,
            review_refs,
            resolutions,
            review,
            ..
        } => (disposition, reason, review_refs, resolutions, review),
    };
    lk_graph::audit::check_review_settlement(
        scoped,
        disposition,
        &review_refs,
        &resolutions,
        review.is_some(),
    )
    .map_err(|error| miette::miette!("{error}"))?;
    Ok(Judgment::Complete {
        disposition,
        reason,
        review_refs,
        resolutions,
        review,
    })
}

/// Each subject's judgment, in subject order, against the reviews its capture read (`scoped`). A
/// reply set its references cannot attribute (a wrong count, a missing, unknown, repeated or
/// omitted `subject_ref`) is an error; a reply attributed to its subject that breaks the contract
/// is only that subject's [`Breach`].
pub(in crate::commands) fn decode_batch(
    value: Value,
    scoped: &[&[AuditReviewDependency]],
) -> miette::Result<Vec<Result<Judgment, Breach>>> {
    let count = scoped.len();
    let replies = crate::commands::work::generation::replies(value, count)?;
    let mut ordered = (0..count).map(|_| None).collect::<Vec<_>>();
    for reply in replies {
        let subject_ref = reply["subject_ref"]
            .as_str()
            .ok_or_else(|| miette::miette!("audit response has no subject_ref"))?
            .to_owned();
        let index = (0..count)
            .find(|index| subject_ref == format!("s{index}"))
            .ok_or_else(|| miette::miette!("audit response contains an unknown subject_ref"))?;
        if ordered[index].is_some() {
            return Err(miette::miette!("audit response repeats a subject_ref"));
        }
        ordered[index] = Some(
            decode(reply.clone(), &subject_ref, scoped[index])
                .map_err(|detail| Breach { reply, detail }),
        );
    }
    ordered
        .into_iter()
        .map(|judgment| {
            judgment.ok_or_else(|| miette::miette!("audit response omits a subject_ref"))
        })
        .collect()
}

/// The smallest settlement must fit both the stored-result bound and the reply ceiling.
pub(in crate::commands) fn validate_result_capacity(
    assessments: &[AuditAssessment],
    limit: usize,
) -> miette::Result<()> {
    response_limit(assessments, limit).map(|_| ())
}

/// Reserve the largest stored-result overhead over the reply, when both settlement
/// fields appear on both sides. Check that the smallest settlement fits both bounds.
/// Assembly checks the exact stored bytes, including any admitted review publication.
pub(in crate::commands) fn response_limit(
    assessments: &[AuditAssessment],
    limit: usize,
) -> miette::Result<usize> {
    let mut minimum = assessments
        .iter()
        .map(|assessment| AuditAssessment {
            reason: "x".into(),
            ..assessment.clone()
        })
        .collect::<Vec<_>>();
    let (minimum_stored, minimum_reply) = settlement_sizes(&minimum)?;
    for assessment in &mut minimum {
        assessment.review_refs = vec!["x".into()];
        assessment.resolutions = vec![AuditResolution {
            review: "x".into(),
            resolution: "x".into(),
        }];
    }
    let (stored, reply) = settlement_sizes(&minimum)?;
    let stored_overhead = stored.saturating_sub(reply);
    let reply_overhead = reply.saturating_sub(stored);
    let minimum_bytes = minimum_stored.max(
        minimum_reply
            .saturating_sub(reply_overhead)
            .saturating_add(stored_overhead),
    );
    if minimum_bytes > limit {
        return Err(crate::commands::work::generation::ResultCapacity {
            minimum_bytes,
            max_result_bytes: limit,
        }
        .into());
    }
    Ok((limit - stored_overhead).saturating_add(reply_overhead))
}

fn settlement_sizes(assessments: &[AuditAssessment]) -> miette::Result<(usize, usize)> {
    let responses = assessments
        .iter()
        .enumerate()
        .map(|(index, assessment)| {
            json!({"subject_ref":format!("s{index}"),"status":"complete",
                "disposition":assessment.disposition,"reason":assessment.reason,
                "review_refs":assessment.review_refs,"resolutions":assessment.resolutions})
        })
        .collect::<Vec<_>>();
    let response_bytes = serde_json::to_vec(&json!({"results":responses}))
        .into_diagnostic()?
        .len();
    let result_bytes = serde_json::to_vec(&json!({"assessments":assessments}))
        .into_diagnostic()?
        .len();
    Ok((result_bytes, response_bytes))
}

/// The lore-wiki sections a native assessment's request supplies.
const SUPPLIED: [(&str, &str); 2] = [
    ("references/maintenance.md", "## Native assessment"),
    ("references/curation.md", "## Curation criteria"),
];

/// The lore-wiki sections a native assessment reads when it needs a repair, which its supplied
/// section names. With the supplied sections, the reply schema and the instructions they are the
/// contract a held judgment is bound to; the rest of these references (operating notes, the manual
/// workflow) is outside it, as is guidance the procedures point to.
const REPAIR_PROCEDURES: [(&str, &str); 3] = [
    (
        "references/curation.md",
        "## Metadata and review corrections",
    ),
    (
        "references/curation.md",
        "## Repair a broken concept address",
    ),
    ("references/curation.md", "## Merge equivalent concepts"),
];

pub(in crate::commands) fn contracts() -> miette::Result<Vec<Value>> {
    sections(&SUPPLIED)
}

pub(in crate::commands) fn repair_procedures() -> miette::Result<Vec<Value>> {
    sections(&REPAIR_PROCEDURES)
}

fn sections(sections: &[(&str, &str)]) -> miette::Result<Vec<Value>> {
    let files = lk_dist::skill_files_for(lk_core::execution::AgentEngine::Codex, "lore-wiki");
    sections
        .iter()
        .map(|(path, heading)| {
            let file = files
                .iter()
                .find(|file| file.relative == *path)
                .ok_or_else(|| miette::miette!("missing native audit contract: {path}"))?;
            Ok(json!({
                "source":format!("lore-wiki/{path}"), "heading":heading,
                "body":super::finalization::instruction_section(file.contents, heading)?,
            }))
        })
        .collect()
}

pub(in crate::commands) fn instructions() -> &'static str {
    "Judge exactly these subjects by the supplied contracts. Keep the complete JSON within max_response_bytes; if it cannot fit, use needs-action rather than omit material evidence or uncertainty."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplied_contracts_preserve_native_judgment_and_curation_sections() {
        let contracts = contracts().unwrap();
        for (source, body) in [
            (
                "lore-wiki/references/maintenance.md",
                include_str!("../../../../../skills/lore-wiki/references/maintenance.md"),
            ),
            (
                "lore-wiki/references/curation.md",
                include_str!("../../../../../skills/lore-wiki/references/curation.md"),
            ),
        ] {
            assert_eq!(
                contracts
                    .iter()
                    .find(|contract| contract["source"] == source)
                    .unwrap()["body"],
                super::super::finalization::instruction_section(
                    body,
                    if source.ends_with("maintenance.md") {
                        "## Native assessment"
                    } else {
                        "## Curation criteria"
                    },
                )
                .unwrap()
            );
        }
    }

    fn open_review(
        path: &str,
        unedited_publisher: Option<lk_vault::ReviewPublisher>,
    ) -> AuditReviewDependency {
        AuditReviewDependency {
            path: path.into(),
            owner: Some(path.into()),
            file_revision: None,
            source_revision: None,
            state: lk_graph::audit::AuditReviewState::Open,
            errors: Vec::new(),
            evidence: Vec::new(),
            unedited_publisher,
        }
    }

    fn reply(
        status: &str,
        disposition: Value,
        refs: Value,
        resolutions: Value,
        review: Value,
    ) -> Value {
        let mut reply =
            json!({"subject_ref":"s0","status":status,"reason":"Read the supplied scope."});
        for (field, value) in [
            ("disposition", disposition),
            ("review_refs", refs),
            ("resolutions", resolutions),
            ("review", review),
        ] {
            if !value.is_null() {
                reply[field] = value;
            }
        }
        reply
    }

    #[test]
    fn a_reply_can_name_only_the_open_reviews_its_request_lists() {
        let follow_ups = |open: &[&str]| {
            schema(&open.iter().copied().collect())["properties"]["results"]["items"]["anyOf"]
                .as_array()
                .unwrap()
                .iter()
                .map(|answer| answer["properties"].clone())
                .filter(|fields| fields["disposition"]["enum"][0] == "follow-up")
                .collect::<Vec<_>>()
        };
        let lists = |fields: &Value| {
            [
                (&fields["review_refs"], "/items"),
                (&fields["resolutions"], "/items/properties/review"),
                (
                    &fields["review"]["properties"]["distinct_from"],
                    "/items/properties/review",
                ),
            ]
            .map(|(list, address)| (list.clone(), list.pointer(address).unwrap().clone()))
        };
        let open = ["wiki/explorations/a.md", "wiki/explorations/b.md"];
        let [resting, proposing] = &follow_ups(&open)[..] else {
            panic!("a follow-up proposes a review or rests on an open one");
        };
        for (list, address) in lists(proposing) {
            assert_eq!(address["enum"], json!(open));
            assert!(list["maxItems"].is_null());
        }
        assert!(resting["review"].is_null());
        assert_eq!(resting["review_refs"]["minItems"], 1);
        let [proposing] = &follow_ups(&[])[..] else {
            panic!("a follow-up proposes its review where none is open");
        };
        assert!(proposing["review_refs"].is_null() && proposing["resolutions"].is_null());
        assert_eq!(
            proposing["review"]["properties"]["distinct_from"]["maxItems"],
            0
        );
    }

    #[test]
    fn judgments_distinguish_completed_follow_up_from_unfinished_work() {
        let owner = "wiki/explorations/owner.md";
        let audit = "wiki/explorations/audit.md";
        let scoped = [
            open_review(owner, None),
            open_review(audit, Some(lk_vault::ReviewPublisher::Audit)),
        ];
        let resolved =
            json!([{"review":audit,"resolution":"The concept now states the condition."}]);
        assert!(matches!(
            decode(reply("complete", json!("follow-up"), json!([owner]), resolved.clone(), Value::Null), "s0", &scoped).unwrap(),
            Judgment::Complete { disposition: AuditDisposition::FollowUp, review: None, ref review_refs, ref resolutions, .. }
                if review_refs == &[owner] && resolutions.len() == 1
        ));
        assert!(matches!(
            decode(
                reply(
                    "needs-action",
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null
                ),
                "s0",
                &scoped
            )
            .unwrap(),
            Judgment::NeedsAction(_)
        ));
        let review = json!({"kind":"evidence-gap","title":"Unsupported retry policy","body":"No cited source states it.","evidence":[0],"distinct_from":[]});
        assert!(matches!(
            decode(
                reply(
                    "complete",
                    json!("follow-up"),
                    json!([]),
                    resolved.clone(),
                    review.clone()
                ),
                "s0",
                &scoped
            )
            .unwrap(),
            Judgment::Complete {
                disposition: AuditDisposition::FollowUp,
                review: Some(_),
                ..
            }
        ));
        assert!(matches!(
            decode(
                reply(
                    "complete",
                    json!("reviewed"),
                    json!([]),
                    resolved.clone(),
                    Value::Null
                ),
                "s0",
                &scoped
            )
            .unwrap(),
            Judgment::Complete {
                disposition: AuditDisposition::Reviewed,
                ..
            }
        ));
        for value in [
            json!({"subject_ref":"s0","status":"needs-action","disposition":"reviewed","reason":"Conflicting"}),
            json!({"subject_ref":"s0","status":"complete","disposition":"reviewed","reason":"  ","resolutions":resolved}),
            json!({"subject_ref":"s0","status":"complete","reason":"Missing disposition","resolutions":resolved}),
            json!({"subject_ref":"s0","status":"complete","disposition":"reviewed","reason":"Unsettled audit review"}),
            json!({"subject_ref":"s0","status":"complete","disposition":"reviewed","reason":"Claim","resolutions":resolved,"path":"forged"}),
            json!({"subject_ref":"s0","status":"unknown","reason":"Unknown"}),
            reply(
                "complete",
                json!("reviewed"),
                json!([]),
                resolved.clone(),
                review.clone(),
            ),
            reply(
                "needs-action",
                Value::Null,
                Value::Null,
                Value::Null,
                review.clone(),
            ),
            reply(
                "complete",
                json!("follow-up"),
                json!([owner]),
                resolved.clone(),
                json!({"kind":"evidence-gap"}),
            ),
            // The settlement the subject's reviews require (`check_review_settlement`).
            reply(
                "needs-action",
                Value::Null,
                json!([owner]),
                Value::Null,
                Value::Null,
            ),
            reply(
                "complete",
                json!("follow-up"),
                json!([]),
                resolved.clone(),
                Value::Null,
            ),
            reply(
                "complete",
                json!("follow-up"),
                json!([owner]),
                json!([]),
                Value::Null,
            ),
            reply(
                "complete",
                json!("reviewed"),
                json!([owner]),
                resolved.clone(),
                Value::Null,
            ),
            reply(
                "complete",
                json!("reviewed"),
                json!([]),
                json!([{"review":owner,"resolution":"Settled."},{"review":audit,"resolution":"Settled."}]),
                Value::Null,
            ),
        ] {
            assert!(decode(value, "s0", &scoped).is_err());
        }
    }

    /// A review whose evidence changed carries no follow-up. Automation's is resolved, whichever
    /// automation published it; a person's admits no judgment until they reassess it.
    #[test]
    fn a_review_whose_evidence_changed_is_resolved_unless_a_person_wrote_it() {
        use lk_graph::audit::AuditReviewState;
        use lk_vault::ReviewPublisher::{Audit, Synthesis};
        let changed = "wiki/explorations/changed.md";
        let judge = |scoped: &AuditReviewDependency, disposition, refs, resolutions| {
            let value = reply(
                "complete",
                json!(disposition),
                refs,
                resolutions,
                Value::Null,
            );
            decode(value, "s0", std::slice::from_ref(scoped)).is_ok()
        };
        let settled = json!([{"review":changed,"resolution":"Its evidence changed and the finding is gone."}]);
        for (publisher, resolvable) in [(Some(Audit), true), (Some(Synthesis), true), (None, false)]
        {
            let mut stale = open_review(changed, publisher);
            stale.state = AuditReviewState::NeedsReassessment;
            assert_eq!(stale.assessment_blocker().is_none(), resolvable);
            assert_eq!(
                judge(&stale, "reviewed", json!([]), settled.clone()),
                resolvable
            );
            assert!(!judge(&stale, "follow-up", json!([changed]), json!([])));
        }
        let open = open_review(changed, Some(Synthesis));
        assert!(
            !judge(&open, "reviewed", json!([]), settled),
            "a synthesis's review stays open while its evidence is what it judged"
        );
        assert!(judge(&open, "reviewed", json!([]), json!([])));
    }

    #[test]
    fn batches_bind_unique_complete_references_without_relying_on_response_order() {
        let response = |reference| json!({"subject_ref":reference,"status":"complete","disposition":"reviewed","reason":"Read the supplied scope.","review_refs":[],"resolutions":[]});
        let scoped: [&[AuditReviewDependency]; 2] = [&[], &[]];
        let ordered =
            decode_batch(json!({"results":[response("s1"), response("s0")]}), &scoped).unwrap();
        assert_eq!(ordered.len(), 2);
        assert!(ordered.iter().all(Result::is_ok));
        for values in [
            vec![response("s0"), response("s0")],
            vec![response("s0"), response("s2")],
            vec![response("s0")],
            vec![response("s0"), json!({"status":"complete"})],
        ] {
            assert!(decode_batch(json!({"results":values}), &scoped).is_err());
        }
        assert!(decode(response("s1"), "s0", &[]).is_err());
        let mut blank = response("s1");
        blank["reason"] = json!(" ");
        let ordered =
            decode_batch(json!({"results":[response("s0"), blank.clone()]}), &scoped).unwrap();
        assert!(ordered[0].is_ok());
        let Err(breach) = &ordered[1] else {
            panic!("a blank reason is its subject's breach");
        };
        assert_eq!(breach.reply, blank);
    }

    #[test]
    fn response_allowance_reserves_the_complete_assessment_identity() {
        let assessment = AuditAssessment {
            path: "wiki/concepts/한글.md".into(),
            file_revision: "f".repeat(64),
            input_revision: "a".repeat(64),
            disposition: AuditDisposition::Reviewed,
            reason: String::new(),
            reviews: vec!["wiki/explorations/review.md".into()],
            review_refs: Vec::new(),
            resolutions: Vec::new(),
        };
        assert!(response_limit(std::slice::from_ref(&assessment), 64).is_err());
        let empty_bytes = serde_json::to_vec(&json!({"assessments":[assessment.clone()]}))
            .unwrap()
            .len();
        assert!(response_limit(std::slice::from_ref(&assessment), empty_bytes).is_err());
        let settlement_fields = r#","review_refs":[],"resolutions":[]"#.len();
        assert!(
            response_limit(
                std::slice::from_ref(&assessment),
                empty_bytes + settlement_fields
            )
            .is_err()
        );
        assert!(
            response_limit(
                std::slice::from_ref(&assessment),
                empty_bytes + settlement_fields + 1
            )
            .is_ok()
        );
        let allowance = response_limit(std::slice::from_ref(&assessment), 1024).unwrap();
        assert!(allowance < 1024);
        let response = json!({"results":[{"subject_ref":"s0","status":"complete","disposition":"reviewed","reason":"x".repeat(100),"review_refs":[],"resolutions":[]}]});
        let result =
            json!({"assessments":[AuditAssessment { reason:"x".repeat(100), ..assessment }]});
        assert_eq!(
            1024 - allowance,
            serde_json::to_vec(&result).unwrap().len() + settlement_fields
                - serde_json::to_vec(&response).unwrap().len()
        );
    }

    #[test]
    fn audit_reply_ceiling_bounds_every_settlement_shape_and_the_batch() {
        use lk_graph::audit::{AuditResults, AuditReviewState};
        let publisher = Some(lk_vault::ReviewPublisher::Audit);
        let current = open_review("wiki/explorations/current.md", publisher);
        let mut stale = open_review("wiki/explorations/stale.md", publisher);
        stale.state = AuditReviewState::NeedsReassessment;
        let other = open_review("wiki/explorations/other.md", publisher);
        let cases = [
            (vec![], 0, 0),
            (vec![current.clone()], 1, 1),
            (vec![stale], 0, 0),
            (vec![current, other], 2, 1),
        ];
        let assessment =
            |index: usize, scoped: &[AuditReviewDependency], refs: usize| AuditAssessment {
                path: format!("wiki/concepts/subject-{index}.md"),
                file_revision: "f".repeat(64),
                input_revision: "a".repeat(64),
                disposition: if refs == 0 {
                    AuditDisposition::Reviewed
                } else {
                    AuditDisposition::FollowUp
                },
                reason: "x".into(),
                reviews: scoped.iter().map(|review| review.path.clone()).collect(),
                review_refs: scoped[..refs]
                    .iter()
                    .map(|review| review.path.clone())
                    .collect(),
                resolutions: scoped[refs..]
                    .iter()
                    .map(|review| AuditResolution {
                        review: review.path.clone(),
                        resolution: "x".into(),
                    })
                    .collect(),
            };
        let reply = |assessments: &[AuditAssessment]| {
            json!({"results":assessments.iter().enumerate().map(|(index, assessment)| json!({
                "subject_ref":format!("s{index}"),"status":"complete","disposition":assessment.disposition,
                "reason":assessment.reason,"review_refs":assessment.review_refs,
                "resolutions":assessment.resolutions
            })).collect::<Vec<_>>()})
        };
        let reply_bytes = |value: &Value| serde_json::to_vec(value).unwrap().len();
        let stored_bytes = |assessments| {
            serde_json::to_vec(&AuditResults::from(assessments))
                .unwrap()
                .len()
        };
        for batch in cases
            .iter()
            .map(|case| vec![case])
            .chain([vec![&cases[0], &cases[3]]])
        {
            let scoped = batch
                .iter()
                .map(|case| case.0.as_slice())
                .collect::<Vec<_>>();
            let minimum = batch
                .iter()
                .enumerate()
                .map(|(index, (reviews, refs, _))| assessment(index, reviews, *refs))
                .collect::<Vec<_>>();
            let error = validate_result_capacity(&minimum, 0).unwrap_err();
            let floor = error
                .downcast_ref::<crate::commands::work::generation::ResultCapacity>()
                .unwrap()
                .minimum_bytes;
            let floor_ceiling = response_limit(&minimum, floor).unwrap();
            let minimum_reply = reply_bytes(&reply(&minimum));
            let minimum_stored = stored_bytes(minimum.clone());
            assert!(minimum_reply <= floor_ceiling && minimum_stored <= floor);
            assert!(minimum_reply == floor_ceiling || minimum_stored == floor);
            assert!(validate_result_capacity(&minimum, floor - 1).is_err());

            let limit = floor + 256;
            let ceiling = response_limit(&minimum, limit).unwrap();
            let mut results = batch
                .iter()
                .enumerate()
                .map(|(index, (reviews, _, refs))| assessment(index, reviews, *refs))
                .collect::<Vec<_>>();
            let mut wire = reply(&results);
            wire["results"][0]["reason"] = json!("x".repeat(1 + ceiling - reply_bytes(&wire)));
            assert_eq!(reply_bytes(&wire), ceiling);
            for (judgment, result) in decode_batch(wire, &scoped)
                .unwrap()
                .into_iter()
                .zip(&mut results)
            {
                let Ok(Judgment::Complete {
                    disposition,
                    reason,
                    review_refs,
                    resolutions,
                    review: None,
                }) = judgment
                else {
                    panic!("the boundary reply is a valid complete assessment");
                };
                result.disposition = disposition;
                result.reason = reason;
                result.review_refs = review_refs;
                result.resolutions = resolutions;
            }
            let actual = stored_bytes(results);
            assert!(
                actual <= limit,
                "stored result takes {actual} bytes, above {limit}"
            );
        }
    }
}
