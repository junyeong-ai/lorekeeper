//! A native judgment's review proposal. A synthesis or audit finalizer runs alone on its subject,
//! so it takes the coordinator's part its contract assigns for a material disagreement or a
//! material evidence gap: it proposes one durable review, and Rust publishes it as an open review
//! of that subject. Models never write the vault themselves.
//!
//! Any proposal may be of a kind already open for its subject when it declares, for each such
//! open review, how its question differs (`distinct_from`); Rust checks that the list is complete.
//! A proposal repeating a scoped review exactly (kind, title, judgment and evidence) is that review
//! and publishes nothing. A concept's review records the citation digest it was judged against
//! (`judged_citation_digest`).
//!
//! A synthesis publishes its review at once, guarded by its Work's reads, and only the causal loop
//! is blocked. A synthesis that publishes a review makes its concept owed a resynthesis; that
//! resynthesis, when the only changed inputs are unedited publications of syntheses of this
//! concept (everything else it reads is as it was when one of them was published), may not propose
//! another review of any kind, or rephrased or alternating questions would open review after
//! review. Its review therefore also records the digest of every other input it was judged against,
//! unedited synthesis publications aside (`judged_input_digest`), and its own `publication_digest`: a
//! publication is unedited while its page still matches that digest, and an operator's edit makes it
//! an ordinary input, as is a review recorded without one. A refused synthesis proposal never holds
//! the synthesis: every needs-review reply carries the complete synthesis the finalizer would
//! publish without the review, and Rust stages it and drops only the proposal. A target publishes at
//! most one review per run; a further admissible proposal waits unrecorded for a later run.
//!
//! An audit's review travels with the follow-up it completes and publishes in the journal that
//! records it (`lk_graph::audit::AuditResults::reviews`). It records its `publication_digest`
//! too, without a `judged_input_digest`: while unedited it is the audits' own, which a later
//! assessment of its subject either rests on or resolves
//! (`lk_graph::audit::check_review_settlement`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use lk_core::semantic::{SemanticAuthority, SemanticResource};
use lk_core::vault_path::address as page_address;
use lk_graph::audit::{AuditReviewDependency, AuditReviewState};
use lk_queue::{QueueTask, TaskKind};
use lk_vault::{MutationPlan, MutationSession};
use miette::IntoDiagnostic;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Prepared, resources::Subject};

/// One proposed open review of a judgment's subject. `evidence` names resources of the judged
/// Work by their index.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::commands) struct ProposedReview {
    pub kind: lk_vault::ReviewKind,
    pub title: String,
    pub body: String,
    pub evidence: Vec<usize>,
    /// For each open review of this kind naming the subject, how this question differs.
    pub distinct_from: Vec<Distinction>,
}

/// A synthesis finalizer's proposal: the review, and the complete synthesis published instead if
/// Rust refuses it.
#[derive(Debug)]
pub(in crate::commands) struct ReviewProposal {
    pub review: ProposedReview,
    pub synthesis: Value,
}

impl ReviewProposal {
    /// The proposal a needs-review reply carries: its review fields beside `synthesis`.
    pub(in crate::commands) fn from_value(mut value: Value) -> Result<Self, serde_json::Error> {
        let synthesis = value
            .as_object_mut()
            .and_then(|fields| fields.remove("synthesis"))
            .ok_or_else(|| serde::de::Error::missing_field("synthesis"))?;
        Ok(Self {
            review: serde_json::from_value(value)?,
            synthesis,
        })
    }
}

/// How a proposed review's question differs from one open review of the same kind.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::commands) struct Distinction {
    pub review: String,
    pub difference: String,
}

/// The reply schema of a proposed review's fields (`ProposedReview`).
pub(in crate::commands) fn proposal_properties() -> serde_json::Map<String, Value> {
    let properties = json!({"kind":{"type":"string","enum":["conflict","evidence-gap"]},
        "title":{"type":"string","minLength":1},"body":{"type":"string","minLength":1},
        "evidence":{"type":"array","minItems":1,"items":{"type":"integer","minimum":0}},
        "distinct_from":{"type":"array","items":{"type":"object","additionalProperties":false,
            "properties":{"review":{"type":"string"},"difference":{"type":"string","minLength":1}},"required":["review","difference"]}}});
    let Value::Object(properties) = properties else {
        unreachable!("a JSON object literal")
    };
    properties
}

/// The required fields of a proposed review's reply schema.
pub(in crate::commands) const PROPOSAL_FIELDS: [&str; 5] =
    ["kind", "title", "body", "evidence", "distinct_from"];

const MAX_TITLE_CHARACTERS: usize = 200;

/// A proposal checked against the judged Work: the review it publishes, at the address its title
/// names, and the curation plan that publishes it now at `address`.
pub(in crate::commands) struct AdmittedReview {
    publication: lk_vault::ReviewPublication,
    address: String,
    curation: MutationPlan,
}

impl AdmittedReview {
    /// The review, for the recording of the follow-up it completes.
    pub(in crate::commands) fn into_publication(self) -> lk_vault::ReviewPublication {
        self.publication
    }
}

/// Why Rust refused a review proposal.
#[derive(Debug)]
pub(in crate::commands) enum Refusal {
    /// It repeats this scoped review exactly, which already records its question.
    Repeats { review: String, owner: String },
    /// It breaks the review rule, or the vault refuses it.
    Refused(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Repeats { review, .. } => write!(
                f,
                "the proposal repeats the scoped review {review}; complete the judgment with that review in scope"
            ),
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

/// What a review is published about: its subject and what the proposing judgment read.
struct ReviewSubject<'a> {
    /// The reviewed page's vault address.
    address: &'a str,
    /// The subject's citations, which map an RSS event the Work read to the citation selecting it.
    citations: &'a [lk_core::concept::Citation],
    /// The authorities of the resources that can be review evidence.
    evidence: &'a [SemanticAuthority],
    /// Whether a page carrying review metadata can be evidence: a synthesis cites what its concept
    /// cites, a review linking it included, while an audit's review rests on source pages.
    admits_reviews: bool,
    judged_citation_digest: Option<String>,
    /// A synthesis's `judged_input_digest`, which its review records beside its
    /// `publication_digest` so that a later synthesis recognizes the causal loop.
    loop_guard: Option<String>,
    /// The scoped reviews the judgment read beside the Work's review resources.
    reviews: Vec<String>,
}

/// Check a synthesis proposal against the Work it answers and plan its publication. `Err` is a
/// fault reading the vault.
pub(in crate::commands) fn admit(
    root: &Path,
    config: &lk_core::config::Config,
    task: &QueueTask,
    prepared: &Prepared,
    proposal: &ProposedReview,
) -> miette::Result<Result<AdmittedReview, Refusal>> {
    let cited: Vec<lk_core::concept::Citation> = match task
        .input
        .get("citations")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
    {
        Ok(cited) => cited.unwrap_or_default(),
        Err(error) => {
            return Ok(Err(Refusal::Refused(format!(
                "synthesis citations: {error}"
            ))));
        }
    };
    let open = open_naming(root, config, &task.target.vault_path)?;
    let reviews =
        prepared.context["purpose"]["parameters"]["knowledge_scope"]["review_dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    admit_review(
        root,
        config,
        prepared,
        &ReviewSubject {
            address: &task.target.vault_path,
            citations: &cited,
            evidence: &[SemanticAuthority::Page, SemanticAuthority::RssEvent],
            admits_reviews: true,
            judged_citation_digest: Some(task.cache_hash.clone()),
            loop_guard: Some(judged_input_digest(&prepared.resources, &open)),
            reviews,
        },
        proposal,
        &open,
    )
}

/// Check an audit's proposal against the subject it assessed, on evidence among the
/// `review_evidence` its request showed. `Err` is a fault reading the vault.
pub(in crate::commands) fn admit_audit(
    root: &Path,
    config: &lk_core::config::Config,
    prepared: &Prepared,
    review_evidence: &[usize],
    proposal: &ProposedReview,
) -> miette::Result<Result<AdmittedReview, Refusal>> {
    if let Some(index) = proposal
        .evidence
        .iter()
        .find(|index| !review_evidence.contains(index))
    {
        return Ok(Err(Refusal::Refused(format!(
            "review evidence {index} is not among the subject's review_evidence"
        ))));
    }
    let subject = audit_review_subject(prepared)?;
    let admission = admit_review(
        root,
        config,
        prepared,
        &subject,
        proposal,
        &open_naming(root, config, subject.address)?,
    )?;
    let Err(Refusal::Repeats { review, owner }) = admission else {
        return Ok(admission);
    };
    let repeated = audit_settlement_reviews(prepared.scoped_audit_reviews()?)?.find(|dependency| {
        dependency.owner.as_deref() == Some(owner.as_str())
            && dependency.state == AuditReviewState::Open
    });
    let refusal = match repeated {
        Some(dependency) => Refusal::Repeats {
            review: dependency.path.clone(),
            owner,
        },
        None => Refusal::Refused(format!(
            "the proposal repeats {review}, which is not an effectively open review in the audit scope"
        )),
    };
    Ok(Err(refusal))
}

/// One settlement address per verified review owner, using the shortest encoded path
/// and path order to break ties.
pub(super) fn audit_settlement_reviews(
    scoped: &[AuditReviewDependency],
) -> miette::Result<impl Iterator<Item = &AuditReviewDependency>> {
    let mut by_owner = BTreeMap::new();
    for review in scoped {
        if (review.state == AuditReviewState::Open || review.requires_audit_settlement())
            && let Some(owner) = review.owner.as_deref()
        {
            let rank = (
                serde_json::to_string(&review.path).into_diagnostic()?.len(),
                review.path.as_str(),
            );
            let entry = by_owner.entry(owner).or_insert((rank, review));
            if rank < entry.0 {
                *entry = (rank, review);
            }
        }
    }
    Ok(by_owner.into_values().map(|(_, review)| review))
}

/// The indices of the resources a review an audit of `prepared`'s subject proposes can rest on:
/// exactly those `admit_audit` admits as its evidence. `Err` is a fault reading the vault.
pub(in crate::commands) fn audit_review_evidence(
    root: &Path,
    config: &lk_core::config::Config,
    prepared: &Prepared,
) -> miette::Result<Vec<usize>> {
    let subject = audit_review_subject(prepared)?;
    let mut admitted = Vec::new();
    for index in 0..prepared.resources.len() {
        if evidence_citation(root, &config.vault.dirs, prepared, &subject, index)?.is_ok() {
            admitted.push(index);
        }
    }
    Ok(admitted)
}

/// An audited subject as the review its follow-up proposes is checked against.
fn audit_review_subject(prepared: &Prepared) -> miette::Result<ReviewSubject<'_>> {
    let Subject::Audit { path, .. } = &prepared.subject else {
        return Err(miette::miette!("an audit review requires an audit subject"));
    };
    let citations = &prepared.audit_citations;
    let is_concept = prepared.context["purpose"]["subject_kind"]
        == serde_json::to_value(lk_graph::audit::AuditSubjectKind::Concept).into_diagnostic()?;
    let reviews =
        serde_json::from_value(prepared.context["purpose"]["review_dependencies"].clone())
            .into_diagnostic()?;
    Ok(ReviewSubject {
        address: path,
        citations,
        // A concept citing nothing has no source to cite, so its review may also rest on the
        // concept itself, pinning its revision (`lk_graph::audit::check_review_evidence`); a cited
        // concept's rests on its sources.
        evidence: if is_concept && !citations.is_empty() {
            &[
                SemanticAuthority::Page,
                SemanticAuthority::RssEvent,
                SemanticAuthority::Context,
            ]
        } else {
            &[
                SemanticAuthority::Subject,
                SemanticAuthority::Page,
                SemanticAuthority::RssEvent,
                SemanticAuthority::Context,
            ]
        },
        admits_reviews: false,
        judged_citation_digest: is_concept.then(|| lk_core::concept::citation_digest(citations)),
        loop_guard: None,
        reviews,
    })
}

/// Check `proposal` against the judged Work and the open reviews naming its subject, and plan its
/// publication.
fn admit_review(
    root: &Path,
    config: &lk_core::config::Config,
    prepared: &Prepared,
    subject: &ReviewSubject<'_>,
    proposal: &ProposedReview,
    open: &[NamingReview],
) -> miette::Result<Result<AdmittedReview, Refusal>> {
    let refuse = |reason: String| Ok(Err(Refusal::Refused(reason)));
    let title = proposal.title.trim();
    if title.is_empty() || title.contains('\n') || title.chars().count() > MAX_TITLE_CHARACTERS {
        return refuse(format!(
            "a review needs a nonblank single-line title of at most {MAX_TITLE_CHARACTERS} characters"
        ));
    }
    if proposal.body.trim().is_empty() {
        return refuse("a review needs a judgment body".into());
    }
    let mut evidence = proposal.evidence.clone();
    evidence.sort_unstable();
    evidence.dedup();
    if evidence.is_empty() || evidence.len() != proposal.evidence.len() {
        return refuse("a review needs distinct evidence resource indices".into());
    }
    let mut citations = Vec::new();
    for index in &evidence {
        match evidence_citation(root, &config.vault.dirs, prepared, subject, *index)? {
            Ok(citation) => citations.push(citation),
            Err(refusal) => return refuse(refusal),
        }
    }
    let citations = without_cited_origins(citations);
    if let Some(owner) = recorded(
        root,
        prepared,
        subject,
        title,
        proposal.kind,
        &proposal.body,
        &citations,
    )? {
        // An open review already records the question; a closed one was settled, and the finding
        // returning is a reassessment of it, not another review.
        return Ok(Err(
            if let Some(review) = open.iter().find(|review| review.owner == owner) {
                Refusal::Repeats {
                    review: review.path.clone(),
                    owner,
                }
            } else {
                Refusal::Refused(format!(
                    "the proposal repeats the scoped review {owner}, which is not open; reassess that review instead"
                ))
            },
        ));
    }
    if let Some(judged) = &subject.loop_guard
        && let Some(review) = open.iter().find(|review| {
            review.unedited_publisher == Some(lk_vault::ReviewPublisher::Synthesis)
                && review.judged_citation_digest == subject.judged_citation_digest
                && review.judged_input_digest.as_ref() == Some(judged)
        })
    {
        return refuse(format!(
            "this synthesis is owed only to reviews syntheses of this concept published, such as the open review {}, and nothing else it read changed since; reference them in the synthesis instead of proposing another review",
            review.path
        ));
    }
    let kind = serde_json::to_value(proposal.kind)
        .into_diagnostic()?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let distinguished = proposal
        .distinct_from
        .iter()
        .filter(|distinction| !distinction.difference.trim().is_empty())
        .filter_map(|distinction| {
            lk_vault::find_page_owner(root, Path::new(&distinction.review))
                .ok()
                .flatten()
        })
        .map(|owner| page_address(&owner))
        .collect::<BTreeSet<_>>();
    let undeclared = open
        .iter()
        .filter(|review| review.kind == Some(proposal.kind))
        .filter(|review| !distinguished.contains(&review.owner))
        .map(|review| review.path.as_str())
        .collect::<Vec<_>>();
    if !undeclared.is_empty() {
        return refuse(format!(
            "the proposal does not declare how its question differs from the open {kind} review(s) {}",
            undeclared.join(", ")
        ));
    }
    let mut metadata = json!({"status":"open","kind":proposal.kind,"subjects":[subject.address],
        "evidence":citations,"resolution":null});
    if let Some(digest) = &subject.judged_citation_digest {
        metadata["judged_citation_digest"] = digest.as_str().into();
    }
    let render = |metadata: &Value| -> miette::Result<String> {
        Ok(format!(
            "---\ntype: exploration\ntitle: {}\nreview: {metadata}\n---\n{}\n",
            serde_json::to_string(title).into_diagnostic()?,
            proposal.body.trim_end(),
        ))
    };
    if let Some(judged) = &subject.loop_guard {
        metadata["judged_input_digest"] = judged.as_str().into();
    }
    // The digest is taken from the page as it will be read back, so an unedited publication
    // matches it exactly.
    let published = match lk_vault::parse_page(&render(&metadata)?) {
        Ok(page) => page,
        Err(error) => return refuse(format!("the review cannot be published: {error}")),
    };
    metadata["publication_digest"] = lk_vault::publication_digest(&published).into();
    let publication = lk_vault::ReviewPublication {
        path: lk_vault::review_address(
            &lk_core::vault_path::explorations_dir(&config.vault.dirs),
            title,
            Some(proposal.kind),
        ),
        content: render(&metadata)?,
    };
    // Its publication takes an address beside what this Work read.
    let mut around = lk_vault::MutationPlan::default();
    prepared.guard_pages(&mut around);
    match lk_vault::plan_review_publications(
        root,
        &config.vault.dirs,
        std::slice::from_ref(&publication),
        &around,
    ) {
        Ok((curation, mut addresses)) => Ok(Ok(AdmittedReview {
            publication,
            address: addresses.remove(0),
            curation,
        })),
        Err(lk_vault::VaultError::Io(error)) => Err(error).into_diagnostic(),
        Err(error) => refuse(format!("the review cannot be published: {error}")),
    }
}

/// One open review naming a subject, as the review rule compares it.
struct NamingReview {
    path: String,
    owner: String,
    revision: String,
    kind: Option<lk_vault::ReviewKind>,
    judged_citation_digest: Option<String>,
    judged_input_digest: Option<String>,
    /// The automation that published the page, while it records a `publication_digest` its
    /// current content still matches. A review edited since, or one recorded without that
    /// digest, is an ordinary input.
    unedited_publisher: Option<lk_vault::ReviewPublisher>,
}

/// The digest, by address and revision, of what a synthesis's proposal is judged against:
/// every resource its Work read (citations, links, discovery context, reviews) and every open
/// review naming the concept, unedited synthesis publications naming it aside. A resynthesis
/// those publications alone caused finds the digest its predecessor recorded, whatever their
/// kinds; any other changed input, an edit to a publication included, changes it.
fn judged_input_digest(resources: &[SemanticResource], open: &[NamingReview]) -> String {
    let unedited = open
        .iter()
        .filter(|review| review.unedited_publisher == Some(lk_vault::ReviewPublisher::Synthesis))
        .map(|review| review.path.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let mut entries = resources
        .iter()
        .map(|resource| (resource.address.as_str(), resource.revision.as_str()))
        .chain(
            open.iter()
                .map(|review| (review.path.as_str(), review.revision.as_str())),
        )
        .filter(|(address, _)| !unedited.contains(address))
        .collect::<Vec<_>>();
    entries.sort_unstable();
    entries.dedup();
    let bytes = serde_json::to_vec(&entries).expect("review entries serialize");
    blake3::hash(&bytes).to_hex()[..32].to_string()
}

/// The captured owner address of the scoped review that records the same question: the same
/// kind, title, judgment and evidence set, whatever its status and evidence order, and
/// whatever authority the capture first read its page under (a discovery match can read a
/// review as context).
fn recorded(
    root: &Path,
    prepared: &Prepared,
    subject: &ReviewSubject<'_>,
    title: &str,
    kind: lk_vault::ReviewKind,
    body: &str,
    evidence: &[Value],
) -> miette::Result<Option<String>> {
    let kind = serde_json::to_value(kind).into_diagnostic()?;
    let evidence_set = |values: &[Value]| {
        let mut set = values.iter().map(Value::to_string).collect::<Vec<_>>();
        set.sort_unstable();
        set
    };
    let evidence = evidence_set(evidence);
    let owner = |address: &str| lk_vault::resolve_page_owner(root, Path::new(address)).ok();
    let subject_owner = owner(subject.address);
    let addresses = prepared
        .resources
        .iter()
        .filter(|resource| resource.authority == SemanticAuthority::Review)
        .map(|resource| resource.address.clone())
        .chain(subject.reviews.iter().cloned())
        .collect::<std::collections::BTreeSet<_>>();
    for address in &addresses {
        let Some(page) = prepared
            .captured_page(address)
            .and_then(|raw| lk_vault::parse_page(raw).ok())
        else {
            continue;
        };
        let fields = &page.frontmatter.fields;
        let review = fields.get("review");
        let names_subject = review
            .and_then(|review| review.get("subjects"))
            .and_then(Value::as_array)
            .is_some_and(|subjects| {
                subjects
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|named| owner(named) == subject_owner)
            });
        if fields.get("title").and_then(Value::as_str) == Some(title)
            && review.and_then(|review| review.get("kind")) == Some(&kind)
            && review
                .and_then(|review| review.get("evidence"))
                .and_then(Value::as_array)
                .is_some_and(|recorded| evidence_set(recorded) == evidence)
            && names_subject
            && judgment(&page.body) == judgment(&body.replace("\r\n", "\n"))
        {
            return Ok(Some(address.clone()));
        }
    }
    Ok(None)
}

/// The open reviews that name `subject` under its verified owner, among every review in the
/// vault: the shared inventory, not only the reviews this Work read.
fn open_naming(
    root: &Path,
    config: &lk_core::config::Config,
    subject: &str,
) -> miette::Result<Vec<NamingReview>> {
    let owner = |address: &str| lk_vault::resolve_page_owner(root, Path::new(address)).ok();
    let Some(subject_owner) = owner(subject) else {
        return Ok(Vec::new());
    };
    let mut inventory =
        lk_vault::ReviewInventory::load(root, &config.vault.dirs).into_diagnostic()?;
    let naming = inventory
        .paths()
        .filter(|path| {
            inventory.subjects(path).is_some_and(|subjects| {
                subjects
                    .iter()
                    .any(|named| owner(named).as_ref() == Some(&subject_owner))
            })
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut open = Vec::new();
    for path in naming {
        let Some(report) = inventory.load_report(&path) else {
            continue;
        };
        let unedited_publisher = report.unedited_publisher();
        let Some(review) = report
            .review
            .filter(|review| review.status == lk_vault::ReviewStatus::Open)
        else {
            continue;
        };
        let owner = lk_vault::resolve_page_owner(root, Path::new(&path)).into_diagnostic()?;
        let text = std::fs::read_to_string(root.join(&owner)).into_diagnostic()?;
        open.push(NamingReview {
            revision: lk_core::concept::file_revision(&text),
            owner: page_address(&owner),
            path,
            kind: review.kind,
            judged_citation_digest: review.judged_citation_digest,
            judged_input_digest: review.judged_input_digest,
            unedited_publisher,
        });
    }
    Ok(open)
}

/// A review judgment as compared for an exact repeat: without the blank lines framing it,
/// keeping the leading indentation that can make it a code block.
fn judgment(body: &str) -> &str {
    body.trim_start_matches(['\n', '\r']).trim_end()
}

/// The citation resource `index` gives a review of `subject`, or why it gives none. `Err` is a
/// fault reading the vault.
fn evidence_citation(
    root: &Path,
    dirs: &lk_core::config::VaultDirs,
    prepared: &Prepared,
    subject: &ReviewSubject<'_>,
    index: usize,
) -> miette::Result<Result<Value, String>> {
    let Some(resource) = prepared.resources.get(index) else {
        return Ok(Err(format!(
            "review evidence {index} is no resource this Work read"
        )));
    };
    if !subject.evidence.contains(&resource.authority) {
        return Ok(Err(format!(
            "review evidence {index} is not a source this judgment can cite"
        )));
    }
    if resource.authority == SemanticAuthority::RssEvent {
        return rss_evidence(root, subject.citations, &prepared.pages, &resource.address);
    }
    Ok(page_evidence(
        root,
        dirs,
        prepared,
        &resource.address,
        subject.admits_reviews,
        resource.authority == SemanticAuthority::Subject,
    ))
}

/// `citations` without a page citation of an origin whose RSS events are also cited. A review
/// cites an origin either as a page or by its events (`lk_vault` review evidence); the events
/// are the narrower evidence the judgment selected, and they guard the same origin bytes.
fn without_cited_origins(citations: Vec<Value>) -> Vec<Value> {
    let origins = citations
        .iter()
        .filter(|citation| {
            citation
                .get("rss_event")
                .is_some_and(|event| !event.is_null())
        })
        .filter_map(|citation| citation["path"].as_str().map(str::to_owned))
        .collect::<std::collections::BTreeSet<_>>();
    citations
        .into_iter()
        .filter(|citation| {
            citation
                .get("rss_event")
                .is_some_and(|event| !event.is_null())
                || !citation["path"]
                    .as_str()
                    .is_some_and(|path| origins.contains(path))
        })
        .collect()
}

/// A read page as page evidence at its source revision: never a concept under any spelling, which
/// a review names as its subject, unless it is the `subject_page` its subject admitted, and a
/// review only where `admits_reviews` allows one.
fn page_evidence(
    root: &Path,
    dirs: &lk_core::config::VaultDirs,
    prepared: &Prepared,
    address: &str,
    admits_reviews: bool,
    subject_page: bool,
) -> Result<Value, String> {
    if Path::new(address)
        .extension()
        .is_none_or(|extension| extension != "md")
    {
        return Err(format!("review evidence {address} is not a Markdown page"));
    }
    let raw = prepared
        .pages
        .get(Path::new(address))
        .map(|page| &page.raw)
        .filter(|_| subject_page || !lk_graph::audit::is_concept_evidence(root, dirs, address))
        .ok_or_else(|| format!("review evidence {address} is not a source page this Work read"))?;
    let page = lk_core::frontmatter::parse_page(raw)
        .map_err(|error| format!("review evidence {address} is unreadable: {error}"))?;
    if !admits_reviews && page.frontmatter.get("review").is_some() {
        return Err(format!(
            "review evidence {address} is a review; cite the pages it rests on"
        ));
    }
    Ok(json!({"path":address,"revision":lk_core::concept::source_revision(&page)}))
}

/// A read RSS event payload as the subject's own RSS citation of it, whose origin page the Work
/// read under its owner. The payload's file name is its revision.
fn rss_evidence(
    root: &Path,
    cited: &[lk_core::concept::Citation],
    pages: &std::collections::BTreeMap<PathBuf, lk_vault::Pinned>,
    address: &str,
) -> miette::Result<Result<Value, String>> {
    let Some(citation) = Path::new(address)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|revision| {
            cited
                .iter()
                .find(|citation| citation.rss_event.is_some() && citation.revision == revision)
        })
    else {
        return Ok(Err(format!(
            "review evidence {address} is not an RSS event this subject cites"
        )));
    };
    let owner = lk_vault::find_page_owner(root, Path::new(&citation.path)).into_diagnostic()?;
    if !owner.is_some_and(|owner| pages.contains_key(&owner)) {
        return Ok(Err(format!(
            "the origin page of {address} is not one this Work read"
        )));
    }
    Ok(Ok(serde_json::to_value(citation).into_diagnostic()?))
}

/// Publish an admitted synthesis review in the same journal as `plan`, which carries the
/// finalized Work's read guards. Returns the review's vault path.
pub(in crate::commands::work) fn record(
    session: &MutationSession,
    task: &QueueTask,
    prepared: &Prepared,
    review: AdmittedReview,
    mut plan: MutationPlan,
) -> miette::Result<String> {
    if task.kind != TaskKind::SynthesizeConcept {
        return Err(miette::miette!("only a synthesis proposes a review"));
    }
    prepared.guard_pages(&mut plan);
    plan.extend(review.curation);
    session.apply(plan).map_err(crate::commands::typed_error)?;
    Ok(review.address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_rss_payload_maps_to_the_synthesis_citation_that_selects_it() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("imports")).unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(root.path().join("imports/rss.md"), "origin bytes").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../imports/rss.md", root.path().join("daily/rss.md")).unwrap();
        let (cited, owner) = if cfg!(unix) {
            ("daily/rss.md", "imports/rss.md")
        } else {
            ("imports/rss.md", "imports/rss.md")
        };
        let root = root.path().canonicalize().unwrap();
        let revision = "a".repeat(64);
        let citation = lk_core::concept::Citation {
            path: cited.into(),
            revision: revision.clone(),
            rss_event: Some(lk_core::rss_evidence::RssEventSelector {
                schema: lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA.into(),
                event_id: "rss:2026-10-18:0000000000000000".into(),
            }),
        };
        let page = lk_core::concept::Citation::at_revision(Path::new(cited), "b".repeat(32));
        let payload = lk_core::rss_original::event_payload_path(&revision);
        let pages = std::collections::BTreeMap::from([(
            PathBuf::from(owner),
            lk_vault::Pinned::new("origin bytes".to_owned(), lk_vault::Pin::Editable),
        )]);
        let mapped = rss_evidence(&root, &[page.clone(), citation.clone()], &pages, &payload)
            .unwrap()
            .unwrap();
        assert_eq!(
            mapped,
            serde_json::to_value(&citation).unwrap(),
            "the origin is read under its owner"
        );
        assert!(
            rss_evidence(&root, &[page], &pages, &payload)
                .unwrap()
                .is_err(),
            "an uncited event"
        );
        assert!(
            rss_evidence(&root, &[citation], &Default::default(), &payload)
                .unwrap()
                .is_err(),
            "an origin this Work did not read"
        );
    }

    #[test]
    fn the_judged_inputs_leave_out_only_unedited_publications() {
        use super::{NamingReview, judged_input_digest};
        use lk_core::semantic::{SemanticAuthority, SemanticResource};
        let resource = |address: &str, revision: &str, authority| SemanticResource {
            address: address.into(),
            revision: revision.into(),
            authority,
            text: String::new(),
        };
        let review = |path: &str, revision: &str, unedited: bool| NamingReview {
            path: path.into(),
            owner: path.into(),
            revision: revision.into(),
            kind: None,
            judged_citation_digest: None,
            judged_input_digest: None,
            unedited_publisher: unedited.then_some(lk_vault::ReviewPublisher::Synthesis),
        };
        let read = vec![
            resource("wiki/documents/source.md", "a", SemanticAuthority::Page),
            resource("wiki/concepts/linked.md", "b", SemanticAuthority::Context),
        ];
        let judged = judged_input_digest(&read, &[]);
        // A resynthesis owed only to the review a synthesis published reads it unchanged.
        let mut owed = read.clone();
        owed.push(resource(
            "wiki/explorations/gap.md",
            "c",
            SemanticAuthority::Review,
        ));
        let published = [review("wiki/explorations/gap.md", "c", true)];
        assert_eq!(judged_input_digest(&owed, &published), judged);
        // An edit to that review, or any other changed input, is a new input.
        let edited = [review("wiki/explorations/gap.md", "c", false)];
        assert_ne!(judged_input_digest(&owed, &edited), judged);
        let mut revised = owed.clone();
        revised[1].revision = "b2".into();
        assert_ne!(judged_input_digest(&revised, &published), judged);
    }

    #[test]
    fn an_origin_cited_by_its_events_drops_its_page_citation() {
        let event = |id: &str| json!({"path":"daily/news/2026-11-03.md","revision":id,"rss_event":{"event_id":id}});
        let page = json!({"path":"daily/news/2026-11-03.md","revision":"page"});
        let other = json!({"path":"wiki/documents/spec.md","revision":"spec"});
        assert_eq!(
            without_cited_origins(vec![page.clone(), event("a"), other.clone(), event("b")]),
            [event("a"), other.clone(), event("b")]
        );
        assert_eq!(
            without_cited_origins(vec![page.clone(), other.clone()]),
            [page, other],
            "a page cited alone stays"
        );
    }
}
