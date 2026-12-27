//! Incremental semantic-review receipts. They track work, never establish factual truth.
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use lk_core::concept::{Citation, file_revision, source_revision};
pub use lk_core::config::AuditSubjectKind;
use lk_core::config::VaultDirs;
use lk_core::frontmatter::KnowledgeStatus;
use lk_core::vault_path::address as page_address;
use lk_vault::{MutationPlan, MutationSession};
use serde::{Deserialize, Serialize};

use crate::{GraphError, scan::ScannedPage};
use lk_vault::EvidenceHold;

/// What automatic plans and corpus coverage include: the subject kinds, and the fewest
/// distinct source pages citing a concept that coverage requires to be assessed.
#[derive(Clone, Copy, Debug)]
pub struct AuditCorpus<'a> {
    pub kinds: &'a BTreeSet<AuditSubjectKind>,
    pub min_sources: usize,
}

impl<'a> From<&'a lk_core::config::GraphAuditConfig> for AuditCorpus<'a> {
    fn from(config: &'a lk_core::config::GraphAuditConfig) -> Self {
        Self {
            kinds: &config.subjects,
            min_sources: config.min_sources,
        }
    }
}

const STATE: &str = ".lorekeeper/knowledge-audit.json";
/// An assessment's read identity (`input_revision`): every page it reads at its revision,
/// context included, and its discovery state. Recording requires it unchanged, so a verdict
/// is never stored for a scope other than the one it read.
const CONCEPT_POLICY: &str = "concept-audit-v3";
const DOCUMENT_POLICY: &str = "document-audit-v2";
/// An assessment's currency key (`currency_revision`): what the audit owns, which decides
/// when its subject is due again. Context page revisions, discovery matches and screening
/// decisions are not part of it, so their churn leaves a receipt current.
const CONCEPT_CURRENCY_POLICY: &str = "concept-audit-currency-v1";
const DOCUMENT_CURRENCY_POLICY: &str = "document-audit-currency-v1";

pub mod selection;

/// Decode stored audit state with unique fields at every nesting level. A duplicated key would
/// otherwise keep one value silently, and the next rewrite of the store would drop the other.
pub(crate) fn decode_state<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, GraphError> {
    lk_core::json::decode_object(raw.as_bytes())
        .and_then(serde_json::from_value)
        .map_err(error)
}

fn error(message: impl std::fmt::Display) -> GraphError {
    GraphError::Io(message.to_string())
}

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AuditDisposition {
    Reviewed,
    FollowUp,
}

/// A caller may authorize partitioned reads only after validating completed work
/// for this exact assessment and attaching its resource/result guards to the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditReadCoverage {
    WholeInput,
    CompletedWork,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuditAssessment {
    pub path: String,
    pub file_revision: String,
    pub input_revision: String,
    pub disposition: AuditDisposition,
    pub reason: String,
    #[serde(default)]
    pub reviews: Vec<String>,
    /// The open reviews among `reviews` whose question the subject as assessed still leaves
    /// open: what a follow-up rests on beside a review its recording publishes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_refs: Vec<String>,
    /// The open reviews among `reviews` an audit published, still exactly as published, that
    /// the subject as assessed no longer leaves open: its recording resolves each of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolutions: Vec<AuditResolution>,
}

/// An audit's own open review that an assessment of its subject resolves, and why its
/// question is settled.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuditResolution {
    pub review: String,
    pub resolution: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuditResults {
    pub assessments: Vec<AuditAssessment>,
    /// New open reviews the follow-ups among `assessments` record against: each names a subject
    /// whose follow-up this recording records, and publishes in its journal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<lk_vault::ReviewPublication>,
}

impl From<Vec<AuditAssessment>> for AuditResults {
    fn from(assessments: Vec<AuditAssessment>) -> Self {
        Self {
            assessments,
            reviews: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuditAssessmentError {
    #[error(
        "audit scoped review is not current: {review} ({state:?}); reassess or repair before recording"
    )]
    ReviewNotCurrent {
        review: String,
        state: AuditReviewState,
    },
    #[error("audit follow-up requires an open scoped review it rests on, or one it publishes")]
    FollowUpWithoutOpenReview,
    #[error("an assessment rests only on open reviews of its subject, each once: {review}")]
    ReviewRefNotOpen { review: String },
    #[error(
        "an assessment resolves only reviews of its subject it has to settle, each once, with a nonblank resolution and never one it rests on: {review}"
    )]
    ReviewNotResolvable { review: String },
    #[error(
        "the review {review} is this assessment's to settle, and it neither rests on nor resolves it"
    )]
    ReviewUnsettled { review: String },
    #[error("a reviewed subject rests on no open review: {review}")]
    ReviewedRestsOnReview { review: String },
    #[error("audit review must currently assess this subject")]
    UnscopedReview { review: String },
    #[error("a review an audit recording publishes must be a valid open review: {review}")]
    ReviewNotOpen { review: String },
    #[error("the review {review} names no subject it follows up")]
    ReviewNamesNoSubject { review: String },
    #[error("the review {review} names {subject}, whose follow-up this recording does not record")]
    ReviewSubjectNotFollowedUp { review: String, subject: String },
    #[error("the review {review} cites {evidence}, which its assessment did not read as evidence")]
    ReviewEvidenceUnread { review: String, evidence: String },
    #[error("review publication refused: {reason}")]
    ReviewRefused { reason: String },
}

/// Validate scoped review obligations independently of assessment input identity: `scoped`
/// are the reviews the subject's capture read, `published` those its recording publishes.
pub fn validate_assessment_reviews(
    scoped: &[AuditReviewDependency],
    published: &[AuditReviewDependency],
    assessment: &AuditAssessment,
) -> Result<(), AuditAssessmentError> {
    let resolution_paths = assessment
        .resolutions
        .iter()
        .map(|resolution| resolution.review.as_str())
        .collect::<BTreeSet<_>>();
    let resolved = scoped
        .iter()
        .filter(|review| resolution_paths.contains(review.path.as_str()))
        .filter_map(|review| review.owner.as_deref())
        .collect::<BTreeSet<_>>();
    let reviews = || scoped.iter().chain(published);
    for path in &assessment.reviews {
        if !reviews().any(|review| review.path == *path) {
            return Err(AuditAssessmentError::UnscopedReview {
                review: path.clone(),
            });
        }
    }
    if let Some(review) = reviews()
        .find(|review| {
            matches!(
                review.state,
                AuditReviewState::Missing | AuditReviewState::Invalid
            )
        })
        .or_else(|| {
            reviews().find(|review| {
                !review.state.is_current()
                    && review
                        .owner
                        .as_deref()
                        .is_none_or(|owner| !resolved.contains(owner))
            })
        })
    {
        return Err(AuditAssessmentError::ReviewNotCurrent {
            review: review.path.clone(),
            state: review.state,
        });
    }
    check_review_settlement(
        scoped,
        assessment.disposition,
        &assessment.review_refs,
        &assessment.resolutions,
        !published.is_empty(),
    )
}

/// Checks what an assessment decides about the open reviews `scoped` to its subject: those it
/// rests on (`review_refs`) and those it resolves, every review it has to settle
/// (`AuditReviewDependency::requires_audit_settlement`) being one or the other. One whose
/// evidence changed since needs reassessment, so it cannot be rested on and is resolved; its
/// finding, if it remains, takes a new review. Any other open review stays open. A follow-up
/// rests on a referenced review or on one its recording `publishes`; a reviewed subject rests on
/// none.
pub fn check_review_settlement(
    scoped: &[AuditReviewDependency],
    disposition: AuditDisposition,
    review_refs: &[String],
    resolutions: &[AuditResolution],
    publishes: bool,
) -> Result<(), AuditAssessmentError> {
    let by_path = scoped
        .iter()
        .map(|review| (review.path.as_str(), review))
        .collect::<BTreeMap<_, _>>();
    let mut referenced = BTreeSet::new();
    for path in review_refs {
        let owner = by_path
            .get(path.as_str())
            .filter(|review| review.state == AuditReviewState::Open)
            .and_then(|review| review.owner.as_deref());
        if !owner.is_some_and(|owner| referenced.insert(owner)) {
            return Err(AuditAssessmentError::ReviewRefNotOpen {
                review: path.clone(),
            });
        }
    }
    let mut resolved = BTreeSet::new();
    for resolution in resolutions {
        let path = resolution.review.as_str();
        let owner = by_path
            .get(path)
            .filter(|review| review.requires_audit_settlement())
            .and_then(|review| review.owner.as_deref());
        if resolution.resolution.trim().is_empty()
            || !owner.is_some_and(|owner| !referenced.contains(owner) && resolved.insert(owner))
        {
            return Err(AuditAssessmentError::ReviewNotResolvable {
                review: path.to_owned(),
            });
        }
    }
    if let Some(review) = scoped.iter().find(|review| {
        review.requires_audit_settlement()
            && review
                .owner
                .as_deref()
                .is_none_or(|owner| !referenced.contains(owner) && !resolved.contains(owner))
    }) {
        return Err(AuditAssessmentError::ReviewUnsettled {
            review: review.path.clone(),
        });
    }
    match (disposition, review_refs.first()) {
        (AuditDisposition::FollowUp, None) if !publishes => {
            Err(AuditAssessmentError::FollowUpWithoutOpenReview)
        }
        (AuditDisposition::Reviewed, Some(review)) => {
            Err(AuditAssessmentError::ReviewedRestsOnReview {
                review: review.clone(),
            })
        }
        _ => Ok(()),
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipts {
    entries: BTreeMap<String, AuditAssessment>,
    pending: Vec<String>,
    next_class: AuditClass,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    discovery: BTreeMap<String, DiscoveryPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_merges: Option<WorkflowMerges>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    selection_assessments: BTreeMap<String, selection::StateReference>,
    /// The scope each recorded assessment checked (`AuditScope`), by subject address.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    scopes: BTreeMap<String, AuditScope>,
    /// The currency key each recorded assessment was due under, by subject address. A
    /// receipt without one is due.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    currency: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryPlan {
    subject_revision: String,
    queries: Vec<lk_vault::DiscoveryQuery>,
    /// The recipe's screening; one that has decided no candidate yet is the default plan.
    #[serde(default)]
    selection: selection::SelectionPlan,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditDiscoveryRequest {
    pub path: String,
    pub file_revision: String,
    pub queries: Vec<lk_vault::DiscoveryQuery>,
}

#[derive(Clone, Serialize)]
pub struct AuditDiscovery {
    pub queries: Vec<lk_vault::DiscoveryQuery>,
    pub matches: Vec<Citation>,
    /// For a synthesis, each query's `matches` in the shared search order, one per verified
    /// owner, as a ranked roster reads them. An audit does not load it.
    #[serde(skip)]
    pub ranked: Option<Vec<(lk_vault::DiscoveryQuery, Vec<lk_vault::RankedMatch>)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<selection::SelectionProgress>,
}

pub fn record_discovery(
    session: &MutationSession,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    request: AuditDiscoveryRequest,
) -> Result<(), GraphError> {
    record_discovery_guarded(
        session,
        dirs,
        pages,
        request,
        DiscoveryWrite::Replace,
        |_| Ok(()),
        &lk_vault::ReadControl::default(),
    )
    .map(|_| ())
}

/// How a discovery recording treats a recipe already recorded for the subject's revision.
pub enum DiscoveryWrite {
    /// Records the request's queries in its place.
    Replace,
    /// Keeps it, recording nothing new.
    IfMissing,
}

/// Records a screened discovery recipe with `guard`'s steps in the same mutation. `guard`
/// also runs when `IfMissing` keeps a recipe already current for the subject's revision,
/// against those receipt bytes, so a caller settling the stage's pending state settles it
/// whichever write published the recipe. Whether a recipe was recorded.
pub fn record_discovery_with_guard_controlled(
    session: &MutationSession,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    request: AuditDiscoveryRequest,
    write: DiscoveryWrite,
    guard: impl FnOnce(&mut MutationPlan) -> Result<(), GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<bool, GraphError> {
    record_discovery_guarded(session, dirs, pages, request, write, guard, read)
}

/// Whether the page `raw` at `path` has a recorded discovery of its current revision.
pub fn has_current_discovery(
    root: &Path,
    path: &str,
    raw: &str,
    read: &lk_vault::ReadControl,
) -> Result<bool, GraphError> {
    let revision = source_revision(&lk_vault::parse_page(raw).map_err(error)?);
    let (_, receipts) = load_controlled(root, read)?;
    Ok(receipts.current_discovery(path, &revision).is_some())
}

fn record_discovery_guarded(
    session: &MutationSession,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    request: AuditDiscoveryRequest,
    mode: DiscoveryWrite,
    guard: impl FnOnce(&mut MutationPlan) -> Result<(), GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<bool, GraphError> {
    let root = session.root();
    let (before, mut receipts) = load_controlled(root, read)?;
    require_readable_subjects(
        pages,
        dirs,
        &Scope::Selection(BTreeSet::from([request.path.as_str()])),
    )?;
    if !subject_kinds(pages, dirs).contains_key(Path::new(&request.path)) {
        return Err(GraphError::AuditSubjectRemoved(request.path));
    }
    if request.queries.is_empty() || request.queries.len() > 16 {
        return Err(error("discovery requires 1..16 explicit queries"));
    }
    for query in &request.queries {
        query.validate().map_err(error)?;
    }
    let mut queries = request.queries;
    queries.sort();
    queries.dedup();
    let raw = read_subject(root, &request.path, read)?;
    let revision = source_revision(&lk_vault::parse_page(&raw).map_err(error)?);
    // A subject a writer edited after its discovery was requested is that subject's drift.
    if file_revision(&raw) != request.file_revision
        || !pages.iter().any(|page| {
            page.path == Path::new(&request.path) && page.revision.as_deref() == Some(&revision)
        })
    {
        return Err(GraphError::AuditSubjectInputChanged {
            subject: request.path.clone(),
            input: request.path.clone(),
        });
    }
    if matches!(mode, DiscoveryWrite::IfMissing)
        && receipts
            .current_discovery(&request.path, &revision)
            .is_some()
    {
        let mut plan = MutationPlan::default();
        plan.require(&request.path, raw, lk_vault::Pin::Editable);
        if let Some(before) = before {
            plan.require(STATE, before, lk_vault::Pin::Editable);
        }
        guard(&mut plan)?;
        if plan.has_changes() {
            read.check().map_err(GraphError::from)?;
            session.apply(plan)?;
        }
        return Ok(false);
    }
    // Decisions bind the subject revision and each candidate's own matched queries, so a
    // recipe keeps its screening state when only the query list changes.
    let selection = receipts
        .current_discovery(&request.path, &revision)
        .map(|plan| plan.selection.clone())
        .unwrap_or_default();
    receipts.discovery.insert(
        request.path.clone(),
        DiscoveryPlan {
            subject_revision: revision,
            queries,
            selection,
        },
    );
    let mut plan = MutationPlan::default();
    plan.require(&request.path, raw, lk_vault::Pin::Editable);
    plan.publish_expected(
        root,
        STATE,
        before,
        serde_json::to_string_pretty(&receipts).map_err(error)? + "\n",
    )
    .map_err(error)?;
    guard(&mut plan)?;
    read.check().map_err(GraphError::from)?;
    session.apply(plan)?;
    Ok(true)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkflowMerges {
    workflow_id: lk_core::execution::WorkflowId,
    concepts: BTreeMap<String, ConceptRetirement>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConceptRetirement {
    into: String,
    from_revision: String,
}

#[derive(Debug, Serialize)]
pub struct AuditCompletion {
    pub kind: AuditSubjectKind,
    pub requested_path: String,
    pub assessed_path: String,
    pub disposition: AuditDisposition,
}

pub(crate) fn record_merge(
    plan: &mut MutationPlan,
    root: &Path,
    workflow_id: &lk_core::execution::WorkflowId,
    from: &Path,
    original: &str,
    into: &Path,
) -> Result<(), GraphError> {
    let (before, mut receipts) = load(root)?;
    if receipts
        .last_merges
        .as_ref()
        .is_none_or(|merges| merges.workflow_id != *workflow_id)
    {
        receipts.last_merges = Some(WorkflowMerges {
            workflow_id: workflow_id.clone(),
            concepts: BTreeMap::new(),
        });
    }
    receipts
        .last_merges
        .as_mut()
        .expect("initialized merge context")
        .concepts
        .insert(
            page_address(from),
            ConceptRetirement {
                into: page_address(into),
                from_revision: file_revision(original),
            },
        );
    let after = serde_json::to_string_pretty(&receipts).map_err(error)? + "\n";
    plan.publish_expected(root, STATE, before, after)
        .map_err(error)
}

/// Verify original batch slots through current assessments or native guarded merges.
/// The operation identifier correlates receipts; it never authorizes a lock bypass.
pub fn verify_batch(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    batch: &[AuditCandidate],
    workflow_id: &lk_core::execution::WorkflowId,
) -> Result<AuditVerification, GraphError> {
    verify_batch_controlled(
        root,
        dirs,
        pages,
        batch,
        workflow_id,
        &lk_vault::ReadControl::default(),
    )
}

/// The address `original` holds now: its own while the scan holds a subject of its kind there,
/// else that of the concept this workflow merged it into, or none once neither holds it.
fn resolve_subject_path(
    original: &AuditCandidate,
    mut current_kind: impl FnMut(&str) -> Result<Option<AuditSubjectKind>, GraphError>,
    merges: Option<&WorkflowMerges>,
    read: &lk_vault::ReadControl,
) -> Result<Option<String>, GraphError> {
    let mut path = original.path.clone();
    let mut visited = BTreeSet::new();
    loop {
        read.check().map_err(GraphError::from)?;
        if !visited.insert(path.clone()) {
            return Err(error("audit merge chain contains a cycle"));
        }
        if current_kind(&path)? == Some(original.kind) {
            return Ok(Some(path));
        }
        let Some(retirement) = merges.and_then(|merges| merges.concepts.get(&path)) else {
            return Ok(None);
        };
        path = retirement.into.clone();
    }
}

impl Receipts {
    /// The recorded discovery of the subject at `path` as it reads at `revision`.
    fn current_discovery(&self, path: &str, revision: &str) -> Option<&DiscoveryPlan> {
        self.discovery
            .get(path)
            .filter(|plan| plan.subject_revision == revision)
    }

    fn merges_of(&self, workflow_id: &lk_core::execution::WorkflowId) -> Option<&WorkflowMerges> {
        self.last_merges
            .as_ref()
            .filter(|merges| merges.workflow_id == *workflow_id)
    }
}

/// Current address of each original slot, aligned with `batch`; none where the slot's subject
/// left the vault.
fn resolve_batch_paths(
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    kinds: &BTreeMap<PathBuf, AuditSubjectKind>,
    merges: Option<&WorkflowMerges>,
    batch: &[AuditCandidate],
    read: &lk_vault::ReadControl,
) -> Result<Vec<Option<String>>, GraphError> {
    let by_path = pages
        .iter()
        .map(|page| (page.path.as_path(), page))
        .collect::<BTreeMap<_, _>>();
    batch
        .iter()
        .map(|original| {
            resolve_subject_path(
                original,
                |path| {
                    let path = Path::new(path);
                    if is_subject_address(path, dirs)
                        && let Some(page) = by_path.get(path)
                    {
                        page.require_readable()?;
                    }
                    Ok(kinds.get(path).copied())
                },
                merges,
                read,
            )
        })
        .collect()
}

/// What one slot of a planned batch names now.
#[derive(Clone)]
pub enum BatchSubject {
    /// The subject, derived from its current inputs.
    Current(Box<AuditCandidate>),
    /// A writer removed the subject from the vault.
    Removed,
    /// The subject's evidence, or that of a review scoped to it, rests on RSS originals that are
    /// gone or altered: only this slot waits for their restoration.
    Held(BTreeSet<EvidenceHold>),
}

/// Resolve each original slot for fresh planning, without recording read coverage: one
/// derivation answers every slot, each with its own standing.
pub fn resolve_batch_subjects(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    batch: &[AuditCandidate],
    workflow_id: &lk_core::execution::WorkflowId,
) -> Result<Vec<BatchSubject>, GraphError> {
    resolve_batch_subjects_controlled(
        root,
        dirs,
        pages,
        batch,
        workflow_id,
        &lk_vault::ReadControl::default(),
    )
}

pub fn resolve_batch_subjects_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    batch: &[AuditCandidate],
    workflow_id: &lk_core::execution::WorkflowId,
    read: &lk_vault::ReadControl,
) -> Result<Vec<BatchSubject>, GraphError> {
    read.check().map_err(GraphError::from)?;
    let (_, receipts) = load_controlled(root, read)?;
    let kinds = subject_kinds(pages, dirs);
    let paths = resolve_batch_paths(
        dirs,
        pages,
        &kinds,
        receipts.merges_of(workflow_id),
        batch,
        read,
    )?;
    // An empty selection names the corpus, so slots that all left the vault derive nothing.
    if paths.iter().all(Option::is_none) {
        return Ok(paths.iter().map(|_| BatchSubject::Removed).collect());
    }
    let scope = Scope::Selection(paths.iter().flatten().map(String::as_str).collect());
    let inputs = inputs_controlled(root, dirs, pages, &receipts, InputUse::Audit, &scope, read)?;
    let candidates = inputs
        .candidates
        .into_iter()
        .map(|candidate| (candidate.path.clone(), candidate))
        .collect::<BTreeMap<_, _>>();
    paths
        .iter()
        .map(|path| {
            let Some(path) = path else {
                return Ok(BatchSubject::Removed);
            };
            if let Some(holds) = inputs.held.get(path) {
                return Ok(BatchSubject::Held(holds.clone()));
            }
            candidates
                .get(path)
                .map(|candidate| BatchSubject::Current(Box::new(candidate.clone())))
                .ok_or_else(|| error(format!("audit subject is no longer current: {path}")))
        })
        .collect()
}

/// Verify canonical assessments against current semantic inputs. Publication
/// admission and its disposable Work proofs belong to assessment recording.
pub fn verify_batch_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    batch: &[AuditCandidate],
    workflow_id: &lk_core::execution::WorkflowId,
    read: &lk_vault::ReadControl,
) -> Result<AuditVerification, GraphError> {
    verify_batch_with_readiness_controlled(
        root,
        dirs,
        pages,
        batch,
        workflow_id,
        |_| Ok(true),
        read,
    )
}

/// Only the batch's subjects are derived: a subject outside it that cannot be derived fails the
/// vault's coverage (`coverage`), never the batch's completion.
pub fn verify_batch_with_readiness_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    batch: &[AuditCandidate],
    workflow_id: &lk_core::execution::WorkflowId,
    mut ready: impl FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<AuditVerification, GraphError> {
    read.check().map_err(GraphError::from)?;
    let (_, receipts) = load_controlled(root, read)?;
    let kinds = subject_kinds(pages, dirs);
    let paths = resolve_batch_paths(
        dirs,
        pages,
        &kinds,
        receipts.merges_of(workflow_id),
        batch,
        read,
    )?;
    let scope = Scope::Selection(paths.iter().flatten().map(String::as_str).collect());
    let inputs = inputs_controlled(root, dirs, pages, &receipts, InputUse::Audit, &scope, read)?;
    let candidates = inputs
        .candidates
        .into_iter()
        .map(|candidate| (candidate.path.clone(), candidate))
        .collect::<BTreeMap<_, _>>();
    let mut verified = Vec::new();
    let mut pending = BTreeSet::new();
    let mut removed = Vec::new();
    let mut held = BTreeMap::new();
    let mut currentness = BTreeMap::new();
    for (original, path) in batch.iter().zip(&paths) {
        read.check().map_err(GraphError::from)?;
        let Some(path) = path else {
            removed.push(original.path.clone());
            continue;
        };
        if let Some(holds) = inputs.held.get(path) {
            held.insert(original.path.clone(), holds.clone());
            continue;
        }
        let candidate = &candidates[path];
        let current = match currentness.get(&candidate.path) {
            Some(current) => *current,
            None => {
                let available = ready(candidate);
                read.check().map_err(GraphError::from)?;
                let current = available? && candidate.reason == AuditReason::Current;
                currentness.insert(candidate.path.clone(), current);
                current
            }
        };
        if !current {
            pending.insert(candidate.path.clone());
            continue;
        }
        let receipt = &receipts.entries[&candidate.path];
        verified.push(AuditCompletion {
            kind: candidate.kind,
            requested_path: original.path.clone(),
            assessed_path: candidate.path.clone(),
            disposition: receipt.disposition,
        });
    }
    read.check().map_err(GraphError::from)?;
    Ok(AuditVerification {
        completed: verified,
        pending: pending.into_iter().collect(),
        removed,
        held,
    })
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum AuditClass {
    #[default]
    Changed,
    Unreviewed,
}

/// Declared from the most to the least severe obligation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuditReviewState {
    Missing,
    Invalid,
    /// RSS evidence the review cites is bound to an original that is gone or altered: the
    /// subjects it scopes are held (`GraphError::EvidenceHeld`) until the original is restored.
    Held,
    NeedsReassessment,
    Open,
    Resolved,
}

impl AuditReviewState {
    fn is_current(self) -> bool {
        matches!(self, Self::Open | Self::Resolved)
    }
}

/// An exact readable page; authored identity excludes operational bookkeeping.
#[derive(Clone, Serialize)]
pub struct AuditPageInput {
    pub path: String,
    pub file_revision: String,
    pub source_revision: Option<String>,
}

impl AuditPageInput {
    fn authored_revision(&self) -> &str {
        self.source_revision
            .as_deref()
            .unwrap_or(&self.file_revision)
    }
}

#[derive(Clone, Serialize)]
pub struct AuditReviewEvidence {
    pub recorded: Citation,
    pub current: Option<AuditPageInput>,
    /// Verified prior snapshot when current evidence differs or is missing.
    pub archived: Option<AuditPageInput>,
}

#[derive(Clone, Serialize)]
pub struct AuditReviewDependency {
    pub path: String,
    /// The verified owner of this captured review, which may be reached by several paths.
    #[serde(skip)]
    pub owner: Option<String>,
    pub file_revision: Option<String>,
    pub source_revision: Option<String>,
    pub state: AuditReviewState,
    pub errors: Vec<String>,
    pub evidence: Vec<AuditReviewEvidence>,
    /// The automation that published the review, while it is exactly as published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unedited_publisher: Option<lk_vault::ReviewPublisher>,
}

impl AuditReviewDependency {
    /// Whether an assessment of the subject has to settle this review: an audit's own while it is
    /// open, and any automation's once its evidence changed. A synthesis publishes a review and
    /// never judges it again; until its evidence changes, though, an audit resolving it would
    /// only have the next synthesis propose the question anew.
    pub fn requires_audit_settlement(&self) -> bool {
        match self.state {
            AuditReviewState::Open => {
                self.unedited_publisher == Some(lk_vault::ReviewPublisher::Audit)
            }
            AuditReviewState::NeedsReassessment => self.unedited_publisher.is_some(),
            _ => false,
        }
    }

    /// Why no assessment of the subject records while this review stays as it is: its evidence
    /// changed, and only the person who wrote or edited it can judge it again.
    pub fn assessment_blocker(&self) -> Option<AuditAssessmentError> {
        (self.state == AuditReviewState::NeedsReassessment && !self.requires_audit_settlement())
            .then(|| AuditAssessmentError::ReviewNotCurrent {
                review: self.path.clone(),
                state: self.state,
            })
    }

    fn document(&self) -> Option<AuditPageInput> {
        Some(AuditPageInput {
            path: self.path.clone(),
            file_revision: self.file_revision.clone()?,
            source_revision: self.source_revision.clone(),
        })
    }

    fn identity(&self) -> serde_json::Value {
        let identity =
            |page: &AuditPageInput| serde_json::json!([page.path, page.authored_revision()]);
        serde_json::json!({
            "path": self.path,
            "revision": self.source_revision.as_ref().or(self.file_revision.as_ref()),
            "state": self.state,
            "evidence": self.evidence.iter().map(|evidence| serde_json::json!({
                "recorded": evidence.recorded,
                "current": evidence.current.as_ref().map(identity),
                "archived": evidence.archived.as_ref().map(identity),
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Clone, Serialize)]
pub struct AuditCandidate {
    pub kind: AuditSubjectKind,
    pub path: String,
    pub title: String,
    pub file_revision: String,
    pub input_revision: String,
    /// What decides when the subject is due again: the owned inputs and the owner each
    /// direct link resolves to, without context page revisions or discovery state.
    pub currency_revision: String,
    /// What `currency_revision` binds beside the scoped reviews, citations and discovery queries.
    #[serde(skip)]
    currency: CurrencyBasis,
    pub knowledge_status: KnowledgeStatus,
    pub evidence: Vec<Citation>,
    /// Context pages: direct links, plus for an audit the first `AUDIT_CONTEXT_PAGES` discovery
    /// matches its screening selected that are not already cited or linked (every match when
    /// its discovery has no selection).
    pub related_pages: Vec<Citation>,
    /// The direct-link part of `related_pages`, without any discovery match.
    pub linked_pages: Vec<Citation>,
    /// Selected discovery owners beyond `AUDIT_CONTEXT_PAGES`, shown by address and title only:
    /// previews, never read in full and never evidence.
    pub context_cards: Vec<AuditContextCard>,
    /// What an assessment of this candidate checked, recorded with its receipt.
    pub scope: AuditScope,
    pub reviews: Vec<AuditReviewDependency>,
    pub discovery: Option<AuditDiscovery>,
    pub reason: AuditReason,
    pub priority: AuditPriority,
}

impl AuditCandidate {
    /// Every page an assessment of this candidate reads: the subject, its citations and related
    /// pages, its scoped reviews and their current evidence.
    pub fn read_pages(&self) -> BTreeSet<&str> {
        let mut pages = BTreeSet::from([self.path.as_str()]);
        pages.extend(
            self.evidence
                .iter()
                .chain(&self.related_pages)
                .map(|citation| citation.path.as_str()),
        );
        for review in &self.reviews {
            if review.file_revision.is_some() {
                pages.insert(&review.path);
            }
            pages.extend(
                review
                    .evidence
                    .iter()
                    .filter_map(|evidence| evidence.current.as_ref())
                    .map(|current| current.path.as_str()),
            );
        }
        pages
    }
}

/// What a subject's currency key binds beside its scoped reviews, citations and discovery
/// queries, kept so that a recording keys the scope its own review publications complete.
#[derive(Clone)]
struct CurrencyBasis {
    policy: &'static str,
    source_revision: String,
    /// Each direct link by its address and the verified owner it resolves to.
    linked_owners: Vec<(String, String)>,
}

impl CurrencyBasis {
    /// The currency key (`AuditCandidate::currency_revision`) of a subject with these `citations`,
    /// `discovery` and scoped `reviews`.
    fn revision(
        &self,
        citations: &[Citation],
        discovery: Option<&AuditDiscovery>,
        reviews: &[AuditReviewDependency],
    ) -> Result<String, GraphError> {
        Ok(file_revision(
            &serde_json::to_string(&(
                self.policy,
                &self.source_revision,
                citations,
                &self.linked_owners,
                discovery.map(|discovery| &discovery.queries),
                reviews
                    .iter()
                    .map(AuditReviewDependency::identity)
                    .collect::<Vec<_>>(),
                (AUDIT_CANDIDATES_PER_QUERY, AUDIT_CONTEXT_PAGES),
            ))
            .map_err(error)?,
        ))
    }
}

/// A discovery owner an audit shows without reading it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditContextCard {
    pub path: String,
    pub title: String,
}

/// The scope an audit assessment checks: the subject, its citations, its direct links and its
/// discovery context in full, and further selected discovery owners as cards. Uncited pages
/// that might contradict the subject outside this scope are not part of the assessment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditScope {
    pub citations: usize,
    pub linked_pages: usize,
    pub context_pages: usize,
    pub context_cards: usize,
    /// The bounds the subject's discovery screened under; a subject without discovery has none.
    pub screening: Option<AuditScreeningScope>,
}

/// Discovery screening: `candidates` screened under `candidates_per_query`, of which the first
/// `context_page_limit` selected owners are read in full.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditScreeningScope {
    pub candidates: usize,
    pub candidates_per_query: usize,
    pub context_page_limit: usize,
}

/// A subject's standing against its latest assessment receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuditReason {
    Unreviewed,
    Changed,
    Current,
}

/// Typed signals that order pending subjects inside their class, compared in field
/// order. Text, titles and names never enter it; equal priorities keep pending
/// first-discovery order. It ranks work, never the truth of a subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct AuditPriority {
    /// The most severe scoped review that is not resolved.
    pub review: Option<AuditReviewState>,
    /// The latest receipt recorded a follow-up.
    pub follow_up: bool,
    /// Distinct pages citing the subject through the backlink authority.
    pub evidence_pages: usize,
    /// Discovery is recorded for the exact subject revision.
    pub discovery: bool,
}

impl AuditPriority {
    /// Ascending order plans first.
    fn order(&self) -> impl Ord + use<> {
        (
            self.review.is_none(),
            self.review,
            Reverse(self.follow_up),
            Reverse(self.evidence_pages),
            Reverse(self.discovery),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuditCoverageScope {
    Corpus,
    Selection,
}

/// A subject corpus planning left for a later plan because `input`, a page its inputs read,
/// changed after the subject was derived.
#[derive(Clone, Debug, Serialize)]
pub struct AuditInputDrift {
    pub kind: AuditSubjectKind,
    pub path: String,
    pub file_revision: String,
    pub input_revision: String,
    pub input: String,
}

#[derive(Serialize)]
pub struct AuditPlan {
    pub coverage_scope: AuditCoverageScope,
    pub candidates: Vec<AuditCandidate>,
    /// Subjects skipped because an input changed while this plan read them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_changed: Vec<AuditInputDrift>,
    /// Individually oversized inputs encountered while selecting this automatic batch.
    /// At most 100 details, in selection order; exact selections do not defer inputs.
    pub blocked: Vec<AuditBlockedInput>,
    /// All blockers encountered before filling the batch, not a corpus-wide inventory.
    pub blocked_count: usize,
    pub total: usize,
    pub reviewed_current: usize,
    pub follow_up_current: usize,
    pub unreviewed: usize,
    pub changed: usize,
    pub counts_by_kind: BTreeMap<AuditSubjectKind, AuditCounts>,
    /// Subjects of kinds outside `graph.audit.subjects`: counted, never planned or
    /// evaluated automatically. Empty for an exact selection.
    pub excluded_by_kind: BTreeMap<AuditSubjectKind, usize>,
    /// `graph.audit.min_sources`; 0 for an exact selection.
    pub min_sources: usize,
    /// Concepts with fewer distinct citing pages: planned after every required subject
    /// and left out of `total` and the other counts above.
    pub below_min_sources: AuditCounts,
    /// Subjects whose evidence, or that of a review scoped to them, is held, with what holds
    /// each: neither planned nor in any count above until the originals are restored, while they
    /// keep their pending position. Empty for an exact selection, which refuses a held subject.
    pub held: BTreeMap<String, BTreeSet<EvidenceHold>>,
    pub limit: usize,
    pub input: AuditInputBound,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AuditCounts {
    pub total: usize,
    pub reviewed_current: usize,
    pub follow_up_current: usize,
    pub unreviewed: usize,
    pub changed: usize,
}

impl AuditCounts {
    fn add(&mut self, candidate: &AuditCandidate) {
        self.total += 1;
        match candidate.reason {
            AuditReason::Current => {
                self.reviewed_current += 1;
                self.follow_up_current += usize::from(candidate.priority.follow_up);
            }
            AuditReason::Changed => self.changed += 1,
            AuditReason::Unreviewed => self.unreviewed += 1,
        }
    }
}

/// Corpus coverage is `reviewed_current` of `total` over the automatic subject kinds.
/// It describes current assessment receipts, not factual confidence.
#[derive(Clone, Debug, Serialize)]
pub struct AuditCoverage {
    pub coverage_scope: AuditCoverageScope,
    pub total: usize,
    pub reviewed_current: usize,
    pub follow_up_current: usize,
    pub unreviewed: usize,
    pub changed: usize,
    pub counts_by_kind: BTreeMap<AuditSubjectKind, AuditCounts>,
    pub excluded_by_kind: BTreeMap<AuditSubjectKind, usize>,
    pub min_sources: usize,
    pub below_min_sources: AuditCounts,
    /// Counted subjects whose evidence, or that of a review scoped to them, is held: in no count
    /// above.
    pub held: usize,
}

impl AuditCoverage {
    fn build(
        counts_by_kind: BTreeMap<AuditSubjectKind, AuditCounts>,
        excluded_by_kind: BTreeMap<AuditSubjectKind, usize>,
        (min_sources, below_min_sources): (usize, AuditCounts),
        held: usize,
        coverage_scope: AuditCoverageScope,
    ) -> Self {
        Self {
            coverage_scope,
            total: counts_by_kind.values().map(|count| count.total).sum(),
            reviewed_current: counts_by_kind
                .values()
                .map(|count| count.reviewed_current)
                .sum(),
            follow_up_current: counts_by_kind
                .values()
                .map(|count| count.follow_up_current)
                .sum(),
            unreviewed: counts_by_kind.values().map(|count| count.unreviewed).sum(),
            changed: counts_by_kind.values().map(|count| count.changed).sum(),
            counts_by_kind,
            excluded_by_kind,
            min_sources,
            below_min_sources,
            held,
        }
    }
}

impl AuditPlan {
    /// The plan of an exact selection none of whose subjects remain: it plans nothing, where
    /// an empty selection passed to the planners would name the corpus.
    pub fn empty_selection(limit: usize, max_input_bytes: u64) -> Result<Self, GraphError> {
        Ok(Self {
            coverage_scope: AuditCoverageScope::Selection,
            candidates: Vec::new(),
            input_changed: Vec::new(),
            blocked: Vec::new(),
            blocked_count: 0,
            total: 0,
            reviewed_current: 0,
            follow_up_current: 0,
            unreviewed: 0,
            changed: 0,
            counts_by_kind: BTreeMap::new(),
            excluded_by_kind: BTreeMap::new(),
            min_sources: 0,
            below_min_sources: AuditCounts::default(),
            held: BTreeMap::new(),
            limit,
            input: InputResources::default().bound(max_input_bytes)?,
        })
    }

    pub fn coverage(&self) -> AuditCoverage {
        AuditCoverage::build(
            self.counts_by_kind.clone(),
            self.excluded_by_kind.clone(),
            (self.min_sources, self.below_min_sources.clone()),
            self.held.len(),
            self.coverage_scope,
        )
    }
}

#[derive(Debug)]
pub struct AuditVerification {
    pub completed: Vec<AuditCompletion>,
    pub pending: Vec<String>,
    /// The requested paths of slots whose subject left the vault.
    pub removed: Vec<String>,
    /// The requested paths of slots whose evidence is held, with what holds each: neither
    /// complete nor changed, they wait for the originals' restoration.
    pub held: BTreeMap<String, BTreeSet<EvidenceHold>>,
}

#[derive(Serialize)]
pub struct AuditBlockedInput {
    pub kind: AuditSubjectKind,
    pub path: String,
    pub file_revision: String,
    pub input_revision: String,
    pub input: AuditInputBound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuditInputStatus {
    Ready,
    Oversized,
}

/// Complete distinct source footprint, not a bound on model tokens, calls or cost.
/// Pages include selected subjects, direct evidence, directly related context and scoped
/// review documents with their current and available verified historical evidence;
/// RSS payloads include the exact immutable selected JSON, in addition to origin pages.
#[derive(Serialize)]
pub struct AuditInputBound {
    pub status: AuditInputStatus,
    pub bytes: u64,
    pub max_bytes: u64,
    pub pages: usize,
    pub rss_payloads: usize,
}

impl AuditInputBound {
    pub fn ensure_ready(&self) -> Result<(), GraphError> {
        if self.status == AuditInputStatus::Oversized {
            return Err(error(format!(
                "audit input is oversized: {} source bytes exceeds graph.audit.max_input_bytes {}; selected work remains pending",
                self.bytes, self.max_bytes,
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
struct InputResources {
    read: lk_vault::ReadControl,
    rss: Option<lk_vault::RssEvidenceCapture>,
    pages: BTreeMap<PathBuf, (String, u64)>,
    rss_payloads: BTreeMap<(String, String), u64>,
}

impl InputResources {
    fn page(
        &mut self,
        root: &Path,
        path: &str,
        expected_file: Option<&str>,
        expected_source: Option<&str>,
    ) -> Result<(), GraphError> {
        self.read.check().map_err(GraphError::from)?;
        let absolute = lk_vault::page_path(root, Path::new(path)).map_err(error)?;
        let changed = || GraphError::AuditInputChanged(path.to_owned());
        let canonical = match lk_core::fs::canonicalize(&absolute) {
            Ok(canonical) => canonical,
            Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {
                return Err(changed());
            }
            Err(failure) => return Err(error(failure)),
        };
        let raw = match self.read.read_to_string(&absolute) {
            Ok(raw) => raw,
            Err(lk_vault::VaultError::Io(failure))
                if failure.kind() == std::io::ErrorKind::NotFound =>
            {
                return Err(changed());
            }
            Err(failure) => return Err(GraphError::from(failure)),
        };
        let revision = file_revision(&raw);
        let source_matches = match expected_source {
            Some(expected) => {
                source_revision(&lk_vault::parse_page(&raw).map_err(error)?) == expected
            }
            None => true,
        };
        if expected_file.is_some_and(|expected| expected != revision)
            || !source_matches
            || self
                .pages
                .get(&canonical)
                .is_some_and(|(prior, _)| prior != &revision)
        {
            return Err(changed());
        }
        self.pages.insert(canonical, (revision, raw.len() as u64));
        Ok(())
    }

    fn rss_payload(
        &mut self,
        root: &Path,
        concept: &str,
        citation: &Citation,
    ) -> Result<(), GraphError> {
        self.read.check().map_err(GraphError::from)?;
        if self.rss.is_none() {
            self.rss = Some(
                lk_vault::RssEvidenceCapture::build(root, &self.read).map_err(GraphError::from)?,
            );
        }
        let input = self
            .rss
            .as_mut()
            .expect("RSS capture initialized")
            .load_citation(Path::new(concept), citation)
            .map_err(|failure| rss_citation_failure(failure, citation))?;
        let owner = lk_core::fs::canonicalize(root)
            .map_err(error)?
            .join(&input.origin_owner);
        let revision = file_revision(&input.origin);
        if self
            .pages
            .get(&owner)
            .is_some_and(|(prior, _)| prior != &revision)
        {
            return Err(GraphError::AuditInputChanged(citation.path.clone()));
        }
        self.pages
            .insert(owner, (revision, input.origin.len() as u64));
        let selector = citation.rss_event.as_ref().expect("validated RSS citation");
        self.read.check().map_err(GraphError::from)?;
        self.rss_payloads.insert(
            (selector.event_id.clone(), citation.revision.clone()),
            input.payload.len() as u64,
        );
        Ok(())
    }

    /// A review's retained RSS payload, counted once with the same event a subject cites.
    fn retained_payload(
        &mut self,
        root: &Path,
        selector: &lk_core::rss_evidence::RssEventSelector,
        citation: &Citation,
        archived: &AuditPageInput,
    ) -> Result<(), GraphError> {
        self.read.check().map_err(GraphError::from)?;
        let payload = lk_vault::load_retained_rss_payload_controlled(root, citation, &self.read)
            .map_err(GraphError::from)?;
        if file_revision(&payload) != archived.file_revision {
            return Err(error(format!(
                "audit dependency changed during input measurement: {}",
                archived.path
            )));
        }
        self.rss_payloads.insert(
            (selector.event_id.clone(), citation.revision.clone()),
            payload.len() as u64,
        );
        Ok(())
    }

    fn include_candidate(
        &mut self,
        root: &Path,
        candidate: &AuditCandidate,
    ) -> Result<(), GraphError> {
        self.page(root, &candidate.path, Some(&candidate.file_revision), None)?;
        for citation in candidate.evidence.iter().chain(&candidate.related_pages) {
            if citation.rss_event.is_some() {
                self.rss_payload(root, &candidate.path, citation)?;
            } else {
                self.page(root, &citation.path, None, Some(&citation.revision))?;
            }
        }
        for review in &candidate.reviews {
            if let Some(document) = review.document() {
                self.page(
                    root,
                    &document.path,
                    Some(&document.file_revision),
                    document.source_revision.as_deref(),
                )?;
            } else if review.state == AuditReviewState::Invalid && exact_page_address(&review.path)
            {
                // Unreadable selected documents cannot masquerade as a zero-byte input.
                load_page_input_controlled(root, &review.path, &self.read)?;
            }
            for evidence in &review.evidence {
                if evidence.current.is_none()
                    && exact_page_address(&evidence.recorded.path)
                    && load_page_input_controlled(root, &evidence.recorded.path, &self.read)?
                        .is_some()
                {
                    return Err(GraphError::AuditInputChanged(
                        evidence.recorded.path.clone(),
                    ));
                }
            }
            for evidence in &review.evidence {
                if let Some(page) = &evidence.current {
                    self.page(
                        root,
                        &page.path,
                        Some(&page.file_revision),
                        page.source_revision.as_deref(),
                    )?;
                }
                let Some(archived) = &evidence.archived else {
                    continue;
                };
                match &evidence.recorded.rss_event {
                    Some(selector) => {
                        self.retained_payload(root, selector, &evidence.recorded, archived)?
                    }
                    None => self
                        .page(
                            root,
                            &archived.path,
                            Some(&archived.file_revision),
                            archived.source_revision.as_deref(),
                        )
                        .map_err(immutable_capture_failure)?,
                }
            }
        }
        Ok(())
    }

    fn bound(&self, max_input_bytes: u64) -> Result<AuditInputBound, GraphError> {
        if max_input_bytes == 0 {
            return Err(error("audit max_input_bytes must be positive"));
        }
        let bytes = self
            .pages
            .values()
            .map(|(_, bytes)| *bytes)
            .chain(self.rss_payloads.values().copied())
            .try_fold(0u64, |total, bytes| total.checked_add(bytes))
            .ok_or_else(|| error("audit input byte count overflow"))?;
        Ok(AuditInputBound {
            status: if bytes > max_input_bytes {
                AuditInputStatus::Oversized
            } else {
                AuditInputStatus::Ready
            },
            bytes,
            max_bytes: max_input_bytes,
            pages: self.pages.len(),
            rss_payloads: self.rss_payloads.len(),
        })
    }
}

#[cfg(test)]
fn measure_inputs<'a>(
    root: &Path,
    candidates: impl IntoIterator<Item = &'a AuditCandidate>,
    max_input_bytes: u64,
) -> Result<AuditInputBound, GraphError> {
    measure_inputs_controlled(
        root,
        candidates,
        max_input_bytes,
        &lk_vault::ReadControl::default(),
    )
}

fn measure_inputs_controlled<'a>(
    root: &Path,
    candidates: impl IntoIterator<Item = &'a AuditCandidate>,
    max_input_bytes: u64,
    read: &lk_vault::ReadControl,
) -> Result<AuditInputBound, GraphError> {
    read.check().map_err(GraphError::from)?;
    if max_input_bytes == 0 {
        return Err(error("audit max_input_bytes must be positive"));
    }
    let mut resources = InputResources {
        read: read.clone(),
        ..InputResources::default()
    };
    for candidate in candidates {
        resources.include_candidate(root, candidate)?;
    }
    resources.bound(max_input_bytes)
}

/// Measures an exact selection subject by subject, so a dependency a writer edited or removed
/// since derivation is reported with the subject that read it
/// (`GraphError::AuditSubjectInputChanged`).
pub fn measure_selection_controlled(
    root: &Path,
    candidates: &[AuditCandidate],
    max_input_bytes: u64,
    read: &lk_vault::ReadControl,
) -> Result<AuditInputBound, GraphError> {
    read.check().map_err(GraphError::from)?;
    if max_input_bytes == 0 {
        return Err(error("audit max_input_bytes must be positive"));
    }
    let mut resources = InputResources {
        read: read.clone(),
        ..InputResources::default()
    };
    for candidate in candidates {
        match resources.include_candidate(root, candidate) {
            Ok(()) => {}
            Err(GraphError::AuditInputChanged(input)) => {
                return Err(GraphError::AuditSubjectInputChanged {
                    subject: candidate.path.clone(),
                    input,
                });
            }
            Err(failure) => return Err(failure),
        }
    }
    resources.bound(max_input_bytes)
}

fn load(root: &Path) -> Result<(Option<String>, Receipts), GraphError> {
    load_controlled(root, &lk_vault::ReadControl::default())
}

fn load_controlled(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> Result<(Option<String>, Receipts), GraphError> {
    match load_controlled_raw(root, read)? {
        Some(raw) => {
            let state = decode_state(&raw)?;
            Ok((Some(raw), state))
        }
        None => Ok((None, Receipts::default())),
    }
}

fn load_controlled_raw(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> Result<Option<String>, GraphError> {
    read.check().map_err(GraphError::from)?;
    let path = lk_vault::page_path(root, Path::new(STATE)).map_err(error)?;
    match read.read_to_string(&path) {
        Ok(raw) => Ok(Some(raw)),
        Err(lk_vault::VaultError::Io(failure))
            if failure.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(failure) => Err(GraphError::from(failure)),
    }
}

fn exact_page_address(path: &str) -> bool {
    lk_core::link::resolve_dest(Path::new(""), path).is_some_and(|resolved| {
        page_address(&resolved) == path && resolved.extension().is_some_and(|ext| ext == "md")
    })
}

fn page_input(path: &str, raw: &str) -> AuditPageInput {
    AuditPageInput {
        path: path.into(),
        file_revision: file_revision(raw),
        source_revision: lk_vault::parse_page(raw)
            .ok()
            .map(|page| source_revision(&page)),
    }
}

fn load_page_input_controlled(
    root: &Path,
    path: &str,
    read: &lk_vault::ReadControl,
) -> Result<Option<(String, AuditPageInput)>, GraphError> {
    read.check().map_err(GraphError::from)?;
    let absolute = lk_vault::page_path(root, Path::new(path));
    read.check().map_err(GraphError::from)?;
    let raw = match absolute
        .map_err(lk_vault::VaultError::from)
        .and_then(|path| read.read_to_string(&path))
    {
        Ok(raw) => raw,
        Err(lk_vault::VaultError::Io(failure))
            if failure.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(None);
        }
        Err(failure) => return Err(GraphError::from(failure)),
    };
    let input = page_input(path, &raw);
    read.check().map_err(GraphError::from)?;
    Ok(Some((raw, input)))
}

enum ReviewReports<'a> {
    Evaluated(BTreeMap<String, lk_vault::ReviewReport>),
    Scoped {
        inventory: &'a mut lk_vault::ReviewInventory,
        paths: BTreeMap<String, String>,
    },
}

struct ReviewDependencyIndex<'a> {
    reports: ReviewReports<'a>,
    subjects: BTreeMap<String, Vec<String>>,
    by_subject: BTreeMap<String, BTreeSet<String>>,
    dependencies: BTreeMap<(String, bool), AuditReviewDependency>,
    card_dependencies: BTreeMap<String, AuditReviewDependency>,
    read: lk_vault::ReadControl,
}

impl<'a> ReviewDependencyIndex<'a> {
    fn from_inventory(
        root: &Path,
        inventory: &'a mut lk_vault::ReviewInventory,
        read: &lk_vault::ReadControl,
    ) -> Result<Self, GraphError> {
        read.check().map_err(GraphError::from)?;
        inventory.validate_root(root).map_err(GraphError::from)?;
        let paths = inventory.paths().map(str::to_owned).collect::<Vec<_>>();
        let mut subjects = BTreeMap::new();
        let mut by_subject: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut owners = BTreeMap::new();
        for path in paths {
            read.check().map_err(GraphError::from)?;
            let declared = inventory
                .subjects(&path)
                .expect("captured review path")
                .iter()
                .filter(|subject| exact_page_address(subject))
                .cloned()
                .collect::<Vec<_>>();
            let mut resolved = Vec::new();
            for subject in declared {
                read.check().map_err(GraphError::from)?;
                let owner = lk_vault::find_page_owner(root, Path::new(&subject));
                read.check().map_err(GraphError::from)?;
                match owner {
                    Ok(Some(owner)) => resolved.push(page_address(&owner)),
                    Ok(None) => {}
                    Err(failure) => {
                        if !inventory.has_errors(&path).expect("captured review path") {
                            let report = inventory
                                .load_report_controlled(&path, read)
                                .map_err(GraphError::from)?
                                .expect("captured review path");
                            if report.effective_state != lk_vault::ReviewEffectiveState::Invalid {
                                return Err(error(failure));
                            }
                        }
                    }
                }
            }
            let owner =
                page_address(&lk_vault::resolve_page_owner(root, Path::new(&path)).map_err(error)?);
            for subject in &resolved {
                by_subject
                    .entry(subject.clone())
                    .or_default()
                    .insert(path.clone());
            }
            subjects.insert(owner.clone(), resolved);
            owners.insert(owner, path);
        }
        Ok(Self {
            reports: ReviewReports::Scoped {
                inventory,
                paths: owners,
            },
            subjects,
            by_subject,
            dependencies: BTreeMap::new(),
            card_dependencies: BTreeMap::new(),
            read: read.clone(),
        })
    }

    fn from_reports(
        root: &Path,
        reports: Vec<lk_vault::ReviewReport>,
        read: &lk_vault::ReadControl,
    ) -> Result<Self, GraphError> {
        read.check().map_err(GraphError::from)?;
        let mut subjects = review_subjects(root, &reports, read)?;
        let mut by_subject: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut indexed_subjects = BTreeMap::new();
        let mut indexed_reports = BTreeMap::new();
        for report in reports {
            read.check().map_err(GraphError::from)?;
            let owner = page_address(
                &lk_vault::resolve_page_owner(root, Path::new(&report.path)).map_err(error)?,
            );
            let declared = subjects.remove(&report.path).unwrap_or_default();
            for subject in &declared {
                by_subject
                    .entry(subject.clone())
                    .or_default()
                    .insert(report.path.clone());
            }
            indexed_subjects.insert(owner.clone(), declared);
            indexed_reports.insert(owner, report);
        }
        Ok(Self {
            reports: ReviewReports::Evaluated(indexed_reports),
            subjects: indexed_subjects,
            by_subject,
            dependencies: BTreeMap::new(),
            card_dependencies: BTreeMap::new(),
            read: read.clone(),
        })
    }

    /// The reviews naming the subject owned at `owner` that are unedited synthesis
    /// publications (`lk_vault::ReviewReport::unedited_publisher`).
    fn unedited_synthesis_publications(&self, owner: &str) -> BTreeSet<String> {
        let synthesis = Some(lk_vault::ReviewPublisher::Synthesis);
        let naming = self.by_subject.get(owner).into_iter().flatten();
        match &self.reports {
            ReviewReports::Scoped { inventory, .. } => naming
                .filter(|path| inventory.unedited_publisher(path) == synthesis)
                .cloned()
                .collect(),
            ReviewReports::Evaluated(reports) => reports
                .values()
                .filter(|report| report.unedited_publisher() == synthesis)
                .map(|report| report.path.clone())
                .filter(|path| naming.clone().any(|named| named == path))
                .collect(),
        }
    }

    fn dependency(
        &mut self,
        root: &Path,
        subject: &str,
        path: &str,
    ) -> Result<AuditReviewDependency, GraphError> {
        self.read.check().map_err(GraphError::from)?;
        let subject =
            page_address(&lk_vault::resolve_page_owner(root, Path::new(subject)).map_err(error)?);
        let owner = lk_vault::find_page_owner(root, Path::new(path));
        self.read.check().map_err(GraphError::from)?;
        let owner = match owner {
            Ok(owner) => owner.map(|owner| page_address(&owner)),
            Err(_) => {
                return capture_review_dependency(
                    root,
                    path,
                    None,
                    ReviewDependencyScope::Subject {
                        subject: &subject,
                        subjects: None,
                    },
                    &self.read,
                );
            }
        };
        let lookup = owner.as_deref().unwrap_or(path);
        let declares_subject = self
            .subjects
            .get(lookup)
            .is_some_and(|subjects| subjects.iter().any(|declared| declared == &subject));
        let key = (path.to_owned(), declares_subject);
        if let Some(dependency) = self.dependencies.get(&key) {
            return Ok(dependency.clone());
        }
        let report = self.load_report(lookup)?;
        let mut dependency = capture_review_dependency(
            root,
            path,
            report.as_ref(),
            ReviewDependencyScope::Subject {
                subject: &subject,
                subjects: self.subjects.get(lookup),
            },
            &self.read,
        )?;
        dependency.owner = owner;
        self.read.check().map_err(GraphError::from)?;
        self.dependencies.insert(key, dependency.clone());
        Ok(dependency)
    }

    /// What holds the scoped review at `path`, which a `Held` dependency names.
    fn held_evidence(
        &mut self,
        root: &Path,
        path: &str,
    ) -> Result<BTreeSet<EvidenceHold>, GraphError> {
        let owner = lk_vault::find_page_owner(root, Path::new(path)).map_err(error)?;
        let owner = owner.as_ref().map(|owner| page_address(owner));
        self.load_report(owner.as_deref().unwrap_or(path))?
            .map(|report| report.held_evidence)
            .ok_or_else(|| error(format!("held review has no report: {path}")))
    }

    /// The subjects, by owner address, that a held review declares, with what holds each.
    fn held_subjects(
        &mut self,
        root: &Path,
    ) -> Result<BTreeMap<String, BTreeSet<EvidenceHold>>, GraphError> {
        let mut held = BTreeMap::<String, BTreeSet<EvidenceHold>>::new();
        let mut reviews = BTreeMap::<String, BTreeSet<EvidenceHold>>::new();
        for (subject, paths) in self.by_subject.clone() {
            for path in paths {
                self.read.check().map_err(GraphError::from)?;
                let holds = match reviews.get(&path) {
                    Some(holds) => holds.clone(),
                    None => {
                        let owner =
                            lk_vault::find_page_owner(root, Path::new(&path)).map_err(error)?;
                        let owner = owner.as_ref().map(|owner| page_address(owner));
                        let holds = self
                            .load_report(owner.as_deref().unwrap_or(&path))?
                            .filter(|report| {
                                report.effective_state == lk_vault::ReviewEffectiveState::Held
                            })
                            .map(|report| report.held_evidence)
                            .unwrap_or_default();
                        reviews.insert(path, holds.clone());
                        holds
                    }
                };
                if !holds.is_empty() {
                    held.entry(subject.clone()).or_default().extend(holds);
                }
            }
        }
        Ok(held)
    }

    fn load_report(&mut self, owner: &str) -> Result<Option<lk_vault::ReviewReport>, GraphError> {
        match &mut self.reports {
            ReviewReports::Evaluated(reports) => Ok(reports.get(owner).cloned()),
            ReviewReports::Scoped { inventory, paths } => match paths.get(owner) {
                Some(path) => inventory
                    .load_report_controlled(path, &self.read)
                    .map_err(GraphError::from),
                None => Ok(None),
            },
        }
    }

    fn card_dependencies(
        &mut self,
        root: &Path,
        owner: &str,
    ) -> Result<Vec<AuditReviewDependency>, GraphError> {
        let paths = match &mut self.reports {
            ReviewReports::Scoped { inventory, .. } => inventory
                .evidence_review_paths_controlled(owner, &self.read)
                .map_err(GraphError::from)?,
            ReviewReports::Evaluated(_) => {
                return Err(error(
                    "audit card capture requires a fresh review inventory",
                ));
            }
        };
        let mut dependencies = Vec::new();
        for path in paths {
            self.read.check().map_err(GraphError::from)?;
            if let Some(dependency) = self.card_dependencies.get(&path) {
                dependencies.push(dependency.clone());
                continue;
            }
            let owner = lk_vault::find_page_owner(root, Path::new(&path)).map_err(error)?;
            self.read.check().map_err(GraphError::from)?;
            let owner = owner.as_ref().map(|owner| page_address(owner));
            let report = self.load_report(owner.as_deref().unwrap_or(&path))?;
            let mut dependency = capture_review_dependency(
                root,
                &path,
                report.as_ref(),
                ReviewDependencyScope::Card,
                &self.read,
            )?;
            dependency.owner = owner;
            self.card_dependencies.insert(path, dependency.clone());
            dependencies.push(dependency);
        }
        self.read.check().map_err(GraphError::from)?;
        Ok(dependencies)
    }
}

/// Capture review scopes for already selected, revision-guarded pages without a graph scan.
/// Shared reviews and their evidence are loaded once per distinct scope validity.
pub fn review_dependencies(
    root: &Path,
    dirs: &VaultDirs,
    pages: &BTreeMap<String, lk_vault::VaultPage>,
) -> Result<BTreeMap<String, Vec<AuditReviewDependency>>, GraphError> {
    review_dependencies_controlled(root, dirs, pages, &lk_vault::ReadControl::default())
}

pub fn review_dependencies_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &BTreeMap<String, lk_vault::VaultPage>,
    read: &lk_vault::ReadControl,
) -> Result<BTreeMap<String, Vec<AuditReviewDependency>>, GraphError> {
    let mut inventory =
        lk_vault::ReviewInventory::load_controlled(root, dirs, read).map_err(GraphError::from)?;
    review_dependencies_with_inventory(root, pages, &mut inventory, read)
}

pub fn review_dependencies_with_inventory(
    root: &Path,
    pages: &BTreeMap<String, lk_vault::VaultPage>,
    inventory: &mut lk_vault::ReviewInventory,
    read: &lk_vault::ReadControl,
) -> Result<BTreeMap<String, Vec<AuditReviewDependency>>, GraphError> {
    read.check().map_err(GraphError::from)?;
    let (_, receipts) = load_controlled(root, read)?;
    let mut index = ReviewDependencyIndex::from_inventory(root, inventory, read)?;
    scoped_review_dependencies(root, pages, &mut index, &receipts)
}

/// A concept as read by the synthesis review sweep.
pub struct SynthesisReviewSubject<'a> {
    pub raw: &'a str,
    pub has_publication_record: bool,
}

/// Concepts' review dependencies as their synthesis captures read them.
#[derive(Default)]
pub struct SynthesisReviewScope {
    pub dependencies: BTreeMap<String, Vec<AuditReviewDependency>>,
    /// Open review owners recorded by a follow-up against the concept's current file revision.
    pub follow_up_reviews: BTreeMap<String, BTreeSet<String>>,
    /// Among them, those that follow-up named as left open by the text it read.
    pub left_open_reviews: BTreeMap<String, BTreeSet<String>>,
    /// Concepts whose own audit records cannot be read, with the reason; their synthesis is
    /// held until the records are repaired.
    pub held: BTreeMap<String, String>,
}

/// The review dependencies of the concepts eligible for a review sweep, using the same
/// per-concept audit records as a synthesis capture.
pub fn synthesis_review_dependencies_controlled(
    root: &Path,
    dirs: &VaultDirs,
    scanned: &[ScannedPage],
    subjects: &BTreeMap<String, SynthesisReviewSubject<'_>>,
    read: &lk_vault::ReadControl,
) -> Result<SynthesisReviewScope, GraphError> {
    if subjects.is_empty() {
        return Ok(SynthesisReviewScope::default());
    }
    let concepts = subjects.keys().cloned().collect::<Vec<_>>();
    let (receipts, held) = load_synthesis_receipts(root, scanned, &concepts, read)?;
    let mut scope = SynthesisReviewScope {
        held,
        ..SynthesisReviewScope::default()
    };
    let eligible = subjects
        .iter()
        .filter_map(|(path, subject)| {
            if scope.held.contains_key(path) {
                return None;
            }
            let follow_up = receipts.entries.get(path).filter(|receipt| {
                receipt.disposition == AuditDisposition::FollowUp
                    && receipt.path == *path
                    && receipt.file_revision == file_revision(subject.raw)
            });
            (subject.has_publication_record || follow_up.is_some())
                .then_some((path, subject, follow_up))
        })
        .collect::<Vec<_>>();
    if eligible.is_empty() {
        return Ok(scope);
    }
    let mut inventory =
        lk_vault::ReviewInventory::load_controlled(root, dirs, read).map_err(GraphError::from)?;
    let mut index = ReviewDependencyIndex::from_inventory(root, &mut inventory, read)?;
    for (path, subject, follow_up) in eligible {
        read.check().map_err(GraphError::from)?;
        let Ok(page) = lk_vault::parse_page(subject.raw) else {
            continue;
        };
        let reviews = scoped_reviews(root, Path::new(path), &page, &mut index, &receipts)?;
        if let Some(receipt) = follow_up {
            let open_owners = |listed: &[String]| {
                reviews
                    .iter()
                    .filter(|review| {
                        review.state == AuditReviewState::Open && listed.contains(&review.path)
                    })
                    .filter_map(|review| review.owner.clone())
                    .collect()
            };
            scope
                .follow_up_reviews
                .insert(path.clone(), open_owners(&receipt.reviews));
            scope
                .left_open_reviews
                .insert(path.clone(), open_owners(&receipt.review_refs));
        }
        scope.dependencies.insert(path.clone(), reviews);
    }
    Ok(scope)
}

/// Reuse freshly read reports within one capture, retaining current review/evidence guards.
pub fn review_dependencies_with_reports(
    root: &Path,
    pages: &BTreeMap<String, lk_vault::VaultPage>,
    reports: Vec<lk_vault::ReviewReport>,
) -> Result<BTreeMap<String, Vec<AuditReviewDependency>>, GraphError> {
    let (_, receipts) = load(root)?;
    let mut index =
        ReviewDependencyIndex::from_reports(root, reports, &lk_vault::ReadControl::default())?;
    scoped_review_dependencies(root, pages, &mut index, &receipts)
}

fn scoped_review_dependencies(
    root: &Path,
    pages: &BTreeMap<String, lk_vault::VaultPage>,
    index: &mut ReviewDependencyIndex<'_>,
    receipts: &Receipts,
) -> Result<BTreeMap<String, Vec<AuditReviewDependency>>, GraphError> {
    pages
        .iter()
        .map(|(path, page)| {
            scoped_reviews(root, Path::new(path), page, index, receipts)
                .map(|reviews| (path.clone(), reviews))
        })
        .collect()
}

/// Retain explicit subjects even when another review metadata field is invalid.
/// Unreadable prose and malformed subjects cannot establish a semantic association.
fn review_subjects(
    root: &Path,
    reviews: &[lk_vault::ReviewReport],
    read: &lk_vault::ReadControl,
) -> Result<BTreeMap<String, Vec<String>>, GraphError> {
    let mut subjects = BTreeMap::new();
    for review in reviews {
        read.check().map_err(GraphError::from)?;
        let owners = review
            .subjects()
            .iter()
            .filter(|path| exact_page_address(path))
            .map(|path| {
                read.check().map_err(GraphError::from)?;
                let owner = lk_vault::find_page_owner(root, Path::new(path));
                read.check().map_err(GraphError::from)?;
                match owner {
                    Ok(owner) => Ok(owner.map(|owner| page_address(&owner))),
                    Err(_) if review.effective_state == lk_vault::ReviewEffectiveState::Invalid => {
                        Ok(None)
                    }
                    Err(failure) => Err(error(failure)),
                }
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();
        subjects.insert(review.path.clone(), owners);
    }
    Ok(subjects)
}

fn scoped_reviews(
    root: &Path,
    subject: &Path,
    page: &lk_vault::VaultPage,
    index: &mut ReviewDependencyIndex<'_>,
    receipts: &Receipts,
) -> Result<Vec<AuditReviewDependency>, GraphError> {
    index.read.check().map_err(GraphError::from)?;
    let subject = page_address(subject);
    let owner =
        page_address(&lk_vault::resolve_page_owner(root, Path::new(&subject)).map_err(error)?);
    let mut paths = index.by_subject.get(&owner).cloned().unwrap_or_default();
    // Preserve dependencies recorded by earlier assessments, including now missing reviews.
    if let Some(receipt) = receipts.entries.get(&subject) {
        paths.extend(receipt.reviews.iter().cloned());
    }
    let mut result = Vec::new();
    if let Some(pointer) = page.frontmatter.get("knowledge_review") {
        if let Some(path) = pointer.as_str().filter(|path| exact_page_address(path)) {
            paths.insert(path.into());
        } else {
            result.push(AuditReviewDependency {
                path: pointer.as_str().unwrap_or("").into(),
                owner: None,
                file_revision: None,
                source_revision: None,
                state: AuditReviewState::Invalid,
                errors: vec![
                    "knowledge_review must be an exact vault-relative Markdown address".into(),
                ],
                evidence: Vec::new(),
                unedited_publisher: None,
            });
        }
    }
    for path in paths {
        index.read.check().map_err(GraphError::from)?;
        result.push(index.dependency(root, &subject, &path)?);
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}

/// Refuses a review an assessment of `subject` publishes that rests on anything but what that
/// assessment read (`read_pages`, as `AuditCandidate::read_pages` gives them, under any spelling of
/// their files): a non-concept page, an RSS event among the subject's `citations`, or the page of
/// a concept subject citing nothing. Such a concept has no source to cite, so its review may also
/// rest on the concept itself, pinning its revision: an edit makes the review need reassessment,
/// and a source it gains makes its audit due again.
pub fn check_review_evidence(
    root: &Path,
    read_pages: &BTreeSet<&str>,
    subject: (&str, AuditSubjectKind),
    citations: &[Citation],
    dirs: &VaultDirs,
    review: &AuditReviewDependency,
) -> Result<(), GraphError> {
    // A page read under one spelling is read under every spelling of its file, and a concept
    // under none. The concept judged is known by its owner, so no spelling of its file passes
    // as another page.
    let owner = |path: &str| lk_vault::resolve_page_owner(root, Path::new(path)).ok();
    let read_owners = read_pages
        .iter()
        .filter_map(|path| owner(path))
        .collect::<BTreeSet<_>>();
    let concept_page = (subject.1 == AuditSubjectKind::Concept)
        .then(|| owner(subject.0))
        .flatten();
    for evidence in &review.evidence {
        let cited = &evidence.recorded;
        let read = if cited.rss_event.is_some() {
            citations.contains(cited)
        } else if concept_page.is_some() && owner(&cited.path) == concept_page {
            citations.is_empty()
        } else if is_concept_evidence(root, dirs, &cited.path) {
            false
        } else {
            read_pages.contains(cited.path.as_str())
                || owner(&cited.path).is_some_and(|owner| read_owners.contains(&owner))
        };
        if !read {
            return Err(AuditAssessmentError::ReviewEvidenceUnread {
                review: review.path.clone(),
                evidence: cited.path.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// Plans publishing the reviews a recording carries beside the steps of `around`, its journal
/// (`lk_vault::plan_review_publications`); a review that cannot publish as it is refuses the
/// recording as `AuditAssessmentError::ReviewRefused`.
pub fn plan_review_publications(
    root: &Path,
    dirs: &VaultDirs,
    reviews: &[lk_vault::ReviewPublication],
    around: &MutationPlan,
) -> Result<(MutationPlan, Vec<String>), GraphError> {
    lk_vault::plan_review_publications(root, dirs, reviews, around).map_err(|failure| match failure
    {
        lk_vault::VaultError::ReviewRefused(reason) => {
            AuditAssessmentError::ReviewRefused { reason }.into()
        }
        failure => GraphError::from(failure),
    })
}

/// Checks the reviews a recording publishes: each is a valid open review naming only subjects
/// whose follow-up the recording records (`follow_ups`, by address), so no review lands on a
/// subject that was not judged with it.
pub fn validate_review_publications(
    root: &Path,
    dirs: &VaultDirs,
    follow_ups: &[&str],
    reviews: &[lk_vault::ReviewPublication],
    read: &lk_vault::ReadControl,
) -> Result<(), GraphError> {
    let follow_ups = follow_ups
        .iter()
        .map(|path| {
            lk_vault::resolve_page_owner(root, Path::new(path))
                .map(|owner| page_address(&owner))
                .map_err(error)
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    for review in reviews {
        read.check().map_err(GraphError::from)?;
        let report =
            lk_vault::evaluate_review_publication(root, dirs, &review.path, &review.content, read)?
                .filter(|report| report.effective_state == lk_vault::ReviewEffectiveState::Open)
                .ok_or_else(|| AuditAssessmentError::ReviewNotOpen {
                    review: review.path.clone(),
                })?;
        if report.subjects().is_empty() {
            return Err(AuditAssessmentError::ReviewNamesNoSubject {
                review: review.path.clone(),
            }
            .into());
        }
        for subject in report.subjects() {
            let owner = if exact_page_address(subject) {
                lk_vault::find_page_owner(root, Path::new(subject))
                    .map_err(error)?
                    .map(|owner| page_address(&owner))
            } else {
                None
            };
            if !owner.is_some_and(|owner| follow_ups.contains(&owner)) {
                return Err(AuditAssessmentError::ReviewSubjectNotFollowedUp {
                    review: review.path.clone(),
                    subject: subject.clone(),
                }
                .into());
            }
        }
    }
    Ok(())
}

/// The dependencies the reviews `reviews` give `assessment`'s subject once published, by their
/// index in `reviews`: one for each that names the subject, read from its content at its address
/// as a capture reads it.
pub fn published_review_dependencies(
    root: &Path,
    dirs: &VaultDirs,
    assessment: &AuditAssessment,
    reviews: &[lk_vault::ReviewPublication],
    read: &lk_vault::ReadControl,
) -> Result<Vec<(usize, AuditReviewDependency)>, GraphError> {
    let mut dependencies = Vec::new();
    for (index, review) in reviews.iter().enumerate() {
        if let Some(dependency) = published_review_dependency(
            root,
            dirs,
            &assessment.path,
            &review.path,
            &review.content,
            read,
        )? {
            dependencies.push((index, dependency));
        }
    }
    Ok(dependencies)
}

/// The dependency the review page `content` gives the subject at `subject` once published at
/// `path`, or none when it does not name that subject.
fn published_review_dependency(
    root: &Path,
    dirs: &VaultDirs,
    subject: &str,
    path: &str,
    content: &str,
    read: &lk_vault::ReadControl,
) -> Result<Option<AuditReviewDependency>, GraphError> {
    read.check().map_err(GraphError::from)?;
    let subject =
        page_address(&lk_vault::resolve_page_owner(root, Path::new(subject)).map_err(error)?);
    let Some(report) = lk_vault::evaluate_review_publication(root, dirs, path, content, read)?
    else {
        return Ok(None);
    };
    let subjects = review_subjects(root, std::slice::from_ref(&report), read)?
        .remove(&report.path)
        .unwrap_or_default();
    if !subjects.contains(&subject) {
        return Ok(None);
    }
    review_dependency_from(
        root,
        path,
        content,
        page_input(path, content),
        Some(&report),
        ReviewDependencyScope::Subject {
            subject: &subject,
            subjects: Some(&subjects),
        },
        read,
    )
    .map(Some)
}

enum ReviewDependencyScope<'a> {
    Subject {
        subject: &'a str,
        subjects: Option<&'a Vec<String>>,
    },
    Card,
}

fn capture_review_dependency(
    root: &Path,
    path: &str,
    report: Option<&lk_vault::ReviewReport>,
    scope: ReviewDependencyScope<'_>,
    read: &lk_vault::ReadControl,
) -> Result<AuditReviewDependency, GraphError> {
    read.check().map_err(GraphError::from)?;
    let mut result = AuditReviewDependency {
        path: path.into(),
        owner: None,
        file_revision: None,
        source_revision: None,
        state: AuditReviewState::Invalid,
        errors: Vec::new(),
        evidence: Vec::new(),
        unedited_publisher: None,
    };
    if !exact_page_address(path) {
        result
            .errors
            .push("review dependency is not an exact Markdown address".into());
        return Ok(result);
    }
    let (raw, document) = match load_page_input_controlled(root, path, read) {
        Ok(Some(input)) => input,
        Ok(None) => {
            result.state = AuditReviewState::Missing;
            result.errors.push("scoped review is missing".into());
            return Ok(result);
        }
        Err(GraphError::Cancelled) => return Err(GraphError::Cancelled),
        Err(failure) => {
            result.errors.push(failure.to_string());
            return Ok(result);
        }
    };
    review_dependency_from(root, path, &raw, document, report, scope, read)
}

/// The dependency on the review page `raw` at `path`, whose `report` lk-vault evaluated from the
/// same bytes.
fn review_dependency_from(
    root: &Path,
    path: &str,
    raw: &str,
    document: AuditPageInput,
    report: Option<&lk_vault::ReviewReport>,
    scope: ReviewDependencyScope<'_>,
    read: &lk_vault::ReadControl,
) -> Result<AuditReviewDependency, GraphError> {
    let mut result = AuditReviewDependency {
        path: path.into(),
        owner: None,
        file_revision: None,
        source_revision: None,
        state: AuditReviewState::Invalid,
        errors: Vec::new(),
        evidence: Vec::new(),
        unedited_publisher: None,
    };
    result.file_revision = Some(document.file_revision);
    result.source_revision = document.source_revision;
    let Some(report) = report else {
        result
            .errors
            .push("scoped path is not a knowledge review".into());
        return Ok(result);
    };
    result.errors = report.errors.clone();
    result.unedited_publisher = report.unedited_publisher();
    result.state = match report.effective_state {
        lk_vault::ReviewEffectiveState::Open => AuditReviewState::Open,
        lk_vault::ReviewEffectiveState::Resolved => AuditReviewState::Resolved,
        lk_vault::ReviewEffectiveState::NeedsReassessment => AuditReviewState::NeedsReassessment,
        lk_vault::ReviewEffectiveState::Held => AuditReviewState::Held,
        lk_vault::ReviewEffectiveState::Invalid => AuditReviewState::Invalid,
    };
    if let ReviewDependencyScope::Subject { subject, subjects } = scope
        && !subjects.is_some_and(|subjects| subjects.iter().any(|declared| declared == subject))
    {
        result.state = AuditReviewState::Invalid;
        result
            .errors
            .push("scoped review does not declare this audit subject".into());
    }
    let Some(metadata) = &report.review else {
        return Ok(result);
    };
    let current_metadata = lk_vault::parse_page(raw)
        .ok()
        .and_then(|page| page.frontmatter.get("review").cloned())
        .and_then(|value| serde_json::from_value::<lk_vault::KnowledgeReview>(value).ok());
    if current_metadata
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(error)?
        != Some(serde_json::to_value(metadata).map_err(error)?)
    {
        return Err(GraphError::AuditInputChanged(path.to_owned()));
    }
    for citation in &metadata.evidence {
        read.check().map_err(GraphError::from)?;
        let mut origin = None;
        let current = if exact_page_address(&citation.path) {
            match load_page_input_controlled(root, &citation.path, read) {
                Ok(input) => input.map(|(raw, input)| {
                    origin = Some(raw);
                    input
                }),
                Err(GraphError::Cancelled) => return Err(GraphError::Cancelled),
                Err(failure) => {
                    result.state = AuditReviewState::Invalid;
                    result.errors.push(failure.to_string());
                    None
                }
            }
        } else {
            None
        };
        // An RSS citation pins an immutable event payload its origin page binds; the review
        // report owns whether that binding holds, and the retained payload is the evidence
        // itself, supplied whatever the origin's state.
        let rss = citation.rss_event.is_some();
        let current_supplies_recorded = current.as_ref().is_some_and(|page| {
            if rss {
                !report.changed_evidence.contains(&citation.path)
            } else {
                page.source_revision.as_deref() == Some(&citation.revision)
            }
        });
        let archived = if rss {
            match lk_vault::load_retained_rss_payload_controlled(root, citation, read) {
                Ok(payload) => Some(page_input(
                    &lk_core::rss_original::event_payload_path(&citation.revision),
                    &payload,
                )),
                Err(lk_vault::VaultError::Cancelled) => return Err(GraphError::Cancelled),
                // A lost payload is the report's hold to name, not this dependency's failure.
                Err(lk_vault::VaultError::RetainedCaptureChanged(_)) => None,
                Err(failure) => {
                    result.state = AuditReviewState::Invalid;
                    result.errors.push(failure.to_string());
                    None
                }
            }
        } else if current_supplies_recorded {
            None
        } else {
            match lk_vault::load_archived_evidence_controlled(root, &citation.revision, read) {
                Ok(Some(page)) => {
                    let address =
                        lk_vault::evidence_archive_path(&citation.revision).map_err(error)?;
                    Some(page_input(
                        &page_address(&address),
                        page.original
                            .as_deref()
                            .expect("parsed archive retains exact bytes"),
                    ))
                }
                Ok(None) => None,
                Err(lk_vault::VaultError::Cancelled) => return Err(GraphError::Cancelled),
                Err(failure) => {
                    result.state = AuditReviewState::Invalid;
                    result.errors.push(failure.to_string());
                    None
                }
            }
        };
        // A held or invalid report is not relied on, so its evidence is not judged against it.
        let judged = !matches!(
            report.effective_state,
            lk_vault::ReviewEffectiveState::Invalid | lk_vault::ReviewEffectiveState::Held
        );
        if judged && rss {
            // The report names evidence by path, so a binding it judged held must still hold
            // in the origin bytes this capture guards; another event of the origin may be the
            // changed one.
            let unbound = match &origin {
                Some(raw) => lk_vault::find_rss_evidence_binding(
                    root,
                    &metadata.subjects,
                    citation,
                    raw,
                    read,
                )
                .map_err(GraphError::from)?
                .is_none(),
                None => false,
            };
            if current.is_none() != report.missing_evidence.contains(&citation.path)
                || (unbound && !report.changed_evidence.contains(&citation.path))
            {
                return Err(error(format!(
                    "review evidence changed during audit planning: {}",
                    citation.path
                )));
            }
        } else if judged {
            let changed = current
                .as_ref()
                .is_some_and(|page| page.source_revision.as_deref() != Some(&citation.revision));
            if changed != report.changed_evidence.contains(&citation.path)
                || current.is_none() != report.missing_evidence.contains(&citation.path)
                || (!current_supplies_recorded
                    && archived.is_some() != report.archived_evidence.contains(&citation.path))
            {
                return Err(error(format!(
                    "review evidence changed during audit planning: {}",
                    citation.path
                )));
            }
        }
        result.evidence.push(AuditReviewEvidence {
            recorded: citation.clone(),
            current,
            archived,
        });
    }
    result.evidence.sort_by(|a, b| a.recorded.cmp(&b.recorded));
    Ok(result)
}

const SUBJECT_KINDS: [AuditSubjectKind; 2] =
    [AuditSubjectKind::Concept, AuditSubjectKind::Document];

/// Whether `path` names a concept page under any spelling of its file: by its address, or by the
/// owner it resolves to inside the concepts collection. An audit's review rests on one only when it
/// is the page of a concept subject citing nothing (`check_review_evidence`).
pub fn is_concept_evidence(root: &Path, dirs: &VaultDirs, path: &str) -> bool {
    let owner = |path: &str| lk_vault::resolve_page_owner(root, Path::new(path)).ok();
    is_address_of(Path::new(path), dirs, AuditSubjectKind::Concept)
        || owner(path)
            .zip(owner(&lk_core::vault_path::address(
                &lk_core::vault_path::concepts_dir(dirs),
            )))
            .is_some_and(|(owner, concepts)| owner.starts_with(concepts))
}

/// Whether a page at this address could declare the kind, before its `type` is known.
fn is_address_of(path: &Path, dirs: &VaultDirs, kind: AuditSubjectKind) -> bool {
    match kind {
        AuditSubjectKind::Concept => lk_core::vault_path::is_concept_page(path, dirs),
        AuditSubjectKind::Document => {
            path.extension().is_some_and(|extension| extension == "md")
                && lk_core::vault_path::is_under(
                    &lk_core::vault_path::path_slug(path),
                    &lk_core::vault_path::documents_dir(dirs),
                )
        }
    }
}

fn is_subject_address(path: &Path, dirs: &VaultDirs) -> bool {
    SUBJECT_KINDS
        .into_iter()
        .any(|kind| is_address_of(path, dirs, kind))
}

/// The subjects one evaluation derives inputs for.
enum Scope<'a> {
    /// Every subject of the automatic kinds, plus exact addresses of any kind that the
    /// operation names. Coverage counts the automatic kinds only.
    Corpus {
        kinds: &'a BTreeSet<AuditSubjectKind>,
        min_sources: usize,
        named: BTreeSet<&'a str>,
    },
    /// Exact addresses of any kind.
    Selection(BTreeSet<&'a str>),
}

impl<'a> Scope<'a> {
    fn corpus(corpus: AuditCorpus<'a>) -> Self {
        Self::Corpus {
            kinds: corpus.kinds,
            min_sources: corpus.min_sources,
            named: BTreeSet::new(),
        }
    }

    /// Whether coverage requires this subject: a concept needs `min_sources` distinct
    /// citing pages; documents and exact selections are always required.
    fn requires(&self, kind: AuditSubjectKind, evidence_pages: usize) -> bool {
        match self {
            Self::Corpus { min_sources, .. } => {
                kind != AuditSubjectKind::Concept || evidence_pages >= *min_sources
            }
            Self::Selection(_) => true,
        }
    }

    fn min_sources(&self) -> usize {
        match self {
            Self::Corpus { min_sources, .. } => *min_sources,
            Self::Selection(_) => 0,
        }
    }

    fn contains(&self, path: &Path, kind: AuditSubjectKind) -> bool {
        match self {
            Self::Corpus { kinds, named, .. } => {
                kinds.contains(&kind) || named.contains(page_address(path).as_str())
            }
            Self::Selection(paths) => paths.contains(page_address(path).as_str()),
        }
    }

    /// An unreadable page cannot declare its kind, so its address decides.
    fn may_contain(&self, path: &Path, dirs: &VaultDirs) -> bool {
        SUBJECT_KINDS
            .into_iter()
            .any(|kind| is_address_of(path, dirs, kind) && self.contains(path, kind))
    }

    fn coverage_scope(&self) -> AuditCoverageScope {
        match self {
            Self::Corpus { .. } => AuditCoverageScope::Corpus,
            Self::Selection(_) => AuditCoverageScope::Selection,
        }
    }

    fn counts_kind(&self, kind: AuditSubjectKind) -> bool {
        match self {
            Self::Corpus { kinds, .. } => kinds.contains(&kind),
            Self::Selection(_) => true,
        }
    }

    /// Receipt standing per counted kind; named subjects of other kinds are not coverage.
    fn counts<'c>(
        &self,
        candidates: impl IntoIterator<Item = &'c AuditCandidate>,
    ) -> BTreeMap<AuditSubjectKind, AuditCounts> {
        let mut counts = SUBJECT_KINDS
            .into_iter()
            .filter(|kind| self.counts_kind(*kind))
            .map(|kind| (kind, AuditCounts::default()))
            .collect::<BTreeMap<_, _>>();
        for candidate in candidates {
            if !self.requires(candidate.kind, candidate.priority.evidence_pages) {
                continue;
            }
            if let Some(count) = counts.get_mut(&candidate.kind) {
                count.add(candidate);
            }
        }
        counts
    }

    /// Receipt standing of counted concepts that coverage does not require.
    fn below_min_sources<'c>(
        &self,
        candidates: impl IntoIterator<Item = &'c AuditCandidate>,
    ) -> AuditCounts {
        let mut below = AuditCounts::default();
        for candidate in candidates {
            if self.counts_kind(candidate.kind)
                && !self.requires(candidate.kind, candidate.priority.evidence_pages)
            {
                below.add(candidate);
            }
        }
        below
    }

    /// Subjects of the kinds this scope leaves out of automatic plans and coverage.
    fn excluded(
        &self,
        kinds: &BTreeMap<PathBuf, AuditSubjectKind>,
    ) -> BTreeMap<AuditSubjectKind, usize> {
        let mut excluded = SUBJECT_KINDS
            .into_iter()
            .filter(|kind| !self.counts_kind(*kind))
            .map(|kind| (kind, 0))
            .collect::<BTreeMap<_, _>>();
        for kind in kinds.values() {
            if let Some(count) = excluded.get_mut(kind) {
                *count += 1;
            }
        }
        excluded
    }
}

fn require_readable_subjects(
    pages: &[ScannedPage],
    dirs: &VaultDirs,
    scope: &Scope<'_>,
) -> Result<(), GraphError> {
    for page in pages
        .iter()
        .filter(|page| scope.may_contain(&page.path, dirs))
    {
        page.require_readable()?;
    }
    Ok(())
}

fn subject_kinds(pages: &[ScannedPage], dirs: &VaultDirs) -> BTreeMap<PathBuf, AuditSubjectKind> {
    let documents = lk_core::vault_path::documents_dir(dirs);
    pages
        .iter()
        .filter_map(|page| {
            let kind = if lk_core::vault_path::is_concept_page(&page.path, dirs)
                && page.format.as_deref() == Some("concept")
            {
                AuditSubjectKind::Concept
            } else if page.format.as_deref() == Some("document")
                && page
                    .path
                    .extension()
                    .is_some_and(|extension| extension == "md")
                && lk_core::vault_path::is_under(
                    &lk_core::vault_path::path_slug(&page.path),
                    &documents,
                )
            {
                AuditSubjectKind::Document
            } else {
                return None;
            };
            Some((page.path.clone(), kind))
        })
        .collect()
}

/// Discovery matches a synthesis reads per query besides its identity matches. A fixed
/// semantic policy, so every run and profile reconstructs the same read scope for a result.
pub const SYNTHESIS_CANDIDATES_PER_QUERY: usize = 50;

/// Discovery matches an audit screens per query besides its identity matches, in search order.
/// A fixed policy like `SYNTHESIS_CANDIDATES_PER_QUERY`, so the screened inventory and the
/// receipt's stated scope do not depend on the execution profile.
pub const AUDIT_CANDIDATES_PER_QUERY: usize = 10;
/// `AUDIT_CANDIDATES_PER_QUERY` as the card capture's ranked roster.
const AUDIT_ROSTER: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(AUDIT_CANDIDATES_PER_QUERY).unwrap();

/// Screened discovery owners an audit reads in full, in roster order; the other selected
/// owners are shown as metadata cards. Mandatory citations and direct links are always read.
pub const AUDIT_CONTEXT_PAGES: usize = 4;

/// A ranked discovery roster by verified owner, formed as `lk_vault`'s `Ranked` capture recipe
/// forms its candidates, so that audit planning, packet capture and screening publication see
/// each owner as the same row: in each query an owner ranks at its best-ranked spelling, and
/// the query keeps every owner it names by identity and its first `per_query` others. A
/// rostered owner carries every query any of its spellings matched, rostered there or not, and
/// is read through its preferred spelling among all of them
/// (`lk_vault::DiscoveryCandidate::preferred_path`: its own address when a query matched it).
struct RankedRoster {
    /// Each query's rostered owners in search order, with whether the query names the owner.
    queries: Vec<(lk_vault::DiscoveryQuery, Vec<(PathBuf, bool)>)>,
    owners: BTreeMap<PathBuf, RosteredOwner>,
}

struct RosteredOwner {
    citation: Citation,
    queries: BTreeSet<lk_vault::DiscoveryQuery>,
}

impl RankedRoster {
    /// Each query's roster as ranked matches through each owner's preferred spelling.
    fn ranked(&self) -> Vec<(lk_vault::DiscoveryQuery, Vec<lk_vault::RankedMatch>)> {
        self.queries
            .iter()
            .map(|(query, roster)| {
                let roster = roster
                    .iter()
                    .map(|(owner, identity)| lk_vault::RankedMatch {
                        citation: self.owners[owner].citation.clone(),
                        identity: *identity,
                    })
                    .collect();
                (query.clone(), roster)
            })
            .collect()
    }

    /// The rostered owners' preferred spellings in roster order, each once.
    fn ordered(&self) -> Vec<Citation> {
        let mut seen = BTreeSet::new();
        self.queries
            .iter()
            .flat_map(|(_, roster)| roster)
            .filter(|(owner, _)| seen.insert(owner))
            .map(|(owner, _)| self.owners[owner].citation.clone())
            .collect()
    }
}

/// Verified owners shared by the subjects that read discovery or linked context in this
/// traversal. A held recipe leaves its matches unresolved unless another input needs them.
struct DiscoveryOwners<'a> {
    discovered: &'a lk_vault::DiscoveryQueryMatches,
    resolved_queries: BTreeSet<&'a lk_vault::DiscoveryQuery>,
    by_path: HashMap<Cow<'a, str>, PathBuf>,
    aliases: BTreeMap<PathBuf, Vec<Cow<'a, str>>>,
}

impl<'a> DiscoveryOwners<'a> {
    fn new(discovered: &'a lk_vault::DiscoveryQueryMatches) -> Self {
        Self {
            discovered,
            resolved_queries: BTreeSet::new(),
            by_path: HashMap::new(),
            aliases: BTreeMap::new(),
        }
    }

    fn resolve_queries(
        &mut self,
        root: &Path,
        queries: &[lk_vault::DiscoveryQuery],
        read: &lk_vault::ReadControl,
    ) -> Result<(), GraphError> {
        for query in queries {
            let (query, matches) = self
                .discovered
                .matches
                .get_key_value(query)
                .expect("discovery matched the recipe's queries");
            if self.resolved_queries.insert(query) {
                for citation in matches {
                    read.check().map_err(GraphError::from)?;
                    self.resolve_owner(root, Cow::Borrowed(&citation.path))?;
                }
            }
        }
        Ok(())
    }

    fn resolve_owner(&mut self, root: &Path, path: Cow<'a, str>) -> Result<&PathBuf, GraphError> {
        use std::collections::hash_map::Entry;

        match self.by_path.entry(path) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let path = entry.key();
                let owner =
                    lk_vault::resolve_page_owner(root, Path::new(path.as_ref())).map_err(error)?;
                if page_address(&owner) != path.as_ref() {
                    self.aliases
                        .entry(owner.clone())
                        .or_default()
                        .push(path.clone());
                }
                Ok(entry.insert(owner))
            }
        }
    }

    /// Every recipe query that matched this owner, and its preferred matching spelling.
    fn matching_owner(
        &self,
        owner: &Path,
        queries: &[lk_vault::DiscoveryQuery],
    ) -> Result<Option<RosteredOwner>, GraphError> {
        let address = page_address(owner);
        let aliases = self
            .aliases
            .get(owner)
            .into_iter()
            .flatten()
            .map(Cow::as_ref);
        let mut preferred: Option<&Citation> = None;
        let mut matched_queries = BTreeSet::new();
        for query in queries {
            let matches = &self.discovered.matches[query];
            let mut matched = false;
            for path in std::iter::once(address.as_str()).chain(aliases.clone()) {
                // Use each spelling only for the owner it reached during verification.
                if self.by_path.get(path).is_none_or(|actual| actual != owner) {
                    continue;
                }
                let start = matches.partition_point(|citation| citation.path.as_str() < path);
                for citation in matches[start..]
                    .iter()
                    .take_while(|citation| citation.path == path)
                {
                    matched = true;
                    if let Some(previous) = preferred {
                        if previous.revision != citation.revision {
                            return Err(error("audit discovery owner has conflicting revisions"));
                        }
                        if lk_vault::DiscoveryCandidate::preferred_path(
                            &address,
                            &previous.path,
                            &citation.path,
                        ) == previous.path
                        {
                            continue;
                        }
                    }
                    preferred = Some(citation);
                }
            }
            if matched {
                matched_queries.insert(query.clone());
            }
        }
        Ok(preferred.map(|citation| RosteredOwner {
            citation: citation.clone(),
            queries: matched_queries,
        }))
    }

    /// The subject and its own unedited synthesis publications take no roster place.
    fn ranked_roster(
        &self,
        subject: &Path,
        published: &BTreeSet<String>,
        queries: &[lk_vault::DiscoveryQuery],
        per_query: usize,
        read: &lk_vault::ReadControl,
    ) -> Result<RankedRoster, GraphError> {
        let ranked = self
            .discovered
            .ranked
            .as_ref()
            .expect("ranked discovery was requested");
        let excluded = |owner: &Path| {
            owner == subject || (!published.is_empty() && published.contains(&page_address(owner)))
        };
        let mut rostered = BTreeSet::new();
        let mut orders = Vec::with_capacity(queries.len());
        for query in queries {
            let mut places = per_query;
            let mut seen = BTreeSet::new();
            let mut order = Vec::new();
            for candidate in &ranked[query] {
                read.check().map_err(GraphError::from)?;
                // Identity precedes every other field in search order. Only those
                // matches may take a place after the non-identity bound is reached.
                if !candidate.identity && places == 0 {
                    break;
                }
                let owner = &self.by_path[candidate.citation.path.as_str()];
                if excluded(owner) || !seen.insert(owner) {
                    continue;
                }
                places -= usize::from(!candidate.identity);
                rostered.insert(owner);
                order.push((owner.clone(), candidate.identity));
            }
            orders.push((query.clone(), order));
        }
        let mut owners = BTreeMap::new();
        for owner in rostered {
            read.check().map_err(GraphError::from)?;
            let matched = self
                .matching_owner(owner, queries)?
                .expect("rostered owner matched");
            owners.insert(owner.clone(), matched);
        }
        // Even an unrostered owner must agree across the spellings its queries matched.
        for owner in self
            .aliases
            .keys()
            .filter(|owner| !owners.contains_key(*owner) && !excluded(owner))
        {
            read.check().map_err(GraphError::from)?;
            self.matching_owner(owner, queries)?;
        }
        Ok(RankedRoster {
            queries: orders,
            owners,
        })
    }
}

/// Who reads the inputs. Screening state belongs to the audit; a synthesis shares the
/// citations, direct links and discovery matches without loading or validating it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputUse {
    Audit,
    Synthesis,
}

#[cfg(test)]
fn inputs(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    receipts: &Receipts,
) -> Result<Vec<AuditCandidate>, GraphError> {
    Ok(inputs_controlled(
        root,
        dirs,
        pages,
        receipts,
        InputUse::Audit,
        &Scope::corpus(AuditCorpus {
            kinds: &BTreeSet::from(SUBJECT_KINDS),
            min_sources: 0,
        }),
        &lk_vault::ReadControl::default(),
    )?
    .candidates)
}

/// The inputs one evaluation derives, and the concepts in its scope whose evidence is held (by
/// subject address), which have no candidate.
struct ScopedInputs {
    candidates: Vec<AuditCandidate>,
    held: BTreeMap<String, BTreeSet<EvidenceHold>>,
}

impl ScopedInputs {
    /// Refuses a scope holding a subject whose evidence is held, as an exact selection must.
    fn require_derived(&self) -> Result<(), GraphError> {
        match self.held.first_key_value() {
            Some((subject, holds)) => Err(GraphError::EvidenceHeld {
                subject: subject.into(),
                holds: holds.clone(),
            }),
            None => Ok(()),
        }
    }

    /// The candidates of an exact selection, every subject of which must derive.
    fn into_selected(self) -> Result<Vec<AuditCandidate>, GraphError> {
        self.require_derived()?;
        Ok(self.candidates)
    }
}

fn inputs_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    receipts: &Receipts,
    input_use: InputUse,
    scope: &Scope<'_>,
    read: &lk_vault::ReadControl,
) -> Result<ScopedInputs, GraphError> {
    read.check().map_err(GraphError::from)?;
    let existence = crate::scan::VaultExistence::build_at(root, pages, dirs)?;
    let kinds = subject_kinds(pages, dirs);
    let concepts = kinds
        .iter()
        .filter(|(path, kind)| **kind == AuditSubjectKind::Concept && scope.contains(path, **kind))
        .map(|(path, _)| path.as_path())
        .collect::<BTreeSet<_>>();
    let evidence = crate::backlinks::concept_evidence_at(
        pages,
        root,
        dirs,
        &existence,
        crate::backlinks::ConceptScope::Only(&concepts),
        read,
    )?;
    let mut inputs = inputs_from_evidence(
        root,
        dirs,
        pages,
        receipts,
        input_use,
        scope,
        &existence,
        &evidence,
        read,
        lk_vault::discover_ranked_query_matches_controlled,
    )?;
    for (path, holds) in evidence.held {
        inputs
            .held
            .entry(page_address(&path))
            .or_default()
            .extend(holds);
    }
    Ok(inputs)
}

/// The subject at `path`, which the scan holds.
fn read_subject(
    root: &Path,
    path: &str,
    read: &lk_vault::ReadControl,
) -> Result<String, GraphError> {
    match lk_vault::page_path(root, Path::new(path))
        .map_err(lk_vault::VaultError::Io)
        .and_then(|full| read.read_to_string(&full))
    {
        Ok(raw) => Ok(raw),
        Err(lk_vault::VaultError::Io(failure))
            if failure.kind() == std::io::ErrorKind::NotFound =>
        {
            Err(GraphError::AuditSubjectRemoved(path.to_owned()))
        }
        Err(failure) => Err(failure.into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn inputs_from_evidence(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    receipts: &Receipts,
    input_use: InputUse,
    scope: &Scope<'_>,
    existence: &crate::scan::VaultExistence,
    evidence: &crate::backlinks::DerivedEvidence,
    read: &lk_vault::ReadControl,
    discover: impl FnOnce(
        &Path,
        &VaultDirs,
        &[lk_vault::DiscoveryQuery],
        &lk_vault::ReadControl,
    ) -> Result<lk_vault::DiscoveryQueryMatches, lk_vault::VaultError>,
) -> Result<ScopedInputs, GraphError> {
    let mut inventory =
        lk_vault::ReviewInventory::load_controlled(root, dirs, read).map_err(GraphError::from)?;
    require_readable_subjects(pages, dirs, scope)?;
    let mut review_index = ReviewDependencyIndex::from_inventory(root, &mut inventory, read)?;
    let kinds = subject_kinds(pages, dirs);
    let selected = |path: &Path| {
        kinds
            .get(path)
            .is_some_and(|kind| scope.contains(path, *kind))
            && !evidence.held.contains_key(path)
    };
    let by_id: BTreeMap<_, _> = pages.iter().map(|page| (page.id.as_str(), page)).collect();
    let by_path = pages
        .iter()
        .map(|page| (page.path.as_path(), page))
        .collect::<BTreeMap<_, _>>();
    let mut queries = Vec::new();
    for (path, plan) in &receipts.discovery {
        if !selected(Path::new(path))
            || by_path[Path::new(path)].revision.as_deref() != Some(&plan.subject_revision)
        {
            continue;
        }
        if plan.queries.is_empty() || plan.queries.len() > 16 {
            return Err(error("stored discovery requires 1..16 explicit queries"));
        }
        queries.extend(plan.queries.clone());
    }
    // Both readers bound discovery by a ranked roster, so both need the search order.
    let discovered = discover(root, dirs, &queries, read).map_err(GraphError::from)?;
    let mut discovery_owners = DiscoveryOwners::new(&discovered);
    let mut result = Vec::new();
    let mut held = BTreeMap::<String, BTreeSet<EvidenceHold>>::new();
    for page in pages.iter().filter(|page| selected(&page.path)) {
        let kind = kinds[&page.path];
        read.check().map_err(GraphError::from)?;
        let subject = page.path.to_string_lossy().into_owned();
        let raw = read_subject(root, &subject, read)?;
        let parsed = lk_vault::parse_page(&raw).map_err(error)?;
        let revision = source_revision(&parsed);
        if page.revision.as_deref() != Some(&revision) {
            return Err(GraphError::AuditSubjectInputChanged {
                input: subject.clone(),
                subject,
            });
        }
        let mut related_pages = Vec::new();
        for related in page
            .outgoing
            .iter()
            .filter_map(|link| existence.reached(link))
            .filter_map(|id| by_id.get(id))
        {
            if is_subject_address(&related.path, dirs) {
                related.require_readable()?;
            }
            let is_context = match kind {
                AuditSubjectKind::Concept => {
                    kinds.get(&related.path) == Some(&AuditSubjectKind::Concept)
                }
                AuditSubjectKind::Document => kinds.contains_key(&related.path),
            };
            if related.path != page.path && is_context {
                related_pages.push(Citation::at_revision(
                    &related.path,
                    related
                        .revision
                        .clone()
                        .ok_or_else(|| error("unreadable related subject context"))?,
                ));
            }
        }
        related_pages.sort();
        related_pages.dedup();
        let linked_pages = related_pages.clone();
        // A document is the subject being read, not evidence for itself. Its outgoing
        // links supply context only; concepts retain the shared backlink authority.
        let citations = match kind {
            AuditSubjectKind::Concept => evidence.citations[&page.path].clone(),
            AuditSubjectKind::Document => Vec::new(),
        };
        let scoped_reviews =
            scoped_reviews(root, &page.path, &parsed, &mut review_index, receipts)?;
        let review_holds = scoped_reviews
            .iter()
            .filter(|review| review.state == AuditReviewState::Held)
            .map(|review| review_index.held_evidence(root, &review.path))
            .collect::<Result<Vec<_>, _>>()?;
        if !review_holds.is_empty() {
            held.insert(
                page_address(&page.path),
                review_holds.into_iter().flatten().collect(),
            );
            continue;
        }
        let review_identity = scoped_reviews
            .iter()
            .map(AuditReviewDependency::identity)
            .collect::<Vec<_>>();
        let mut context_cards = Vec::new();
        let mut screened = None;
        let discovery = if let Some(plan) =
            receipts.current_discovery(&page_address(&page.path), &revision)
        {
            let subject_owner = lk_vault::resolve_page_owner(root, &page.path).map_err(error)?;
            discovery_owners.resolve_queries(root, &plan.queries, read)?;
            let (matches, ranked, selection) = match input_use {
                // A synthesis reads the complete matches through its ranked roster.
                InputUse::Synthesis => {
                    let roster = discovery_owners.ranked_roster(
                        &subject_owner,
                        &review_index
                            .unedited_synthesis_publications(&page_address(&subject_owner)),
                        &plan.queries,
                        SYNTHESIS_CANDIDATES_PER_QUERY,
                        read,
                    )?;
                    let address = page_address(&page.path);
                    let mut matches = plan
                        .queries
                        .iter()
                        .flat_map(|query| &discovered.matches[query])
                        .filter(|citation| citation.path != address)
                        .collect::<Vec<_>>();
                    matches.sort_unstable();
                    matches.dedup();
                    (
                        matches.into_iter().cloned().collect(),
                        Some(roster.ranked()),
                        None,
                    )
                }
                // An audit screens only its bounded roster, which already excludes the
                // subject's owner, in roster order.
                InputUse::Audit => {
                    let roster = discovery_owners.ranked_roster(
                        &subject_owner,
                        &BTreeSet::new(),
                        &plan.queries,
                        AUDIT_CANDIDATES_PER_QUERY,
                        read,
                    )?;
                    let mut matches = roster.ordered();
                    matches.sort();
                    screened = Some(matches.len());
                    let progress = selection::project(
                        root,
                        selection::SelectionInputs {
                            subject: &page_address(&page.path),
                            subject_revision: &revision,
                            roster: &roster,
                        },
                        &plan.selection,
                        &discovered,
                        &mut review_index,
                        read,
                    )?;
                    // Selected owners in roster order that the audit does not already read as
                    // a citation or direct link: the first `AUDIT_CONTEXT_PAGES` are read in
                    // full, the rest are cards.
                    let selected = progress.selected_owners()?;
                    let mut owner_of = |path: &str| {
                        discovery_owners
                            .resolve_owner(root, Cow::Owned(path.to_owned()))
                            .cloned()
                    };
                    let read_in_full = citations
                        .iter()
                        .chain(&related_pages)
                        .map(|citation| owner_of(&citation.path))
                        .collect::<Result<BTreeSet<_>, _>>()?;
                    let mut chosen = Vec::new();
                    for citation in &roster.ordered() {
                        let owner = owner_of(&citation.path)?;
                        if !read_in_full.contains(&owner)
                            && selected.contains(&page_address(&owner))
                        {
                            chosen.push(citation.clone());
                        }
                    }
                    let cards = chosen.split_off(chosen.len().min(AUDIT_CONTEXT_PAGES));
                    related_pages.extend(chosen);
                    context_cards = cards
                        .into_iter()
                        .map(|citation| {
                            let page = by_path.get(Path::new(&citation.path)).ok_or_else(|| {
                                error("audit discovery matched a page its scan did not read")
                            })?;
                            Ok(AuditContextCard {
                                title: page.title.clone(),
                                path: citation.path,
                            })
                        })
                        .collect::<Result<_, GraphError>>()?;
                    (matches, None, Some(progress))
                }
            };
            related_pages.sort();
            related_pages.dedup();
            Some(AuditDiscovery {
                queries: plan.queries.clone(),
                matches,
                ranked,
                selection,
            })
        } else {
            None
        };
        let scope = AuditScope {
            citations: citations.len(),
            linked_pages: linked_pages.len(),
            context_pages: related_pages.len() - linked_pages.len(),
            context_cards: context_cards.len(),
            screening: screened.map(|candidates| AuditScreeningScope {
                candidates,
                candidates_per_query: AUDIT_CANDIDATES_PER_QUERY,
                context_page_limit: AUDIT_CONTEXT_PAGES,
            }),
        };
        let (policy, currency_policy) = match kind {
            AuditSubjectKind::Concept => (CONCEPT_POLICY, CONCEPT_CURRENCY_POLICY),
            AuditSubjectKind::Document => (DOCUMENT_POLICY, DOCUMENT_CURRENCY_POLICY),
        };
        let input_revision = file_revision(
            &serde_json::to_string(&(
                policy,
                &revision,
                &citations,
                &related_pages,
                &discovery,
                &review_identity,
            ))
            .map_err(error)?,
        );
        // Each direct link by its address and the verified owner it resolves to, so a link
        // that starts resolving elsewhere (a retargeted alias) is due again, while an edit to
        // the page it resolves to is not.
        let linked_owners = linked_pages
            .iter()
            .map(|page| {
                let owner = discovery_owners.resolve_owner(root, Cow::Owned(page.path.clone()))?;
                Ok((page.path.clone(), page_address(owner)))
            })
            .collect::<Result<Vec<_>, GraphError>>()?;
        let currency = CurrencyBasis {
            policy: currency_policy,
            source_revision: revision.clone(),
            linked_owners,
        };
        let currency_revision =
            currency.revision(&citations, discovery.as_ref(), &scoped_reviews)?;
        let path = page_address(&page.path);
        let receipt = receipts.entries.get(&path);
        let reason = match receipt {
            Some(receipt)
                if receipt_is_current(
                    receipt,
                    receipts.currency.get(&path).map(String::as_str),
                    &currency_revision,
                    &scoped_reviews,
                ) =>
            {
                AuditReason::Current
            }
            Some(_) => AuditReason::Changed,
            None => AuditReason::Unreviewed,
        };
        let priority = AuditPriority {
            review: scoped_reviews
                .iter()
                .map(|review| review.state)
                .filter(|state| *state != AuditReviewState::Resolved)
                .min(),
            follow_up: receipt
                .is_some_and(|receipt| receipt.disposition == AuditDisposition::FollowUp),
            evidence_pages: citations
                .iter()
                .map(|citation| citation.path.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
            discovery: discovery.is_some(),
        };
        result.push(AuditCandidate {
            kind,
            path,
            title: page.title.clone(),
            file_revision: file_revision(&raw),
            input_revision,
            currency_revision,
            currency,
            knowledge_status: parsed.frontmatter.knowledge_status().map_err(error)?,
            evidence: citations,
            related_pages,
            linked_pages,
            context_cards,
            scope,
            reviews: scoped_reviews,
            discovery,
            reason,
            priority,
        });
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    read.check().map_err(GraphError::from)?;
    Ok(ScopedInputs {
        candidates: result,
        held,
    })
}

/// Load exact subject inputs together within one planning checkpoint. This does not
/// select an audit batch, limit evidence, or record completion. Returned subjects
/// follow the requested order; every dependency retains its current revision checks.
pub fn load_selected_inputs(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    selection: &[String],
) -> Result<Vec<AuditCandidate>, GraphError> {
    load_selected_inputs_controlled(
        root,
        dirs,
        pages,
        selection,
        &lk_vault::ReadControl::default(),
    )
}

pub fn load_selected_inputs_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    selection: &[String],
    read: &lk_vault::ReadControl,
) -> Result<Vec<AuditCandidate>, GraphError> {
    read.check().map_err(GraphError::from)?;
    let (_, receipts) = load_controlled(root, read)?;
    let selected = load_inputs(
        root,
        dirs,
        pages,
        selection,
        InputUse::Audit,
        &receipts,
        read,
    )?
    .into_selected()?;
    measure_inputs_controlled(root, &selected, u64::MAX, read)?;
    Ok(selected)
}

/// Inputs for synthesizing exact concepts, and the concepts that the vault does not hold or whose
/// own audit records could not be read, each with why; a synthesis of those is held while the
/// others continue.
pub struct SynthesisInputs {
    pub candidates: Vec<AuditCandidate>,
    pub unavailable: BTreeMap<String, String>,
}

/// Synthesis inputs for exact concepts: citations, direct links and current discovery with
/// its ranked roster, without the audit's screening state or unrelated audit records.
pub fn load_synthesis_inputs_controlled(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    concepts: &[String],
    read: &lk_vault::ReadControl,
) -> Result<SynthesisInputs, GraphError> {
    let (receipts, mut unavailable) = load_synthesis_receipts(root, pages, concepts, read)?;
    let scope = Scope::Selection(concepts.iter().map(String::as_str).collect());
    require_readable_subjects(pages, dirs, &scope)?;
    let kinds = subject_kinds(pages, dirs);
    for concept in concepts {
        if kinds.get(Path::new(concept)) != Some(&AuditSubjectKind::Concept) {
            unavailable
                .entry(concept.clone())
                .or_insert_with(|| GraphError::AuditSubjectRemoved(concept.clone()).to_string());
        }
    }
    let available = concepts
        .iter()
        .filter(|concept| !unavailable.contains_key(*concept))
        .cloned()
        .collect::<Vec<_>>();
    let ScopedInputs { candidates, held } = load_inputs(
        root,
        dirs,
        pages,
        &available,
        InputUse::Synthesis,
        &receipts,
        read,
    )?;
    for (concept, holds) in held {
        let reason = GraphError::EvidenceHeld {
            subject: concept.clone().into(),
            holds,
        };
        unavailable.insert(concept, reason.to_string());
    }
    measure_inputs_controlled(root, &candidates, u64::MAX, read)?;
    Ok(SynthesisInputs {
        candidates,
        unavailable,
    })
}

/// The audit records a synthesis of `concepts` reads: each concept's latest assessment and its
/// discovery recipe for the current page revision, decoded one by one. The store's shape is
/// checked as a whole; every other record, a recipe for an earlier revision and the audit-only
/// screening state inside a recipe stay the audit's to validate.
fn load_synthesis_receipts(
    root: &Path,
    pages: &[ScannedPage],
    concepts: &[String],
    read: &lk_vault::ReadControl,
) -> Result<(Receipts, BTreeMap<String, String>), GraphError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Store {
        entries: serde_json::Map<String, serde_json::Value>,
        #[serde(rename = "pending")]
        _pending: Vec<serde::de::IgnoredAny>,
        #[serde(rename = "next_class")]
        _next_class: AuditClass,
        #[serde(default)]
        discovery: serde_json::Map<String, serde_json::Value>,
        #[serde(default, rename = "last_merges")]
        _last_merges: Option<serde::de::IgnoredAny>,
        #[serde(default, rename = "selection_assessments")]
        _selection_assessments: Option<serde::de::IgnoredAny>,
        #[serde(default, rename = "scopes")]
        _scopes: Option<serde::de::IgnoredAny>,
        #[serde(default, rename = "currency")]
        _currency: Option<serde::de::IgnoredAny>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Recipe {
        subject_revision: String,
        queries: Vec<lk_vault::DiscoveryQuery>,
        #[serde(default, rename = "selection")]
        _selection: Option<serde::de::IgnoredAny>,
    }
    let mut receipts = Receipts::default();
    let mut unavailable = BTreeMap::new();
    let Some(raw) = load_controlled_raw(root, read)? else {
        return Ok((receipts, unavailable));
    };
    let store = decode_state::<Store>(&raw)?;
    let revisions = pages
        .iter()
        .map(|page| (page_address(&page.path), page.revision.as_deref()))
        .collect::<BTreeMap<_, _>>();
    for concept in concepts {
        read.check().map_err(GraphError::from)?;
        let address = page_address(Path::new(concept));
        let entry = store
            .entries
            .get(&address)
            .map(|value| serde_json::from_value::<AuditAssessment>(value.clone()))
            .transpose()
            .map_err(|failure| format!("assessment record: {failure}"));
        let current = revisions.get(&address).copied().flatten();
        let recipe = store
            .discovery
            .get(&address)
            .filter(|value| {
                value
                    .get("subject_revision")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|revision| Some(revision) == current)
            })
            .map(|value| serde_json::from_value::<Recipe>(value.clone()))
            .transpose()
            .map_err(|failure| format!("discovery recipe: {failure}"))
            .and_then(|recipe| match recipe {
                Some(recipe)
                    if recipe.queries.is_empty()
                        || recipe.queries.len() > 16
                        || recipe.queries.iter().any(|query| query.validate().is_err()) =>
                {
                    Err("discovery recipe: requires 1..16 valid queries".to_owned())
                }
                recipe => Ok(recipe),
            });
        match (entry, recipe) {
            (Ok(entry), Ok(recipe)) => {
                if let Some(entry) = entry {
                    receipts.entries.insert(address.clone(), entry);
                }
                if let Some(recipe) = recipe {
                    receipts.discovery.insert(
                        address,
                        DiscoveryPlan {
                            subject_revision: recipe.subject_revision,
                            queries: recipe.queries,
                            selection: selection::SelectionPlan::default(),
                        },
                    );
                }
            }
            (Err(failure), _) | (_, Err(failure)) => {
                unavailable.insert(
                    concept.clone(),
                    format!("unreadable audit {failure}; repair {STATE}"),
                );
            }
        }
    }
    Ok((receipts, unavailable))
}

fn load_inputs(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
    selection: &[String],
    input_use: InputUse,
    receipts: &Receipts,
    read: &lk_vault::ReadControl,
) -> Result<ScopedInputs, GraphError> {
    read.check().map_err(GraphError::from)?;
    let unique = selection
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if unique.len() != selection.len() {
        return Err(error("audit selection requires distinct paths"));
    }
    if selection.is_empty() {
        return Ok(ScopedInputs {
            candidates: Vec::new(),
            held: BTreeMap::new(),
        });
    }
    let inputs = inputs_controlled(
        root,
        dirs,
        pages,
        receipts,
        input_use,
        &Scope::Selection(unique),
        read,
    )?;
    let derived = selection
        .iter()
        .filter(|path| !inputs.held.contains_key(*path))
        .cloned()
        .collect::<Vec<_>>();
    Ok(ScopedInputs {
        candidates: select_candidates(&inputs.candidates, &derived)?,
        held: inputs.held,
    })
}

/// The candidates of an exact `selection`, in its order.
fn select_candidates(
    candidates: &[AuditCandidate],
    selection: &[String],
) -> Result<Vec<AuditCandidate>, GraphError> {
    let by_path = candidates
        .iter()
        .map(|candidate| (candidate.path.as_str(), candidate))
        .collect::<BTreeMap<_, _>>();
    selection
        .iter()
        .map(|path| {
            by_path
                .get(path.as_str())
                .map(|candidate| (*candidate).clone())
                .ok_or_else(|| GraphError::AuditSubjectRemoved(path.clone()))
        })
        .collect()
}

/// Whether `receipt` still answers its subject: it was recorded under the current currency
/// key (`recorded_currency`), and every scoped review it depends on is settled.
fn receipt_is_current(
    receipt: &AuditAssessment,
    recorded_currency: Option<&str>,
    currency_revision: &str,
    reviews: &[AuditReviewDependency],
) -> bool {
    recorded_currency == Some(currency_revision)
        && reviews.iter().all(|review| review.state.is_current())
        && (receipt.disposition != AuditDisposition::FollowUp
            || reviews
                .iter()
                .any(|review| review.state == AuditReviewState::Open))
        && receipt.reviews.iter().all(|path| {
            reviews
                .iter()
                .any(|review| review.path == *path && review.state.is_current())
        })
}

/// Subjects without a current receipt, in pending first-discovery order.
fn pending(candidates: Vec<AuditCandidate>, receipts: &Receipts) -> Vec<AuditCandidate> {
    let mut remaining = candidates
        .into_iter()
        .filter(|candidate| candidate.reason != AuditReason::Current)
        .map(|candidate| (candidate.path.clone(), candidate))
        .collect::<BTreeMap<_, _>>();
    let mut work = Vec::new();
    for path in &receipts.pending {
        if let Some(candidate) = remaining.remove(path) {
            work.push(candidate);
        }
    }
    work.extend(remaining.into_values());
    work
}

/// Current receipt coverage of the automatic subject kinds, without planning a batch.
/// Inputs are derived only for subjects that hold a receipt; every other subject of an
/// automatic kind is unreviewed. Counted concepts' evidence is derived for their standing and
/// holds. The result equals an automatic plan's coverage.
pub fn coverage(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    read: &lk_vault::ReadControl,
) -> Result<AuditCoverage, GraphError> {
    read.check().map_err(GraphError::from)?;
    let (_, receipts) = load_controlled(root, read)?;
    let scope = Scope::corpus(corpus);
    require_readable_subjects(pages, dirs, &scope)?;
    let kinds = subject_kinds(pages, dirs);
    let assessed = receipts
        .entries
        .keys()
        .filter(|path| {
            kinds
                .get(Path::new(path))
                .is_some_and(|kind| corpus.kinds.contains(kind))
        })
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let concepts = kinds
        .iter()
        .filter(|(path, kind)| **kind == AuditSubjectKind::Concept && scope.contains(path, **kind))
        .map(|(path, _)| path.as_path())
        .collect::<BTreeSet<_>>();
    // Receipt holders' inputs, required standing and holds share one backlink derivation.
    let existence = if assessed.is_empty() && concepts.is_empty() {
        None
    } else {
        Some(crate::scan::VaultExistence::build_at(root, pages, dirs)?)
    };
    let evidence = match &existence {
        Some(existence) => crate::backlinks::concept_evidence_at(
            pages,
            root,
            dirs,
            existence,
            crate::backlinks::ConceptScope::Only(&concepts),
            read,
        )?,
        None => crate::backlinks::DerivedEvidence::default(),
    };
    let ScopedInputs {
        candidates,
        mut held,
    } = match &existence {
        Some(existence) if !assessed.is_empty() => inputs_from_evidence(
            root,
            dirs,
            pages,
            &receipts,
            InputUse::Audit,
            &Scope::Selection(assessed.clone()),
            existence,
            &evidence,
            read,
            lk_vault::discover_ranked_query_matches_controlled,
        )?,
        _ => ScopedInputs {
            candidates: Vec::new(),
            held: BTreeMap::new(),
        },
    };
    for (path, holds) in &evidence.held {
        held.entry(page_address(path))
            .or_default()
            .extend(holds.iter().cloned());
    }
    // A subject without a receipt derives no inputs here; a held review declaring it holds it,
    // as its plan's scoped reviews would.
    let mut inventory =
        lk_vault::ReviewInventory::load_controlled(root, dirs, read).map_err(GraphError::from)?;
    let declared =
        ReviewDependencyIndex::from_inventory(root, &mut inventory, read)?.held_subjects(root)?;
    if !declared.is_empty() {
        for path in kinds.keys() {
            let address = page_address(path);
            if assessed.contains(address.as_str()) {
                continue;
            }
            let owner = page_address(&lk_vault::resolve_page_owner(root, path).map_err(error)?);
            if let Some(holds) = declared.get(&owner) {
                held.entry(address)
                    .or_default()
                    .extend(holds.iter().cloned());
            }
        }
    }
    held.retain(|path, _| {
        kinds
            .get(Path::new(path))
            .is_some_and(|kind| scope.counts_kind(*kind))
    });
    let requires = |path: &PathBuf, kind: AuditSubjectKind| {
        let sources = evidence.citations.get(path).map_or(0, |citations| {
            citations
                .iter()
                .map(|citation| citation.path.as_str())
                .collect::<BTreeSet<_>>()
                .len()
        });
        scope.requires(kind, sources)
    };
    let derivable = kinds
        .iter()
        .filter(|(path, _)| !held.contains_key(&page_address(path)))
        .collect::<Vec<_>>();
    let mut counts = scope.counts(&candidates);
    for (kind, count) in &mut counts {
        let total = derivable
            .iter()
            .filter(|(path, subject)| *subject == kind && requires(path, *kind))
            .count();
        count.unreviewed += total - count.total;
        count.total = total;
    }
    let mut below = scope.below_min_sources(&candidates);
    let below_total = derivable
        .iter()
        .filter(|(path, kind)| scope.counts_kind(**kind) && !requires(path, **kind))
        .count();
    below.unreviewed += below_total - below.total;
    below.total = below_total;
    Ok(AuditCoverage::build(
        counts,
        scope.excluded(&kinds),
        (scope.min_sources(), below),
        held.len(),
        scope.coverage_scope(),
    ))
}

/// Reports receipt coverage and checks readiness against the same corpus capture.
pub fn coverage_with_readiness(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    mut check: impl FnMut(&AuditCandidate) -> Result<(), GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<AuditCoverage, GraphError> {
    let (_, receipts) = load_controlled(root, read)?;
    let scope = Scope::corpus(corpus);
    let ScopedInputs { candidates, held } =
        inputs_controlled(root, dirs, pages, &receipts, InputUse::Audit, &scope, read)?;
    for candidate in &candidates {
        read.check().map_err(GraphError::from)?;
        check(candidate)?;
    }
    read.check().map_err(GraphError::from)?;
    Ok(AuditCoverage::build(
        scope.counts(&candidates),
        scope.excluded(&subject_kinds(pages, dirs)),
        (scope.min_sources(), scope.below_min_sources(&candidates)),
        held.len(),
        scope.coverage_scope(),
    ))
}

/// Rotate changed and never-reviewed work; each class plans by `AuditPriority`, then
/// first-discovery order.
/// Report oversized inputs as pending blockers while selecting later fitting work.
/// Unchanged inputs skip repeated reads; missing or stale finding reviews reopen work.
pub fn plan(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    max_input_bytes: u64,
) -> Result<AuditPlan, GraphError> {
    plan_selected(root, dirs, corpus, pages, limit, &[], max_input_bytes)
}

/// Re-read exact batch members after repairs without expanding semantic work scope.
pub fn plan_selected(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
) -> Result<AuditPlan, GraphError> {
    plan_selected_controlled(
        root,
        dirs,
        corpus,
        pages,
        limit,
        selection,
        max_input_bytes,
        &lk_vault::ReadControl::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_selected_controlled(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
    read: &lk_vault::ReadControl,
) -> Result<AuditPlan, GraphError> {
    plan_selected_inner(
        root,
        dirs,
        corpus,
        pages,
        limit,
        selection,
        max_input_bytes,
        Planning::WholeInput,
        read,
    )
    .map(|prepared| prepared.plan)
}

/// Select fair work for bounded partitioned execution. Complete footprint/status
/// remain explicit; this selection neither approves reads nor records completion.
pub fn plan_partitioned(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    max_input_bytes: u64,
) -> Result<AuditPlan, GraphError> {
    plan_selected_partitioned(root, dirs, corpus, pages, limit, &[], max_input_bytes)
}

pub fn plan_selected_partitioned(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
) -> Result<AuditPlan, GraphError> {
    plan_selected_partitioned_controlled(
        root,
        dirs,
        corpus,
        pages,
        limit,
        selection,
        max_input_bytes,
        &lk_vault::ReadControl::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_selected_partitioned_controlled(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
    read: &lk_vault::ReadControl,
) -> Result<AuditPlan, GraphError> {
    plan_selected_inner(
        root,
        dirs,
        corpus,
        pages,
        limit,
        selection,
        max_input_bytes,
        Planning::Partitioned,
        read,
    )
    .map(|prepared| prepared.plan)
}

pub fn plan_available_partitioned(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    max_input_bytes: u64,
    available: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
) -> Result<AuditPlan, GraphError> {
    plan_selected_available_partitioned(
        root,
        dirs,
        corpus,
        pages,
        limit,
        &[],
        max_input_bytes,
        available,
    )
}

/// Recheck readiness within an exact batch without expanding its scope. Counts
/// retain the requested selection; candidates and input contain only ready members.
#[allow(clippy::too_many_arguments)]
pub fn plan_selected_available_partitioned(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
    available: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
) -> Result<AuditPlan, GraphError> {
    plan_selected_available_partitioned_controlled(
        root,
        dirs,
        corpus,
        pages,
        limit,
        selection,
        max_input_bytes,
        available,
        &lk_vault::ReadControl::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_selected_available_partitioned_controlled(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
    available: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<AuditPlan, GraphError> {
    plan_selected_inner(
        root,
        dirs,
        corpus,
        pages,
        limit,
        selection,
        max_input_bytes,
        Planning::Available(available),
        read,
    )
    .map(|prepared| prepared.plan)
}

/// Reserve first-discovery order before native execution, without recording a read
/// or advancing a class turn. The caller guards selected-subject readiness while
/// holding any narrower claims; ordinary planning remains read-only.
/// Execution admission examines only the available pending prefix needed to fill
/// the configured limit. Refused subjects keep their pending position.
#[allow(clippy::too_many_arguments)]
pub fn admit_available_partitioned(
    session: &MutationSession,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    max_input_bytes: u64,
    available: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    admit: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    guard: impl FnOnce(&[AuditCandidate], &mut MutationPlan) -> Result<(), GraphError>,
) -> Result<AuditPlan, GraphError> {
    admit_available_partitioned_controlled(
        session,
        dirs,
        corpus,
        pages,
        limit,
        max_input_bytes,
        available,
        admit,
        guard,
        &lk_vault::ReadControl::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn admit_available_partitioned_controlled(
    session: &MutationSession,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    max_input_bytes: u64,
    available: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    admit: &mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    guard: impl FnOnce(&[AuditCandidate], &mut MutationPlan) -> Result<(), GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<AuditPlan, GraphError> {
    let root = session.root();
    let prepared = plan_selected_inner(
        root,
        dirs,
        corpus,
        pages,
        limit,
        &[],
        max_input_bytes,
        Planning::Admission { available, admit },
        read,
    )?;
    let mut mutation = MutationPlan::default();
    read.check().map_err(GraphError::from)?;
    let guarded = guard(&prepared.plan.candidates, &mut mutation);
    read.check().map_err(GraphError::from)?;
    guarded?;
    for candidate in &prepared.plan.candidates {
        guard_candidate_controlled(&mut mutation, root, candidate, read)?;
    }
    let after = serde_json::to_string_pretty(&prepared.receipts).map_err(error)? + "\n";
    if prepared.before.as_deref() != Some(&after)
        && (!prepared.receipts.pending.is_empty() || prepared.before.is_some())
    {
        mutation
            .publish_expected(root, STATE, prepared.before, after)
            .map_err(error)?;
    }
    read.check().map_err(GraphError::from)?;
    session.apply(mutation)?;
    Ok(prepared.plan)
}

enum Planning<'a> {
    WholeInput,
    Partitioned,
    Available(&'a mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>),
    Admission {
        available: &'a mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
        admit: &'a mut dyn FnMut(&AuditCandidate) -> Result<bool, GraphError>,
    },
}

struct PreparedAudit {
    plan: AuditPlan,
    before: Option<String>,
    receipts: Receipts,
}

#[allow(clippy::too_many_arguments)]
fn plan_selected_inner(
    root: &Path,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    limit: usize,
    selection: &[String],
    max_input_bytes: u64,
    mut planning: Planning<'_>,
    read: &lk_vault::ReadControl,
) -> Result<PreparedAudit, GraphError> {
    read.check().map_err(GraphError::from)?;
    if !(1..=100).contains(&limit) {
        return Err(error("audit limit must be 1..100"));
    }
    let unique = selection
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if unique.len() != selection.len() || selection.len() > limit {
        return Err(error(
            "audit selection requires distinct paths within the batch limit",
        ));
    }
    let (before, mut receipts) = load_controlled(root, read)?;
    let scope = if selection.is_empty() {
        Scope::corpus(corpus)
    } else {
        Scope::Selection(unique)
    };
    let inputs = inputs_controlled(root, dirs, pages, &receipts, InputUse::Audit, &scope, read)?;
    if !selection.is_empty() {
        inputs.require_derived()?;
    }
    let ScopedInputs { candidates, held } = inputs;
    let mut unavailable = BTreeSet::new();
    if let Planning::Available(available) = &mut planning {
        for candidate in &candidates {
            read.check().map_err(GraphError::from)?;
            let ready = available(candidate);
            read.check().map_err(GraphError::from)?;
            if !ready? {
                unavailable.insert(candidate.path.clone());
            }
        }
    }
    let below_min_sources = scope.below_min_sources(&candidates);
    let total = candidates.len() - below_min_sources.total;
    let selected = select_candidates(&candidates, selection)?;
    let counts_by_kind = scope.counts(&candidates);
    let excluded_by_kind = scope.excluded(&subject_kinds(pages, dirs));
    let pending = pending(candidates, &receipts);
    // A held subject keeps, or first takes, its place in first-discovery order for when it
    // derives again.
    let listed = receipts.pending.iter().cloned().collect::<BTreeSet<_>>();
    let planned = pending
        .iter()
        .map(|candidate| candidate.path.as_str())
        .collect::<BTreeSet<_>>();
    let discovered = pending
        .iter()
        .map(|candidate| candidate.path.as_str())
        .chain(held.keys().map(String::as_str))
        .filter(|path| !listed.contains(*path))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    receipts.pending = receipts
        .pending
        .iter()
        .filter(|path| planned.contains(path.as_str()) || held.contains_key(*path))
        .cloned()
        .chain(discovered)
        .collect();
    let reviewed_current = counts_by_kind
        .values()
        .map(|counts| counts.reviewed_current)
        .sum();
    let follow_up_current = counts_by_kind
        .values()
        .map(|counts| counts.follow_up_current)
        .sum();
    let (mut changed, mut unreviewed): (Vec<_>, Vec<_>) = pending
        .into_iter()
        .partition(|candidate| candidate.reason == AuditReason::Changed);
    let changed_count = changed.len() - below_min_sources.changed;
    let unreviewed_count = unreviewed.len() - below_min_sources.unreviewed;
    // Required subjects precede the rest in each class, and the rotation below takes the
    // other class's required subject before its own turn's unrequired one. A stable sort
    // keeps pending first-discovery order among equal priorities.
    for class in [&mut changed, &mut unreviewed] {
        class.sort_by_key(|candidate| {
            (
                !scope.requires(candidate.kind, candidate.priority.evidence_pages),
                candidate.priority.order(),
            )
        });
    }
    let (mut changed, mut unreviewed) = (VecDeque::from(changed), VecDeque::from(unreviewed));
    let mut candidates = selected
        .into_iter()
        .filter(|candidate| !unavailable.contains(&candidate.path))
        .collect::<Vec<_>>();
    let mut resources = InputResources {
        read: read.clone(),
        ..InputResources::default()
    };
    let mut input = if selection.is_empty() {
        resources.bound(max_input_bytes)?
    } else {
        measure_selection_controlled(root, &candidates, max_input_bytes, read)?
    };
    let mut blocked = Vec::new();
    let mut blocked_count = 0;
    let mut input_changed = Vec::new();
    let drifted = |candidate: &AuditCandidate, input: String| AuditInputDrift {
        kind: candidate.kind,
        path: candidate.path.clone(),
        file_revision: candidate.file_revision.clone(),
        input_revision: candidate.input_revision.clone(),
        input,
    };
    let mut next_class = receipts.next_class;
    while selection.is_empty() && candidates.len() < limit {
        read.check().map_err(GraphError::from)?;
        let (turn, other) = match next_class {
            AuditClass::Changed => (&mut changed, &mut unreviewed),
            AuditClass::Unreviewed => (&mut unreviewed, &mut changed),
        };
        let required = |class: &VecDeque<AuditCandidate>| {
            class.front().is_some_and(|candidate| {
                scope.requires(candidate.kind, candidate.priority.evidence_pages)
            })
        };
        let next = if required(turn) || !required(other) {
            turn.pop_front().or_else(|| other.pop_front())
        } else {
            other.pop_front()
        };
        let Some(candidate) = next else { break };
        if unavailable.contains(&candidate.path) {
            continue;
        }
        if let Planning::Admission { available, admit } = &mut planning {
            let ready = available(&candidate);
            read.check().map_err(GraphError::from)?;
            if !ready? {
                continue;
            }
            let admitted = admit(&candidate);
            read.check().map_err(GraphError::from)?;
            if !admitted? {
                continue;
            }
        }
        let mut prospective = resources.clone();
        match prospective.include_candidate(root, &candidate) {
            Ok(()) => {}
            // A page its inputs read changed after it was derived: a later plan reads it again.
            Err(GraphError::AuditInputChanged(input)) => {
                input_changed.push(drifted(&candidate, input));
                continue;
            }
            Err(failure) => return Err(failure),
        }
        let combined = prospective.bound(max_input_bytes)?;
        if !matches!(planning, Planning::WholeInput) || combined.status == AuditInputStatus::Ready {
            next_class = if candidate.reason == AuditReason::Changed {
                AuditClass::Unreviewed
            } else {
                AuditClass::Changed
            };
            candidates.push(candidate);
            resources = prospective;
            input = combined;
            continue;
        }
        let individual = if candidates.is_empty() {
            combined
        } else {
            match measure_inputs_controlled(
                root,
                std::iter::once(&candidate),
                max_input_bytes,
                read,
            ) {
                Ok(individual) => individual,
                Err(GraphError::AuditInputChanged(input)) => {
                    input_changed.push(drifted(&candidate, input));
                    continue;
                }
                Err(failure) => return Err(failure),
            }
        };
        if individual.status == AuditInputStatus::Ready {
            // This complete input fits a fresh batch. Preserve its position instead
            // of treating remaining batch capacity as an individual blocker.
            break;
        }
        blocked_count += 1;
        if blocked.len() < 100 {
            blocked.push(AuditBlockedInput {
                kind: candidate.kind,
                path: candidate.path,
                file_revision: candidate.file_revision,
                input_revision: candidate.input_revision,
                input: individual,
            });
        }
    }
    read.check().map_err(GraphError::from)?;
    Ok(PreparedAudit {
        plan: AuditPlan {
            coverage_scope: scope.coverage_scope(),
            candidates,
            input_changed,
            blocked,
            blocked_count,
            total,
            reviewed_current,
            follow_up_current,
            unreviewed: unreviewed_count,
            changed: changed_count,
            counts_by_kind,
            excluded_by_kind,
            min_sources: scope.min_sources(),
            below_min_sources,
            held,
            limit,
            input,
        },
        before,
        receipts,
    })
}

#[cfg(test)]
fn guard_page_input(
    plan: &mut MutationPlan,
    root: &Path,
    input: &AuditPageInput,
) -> Result<(), GraphError> {
    guard_page_input_controlled(plan, root, input, &lk_vault::ReadControl::default())
}

fn guard_page_input_controlled(
    plan: &mut MutationPlan,
    root: &Path,
    input: &AuditPageInput,
    read: &lk_vault::ReadControl,
) -> Result<(), GraphError> {
    let (direct, raw) = pinned_page_input(root, input, read)?;
    plan.require(direct, raw, lk_vault::Pin::Editable);
    Ok(())
}

/// Guards an immutable capture a scoped review cites (`lk_vault::Pin::Retained`): one
/// missing or changed now, or at publication, is an integrity failure.
fn guard_retained_input_controlled(
    plan: &mut MutationPlan,
    root: &Path,
    input: &AuditPageInput,
    read: &lk_vault::ReadControl,
) -> Result<(), GraphError> {
    let (direct, raw) = pinned_page_input(root, input, read).map_err(immutable_capture_failure)?;
    plan.require(direct, raw, lk_vault::Pin::Retained);
    Ok(())
}

/// The vault-relative path and current bytes of `input`, which must still hold its pinned
/// revision.
fn pinned_page_input(
    root: &Path,
    input: &AuditPageInput,
    read: &lk_vault::ReadControl,
) -> Result<(PathBuf, String), GraphError> {
    let Some((raw, current)) = load_page_input_controlled(root, &input.path, read)? else {
        return Err(GraphError::AuditInputChanged(input.path.clone()));
    };
    if current.file_revision != input.file_revision {
        return Err(GraphError::AuditInputChanged(input.path.clone()));
    }
    let canonical_root = lk_core::fs::canonicalize(root).map_err(error)?;
    let canonical = match lk_core::fs::canonicalize(
        lk_vault::page_path(root, Path::new(&input.path)).map_err(error)?,
    ) {
        Ok(canonical) => canonical,
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {
            return Err(GraphError::AuditInputChanged(input.path.clone()));
        }
        Err(failure) => return Err(error(failure)),
    };
    let direct = canonical.strip_prefix(&canonical_root).map_err(error)?;
    Ok((direct.to_path_buf(), raw))
}

#[cfg(test)]
fn guard_review_dependency(
    plan: &mut MutationPlan,
    root: &Path,
    review: &AuditReviewDependency,
) -> Result<(), GraphError> {
    guard_review_dependency_controlled(plan, root, review, &lk_vault::ReadControl::default())
}

fn guard_review_dependency_controlled(
    plan: &mut MutationPlan,
    root: &Path,
    review: &AuditReviewDependency,
    read: &lk_vault::ReadControl,
) -> Result<(), GraphError> {
    if let Some(document) = review.document() {
        guard_page_input_controlled(plan, root, &document, read)?;
    }
    for evidence in &review.evidence {
        if let Some(current) = &evidence.current {
            guard_page_input_controlled(plan, root, current, read)?;
        } else {
            plan.require_absent(&evidence.recorded.path);
        }
        if let Some(archived) = &evidence.archived {
            guard_retained_input_controlled(plan, root, archived, read)?;
        }
    }
    Ok(())
}

/// A failure reading an immutable capture a scoped review cites (a Markdown archive or a
/// retained RSS payload). A capture is never rewritten, so one missing or changed is an
/// integrity failure to repair, never the input drift an edited page is.
fn immutable_capture_failure(failure: GraphError) -> GraphError {
    match failure {
        GraphError::AuditInputChanged(path) => error(format!(
            "immutable evidence capture is missing or changed: {path}"
        )),
        failure => failure,
    }
}

/// An RSS citation's capture failure as the audit reads it: an origin page a writer removed,
/// or edited to drop the binding, after the citation was derived is that input's drift;
/// anything else stays a failure.
fn rss_citation_failure(failure: lk_vault::VaultError, citation: &Citation) -> GraphError {
    match failure {
        lk_vault::VaultError::RssOriginChanged(_) => {
            GraphError::AuditInputChanged(citation.path.clone())
        }
        failure => GraphError::from(failure),
    }
}

#[cfg(test)]
fn guard_candidate(
    plan: &mut MutationPlan,
    root: &Path,
    candidate: &AuditCandidate,
) -> Result<(), GraphError> {
    guard_candidate_controlled(plan, root, candidate, &lk_vault::ReadControl::default())
}

fn guard_candidate_controlled(
    plan: &mut MutationPlan,
    root: &Path,
    candidate: &AuditCandidate,
    read: &lk_vault::ReadControl,
) -> Result<(), GraphError> {
    if let Some(progress) = candidate
        .discovery
        .as_ref()
        .and_then(|discovery| discovery.selection.as_ref())
    {
        for (path, raw) in &progress.guards {
            plan.require(path, raw.as_ref().clone(), lk_vault::Pin::Retained);
        }
    }
    for review in &candidate.reviews {
        guard_review_dependency_controlled(plan, root, review, read)?;
    }
    guard_page_input_controlled(
        plan,
        root,
        &AuditPageInput {
            path: candidate.path.clone(),
            file_revision: candidate.file_revision.clone(),
            source_revision: None,
        },
        read,
    )?;
    let mut rss = None;
    for citation in candidate.evidence.iter().chain(&candidate.related_pages) {
        read.check().map_err(GraphError::from)?;
        if citation.rss_event.is_some() {
            if rss.is_none() {
                rss = Some(
                    lk_vault::RssEvidenceCapture::build(root, read).map_err(GraphError::from)?,
                );
            }
            rss.as_mut()
                .expect("RSS capture initialized")
                .load_citation(Path::new(&candidate.path), citation)
                .map_err(|failure| rss_citation_failure(failure, citation))?;
            read.check().map_err(GraphError::from)?;
        } else {
            let raw = match read.read_to_string(
                &lk_vault::page_path(root, Path::new(&citation.path)).map_err(error)?,
            ) {
                Ok(raw) => raw,
                Err(lk_vault::VaultError::Io(failure))
                    if failure.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(GraphError::AuditInputChanged(citation.path.clone()));
                }
                Err(failure) => return Err(GraphError::from(failure)),
            };
            if source_revision(&lk_vault::parse_page(&raw).map_err(error)?) != citation.revision {
                return Err(GraphError::AuditInputChanged(citation.path.clone()));
            }
            guard_page_input_controlled(plan, root, &page_input(&citation.path, &raw), read)?;
        }
    }
    if let Some(rss) = rss {
        rss.guard(plan).map_err(GraphError::from)?;
    }
    Ok(())
}

/// Record a completed read with subject, evidence, context-page and scoped-review guards.
/// Findings remain in authored exploration reviews, not in this operational cache.
pub fn record(
    session: &MutationSession,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    results: AuditResults,
    max_input_bytes: u64,
) -> Result<AuditRecordResult, GraphError> {
    record_with_guard(
        session,
        dirs,
        corpus,
        pages,
        results,
        max_input_bytes,
        |_, _, _| Ok(AuditReadCoverage::WholeInput),
    )
}

/// Record exact assessments and completed-work guards in one canonical mutation.
/// Whole-input reads retain their complete distinct-union bound independently of
/// any other assessments authorized by the caller's completed-work verifier.
pub fn record_with_guard(
    session: &MutationSession,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    results: AuditResults,
    max_input_bytes: u64,
    guard: impl FnMut(
        &AuditAssessment,
        &[lk_vault::ReviewPublication],
        &mut MutationPlan,
    ) -> Result<AuditReadCoverage, GraphError>,
) -> Result<AuditRecordResult, GraphError> {
    record_with_guard_controlled(
        session,
        dirs,
        corpus,
        pages,
        results,
        max_input_bytes,
        guard,
        &lk_vault::ReadControl::default(),
    )
}

/// What a recording published: the subjects it assessed, the addresses of the reviews their
/// follow-ups published and of the reviews their assessments resolved.
#[derive(Debug, Serialize)]
pub struct AuditRecordResult {
    pub recorded: Vec<String>,
    pub reviews: Vec<String>,
    pub resolved: Vec<String>,
}

/// Whether a recording may discard the retained audit state of `path`, an address its scan holds
/// no subject at. The entry is inspected afresh: only an absent entry, or a regular file that
/// reads as no subject, loses its state, and a file's discard guards the bytes it was decided on,
/// so an edit before the journal refuses the recording instead of losing another subject's paid
/// assessment, discovery or screening. Anything else keeps its state and guards nothing, so it
/// never refuses an unrelated recording: a page that reads as a subject (the scan's text of it was
/// stale), one that cannot be read, a link or other entry, or an address that no longer resolves.
fn discards_subject_state(
    root: &Path,
    dirs: &VaultDirs,
    path: &str,
    plan: &mut MutationPlan,
    read: &lk_vault::ReadControl,
) -> Result<bool, GraphError> {
    read.check().map_err(GraphError::from)?;
    let Ok(full) = lk_vault::page_path(root, Path::new(path)) else {
        return Ok(false);
    };
    match lk_core::fs::symlink_metadata(&full) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Ok(entry) if entry.file_type().is_file() => {}
        _ => return Ok(false),
    }
    // Opened without following a link and only as a regular file, so an entry replaced since its
    // inspection keeps its state instead of blocking the recording or guarding a link.
    let Ok(file) = lk_core::fs::open_regular_file(&full) else {
        return Ok(false);
    };
    let mut raw = String::new();
    if std::io::Read::read_to_string(&mut &file, &mut raw).is_err() {
        return Ok(false);
    }
    read.check().map_err(GraphError::from)?;
    let page = crate::scan::parse_content(&full, root, &raw);
    if subject_kinds(std::slice::from_ref(&page), dirs).contains_key(Path::new(path)) {
        return Ok(false);
    }
    plan.require(path, raw, lk_vault::Pin::Editable);
    Ok(true)
}

/// Records `results`, each assessment against the inputs it read. The reviews `results` carries
/// publish in the same journal, each at its address or the next vacant one for its title, and
/// complete the scope of the follow-ups naming them: their validation, stored reviews and currency
/// key read each as a capture reads it once published, while their read identity stays what the
/// assessment read. `guard` receives each assessment as submitted, with the reviews naming it.
/// Only the assessed subjects are derived, so another subject that cannot be derived never
/// refuses their recording.
#[allow(clippy::too_many_arguments)]
pub fn record_with_guard_controlled(
    session: &MutationSession,
    dirs: &VaultDirs,
    corpus: AuditCorpus<'_>,
    pages: &[ScannedPage],
    results: AuditResults,
    max_input_bytes: u64,
    mut guard: impl FnMut(
        &AuditAssessment,
        &[lk_vault::ReviewPublication],
        &mut MutationPlan,
    ) -> Result<AuditReadCoverage, GraphError>,
    read: &lk_vault::ReadControl,
) -> Result<AuditRecordResult, GraphError> {
    if results.assessments.is_empty() {
        return Err(error("audit results must contain assessments"));
    }
    let root = session.root();
    read.check().map_err(GraphError::from)?;
    let (before, mut receipts) = load_controlled(root, read)?;
    let scope = Scope::Selection(
        results
            .assessments
            .iter()
            .map(|assessment| assessment.path.as_str())
            .collect(),
    );
    let candidates: BTreeMap<_, _> =
        inputs_controlled(root, dirs, pages, &receipts, InputUse::Audit, &scope, read)?
            .into_selected()?
            .into_iter()
            .map(|candidate| (candidate.path.clone(), candidate))
            .collect();
    let selected = results
        .assessments
        .iter()
        .map(|assessment| {
            let candidate = candidates
                .get(&assessment.path)
                .ok_or_else(|| GraphError::AuditSubjectRemoved(assessment.path.clone()))?;
            // The subject or an input it reads changed since it was assessed: an input change.
            if candidate.file_revision != assessment.file_revision
                || candidate.input_revision != assessment.input_revision
            {
                return Err(GraphError::AuditSubjectInputChanged {
                    subject: assessment.path.clone(),
                    input: assessment.path.clone(),
                });
            }
            Ok(candidate)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let complete =
        measure_inputs_controlled(root, selected.iter().copied(), max_input_bytes, read)?;
    let AuditResults {
        assessments,
        reviews: submitted,
    } = results;
    let follow_ups = assessments
        .iter()
        .filter(|assessment| assessment.disposition == AuditDisposition::FollowUp)
        .map(|assessment| assessment.path.clone())
        .collect::<Vec<_>>();
    let mut plan = MutationPlan::default();
    let mut whole_inputs = Vec::new();
    let mut recorded = BTreeSet::new();
    let mut guarded = Vec::new();
    for (mut assessment, candidate) in assessments.into_iter().zip(selected.iter().copied()) {
        if !recorded.insert(assessment.path.clone()) || assessment.reason.trim().is_empty() {
            return Err(error(
                "audit assessments require distinct paths and a substantive reason",
            ));
        }
        let naming = published_review_dependencies(root, dirs, &assessment, &submitted, read)?
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        // The guard checks the assessment as it was read: its scope before its reviews publish.
        let submitted_reviews = std::mem::replace(
            &mut assessment.reviews,
            candidate
                .reviews
                .iter()
                .map(|review| review.path.clone())
                .collect(),
        );
        selection::guard_ready(root, dirs, candidate, &mut plan, read)?;
        if let Some(reference) = selection::state_reference(candidate)? {
            receipts
                .selection_assessments
                .insert(assessment.path.clone(), reference);
        } else {
            receipts.selection_assessments.remove(&assessment.path);
        }
        let submitted_naming = naming
            .iter()
            .map(|index| submitted[*index].clone())
            .collect::<Vec<_>>();
        let coverage = guard(&assessment, &submitted_naming, &mut plan);
        read.check().map_err(GraphError::from)?;
        if coverage? == AuditReadCoverage::WholeInput {
            whole_inputs.push(candidate);
        }
        guard_candidate_controlled(&mut plan, root, candidate, read)?;
        guarded.push((assessment, candidate, submitted_reviews));
    }
    // The reviews take addresses no step of this recording reaches, so an absence it guards stays
    // absent, and are judged where they publish.
    let (publication, addresses) = if submitted.is_empty() {
        (MutationPlan::default(), Vec::new())
    } else {
        plan_review_publications(root, dirs, &submitted, &plan)?
    };
    let published = submitted
        .iter()
        .zip(&addresses)
        .map(|(review, address)| lk_vault::ReviewPublication {
            path: address.clone(),
            content: review.content.clone(),
        })
        .collect::<Vec<_>>();
    validate_review_publications(
        root,
        dirs,
        &follow_ups.iter().map(String::as_str).collect::<Vec<_>>(),
        &published,
        read,
    )?;
    let mut resolved = Vec::new();
    for (mut assessment, candidate, submitted_reviews) in guarded {
        let read_pages = candidate.read_pages();
        let published_here =
            published_review_dependencies(root, dirs, &assessment, &published, read)?
                .into_iter()
                .map(|(_, dependency)| dependency)
                .collect::<Vec<_>>();
        for dependency in &published_here {
            check_review_evidence(
                root,
                &read_pages,
                (&candidate.path, candidate.kind),
                &candidate.evidence,
                dirs,
                dependency,
            )?;
        }
        validate_assessment_reviews(
            &candidate.reviews,
            &published_here,
            &AuditAssessment {
                reviews: submitted_reviews,
                ..assessment.clone()
            },
        )?;
        let mut reviews = candidate.reviews.clone();
        for settled in &assessment.resolutions {
            let review = reviews
                .iter()
                .find(|review| review.path == settled.review)
                .expect("a validated resolution names a scoped review");
            let dependency = plan_resolution(
                root,
                dirs,
                &candidate.path,
                review,
                settled,
                &mut plan,
                read,
            )?;
            for review in reviews
                .iter_mut()
                .filter(|review| review.owner == dependency.owner)
            {
                let path = std::mem::take(&mut review.path);
                *review = dependency.clone();
                review.path = path;
            }
            resolved.push(settled.review.clone());
        }
        reviews.extend(published_here.iter().cloned());
        reviews.sort_by(|a, b| a.path.cmp(&b.path));
        receipts.next_class = if receipts.entries.contains_key(&assessment.path) {
            AuditClass::Unreviewed
        } else {
            AuditClass::Changed
        };
        receipts
            .scopes
            .insert(assessment.path.clone(), candidate.scope.clone());
        let currency = if published_here.is_empty() && assessment.resolutions.is_empty() {
            candidate.currency_revision.clone()
        } else {
            candidate.currency.revision(
                &candidate.evidence,
                candidate.discovery.as_ref(),
                &reviews,
            )?
        };
        receipts.currency.insert(assessment.path.clone(), currency);
        assessment.reviews = reviews.iter().map(|review| review.path.clone()).collect();
        receipts.entries.insert(assessment.path.clone(), assessment);
    }
    if whole_inputs.len() == selected.len() {
        complete.ensure_ready()?;
    } else {
        measure_inputs_controlled(root, whole_inputs, max_input_bytes, read)?.ensure_ready()?;
    }
    let kinds = subject_kinds(pages, dirs);
    // A page the scan could not read may still hold a subject, so what is recorded for it stays.
    let unreadable = pages
        .iter()
        .filter(|page| page.read_error.is_some())
        .map(|page| page.path.as_path())
        .collect::<BTreeSet<_>>();
    let mut retained = BTreeSet::new();
    let recorded_paths = receipts
        .entries
        .keys()
        .chain(receipts.discovery.keys())
        .chain(receipts.selection_assessments.keys())
        .chain(receipts.scopes.keys())
        .chain(receipts.currency.keys())
        .chain(receipts.pending.iter())
        .filter(|path| {
            !kinds.contains_key(Path::new(path.as_str()))
                && !unreadable.contains(Path::new(path.as_str()))
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    for path in recorded_paths {
        if !discards_subject_state(root, dirs, &path, &mut plan, read)? {
            retained.insert(path);
        }
    }
    let exists = |path: &String| {
        kinds.contains_key(Path::new(path))
            || unreadable.contains(Path::new(path))
            || retained.contains(path)
    };
    receipts.entries.retain(|path, _| exists(path));
    receipts.discovery.retain(|path, _| exists(path));
    receipts
        .selection_assessments
        .retain(|path, _| exists(path));
    receipts.scopes.retain(|path, _| exists(path));
    receipts.currency.retain(|path, _| exists(path));
    // A subject of an automatic kind without a receipt is pending without deriving it, so it joins
    // the order where first seen; one whose assessed inputs changed joins it when a plan that
    // derives it is journaled (native admission).
    receipts
        .pending
        .retain(|path| exists(path) && !recorded.contains(path));
    let listed = receipts.pending.iter().cloned().collect::<BTreeSet<_>>();
    let unreviewed = kinds
        .iter()
        .filter(|(_, kind)| corpus.kinds.contains(kind))
        .map(|(path, _)| page_address(path))
        .filter(|path| !receipts.entries.contains_key(path) && !listed.contains(path))
        .collect::<BTreeSet<_>>();
    receipts.pending.extend(unreviewed);
    let after = serde_json::to_string_pretty(&receipts).map_err(error)? + "\n";
    // The reviews publish after every guard of what the assessments read.
    plan.extend(publication);
    plan.publish_expected(root, STATE, before, after)
        .map_err(error)?;
    read.check().map_err(GraphError::from)?;
    session.apply(plan)?;
    Ok(AuditRecordResult {
        recorded: recorded.into_iter().collect(),
        reviews: addresses,
        resolved,
    })
}

/// Plans resolving `settled`'s review, the scoped `review` of `subject`, exactly as its capture
/// read it, in place of the plan's pins of those bytes, and returns the dependency the resolved
/// page gives the subject, read as a capture reads it once published.
fn plan_resolution(
    root: &Path,
    dirs: &VaultDirs,
    subject: &str,
    review: &AuditReviewDependency,
    settled: &AuditResolution,
    plan: &mut MutationPlan,
    read: &lk_vault::ReadControl,
) -> Result<AuditReviewDependency, GraphError> {
    read.check().map_err(GraphError::from)?;
    let owner = review
        .owner
        .as_deref()
        .expect("a validated resolution has an owner");
    let raw = read
        .read_to_string(&lk_vault::page_path(root, Path::new(owner)).map_err(error)?)
        .map_err(GraphError::from)?;
    if review.file_revision.as_deref() != Some(file_revision(&raw).as_str()) {
        return Err(GraphError::AuditInputChanged(owner.to_owned()));
    }
    let resolved = lk_vault::plan_review_resolution(root, owner, &raw, &settled.resolution, plan)
        .map_err(|failure| match failure {
        lk_vault::VaultError::ReviewRefused(reason) => {
            AuditAssessmentError::ReviewRefused { reason }.into()
        }
        failure => GraphError::from(failure),
    })?;
    let mut dependency = published_review_dependency(root, dirs, subject, owner, &resolved, read)?
        .ok_or_else(|| {
            error(format!(
                "resolved review {owner} no longer names its subject"
            ))
        })?;
    dependency.owner = Some(owner.to_owned());
    Ok(dependency)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    static ALL_KINDS: std::sync::LazyLock<BTreeSet<AuditSubjectKind>> =
        std::sync::LazyLock::new(|| BTreeSet::from(SUBJECT_KINDS));
    static ALL: std::sync::LazyLock<AuditCorpus<'static>> =
        std::sync::LazyLock::new(|| AuditCorpus {
            kinds: &ALL_KINDS,
            min_sources: 0,
        });

    fn write(root: &Path, path: &str, body: &str) {
        let destination = root.join(path);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::write(destination, body).unwrap();
    }
    fn scan(root: &Path) -> Vec<ScannedPage> {
        crate::scan::scan_vault(root, false).unwrap()
    }

    #[test]
    fn short_query_rosters_bound_context_and_preserve_complete_synthesis_matches() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dirs = VaultDirs::default();
        let read = lk_vault::ReadControl::default();
        let subject = "wiki/concepts/대상.md";
        let identity = "wiki/concepts/규정.md";
        let tied = (0..SYNTHESIS_CANDIDATES_PER_QUERY + 2)
            .map(|i| format!("wiki/documents/{i:03}/문서.md"))
            .collect::<Vec<_>>();
        for path in [subject, identity] {
            write(
                root,
                path,
                "---\ntype: concept\ntitle: 정책\n---\n## 요약\n규정의 이름이다.\n",
            );
        }
        for path in &tied {
            write(
                root,
                path,
                "---\ntype: document\n---\n## 요약\n정책을 검토한다.\n",
            );
        }
        let pages = scan(root);
        let query = lk_vault::DiscoveryQuery {
            query: "정책".into(),
            phrase: false,
            spacing: false,
        };
        let queries = vec![query.clone()];
        let session = MutationSession::acquire(root).unwrap();
        record_discovery(
            &session,
            &dirs,
            &pages,
            AuditDiscoveryRequest {
                path: subject.into(),
                file_revision: file_revision(&std::fs::read_to_string(root.join(subject)).unwrap()),
                queries,
            },
        )
        .unwrap();
        let selected = [subject.to_string()];
        let synthesis = |pages: &[ScannedPage]| {
            load_synthesis_inputs_controlled(root, &dirs, pages, &selected, &read)
                .unwrap()
                .candidates
                .remove(0)
        };
        let live = synthesis(&pages);
        lk_vault::prepare_search(&session, &dirs).unwrap();
        let indexed = synthesis(&pages);
        assert_eq!(indexed.input_revision, live.input_revision);
        assert_eq!(indexed.currency_revision, live.currency_revision);
        let discovery = indexed.discovery.unwrap();
        let live_discovery = live.discovery.unwrap();
        assert_eq!(discovery.matches, live_discovery.matches);
        assert_eq!(discovery.ranked, live_discovery.ranked);
        assert_eq!(
            discovery
                .matches
                .iter()
                .map(|c| c.path.as_str())
                .collect::<Vec<_>>(),
            std::iter::once(identity)
                .chain(tied.iter().map(String::as_str))
                .collect::<Vec<_>>()
        );
        let ranked = discovery.ranked.unwrap();
        assert_eq!(ranked[0].0, query);
        assert_eq!(
            ranked[0]
                .1
                .iter()
                .map(|m| (m.citation.path.as_str(), m.identity))
                .collect::<Vec<_>>(),
            std::iter::once((identity, true))
                .chain(
                    tied[..SYNTHESIS_CANDIDATES_PER_QUERY]
                        .iter()
                        .map(|path| (path.as_str(), false))
                )
                .collect::<Vec<_>>()
        );

        let audit = load_selected_inputs_controlled(root, &dirs, &pages, &selected, &read)
            .unwrap()
            .remove(0);
        assert_eq!(
            audit
                .discovery
                .unwrap()
                .matches
                .iter()
                .map(|c| c.path.as_str())
                .collect::<Vec<_>>(),
            std::iter::once(identity)
                .chain(
                    tied[..AUDIT_CANDIDATES_PER_QUERY]
                        .iter()
                        .map(String::as_str)
                )
                .collect::<Vec<_>>()
        );
        let outside_roster = &tied[SYNTHESIS_CANDIDATES_PER_QUERY];
        write(
            root,
            outside_roster,
            "---\ntype: document\n---\n## 요약\n정책을 검토한다. 추가 설명.\n",
        );
        let changed = synthesis(&scan(root));
        assert_ne!(changed.input_revision, indexed.input_revision);
        let changed_discovery = changed.discovery.unwrap();
        assert_eq!(changed_discovery.ranked.unwrap(), ranked);
        assert_eq!(
            changed_discovery
                .matches
                .iter()
                .map(|citation| &citation.path)
                .collect::<Vec<_>>(),
            discovery
                .matches
                .iter()
                .map(|citation| &citation.path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn invalid_review_dependencies_take_priority_over_reassessment() {
        let assessment = AuditAssessment {
            path: "wiki/concepts/subject.md".into(),
            file_revision: "file".into(),
            input_revision: "input".into(),
            disposition: AuditDisposition::Reviewed,
            reason: "Scoped assessment.".into(),
            reviews: Vec::new(),
            review_refs: Vec::new(),
            resolutions: Vec::new(),
        };
        for state in [AuditReviewState::Missing, AuditReviewState::Invalid] {
            let mut reviews =
                [AuditReviewState::NeedsReassessment, state].map(|state| AuditReviewDependency {
                    path: format!("wiki/explorations/{state:?}.md"),
                    owner: None,
                    file_revision: None,
                    source_revision: None,
                    state,
                    errors: Vec::new(),
                    evidence: Vec::new(),
                    unedited_publisher: None,
                });
            for _ in 0..2 {
                assert!(matches!(
                    validate_assessment_reviews(&reviews, &[], &assessment),
                    Err(AuditAssessmentError::ReviewNotCurrent { state: actual, .. }) if actual == state
                ));
                reviews.reverse();
            }
        }
    }

    #[test]
    fn exact_available_planning_preserves_coverage_pending_and_ready_input_union() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let selection = [
            "wiki/documents/a.md".to_owned(),
            "wiki/documents/b.md".to_owned(),
        ];
        for path in &selection {
            write(
                root.path(),
                path,
                &format!("---\ntype: document\ntitle: {path}\n---\nAuthored observation.\n"),
            );
        }
        let pages = scan(root.path());
        let session = MutationSession::acquire(root.path()).unwrap();
        admit_available_partitioned(
            &session,
            &dirs,
            *ALL,
            &pages,
            2,
            u64::MAX,
            &mut |_| Ok(true),
            &mut |_| Ok(true),
            |_, _| Ok(()),
        )
        .unwrap();
        let state = std::fs::read(root.path().join(STATE)).unwrap();
        let mut checked = Vec::new();
        let selected = plan_selected_available_partitioned(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            2,
            &selection,
            u64::MAX,
            &mut |candidate| {
                checked.push(candidate.path.clone());
                Ok(candidate.path == selection[1])
            },
        )
        .unwrap();
        assert_eq!(checked, selection);
        assert_eq!(selected.total, 2);
        assert_eq!(selected.unreviewed, 2);
        assert_eq!(
            selected.counts_by_kind[&AuditSubjectKind::Document].total,
            2
        );
        assert_eq!(
            serde_json::to_value(&selected).unwrap()["coverage_scope"],
            "selection"
        );
        assert_eq!(selected.candidates.len(), 1);
        assert_eq!(selected.candidates[0].path, selection[1]);
        let expected = plan_selected_partitioned(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            1,
            &selection[1..],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(selected.input.bytes, expected.input.bytes);
        assert_eq!(selected.input.pages, 1);
        let unavailable = plan_selected_available_partitioned(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            2,
            &selection,
            u64::MAX,
            &mut |_| Ok(false),
        )
        .unwrap();
        assert!(unavailable.candidates.is_empty());
        assert_eq!(unavailable.total, 2);
        assert_eq!(unavailable.input.bytes, 0);
        assert_eq!(unavailable.input.pages, 0);
        assert!(
            plan_selected_available_partitioned(
                root.path(),
                &dirs,
                *ALL,
                &pages,
                2,
                &selection,
                u64::MAX,
                &mut |_| Err(error("unreadable input"))
            )
            .is_err()
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), state);
    }

    fn assessment(candidate: &AuditCandidate) -> AuditAssessment {
        AuditAssessment {path:candidate.path.clone(),file_revision:candidate.file_revision.clone(),input_revision:candidate.input_revision.clone(),disposition:AuditDisposition::Reviewed,reason:"Read the complete source and concept; the scoped claim and relationship are supported.".into(),reviews:vec![],review_refs:vec![],resolutions:vec![]}
    }

    /// `candidate`'s follow-up, resting on every open review scoped to it.
    fn follow_up(candidate: &AuditCandidate) -> AuditAssessment {
        AuditAssessment {
            disposition: AuditDisposition::FollowUp,
            review_refs: candidate
                .reviews
                .iter()
                .filter(|review| review.state == AuditReviewState::Open)
                .map(|review| review.path.clone())
                .collect(),
            ..assessment(candidate)
        }
    }

    fn review_body(subject: &str, evidence: &str, revision: &str) -> String {
        format!(
            "---\ntype: exploration\nupdated: 2026-01-01\nreview: {}\n---\n## Judgment\nThe claim needs a documented follow-up.\n",
            json!({"status":"open","subjects":[subject],"evidence":[{"path":evidence,"revision":revision}],"resolution":null})
        )
    }

    #[cfg(unix)]
    #[test]
    fn audit_settlement_counts_each_review_owner_once() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let dirs = VaultDirs::default();
        let subject = "wiki/documents/retries.md";
        let review = "wiki/explorations/finding.md";
        let alias = "wiki/explorations/finding-alias.md";
        let raw = format!("---\ntype: document\nknowledge_review: {alias}\n---\nRetry once.\n");
        write(root, subject, &raw);
        let revision = source_revision(&lk_vault::parse_page(&raw).unwrap());
        let render = |metadata: &serde_json::Value| {
            format!(
                "---\ntype: exploration\ntitle: Retries\nreview: {metadata}\n---\nExplain the retry limit.\n"
            )
        };
        let mut metadata = json!({"status":"open","kind":"conflict","subjects":[subject],
            "evidence":[{"path":subject,"revision":revision}],"resolution":null});
        metadata["publication_digest"] = json!(lk_vault::publication_digest(
            &lk_vault::parse_page(&render(&metadata)).unwrap()
        ));
        let sealed = render(&metadata);
        write(root, review, &sealed);
        std::os::unix::fs::symlink("finding.md", root.join(alias)).unwrap();
        let selected = || {
            plan_selected(
                root,
                &dirs,
                *ALL,
                &scan(root),
                1,
                &[subject.into()],
                u64::MAX,
            )
            .unwrap()
        };
        let plan = selected();
        let candidate = &plan.candidates[0];
        assert_eq!(
            candidate
                .reviews
                .iter()
                .map(|review| review.path.as_str())
                .collect::<Vec<_>>(),
            [alias, review]
        );
        assert!(candidate.reviews.iter().all(|review| {
            review.state == AuditReviewState::Open
                && review.unedited_publisher == Some(lk_vault::ReviewPublisher::Audit)
        }));
        let resolution = AuditResolution {
            review: alias.into(),
            resolution: "The subject now states the limit.".into(),
        };
        let mut verdict = assessment(candidate);
        verdict.disposition = AuditDisposition::FollowUp;
        verdict.review_refs = vec![review.into()];
        verdict.resolutions = vec![resolution.clone()];
        assert!(matches!(
            check_review_settlement(&candidate.reviews, verdict.disposition, &verdict.review_refs,
                &verdict.resolutions, false),
            Err(AuditAssessmentError::ReviewNotResolvable { review }) if review == alias
        ));
        let record_assessment = |verdict| {
            record(
                &MutationSession::acquire(root).unwrap(),
                &dirs,
                *ALL,
                &scan(root),
                vec![verdict].into(),
                u64::MAX,
            )
        };
        assert!(matches!(
            record_assessment(verdict),
            Err(GraphError::AuditAssessment(AuditAssessmentError::ReviewNotResolvable {
                review
            })) if review == alias
        ));
        assert_eq!(std::fs::read_to_string(root.join(review)).unwrap(), sealed);

        let mut verdict = assessment(candidate);
        verdict.resolutions = vec![resolution];
        record_assessment(verdict).unwrap();
        assert_eq!(selected().candidates[0].reason, AuditReason::Current);
    }

    fn assert_review_checkpoint_parity(root: &Path, dirs: &VaultDirs, paths: &[&str]) {
        let pages = paths
            .iter()
            .map(|path| {
                let raw = std::fs::read_to_string(root.join(path)).unwrap();
                ((*path).into(), lk_vault::parse_page(&raw).unwrap())
            })
            .collect();
        let expected = review_dependencies(root, dirs, &pages).unwrap();
        let actual = review_dependencies_with_reports(
            root,
            &pages,
            lk_vault::list_reviews(root, dirs).unwrap(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_vec(&expected).unwrap(),
            serde_json::to_vec(&actual).unwrap()
        );
        let read = lk_vault::ReadControl::default();
        let mut inventory = lk_vault::ReviewInventory::load_controlled(root, dirs, &read).unwrap();
        let actual =
            review_dependencies_with_inventory(root, &pages, &mut inventory, &read).unwrap();
        assert_eq!(
            serde_json::to_vec(&expected).unwrap(),
            serde_json::to_vec(&actual).unwrap()
        );
        for (path, page) in pages {
            let actual = review_dependencies_with_inventory(
                root,
                &BTreeMap::from([(path.clone(), page)]),
                &mut inventory,
                &read,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_vec(&expected[&path]).unwrap(),
                serde_json::to_vec(&actual[&path]).unwrap()
            );
        }
    }

    #[test]
    fn controlled_audit_cancellation_discards_admission_and_cached_review_reads() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/a.md";
        let body = "---\ntype: document\n---\nA claim.\n";
        write(root.path(), path, body);
        let cancelled = Arc::new(AtomicBool::new(false));
        let read = lk_vault::ReadControl::new(cancelled.clone());
        let pages = scan(root.path());
        let session = MutationSession::acquire(root.path()).unwrap();
        let result = admit_available_partitioned_controlled(
            &session,
            &dirs,
            *ALL,
            &pages,
            1,
            u64::MAX,
            &mut |_| {
                cancelled.store(true, Ordering::Relaxed);
                Ok(true)
            },
            &mut |_| panic!("cancelled readiness cannot admit work"),
            |_, _| panic!("cancelled admission cannot publish"),
            &read,
        );
        assert!(matches!(result, Err(GraphError::Cancelled)));
        assert!(!root.path().join(STATE).exists());
        assert!(matches!(
            load_selected_inputs_controlled(root.path(), &dirs, &pages, &[], &read),
            Err(GraphError::Cancelled)
        ));
        assert!(matches!(
            crate::scan::scan_vault_controlled(root.path(), false, &read),
            Err(GraphError::Cancelled)
        ));
        cancelled.store(false, Ordering::Relaxed);
        let mut inventory =
            lk_vault::ReviewInventory::load_controlled(root.path(), &dirs, &read).unwrap();
        let subjects = BTreeMap::from([(path.into(), lk_vault::parse_page(body).unwrap())]);
        assert!(
            review_dependencies_with_inventory(root.path(), &subjects, &mut inventory, &read)
                .unwrap()[path]
                .is_empty()
        );
        cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            review_dependencies_with_inventory(root.path(), &subjects, &mut inventory, &read),
            Err(GraphError::Cancelled)
        ));
        assert!(matches!(
            GraphError::Cancelled.into_vault_error(),
            lk_vault::VaultError::Cancelled
        ));
        cancelled.store(false, Ordering::Relaxed);
        let foreign = tempfile::tempdir().unwrap();
        assert!(
            review_dependencies_with_inventory(
                foreign.path(),
                &BTreeMap::new(),
                &mut inventory,
                &read
            )
            .is_err()
        );
        let selected = plan(root.path(), &dirs, *ALL, &pages, 1, u64::MAX).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &pages,
            AuditResults::from(vec![assessment(&selected.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        cancelled.store(true, Ordering::Relaxed);
        let verification = verify_batch_controlled(
            root.path(),
            &dirs,
            &pages,
            &selected.candidates,
            &lk_core::execution::WorkflowId::from_bytes([7; 16]),
            &read,
        );
        assert!(matches!(verification, Err(GraphError::Cancelled)));
        cancelled.store(false, Ordering::Relaxed);
        let verification = verify_batch_with_readiness_controlled(
            root.path(),
            &dirs,
            &pages,
            &selected.candidates,
            &lk_core::execution::WorkflowId::from_bytes([7; 16]),
            |_| {
                cancelled.store(true, Ordering::Relaxed);
                Err(error("readiness failed"))
            },
            &read,
        );
        assert!(matches!(verification, Err(GraphError::Cancelled)));
    }

    #[test]
    fn selected_inputs_match_individual_plans_in_requested_order_and_scope() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let a = "wiki/concepts/a.md";
        let b = "wiki/concepts/b.md";
        let source = "wiki/documents/source.md";
        let unrelated = "wiki/documents/unrelated.md";
        let source_body = "---\ntype: document\n---\nProduction retention evidence.\n[A](../concepts/a.md) [B](../concepts/b.md)\n";
        write(root.path(), a, "---\ntype: concept\n---\nA claim.\n");
        write(root.path(), b, "---\ntype: concept\n---\nB claim.\n");
        write(root.path(), source, source_body);
        write(
            root.path(),
            unrelated,
            "---\ntype: document\n---\nUnrelated.\n",
        );
        write(
            root.path(),
            "wiki/explorations/review.md",
            &review_body(
                a,
                source,
                &source_revision(&lk_vault::parse_page(source_body).unwrap()),
            ),
        );
        let pages = scan(root.path());
        let session = MutationSession::acquire(root.path()).unwrap();
        let initial = plan_selected(root.path(), &dirs, *ALL, &pages, 1, &[a.into()], u64::MAX)
            .unwrap()
            .candidates
            .remove(0);
        record_discovery(
            &session,
            &dirs,
            &pages,
            AuditDiscoveryRequest {
                path: a.into(),
                file_revision: initial.file_revision,
                queries: vec![lk_vault::DiscoveryQuery {
                    query: "production retention".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let (_, mut receipts) = load(root.path()).unwrap();
        for path in [a, b] {
            let candidate = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &pages,
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap()
            .candidates
            .remove(0);
            receipts
                .currency
                .insert(path.into(), candidate.currency_revision.clone());
            receipts.entries.insert(path.into(), assessment(&candidate));
        }
        receipts.discovery.insert(
            unrelated.into(),
            DiscoveryPlan {
                subject_revision: pages
                    .iter()
                    .find(|page| page.path == Path::new(unrelated))
                    .unwrap()
                    .revision
                    .clone()
                    .unwrap(),
                queries: Vec::new(),
                selection: selection::SelectionPlan::default(),
            },
        );
        write(
            root.path(),
            STATE,
            &serde_json::to_string(&receipts).unwrap(),
        );
        write(
            root.path(),
            b,
            "---\ntype: concept\n---\nChanged B claim.\n",
        );
        let pages = scan(root.path());
        let selection = [source, b, a].map(str::to_owned);
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        let expected = selection
            .iter()
            .map(|path| {
                plan_selected(
                    root.path(),
                    &dirs,
                    *ALL,
                    &pages,
                    1,
                    std::slice::from_ref(path),
                    u64::MAX,
                )
                .unwrap()
                .candidates
                .remove(0)
            })
            .collect::<Vec<_>>();
        let actual = load_selected_inputs(root.path(), &dirs, &pages, &selection).unwrap();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(
            json!(
                actual
                    .iter()
                    .map(|candidate| candidate.reason)
                    .collect::<Vec<_>>()
            ),
            json!(["unreviewed", "changed", "current"])
        );
        assert_eq!(actual[2].evidence.len(), 1);
        assert_eq!(actual[2].reviews.len(), 1);
        assert!(actual[2].discovery.is_some());
        assert_eq!(actual[0].related_pages.len(), 2);
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
    }

    #[test]
    fn selected_inputs_have_no_audit_batch_limit_and_reject_inexact_selection() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let selection = (0..101)
            .rev()
            .map(|number| {
                let path = format!("wiki/concepts/subject-{number:03}.md");
                write(root.path(), &path, "---\ntype: concept\n---\nA claim.\n");
                path
            })
            .collect::<Vec<_>>();
        let pages = scan(root.path());
        let actual = load_selected_inputs(root.path(), &dirs, &pages, &selection).unwrap();
        assert_eq!(
            actual
                .iter()
                .map(|candidate| &candidate.path)
                .collect::<Vec<_>>(),
            selection.iter().collect::<Vec<_>>()
        );
        assert!(
            plan_selected(root.path(), &dirs, *ALL, &pages, 101, &selection, u64::MAX).is_err()
        );
        assert!(
            load_selected_inputs(
                root.path(),
                &dirs,
                &pages,
                &[selection[0].clone(), selection[0].clone()],
            )
            .is_err()
        );
        assert!(
            load_selected_inputs(
                root.path(),
                &dirs,
                &pages,
                &["wiki/concepts/missing.md".into()]
            )
            .is_err()
        );
        assert!(
            load_selected_inputs(root.path(), &dirs, &pages, &[])
                .unwrap()
                .is_empty()
        );
        assert!(!root.path().join(STATE).exists());
    }

    #[test]
    fn selected_inputs_preserve_subject_evidence_and_review_mutation_guards() {
        let dirs = VaultDirs::default();
        let subject = "wiki/concepts/a.md";
        let source = "wiki/documents/source.md";
        let review = "wiki/explorations/review.md";
        for changed in [subject, source, review] {
            let root = tempfile::tempdir().unwrap();
            let source_body = "---\ntype: document\n---\nSource evidence.\n[A](../concepts/a.md)\n";
            write(root.path(), subject, "---\ntype: concept\n---\nA claim.\n");
            write(root.path(), source, source_body);
            write(
                root.path(),
                review,
                &review_body(
                    subject,
                    source,
                    &source_revision(&lk_vault::parse_page(source_body).unwrap()),
                ),
            );
            let pages = scan(root.path());
            let selected =
                load_selected_inputs(root.path(), &dirs, &pages, &[subject.into()]).unwrap();
            let raw = std::fs::read_to_string(root.path().join(changed)).unwrap();
            write(root.path(), changed, &(raw + "Changed after capture.\n"));
            assert!(
                measure_inputs(root.path(), &selected, u64::MAX).is_err(),
                "{changed}"
            );
            assert!(
                guard_candidate(&mut MutationPlan::default(), root.path(), &selected[0]).is_err(),
                "{changed}"
            );
            if changed != review {
                assert!(
                    load_selected_inputs(root.path(), &dirs, &pages, &[subject.into()]).is_err(),
                    "{changed}"
                );
            }
        }
    }

    #[test]
    fn shared_review_reports_reject_changed_metadata_and_evidence() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/topic.md";
        let source = "wiki/documents/source.md";
        let review = "wiki/explorations/review.md";
        let body = "---\ntype: concept\n---\nA claim.\n";
        write(root.path(), path, body);
        write(root.path(), source, "Source evidence.\n");
        let revision = source_revision(&lk_vault::parse_page("Source evidence.\n").unwrap());
        let raw = review_body(path, source, &revision);
        write(root.path(), review, &raw);
        let pages = BTreeMap::from([(path.into(), lk_vault::parse_page(body).unwrap())]);
        let reports = lk_vault::list_reviews(root.path(), &dirs).unwrap();
        write(
            root.path(),
            review,
            &raw.replace("\"open\"", "\"resolved\""),
        );
        assert!(review_dependencies_with_reports(root.path(), &pages, reports).is_err());
        write(root.path(), review, &raw);
        let reports = lk_vault::list_reviews(root.path(), &dirs).unwrap();
        write(root.path(), source, "Changed source evidence.\n");
        assert!(review_dependencies_with_reports(root.path(), &pages, reports).is_err());
        assert_review_checkpoint_parity(root.path(), &dirs, &[path]);
    }

    #[test]
    fn readiness_coverage_uses_the_captured_subjects_without_measuring_a_batch() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for name in ["ready", "waiting"] {
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                "---\ntype: document\n---\nRetained source.\n",
            );
        }
        let pages = scan(root.path());
        let mut checked = BTreeSet::new();
        let captured = coverage_with_readiness(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            |candidate| {
                assert!(checked.insert(candidate.path.clone()));
                if candidate.path == "wiki/documents/ready.md" {
                    let page = root.path().join(&candidate.path);
                    std::fs::remove_file(&page).unwrap();
                    std::fs::create_dir(page).unwrap();
                }
                Ok(())
            },
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(checked.len(), 2);
        assert_eq!((captured.total, captured.unreviewed), (2, 2));
        assert!(!root.path().join(STATE).exists());
    }

    #[test]
    fn unavailable_pending_subjects_do_not_block_later_ready_work_or_claim_completion() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for name in ["a", "b", "c"] {
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                "---\ntype: document\n---\nRetained source.\n",
            );
        }
        let files = scan(root.path());
        let selected = plan_available_partitioned(
            root.path(),
            &dirs,
            *ALL,
            &files,
            1,
            u64::MAX,
            &mut |candidate| Ok(candidate.path.ends_with("/c.md")),
        )
        .unwrap();
        assert_eq!(selected.total, 3);
        assert_eq!(selected.unreviewed, 3);
        assert_eq!(selected.reviewed_current, 0);
        assert_eq!(selected.candidates.len(), 1);
        assert_eq!(selected.candidates[0].path, "wiki/documents/c.md");
        assert!(
            !root.path().join(STATE).exists(),
            "planning must not move durable pending order or create receipts"
        );
        let resumed = plan_partitioned(root.path(), &dirs, *ALL, &files, 1, u64::MAX).unwrap();
        assert_eq!(resumed.candidates[0].path, "wiki/documents/a.md");
    }

    #[test]
    fn admission_preserves_discovery_order_without_receipts_or_class_turns() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let z = "wiki/documents/z.md";
        let a = "wiki/documents/a.md";
        let zero = "wiki/documents/0.md";
        let body = "---\ntype: document\n---\nA complete authored source.\n";
        write(root.path(), z, body);
        let planned =
            plan_partitioned(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(planned.candidates[0].path, z);
        assert!(!root.path().join(STATE).exists());
        let session = MutationSession::acquire(root.path()).unwrap();
        let admitted = admit_available_partitioned(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            u64::MAX,
            &mut |_| Ok(true),
            &mut |_| Ok(true),
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(admitted.candidates[0].path, z);
        let (before, receipts) = load(root.path()).unwrap();
        assert_eq!(receipts.pending, [z]);
        assert!(receipts.entries.is_empty());
        assert!(receipts.discovery.is_empty());
        assert!(matches!(receipts.next_class, AuditClass::Changed));

        for path in [a, zero] {
            write(root.path(), path, body);
        }
        let resumed =
            plan_partitioned(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(resumed.candidates[0].path, z);
        assert_eq!(load(root.path()).unwrap().0, before);
        let deferred = admit_available_partitioned(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            u64::MAX,
            &mut |candidate| Ok(candidate.path == a),
            &mut |_| Ok(true),
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(deferred.candidates[0].path, a);
        assert_eq!(deferred.unreviewed, 3);
        assert_eq!(deferred.reviewed_current, 0);
        let (_, receipts) = load(root.path()).unwrap();
        assert_eq!(receipts.pending, [z, zero, a]);
        assert!(receipts.entries.is_empty());
        assert!(matches!(receipts.next_class, AuditClass::Changed));
        let ready =
            plan_partitioned(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(ready.candidates[0].path, z);

        let mut checked = Vec::new();
        let mut readiness_checked = Vec::new();
        let admitted = admit_available_partitioned(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            u64::MAX,
            &mut |candidate| {
                readiness_checked.push(candidate.path.clone());
                Ok(true)
            },
            &mut |candidate| {
                checked.push(candidate.path.clone());
                Ok(candidate.path != z)
            },
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(admitted.candidates[0].path, zero);
        assert_eq!(checked, [z, zero]);
        assert_eq!(readiness_checked, [z, zero]);
        let (before, receipts) = load(root.path()).unwrap();
        assert_eq!(receipts.pending, [z, zero, a]);
        assert!(receipts.entries.is_empty());
        assert!(matches!(receipts.next_class, AuditClass::Changed));
        let all_held = admit_available_partitioned(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            u64::MAX,
            &mut |_| Ok(true),
            &mut |_| Ok(false),
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(all_held.candidates.is_empty());
        assert_eq!(all_held.total, 3);
        assert_eq!(all_held.unreviewed, 3);
        assert_eq!(load(root.path()).unwrap().0, before);
        let failed = admit_available_partitioned(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            u64::MAX,
            &mut |_| Ok(true),
            &mut |_| Err(error("unreadable processing state")),
            |_, _| Ok(()),
        );
        assert!(
            failed
                .err()
                .unwrap()
                .to_string()
                .contains("unreadable processing state")
        );
        assert_eq!(load(root.path()).unwrap().0, before);
    }

    #[test]
    fn admission_refuses_changed_selected_dependencies_before_reserving() {
        for changed in [
            "wiki/documents/subject.md",
            "wiki/explorations/review.md",
            "evidence.md",
        ] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let subject = "wiki/documents/subject.md";
            let evidence = "---\ntype: document\n---\nA scoped source statement.\n";
            write(
                root.path(),
                subject,
                "---\ntype: document\n---\nThe source under assessment.\n",
            );
            write(root.path(), "evidence.md", evidence);
            write(
                root.path(),
                "wiki/explorations/review.md",
                &review_body(
                    subject,
                    "evidence.md",
                    &source_revision(&lk_vault::parse_page(evidence).unwrap()),
                ),
            );
            let session = MutationSession::acquire(root.path()).unwrap();
            let rejected = admit_available_partitioned(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                u64::MAX,
                &mut |_| Ok(true),
                &mut |_| Ok(true),
                |_, _| {
                    let raw = std::fs::read_to_string(root.path().join(changed)).unwrap();
                    write(root.path(), changed, &(raw + "Changed after selection.\n"));
                    Ok(())
                },
            )
            .err()
            .unwrap();
            assert!(
                rejected.to_string().contains("changed"),
                "{changed}: {rejected}"
            );
            assert!(!root.path().join(STATE).exists());
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    #[test]
    fn selected_discovery_does_not_evaluate_unrelated_recipes_or_claim_corpus_coverage() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let a = "wiki/documents/a.md";
        let b = "wiki/documents/b.md";
        write(
            root.path(),
            a,
            "---\ntype: document\n---\nProduction order retention is 30 days.\n",
        );
        write(
            root.path(),
            b,
            "---\ntype: document\n---\nDifferent knowledge.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let files = scan(root.path());
        let initial =
            plan_selected(root.path(), &dirs, *ALL, &files, 1, &[a.into()], u64::MAX).unwrap();
        record_discovery(
            &session,
            &dirs,
            &files,
            AuditDiscoveryRequest {
                path: a.into(),
                file_revision: initial.candidates[0].file_revision.clone(),
                queries: vec![lk_vault::DiscoveryQuery {
                    query: "production order retention".into(),
                    phrase: false,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let (_, mut receipts) = load(root.path()).unwrap();
        receipts.discovery.insert(
            b.into(),
            DiscoveryPlan {
                subject_revision: files
                    .iter()
                    .find(|page| page.path == Path::new(b))
                    .unwrap()
                    .revision
                    .clone()
                    .unwrap(),
                queries: vec![lk_vault::DiscoveryQuery {
                    query: "different knowledge".into(),
                    phrase: false,
                    spacing: false,
                }],
                selection: selection::SelectionPlan::default(),
            },
        );
        write(
            root.path(),
            STATE,
            &serde_json::to_string(&receipts).unwrap(),
        );
        // A roster with no candidate seals its screening state without a decision.
        let limits = selection::ScreeningLimits {
            max_input_bytes: 65536,
            max_result_bytes: 32768,
            max_candidates: 20,
            max_batches: None,
        };
        let packet = selection::candidates(
            root.path(),
            &dirs,
            &files,
            a,
            limits,
            false,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(packet.request.is_none());
        selection::record(
            &session,
            &dirs,
            &files,
            packet.refresh.expect("an empty roster's state to seal"),
            limits,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        let selected =
            plan_selected(root.path(), &dirs, *ALL, &files, 1, &[a.into()], u64::MAX).unwrap();
        assert_eq!(selected.coverage_scope, AuditCoverageScope::Selection);
        assert_eq!(selected.total, 1);
        assert_eq!(selected.unreviewed, 1);
        assert_eq!(selected.candidates[0].path, a);
        assert!(selected.candidates[0].discovery.is_some());
        record(
            &session,
            &dirs,
            *ALL,
            &files,
            AuditResults::from(vec![assessment(&selected.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        let (_, mut receipts) = load(root.path()).unwrap();
        assert!(
            receipts.discovery.contains_key(b),
            "assessment publication must preserve other subjects' discovery plans"
        );
        assert_eq!(receipts.pending, [b]);
        receipts.discovery.get_mut(b).unwrap().queries.clear();
        write(
            root.path(),
            STATE,
            &serde_json::to_string(&receipts).unwrap(),
        );
        let selected =
            plan_selected(root.path(), &dirs, *ALL, &files, 1, &[a.into()], u64::MAX).unwrap();
        assert_eq!(selected.coverage_scope, AuditCoverageScope::Selection);
        assert_eq!(selected.total, 1);
        assert_eq!(selected.reviewed_current, 1);
        let resolved = resolve_batch_subjects(
            root.path(),
            &dirs,
            &files,
            &[
                selected.candidates[0].clone(),
                selected.candidates[0].clone(),
            ],
            &lk_core::execution::WorkflowId::from_bytes([7; 16]),
        )
        .unwrap();
        assert_eq!(resolved.len(), 2);
        for candidate in resolved {
            let BatchSubject::Current(candidate) = candidate else {
                panic!("a current subject resolves current");
            };
            assert_eq!(candidate.path, a);
            assert_eq!(
                candidate.input_revision,
                selected.candidates[0].input_revision
            );
        }
        assert!(
            plan(root.path(), &dirs, *ALL, &files, 1, u64::MAX)
                .err()
                .unwrap()
                .to_string()
                .contains("stored discovery")
        );
    }

    #[test]
    fn a_duplicated_ledger_key_refuses_every_audit_write_instead_of_dropping_a_value() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/subject.md";
        let raw = "---\ntype: document\ntitle: Subject\n---\nAn authored scope.\n";
        write(root.path(), path, raw);
        let recipe = |query: &str| {
            format!(
                r#"{{"subject_revision":"r","queries":[{{"query":"{query}","phrase":true,"spacing":false}}]}}"#
            )
        };
        let ledger = format!(
            r#"{{"entries":{{}},"pending":[],"next_class":"changed","discovery":{{"wiki/documents/other.md":{},"wiki/documents/other.md":{}}}}}"#,
            recipe("first"),
            recipe("second")
        );
        write(root.path(), STATE, &ledger);
        let session = MutationSession::acquire(root.path()).unwrap();
        let recorded = record_discovery(
            &session,
            &dirs,
            &scan(root.path()),
            AuditDiscoveryRequest {
                path: path.into(),
                file_revision: file_revision(raw),
                queries: vec![lk_vault::DiscoveryQuery {
                    query: "authored scope".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        );
        assert!(recorded.unwrap_err().to_string().contains("duplicate"));
        assert_eq!(
            std::fs::read_to_string(root.path().join(STATE)).unwrap(),
            ledger
        );
    }

    #[test]
    fn a_subject_edited_before_its_discovery_records_is_that_subjects_drift() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/subject.md";
        let raw = "---\ntype: document\ntitle: Subject\n---\nAn authored scope.\n";
        write(root.path(), path, raw);
        let pages = scan(root.path());
        write(
            root.path(),
            path,
            "---\ntype: document\ntitle: Subject\n---\nAn edited scope.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let refused = record_discovery(
            &session,
            &dirs,
            &pages,
            AuditDiscoveryRequest {
                path: path.into(),
                file_revision: file_revision(raw),
                queries: vec![lk_vault::DiscoveryQuery {
                    query: "authored scope".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                &refused,
                GraphError::AuditSubjectInputChanged { subject, input }
                    if subject == path && input == path
            ),
            "{refused}"
        );
    }

    #[test]
    fn initial_discovery_preserves_a_current_recipe_and_accepts_a_fresh_subject_revision() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/subject.md";
        let original = "---\ntype: document\ntitle: Subject\n---\nAn authored scope.\n";
        write(root.path(), path, original);
        let session = MutationSession::acquire(root.path()).unwrap();
        let request = |raw: &str, query: &str| AuditDiscoveryRequest {
            path: path.into(),
            file_revision: file_revision(raw),
            queries: vec![lk_vault::DiscoveryQuery {
                query: query.into(),
                phrase: true,
                spacing: false,
            }],
        };
        assert!(
            record_discovery_with_guard_controlled(
                &session,
                &dirs,
                &scan(root.path()),
                request(original, "authored scope"),
                DiscoveryWrite::IfMissing,
                |_| Ok(()),
                &lk_vault::ReadControl::default(),
            )
            .unwrap()
        );
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        assert!(
            !record_discovery_with_guard_controlled(
                &session,
                &dirs,
                &scan(root.path()),
                request(original, "another scope"),
                DiscoveryWrite::IfMissing,
                |_| Ok(()),
                &lk_vault::ReadControl::default(),
            )
            .unwrap()
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
        let changed = original.replace("authored", "changed");
        // An editor that saves the subject after its recipe was found current keeps the step out.
        let retired = record_discovery_with_guard_controlled(
            &session,
            &dirs,
            &scan(root.path()),
            request(original, "another scope"),
            DiscoveryWrite::IfMissing,
            |plan| {
                write(root.path(), path, &changed);
                plan.create("retired.md", "retired".into());
                Ok(())
            },
            &lk_vault::ReadControl::default(),
        );
        assert!(
            matches!(
                &retired,
                Err(GraphError::Vault(lk_vault::VaultError::MutationConflict(guarded)))
                    if guarded == Path::new(path)
            ),
            "{retired:?}"
        );
        assert!(
            record_discovery_with_guard_controlled(
                &session,
                &dirs,
                &scan(root.path()),
                request(original, "stale scope"),
                DiscoveryWrite::IfMissing,
                |_| Ok(()),
                &lk_vault::ReadControl::default(),
            )
            .is_err()
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
        assert!(
            record_discovery_with_guard_controlled(
                &session,
                &dirs,
                &scan(root.path()),
                request(&changed, "changed scope"),
                DiscoveryWrite::IfMissing,
                |_| Ok(()),
                &lk_vault::ReadControl::default(),
            )
            .unwrap()
        );
    }

    #[test]
    fn partitioned_selection_keeps_fair_scope_and_honest_complete_input_status() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/a.md";
        let body = "---\ntype: document\n---\nComplete source.\n";
        write(
            root.path(),
            path,
            &format!("{body}{}", "Long input.\n".repeat(50)),
        );
        write(root.path(), "wiki/documents/b.md", body);
        let pages = scan(root.path());
        let bounded = plan(root.path(), &dirs, *ALL, &pages, 1, body.len() as u64).unwrap();
        assert_eq!(bounded.candidates[0].path, "wiki/documents/b.md");
        assert_eq!(bounded.blocked_count, 1);
        let partitioned =
            plan_partitioned(root.path(), &dirs, *ALL, &pages, 1, body.len() as u64).unwrap();
        assert_eq!(partitioned.candidates[0].path, path);
        assert_eq!(partitioned.input.status, AuditInputStatus::Oversized);
        assert!(partitioned.blocked.is_empty());
        assert!(!root.path().join(STATE).exists());
        let selection = ["wiki/documents/b.md".into(), path.into()];
        let exact = plan_selected_partitioned(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            2,
            &selection,
            body.len() as u64,
        )
        .unwrap();
        assert_eq!(
            exact
                .candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>(),
            selection
        );
        assert_eq!(exact.input.status, AuditInputStatus::Oversized);
    }

    #[test]
    fn completed_work_is_per_assessment_and_shares_the_receipt_mutation() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let large = "wiki/documents/a.md";
        let small = "---\ntype: document\n---\nA complete source.\n";
        write(
            root.path(),
            large,
            &format!("{small}{}", "Long input.\n".repeat(50)),
        );
        for path in ["wiki/documents/b.md", "wiki/documents/c.md"] {
            write(root.path(), path, small);
        }
        let proof = ".lorekeeper/work/proof.json";
        write(root.path(), proof, "Completed work bytes.");
        let pages = scan(root.path());
        let selected =
            plan_partitioned(root.path(), &dirs, *ALL, &pages, 3, small.len() as u64).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let results = || {
            AuditResults::from(
                selected
                    .candidates
                    .iter()
                    .map(assessment)
                    .collect::<Vec<_>>(),
            )
        };
        let coverage = |assessment: &AuditAssessment,
                        _: &[lk_vault::ReviewPublication],
                        plan: &mut MutationPlan| {
            if assessment.path == large {
                plan.require(
                    proof,
                    "Completed work bytes.".into(),
                    lk_vault::Pin::Editable,
                );
                Ok(AuditReadCoverage::CompletedWork)
            } else {
                Ok(AuditReadCoverage::WholeInput)
            }
        };
        let failure = record_with_guard(
            &session,
            &dirs,
            *ALL,
            &pages,
            results(),
            small.len() as u64,
            coverage,
        )
        .unwrap_err();
        assert!(
            failure.to_string().contains("oversized"),
            "uncovered ordinary reads must retain their union bound"
        );
        assert!(!root.path().join(STATE).exists());
        let pair = [
            selected.candidates[0].clone(),
            selected.candidates[1].clone(),
        ];
        let results = || AuditResults::from(pair.iter().map(assessment).collect::<Vec<_>>());
        let rejected = record_with_guard(
            &session,
            &dirs,
            *ALL,
            &pages,
            results(),
            small.len() as u64,
            |assessment, _, plan| {
                if assessment.path == large {
                    plan.require(
                        proof,
                        "Wrong completed work bytes.".into(),
                        lk_vault::Pin::Editable,
                    );
                    Ok(AuditReadCoverage::CompletedWork)
                } else {
                    Ok(AuditReadCoverage::WholeInput)
                }
            },
        );
        assert!(
            rejected.is_err(),
            "proof guards must be applied with the canonical receipt"
        );
        assert!(!root.path().join(STATE).exists());
        record_with_guard(
            &session,
            &dirs,
            *ALL,
            &pages,
            results(),
            small.len() as u64,
            coverage,
        )
        .unwrap();
        let workflow = lk_core::execution::WorkflowId::from_bytes([9; 16]);
        std::fs::remove_file(root.path().join(proof)).unwrap();
        let verified = verify_batch(root.path(), &dirs, &pages, &pair, &workflow).unwrap();
        assert_eq!(verified.completed.len(), 2);
        assert!(verified.pending.is_empty());
        let receipt = std::fs::read(root.path().join(STATE)).unwrap();
        let mut checked = Vec::new();
        let unavailable = verify_batch_with_readiness_controlled(
            root.path(),
            &dirs,
            &pages,
            &pair,
            &workflow,
            |candidate| {
                checked.push(candidate.path.clone());
                Ok(candidate.path != large)
            },
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(checked.len(), 2);
        assert_eq!(unavailable.completed.len(), 1);
        assert_eq!(unavailable.pending, vec![large.to_string()]);
        let original = std::fs::read_to_string(root.path().join(large)).unwrap();
        let bookkeeping =
            original.replacen("type: document", "type: document\nupdated: 2026-11-12", 1);
        write(root.path(), large, &bookkeeping);
        let verified =
            verify_batch(root.path(), &dirs, &scan(root.path()), &pair, &workflow).unwrap();
        assert_eq!(verified.completed.len(), 2);
        assert!(verified.pending.is_empty());
        write(
            root.path(),
            large,
            &(bookkeeping + "\nA new authored claim.\n"),
        );
        let verified =
            verify_batch(root.path(), &dirs, &scan(root.path()), &pair, &workflow).unwrap();
        assert_eq!(verified.completed.len(), 1);
        assert_eq!(verified.pending, vec![large.to_string()]);
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), receipt);
    }

    #[test]
    #[cfg(unix)]
    fn symlink_subjects_record_public_addresses_and_reject_retargeted_reads() {
        for (kind, directory, format) in [
            (AuditSubjectKind::Concept, "wiki/concepts", "concept"),
            (AuditSubjectKind::Document, "wiki/documents", "document"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let alias = format!("{directory}/a-alias.md");
            let owner = format!("{directory}/z-owner.md");
            let other = format!("{directory}/other.md");
            let body = format!("---\ntype: {format}\n---\nThe captured authored subject.\n");
            write(root.path(), &owner, &body);
            write(root.path(), &other, &body.replace("captured", "different"));
            std::os::unix::fs::symlink("z-owner.md", root.path().join(&alias)).unwrap();
            let selected = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                std::slice::from_ref(&alias),
                u64::MAX,
            )
            .unwrap();
            let candidate = &selected.candidates[0];
            assert_eq!(candidate.kind, kind);
            assert_eq!(candidate.path, alias);
            let session = MutationSession::acquire(root.path()).unwrap();
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(candidate)]),
                u64::MAX,
            )
            .unwrap();
            assert!(
                std::fs::symlink_metadata(root.path().join(&alias))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            let before = std::fs::read(root.path().join(STATE)).unwrap();
            let prepared = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                std::slice::from_ref(&alias),
                u64::MAX,
            )
            .unwrap();
            std::fs::remove_file(root.path().join(&alias)).unwrap();
            std::os::unix::fs::symlink("other.md", root.path().join(&alias)).unwrap();
            let rejected = record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(&prepared.candidates[0])]),
                u64::MAX,
            )
            .unwrap_err();
            assert!(
                matches!(rejected, GraphError::AuditSubjectInputChanged { .. }),
                "a retargeted subject is an input change: {rejected}"
            );
            assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_direct_link_that_resolves_to_another_owner_makes_the_receipt_due() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let subject = "wiki/documents/subject.md";
        let page = "---\ntype: document\n---\nOne deployment region.\n";
        write(
            root.path(),
            subject,
            "---\ntype: document\n---\nThe scoped claim. [Spec](spec.md).\n",
        );
        // Two owners with identical bytes, so retargeting changes only which page the link
        // resolves to.
        write(root.path(), "wiki/documents/first.md", page);
        write(root.path(), "wiki/documents/second.md", page);
        let alias = root.path().join("wiki/documents/spec.md");
        std::os::unix::fs::symlink("first.md", &alias).unwrap();
        let candidate = || {
            load_selected_inputs(root.path(), &dirs, &scan(root.path()), &[subject.into()])
                .unwrap()
                .remove(0)
        };
        let first = candidate();
        assert_eq!(first.linked_pages[0].path, "wiki/documents/spec.md");
        record(
            &MutationSession::acquire(root.path()).unwrap(),
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&first)]),
            u64::MAX,
        )
        .unwrap();
        assert_eq!(candidate().reason, AuditReason::Current);
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink("second.md", &alias).unwrap();
        let retargeted = candidate();
        assert_eq!(retargeted.input_revision, first.input_revision);
        assert_ne!(retargeted.currency_revision, first.currency_revision);
        assert_eq!(retargeted.reason, AuditReason::Changed);
    }

    #[test]
    #[cfg(unix)]
    fn symlink_ordinary_evidence_and_context_use_guarded_owner_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let subject = "wiki/concepts/a.md";
        let context = "wiki/concepts/b-alias.md";
        let evidence = "wiki/documents/evidence-alias.md";
        write(
            root.path(),
            subject,
            "---\ntype: concept\n---\nThe scoped claim. [Context](b-alias.md).\n",
        );
        write(
            root.path(),
            "wiki/concepts/b-owner.md",
            "---\ntype: concept\n---\nContext for the scoped claim.\n",
        );
        write(
            root.path(),
            ".private/evidence.md",
            "---\ntype: document\n---\nThe [claim](../concepts/a.md) has supporting evidence.\n",
        );
        std::fs::create_dir_all(root.path().join("wiki/documents")).unwrap();
        std::os::unix::fs::symlink("b-owner.md", root.path().join(context)).unwrap();
        std::os::unix::fs::symlink("../../.private/evidence.md", root.path().join(evidence))
            .unwrap();
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[subject.into()],
            u64::MAX,
        )
        .unwrap();
        let candidate = &selected.candidates[0];
        assert_eq!(candidate.evidence[0].path, evidence);
        assert_eq!(candidate.related_pages[0].path, context);
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(candidate)]),
            u64::MAX,
        )
        .unwrap();
        for alias in [context, evidence] {
            assert!(
                std::fs::symlink_metadata(root.path().join(alias))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        let owner = root.path().join(".private/evidence.md");
        let old = std::fs::read_to_string(&owner).unwrap();
        std::fs::write(&owner, old.replace("supporting", "changed")).unwrap();
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(candidate)]),
                u64::MAX
            )
            .is_err()
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
    }

    #[test]
    fn uncited_documents_have_explicit_subject_kind_and_only_direct_context() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/team/source.md";
        let body = "---\ntype: document\ntitle: Source\n---\nAn authored source. [Topic](../../concepts/a.md), [context](../other.md), [self](source.md).\n";
        write(root.path(), path, body);
        write(
            root.path(),
            "wiki/concepts/a.md",
            "---\ntype: concept\n---\nA scoped claim.\n",
        );
        write(
            root.path(),
            "wiki/documents/other.md",
            "---\ntype: document\n---\nContext links [onward](third.md).\n",
        );
        write(
            root.path(),
            "wiki/documents/third.md",
            "---\ntype: document\n---\nTransitive context.\n",
        );
        write(
            root.path(),
            "wiki/documents/not-a-document.md",
            "---\ntype: exploration\n---\nNot a source document subject.\n",
        );
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        let candidate = &selected.candidates[0];
        assert_eq!(candidate.kind, AuditSubjectKind::Document);
        assert_eq!(candidate.path, path);
        assert!(
            candidate.evidence.is_empty(),
            "a document is not evidence for itself or for the content it links"
        );
        assert_eq!(
            candidate
                .related_pages
                .iter()
                .map(|page| page.path.as_str())
                .collect::<Vec<_>>(),
            vec!["wiki/concepts/a.md", "wiki/documents/other.md"]
        );
        assert_eq!(selected.input.pages, 3);
        assert_eq!(selected.coverage_scope, AuditCoverageScope::Selection);
        assert_eq!(selected.total, 1);
        assert_eq!(selected.counts_by_kind[&AuditSubjectKind::Concept].total, 0);
        assert_eq!(
            selected.counts_by_kind[&AuditSubjectKind::Document].unreviewed,
            1
        );
        let corpus = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(corpus.coverage_scope, AuditCoverageScope::Corpus);
        assert_eq!(corpus.total, 4);
        assert_eq!(corpus.counts_by_kind[&AuditSubjectKind::Concept].total, 1);
        assert_eq!(
            corpus.counts_by_kind[&AuditSubjectKind::Document].unreviewed,
            3
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(candidate)]),
            u64::MAX,
        )
        .unwrap();
        let current = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(current.candidates[0].reason, AuditReason::Current);
        assert_eq!(
            current.counts_by_kind[&AuditSubjectKind::Document].reviewed_current,
            1
        );
        // The document is the audit's own input; a page it links is context.
        for (changed, reason) in [
            (path, AuditReason::Changed),
            ("wiki/documents/other.md", AuditReason::Current),
        ] {
            let before = std::fs::read_to_string(root.path().join(changed)).unwrap();
            write(
                root.path(),
                changed,
                &format!("{before}Changed authored context.\n"),
            );
            let planned = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap();
            assert_eq!(planned.candidates[0].reason, reason, "{changed}");
            // Either way the earlier reads are no longer the page as it is.
            assert_ne!(
                planned.candidates[0].input_revision,
                candidate.input_revision
            );
            assert!(
                record(
                    &session,
                    &dirs,
                    *ALL,
                    &scan(root.path()),
                    AuditResults::from(vec![assessment(candidate)]),
                    u64::MAX
                )
                .is_err(),
                "{changed}"
            );
            write(root.path(), changed, &before);
        }
        let old = std::fs::read_to_string(root.path().join("wiki/documents/third.md")).unwrap();
        write(
            root.path(),
            "wiki/documents/third.md",
            &format!("{old}Unselected change.\n"),
        );
        let unchanged = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(unchanged.candidates[0].reason, AuditReason::Current);
        assert_eq!(
            unchanged.candidates[0].input_revision,
            candidate.input_revision
        );
    }

    #[test]
    fn a_follow_up_publishes_its_review_and_stays_current_against_it() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/report.md";
        let other = "wiki/documents/other.md";
        let body = "---\ntype: document\n---\nService X publication retries are advisory.\n";
        write(root.path(), path, body);
        write(root.path(), other, "---\ntype: document\n---\nUnrelated.\n");
        let selected = || {
            plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap()
        };
        let mut follow_up = assessment(&selected().candidates[0]);
        follow_up.disposition = AuditDisposition::FollowUp;
        let evidence = |page: &str| {
            let raw = std::fs::read_to_string(root.path().join(page)).unwrap();
            json!([{"path":page,"revision":source_revision(&lk_vault::parse_page(&raw).unwrap())}])
        };
        let review = |fields: serde_json::Value| {
            let mut metadata = json!({"status":"open","kind":"evidence-gap","subjects":[path],
                "resolution":null,"evidence":evidence(path)});
            for (key, value) in fields.as_object().unwrap() {
                metadata[key] = value.clone();
            }
            lk_vault::ReviewPublication {
                path: "wiki/explorations/retry-policy.md".into(),
                content: format!(
                    "---\ntype: exploration\ntitle: \"Retry policy\"\nreview: {metadata}\n---\nNo source supports the retry policy.\n"
                ),
            }
        };
        let record_with = |reviews: Vec<lk_vault::ReviewPublication>| {
            record(
                &MutationSession::acquire(root.path()).unwrap(),
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults {
                    assessments: vec![follow_up.clone()],
                    reviews,
                },
                u64::MAX,
            )
        };
        assert!(matches!(
            record_with(Vec::new()),
            Err(GraphError::AuditAssessment(
                AuditAssessmentError::FollowUpWithoutOpenReview
            ))
        ));
        let refused = |fields| match record_with(vec![review(fields)]) {
            Err(GraphError::AuditAssessment(refusal)) => refusal,
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            refused(json!({"status":"resolved","resolution":"A later source settles it."})),
            AuditAssessmentError::ReviewNotOpen { .. }
        ));
        assert!(matches!(
            refused(json!({"subjects":[path, other]})),
            AuditAssessmentError::ReviewSubjectNotFollowedUp { subject, .. } if subject == other
        ));
        assert!(matches!(
            refused(json!({"evidence":evidence(other)})),
            AuditAssessmentError::ReviewEvidenceUnread { evidence, .. } if evidence == other
        ));
        write(
            root.path(),
            "wiki/explorations/retry-policy.md",
            "Taken since.\n",
        );
        // An address the recording itself guards as absent is not one its review can take.
        let guarded = record_with_guard(
            &MutationSession::acquire(root.path()).unwrap(),
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults {
                assessments: vec![follow_up.clone()],
                reviews: vec![review(json!({}))],
            },
            u64::MAX,
            |_, _, plan| {
                plan.require_absent("wiki/explorations/retry-policy-2.md");
                Ok(AuditReadCoverage::WholeInput)
            },
        )
        .unwrap();
        assert_eq!(guarded.reviews, ["wiki/explorations/retry-policy-3.md"]);
        assert_eq!(
            selected().follow_up_current,
            1,
            "the receipt keys the scope its review completes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_evidence_read_under_one_spelling_is_read_under_every_spelling() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/documents/source.md",
            "---\ntype: document\n---\nText.\n",
        );
        write(root.path(), "wiki/documents/unread.md", "Unread.\n");
        write(
            root.path(),
            "wiki/concepts/term.md",
            "---\ntype: concept\n---\nTerm.\n",
        );
        std::os::unix::fs::symlink("documents", root.path().join("wiki/alias")).unwrap();
        std::os::unix::fs::symlink(
            "../concepts/term.md",
            root.path().join("wiki/documents/term.md"),
        )
        .unwrap();
        let citing = |path: &str| AuditReviewDependency {
            owner: None,
            path: "wiki/explorations/gap.md".into(),
            file_revision: None,
            source_revision: None,
            state: AuditReviewState::Open,
            errors: Vec::new(),
            evidence: vec![AuditReviewEvidence {
                recorded: Citation {
                    path: path.into(),
                    revision: "r".into(),
                    rss_event: None,
                },
                current: None,
                archived: None,
            }],
            unedited_publisher: None,
        };
        let read = BTreeSet::from(["wiki/alias/source.md", "wiki/concepts/term.md"]);
        check_review_evidence(
            root.path(),
            &read,
            ("wiki/concepts/subject.md", AuditSubjectKind::Concept),
            &[],
            &dirs,
            &citing("wiki/documents/source.md"),
        )
        .unwrap();
        assert!(matches!(
            check_review_evidence(
                root.path(),
                &read,
                ("wiki/concepts/subject.md", AuditSubjectKind::Concept),
                &[],
                &dirs,
                &citing("wiki/documents/unread.md")
            ),
            Err(GraphError::AuditAssessment(
                AuditAssessmentError::ReviewEvidenceUnread { .. }
            ))
        ));
        assert!(
            matches!(
                check_review_evidence(
                    root.path(),
                    &read,
                    ("wiki/concepts/subject.md", AuditSubjectKind::Concept),
                    &[],
                    &dirs,
                    &citing("wiki/documents/term.md")
                ),
                Err(GraphError::AuditAssessment(
                    AuditAssessmentError::ReviewEvidenceUnread { .. }
                ))
            ),
            "another concept is never review evidence, under any spelling"
        );
        // An uncited concept's review rests on the concept itself, and on no other concept.
        let own = citing("wiki/concepts/term.md");
        let cited = Citation {
            path: "wiki/alias/source.md".into(),
            revision: "r".into(),
            rss_event: None,
        };
        check_review_evidence(
            root.path(),
            &read,
            ("wiki/concepts/term.md", AuditSubjectKind::Concept),
            &[],
            &dirs,
            &own,
        )
        .unwrap();
        for (subject, citations) in [
            (
                ("wiki/concepts/term.md", AuditSubjectKind::Concept),
                std::slice::from_ref(&cited),
            ),
            (
                ("wiki/concepts/term.md", AuditSubjectKind::Document),
                &[][..],
            ),
            (
                ("wiki/concepts/other.md", AuditSubjectKind::Concept),
                &[][..],
            ),
        ] {
            assert!(
                matches!(
                    check_review_evidence(root.path(), &read, subject, citations, &dirs, &own),
                    Err(GraphError::AuditAssessment(
                        AuditAssessmentError::ReviewEvidenceUnread { .. }
                    ))
                ),
                "only an uncited concept rests a review on its own page: {subject:?}"
            );
        }
        // A concept whose file lies outside the collection is its own page under that spelling too.
        write(
            root.path(),
            "notes/outside.md",
            "---\ntype: concept\n---\nOutside.\n",
        );
        std::os::unix::fs::symlink(
            "../../notes/outside.md",
            root.path().join("wiki/concepts/outside.md"),
        )
        .unwrap();
        let read = BTreeSet::from(["wiki/concepts/outside.md", "wiki/alias/source.md"]);
        let subject = ("wiki/concepts/outside.md", AuditSubjectKind::Concept);
        let canonical = citing("notes/outside.md");
        check_review_evidence(root.path(), &read, subject, &[], &dirs, &canonical).unwrap();
        assert!(
            matches!(
                check_review_evidence(
                    root.path(),
                    &read,
                    subject,
                    std::slice::from_ref(&cited),
                    &dirs,
                    &canonical
                ),
                Err(GraphError::AuditAssessment(
                    AuditAssessmentError::ReviewEvidenceUnread { .. }
                ))
            ),
            "a cited concept rests no review on its own page under any spelling"
        );
    }

    #[test]
    fn document_scoped_reviews_guard_explicit_evidence_and_cannot_be_omitted() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/report.md";
        let source = "wiki/documents/evidence.md";
        let review = "wiki/explorations/report-review.md";
        let body = "---\ntype: document\n---\nService X production policy effective 2026-01-01: publication retries are advisory.\n";
        let original = "---\ntype: document\n---\nService X production policy effective 2026-01-01: publication retries are mandatory.\n";
        write(root.path(), path, body);
        write(root.path(), source, original);
        let revision = source_revision(&lk_vault::parse_page(original).unwrap());
        let metadata = json!({
            "status": "open", "subjects": [path, source], "resolution": null,
            "evidence": [
                {"path": path, "revision": source_revision(&lk_vault::parse_page(body).unwrap())},
                {"path": source, "revision": revision},
            ],
        });
        write(
            root.path(),
            review,
            &format!(
                "---\ntype: exploration\nreview: {metadata}\n---\nThe documents give incompatible requirements for the same service, environment and effective date. The authorized policy remains unverified.\n"
            ),
        );
        let ready = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        let candidate = &ready.candidates[0];
        assert!(candidate.evidence.is_empty());
        assert!(candidate.related_pages.is_empty());
        assert_review_checkpoint_parity(root.path(), &dirs, &[path, source]);
        assert_eq!(candidate.reviews.len(), 1);
        assert_eq!(candidate.reviews[0].evidence.len(), 2);
        assert_eq!(ready.coverage_scope, AuditCoverageScope::Selection);
        assert_eq!(ready.counts_by_kind[&AuditSubjectKind::Concept].total, 0);
        assert_eq!(ready.counts_by_kind[&AuditSubjectKind::Document].total, 1);
        let corpus = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(corpus.coverage_scope, AuditCoverageScope::Corpus);
        assert_eq!(corpus.counts_by_kind[&AuditSubjectKind::Document].total, 2);
        assert_eq!(ready.input.pages, 3);
        let session = MutationSession::acquire(root.path()).unwrap();
        let completed = follow_up(candidate);
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![completed]),
            u64::MAX,
        )
        .unwrap();
        let current = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(current.follow_up_current, 1);
        assert_eq!(
            current.counts_by_kind[&AuditSubjectKind::Document].follow_up_current,
            1
        );
        lk_vault::archive_evidence(root.path(), &[source.into()]).unwrap();
        write(
            root.path(),
            source,
            &format!("{original}Changed supporting observation.\n"),
        );
        let stale = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        let candidate = &stale.candidates[0];
        assert_eq!(candidate.reason, AuditReason::Changed);
        assert_eq!(
            candidate.reviews[0].state,
            AuditReviewState::NeedsReassessment
        );
        assert!(candidate.reviews[0].evidence[0].archived.is_some());
        assert_eq!(stale.input.pages, 4);
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(candidate)]),
                u64::MAX
            )
            .unwrap_err()
            .to_string()
            .contains("scoped review is not current")
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
    }

    #[test]
    fn document_completion_requires_the_current_document_at_its_exact_address() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/report.md";
        let body = "---\ntype: document\n---\nAn uncited source document.\n";
        write(root.path(), path, body);
        write(
            root.path(),
            "wiki/concepts/survivor.md",
            "---\ntype: concept\n---\nAnother subject.\n",
        );
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(
                selected
                    .candidates
                    .iter()
                    .map(assessment)
                    .collect::<Vec<_>>(),
            ),
            u64::MAX,
        )
        .unwrap();
        let workflow = lk_core::execution::WorkflowId::from_bytes([3; 16]);
        let completion = verify_batch(
            root.path(),
            &dirs,
            &scan(root.path()),
            &selected.candidates,
            &workflow,
        )
        .unwrap();
        assert_eq!(completion.completed[0].kind, AuditSubjectKind::Document);
        assert_eq!(completion.completed[0].requested_path, path);
        assert_eq!(completion.completed[0].assessed_path, path);
        for replacement in [Some(body.replace("type: document", "type: concept")), None] {
            match &replacement {
                Some(replacement) => write(root.path(), path, replacement),
                None => std::fs::remove_file(root.path().join(path)).unwrap(),
            }
            let verified = verify_batch(
                root.path(),
                &dirs,
                &scan(root.path()),
                &selected.candidates,
                &workflow,
            )
            .unwrap();
            assert!(verified.completed.is_empty());
            assert_eq!(verified.removed, [path]);
        }
    }

    #[test]
    fn a_concept_no_scan_holds_at_its_address_is_a_removed_subject_on_every_read() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let raw = "---\ntype: concept\n---\nA scoped claim.\n";
        let workflow = lk_core::execution::WorkflowId::from_bytes([5; 16]);
        let absolute = root.path().join(path);
        let retype = || std::fs::write(&absolute, raw.replace("concept", "note")).unwrap();
        // Where names fold case the old spelling still opens the page.
        let respell = || {
            std::fs::rename(&absolute, root.path().join("wiki/concepts/A.md")).unwrap();
        };
        let remove = || std::fs::remove_file(&absolute).unwrap();
        let writers: [&dyn Fn(); 3] = [&retype, &respell, &remove];
        for write_over in writers {
            let concepts = absolute.parent().unwrap();
            if concepts.exists() {
                std::fs::remove_dir_all(concepts).unwrap();
            }
            write(root.path(), path, raw);
            let select = |pages: &[ScannedPage]| {
                plan_selected(root.path(), &dirs, *ALL, pages, 1, &[path.into()], u64::MAX)
            };
            let planned = select(&scan(root.path())).unwrap().candidates;
            let stale = scan(root.path());
            write_over();
            let pages = scan(root.path());
            let session = MutationSession::acquire(root.path()).unwrap();
            let synthesis = load_synthesis_inputs_controlled(
                root.path(),
                &dirs,
                &pages,
                &[path.into()],
                &lk_vault::ReadControl::default(),
            )
            .unwrap();
            assert!(synthesis.candidates.is_empty() && synthesis.unavailable.contains_key(path));
            let discover = |pages: &[ScannedPage]| {
                let request = AuditDiscoveryRequest {
                    path: path.into(),
                    file_revision: planned[0].file_revision.clone(),
                    queries: vec![lk_vault::DiscoveryQuery {
                        query: "scoped claim".into(),
                        phrase: true,
                        spacing: false,
                    }],
                };
                record_discovery(&session, &dirs, pages, request).err()
            };
            if !absolute.exists() {
                assert!(
                    matches!(discover(&stale), Some(GraphError::AuditSubjectRemoved(removed)) if removed == path)
                );
            }
            let resolved = resolve_batch_subjects(root.path(), &dirs, &pages, &planned, &workflow);
            assert!(matches!(resolved.as_deref(), Ok([BatchSubject::Removed])));
            let verified = verify_batch(root.path(), &dirs, &pages, &planned, &workflow);
            assert_eq!(verified.unwrap().removed, [path]);
            for failure in [
                select(&pages).err(),
                discover(&pages),
                record(
                    &session,
                    &dirs,
                    *ALL,
                    &pages,
                    AuditResults::from(vec![assessment(&planned[0])]),
                    u64::MAX,
                )
                .err(),
            ] {
                assert!(
                    matches!(&failure, Some(GraphError::AuditSubjectRemoved(removed)) if removed == path),
                    "{failure:?}"
                );
            }
        }
    }

    #[test]
    fn adding_document_subjects_preserves_existing_concept_input_identities() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let body = "---\ntype: concept\n---\nA scoped claim.\n";
        write(root.path(), path, body);
        write(
            root.path(),
            "wiki/documents/source.md",
            "---\ntype: document\n---\n[Claim](../concepts/a.md).\n",
        );
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        let candidate = &selected.candidates[0];
        let previous_identity = file_revision(
            &serde_json::to_string(&(
                CONCEPT_POLICY,
                source_revision(&lk_vault::parse_page(body).unwrap()),
                &candidate.evidence,
                &candidate.related_pages,
                Option::<AuditDiscovery>::None,
                Vec::<serde_json::Value>::new(),
            ))
            .unwrap(),
        );
        assert_eq!(candidate.input_revision, previous_identity);
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(candidate)]),
            u64::MAX,
        )
        .unwrap();
        let current = plan(root.path(), &dirs, *ALL, &scan(root.path()), 2, u64::MAX).unwrap();
        assert_eq!(current.reviewed_current, 1);
        assert_eq!(
            current.counts_by_kind[&AuditSubjectKind::Concept].reviewed_current,
            1
        );
        assert_eq!(current.candidates.len(), 1);
        assert_eq!(current.candidates[0].kind, AuditSubjectKind::Document);
        assert_eq!(current.candidates[0].reason, AuditReason::Unreviewed);
    }

    #[test]
    fn document_bounds_and_exact_mixed_batches_keep_complete_scope() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let document = "wiki/documents/source.md";
        let body = "---\ntype: document\n---\nComplete authored source.\n";
        write(root.path(), document, body);
        let blocked = plan(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            body.len() as u64 - 1,
        )
        .unwrap();
        assert!(blocked.candidates.is_empty());
        assert_eq!(blocked.blocked_count, 1);
        assert_eq!(blocked.blocked[0].kind, AuditSubjectKind::Document);
        assert_eq!(blocked.blocked[0].input.bytes, body.len() as u64);
        assert!(!root.path().join(STATE).exists());
        let concept = "wiki/concepts/a.md";
        let concept_body = "---\ntype: concept\n---\nA scoped claim.\n";
        write(root.path(), concept, concept_body);
        let selection = [document.into(), concept.into()];
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            2,
            &selection,
            body.len() as u64,
        )
        .unwrap();
        assert_eq!(
            selected
                .candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>(),
            selection
        );
        assert_eq!(selected.input.status, AuditInputStatus::Oversized);
        assert_eq!(
            selected.input.bytes,
            (body.len() + concept_body.len()) as u64
        );
        assert!(selected.blocked.is_empty());
    }

    #[test]
    fn scoped_review_drift_cannot_be_omitted_and_reads_current_plus_prior_evidence() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let review = "wiki/explorations/finding.md";
        let source = "wiki/documents/source.md";
        let concept = "---\ntype: concept\n---\nA claim.\n";
        let original = "---\ntype: document\nupdated: 2026-01-01\n---\nPrior evidence.\n";
        write(root.path(), path, concept);
        write(root.path(), source, original);
        let revision = source_revision(&lk_vault::parse_page(original).unwrap());
        let content = review_body(path, source, &revision);
        write(root.path(), review, &content);
        let ready = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        let dependency = &ready.candidates[0].reviews[0];
        assert_eq!(dependency.state, AuditReviewState::Open);
        assert!(dependency.evidence[0].archived.is_none());
        assert_eq!(ready.input.pages, 3);
        assert_eq!(
            ready.input.bytes,
            (concept.len() + content.len() + original.len()) as u64
        );
        let completed = follow_up(&ready.candidates[0]);
        assert!(
            completed.reviews.is_empty(),
            "caller need not repeat automatically scoped paths"
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![completed]),
            u64::MAX,
        )
        .unwrap();
        let (_, receipts) = load(root.path()).unwrap();
        assert_eq!(receipts.entries[path].reviews, [review]);
        let current = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(current.follow_up_current, 1);
        lk_vault::archive_evidence(root.path(), &[source.into()]).unwrap();
        let archived = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(
            archived.reviewed_current, 1,
            "identical archive creation adds history, not a new semantic input"
        );
        let exact = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(exact.input.bytes, ready.input.bytes);
        assert!(
            exact.candidates[0].reviews[0].evidence[0]
                .archived
                .is_none()
        );
        // Raw bookkeeping changes update exact read guards without reopening semantic work.
        write(
            root.path(),
            source,
            &original.replace("2026-01-01", "2026-10-19"),
        );
        write(
            root.path(),
            review,
            &content.replace("2026-01-01", "2026-10-19"),
        );
        assert_eq!(
            plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX)
                .unwrap()
                .reviewed_current,
            1
        );
        let changed = original.replace("Prior evidence.", "Revised evidence with another meaning.");
        write(root.path(), source, &changed);
        let stale = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(stale.changed, 1);
        assert_eq!(stale.reviewed_current, 0);
        let evidence = &stale.candidates[0].reviews[0].evidence[0];
        assert_eq!(
            stale.candidates[0].reviews[0].state,
            AuditReviewState::NeedsReassessment
        );
        assert_eq!(evidence.recorded.revision, revision);
        assert_ne!(
            evidence.current.as_ref().unwrap().source_revision,
            Some(revision.clone())
        );
        assert_eq!(
            evidence.archived.as_ref().unwrap().source_revision,
            Some(revision)
        );
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        let rejected = record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&stale.candidates[0])]),
            u64::MAX,
        )
        .unwrap_err();
        assert!(
            rejected
                .to_string()
                .contains("scoped review is not current")
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
        let workflow = lk_core::execution::WorkflowId::from_bytes([5; 16]);
        let verified = verify_batch(
            root.path(),
            &dirs,
            &scan(root.path()),
            &ready.candidates,
            &workflow,
        )
        .unwrap();
        assert!(verified.completed.is_empty());
        assert_eq!(verified.pending, vec![path.to_string()]);
        let oversized = plan(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            stale.input.bytes - 1,
        )
        .unwrap();
        assert_eq!(oversized.candidates.len(), 1);
        assert_eq!(oversized.candidates[0].kind, AuditSubjectKind::Document);
        assert_eq!(oversized.candidates[0].path, source);
        assert_eq!(oversized.blocked_count, 1);
        assert_eq!(oversized.blocked[0].kind, AuditSubjectKind::Concept);
        assert_eq!(
            oversized.blocked[0].input.status,
            AuditInputStatus::Oversized
        );
        assert_eq!(oversized.blocked[0].input.bytes, stale.input.bytes);
        assert_eq!(
            stale.input.bytes,
            (concept.len() + content.len() + changed.len() + original.len()) as u64
        );
    }

    #[test]
    fn scoped_missing_invalid_and_unrelated_reviews_have_distinct_effects() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let review = "wiki/explorations/finding.md";
        let concept = "---\ntype: concept\n---\nA claim.\n";
        write(root.path(), path, concept);
        let source = "wiki/documents/source.md";
        write(root.path(), source, "Source evidence.\n");
        let revision = source_revision(&lk_vault::parse_page("Source evidence.\n").unwrap());
        // An invalid review for another explicit subject is not a global audit blocker.
        write(
            root.path(),
            review,
            &review_body(source, source, &revision)
                .replace("\"evidence\":[", "\"invalid_field\":true,\"evidence\":["),
        );
        let unrelated = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert!(unrelated.candidates[0].reviews.is_empty());
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&unrelated.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        // Scope-only typed subject parsing retains the association despite invalid metadata.
        let invalid = review_body(path, source, &revision)
            .replace("\"evidence\":[", "\"invalid_field\":true,\"evidence\":[");
        write(root.path(), review, &invalid);
        assert_review_checkpoint_parity(root.path(), &dirs, &[path]);
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(
            selected.candidates[0].reviews[0].state,
            AuditReviewState::Invalid
        );
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(&selected.candidates[0])]),
                u64::MAX
            )
            .is_err()
        );
        std::fs::remove_file(root.path().join(review)).unwrap();
        write(
            root.path(),
            path,
            &concept.replace(
                "type: concept",
                &format!("type: concept\nknowledge_review: {review}"),
            ),
        );
        assert_review_checkpoint_parity(root.path(), &dirs, &[path]);
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            &[path.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(
            selected.candidates[0].reviews[0].state,
            AuditReviewState::Missing
        );
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(&selected.candidates[0])]),
                u64::MAX
            )
            .is_err()
        );
    }

    #[test]
    fn recording_keeps_what_is_recorded_for_a_subject_the_scan_could_not_read() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let (a, b) = ("wiki/concepts/a.md", "wiki/concepts/b.md");
        for path in [a, b] {
            write(root.path(), path, "---\ntype: concept\n---\nA claim.\n");
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let record_one = |path: &str| {
            let pages = scan(root.path());
            let selected = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &pages,
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap();
            (
                pages,
                AuditResults::from(vec![assessment(&selected.candidates[0])]),
            )
        };
        let (pages, results) = record_one(b);
        record(&session, &dirs, *ALL, &pages, results, u64::MAX).unwrap();
        let (_, results) = record_one(a);
        std::fs::write(root.path().join(b), [0xff]).unwrap();
        let unreadable = scan(root.path());
        assert!(unreadable.iter().any(|page| page.read_error.is_some()));
        record(&session, &dirs, *ALL, &unreadable, results, u64::MAX).unwrap();
        let (_, receipts) = load(root.path()).unwrap();
        assert!(receipts.entries.contains_key(a));
        assert!(
            receipts.entries.contains_key(b) && receipts.currency.contains_key(b),
            "a page that could not be read keeps its assessment"
        );
    }

    #[test]
    fn recording_discards_another_subjects_state_only_as_its_page_reads_now() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        // B holds an assessment; C, never assessed, holds only its pending place.
        let (a, b, c) = (
            "wiki/concepts/a.md",
            "wiki/concepts/b.md",
            "wiki/concepts/c.md",
        );
        let (concept, note) = (
            "---\ntype: concept\n---\nA claim.\n",
            "---\ntype: note\n---\nA claim.\n",
        );
        for path in [a, b, c] {
            write(root.path(), path, concept);
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let record_one = |path: &str| {
            let pages = scan(root.path());
            let selected = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &pages,
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap();
            (
                pages,
                AuditResults::from(vec![assessment(&selected.candidates[0])]),
            )
        };
        let receipts = || load(root.path()).unwrap().1;
        let recorded = |path: &str| {
            let receipts = receipts();
            receipts.entries.contains_key(path) && receipts.currency.contains_key(path)
        };
        let discarded = |path: &str| {
            let receipts = receipts();
            !receipts.entries.contains_key(path)
                && !receipts.currency.contains_key(path)
                && !receipts.scopes.contains_key(path)
        };
        let pending = |path: &str| receipts().pending.iter().any(|listed| listed == path);
        let (pages, results) = record_one(b);
        record(&session, &dirs, *ALL, &pages, results, u64::MAX).unwrap();
        assert!(pending(c));

        // A scan whose text of B and C is stale (both read as subjects again) keeps their state.
        write(root.path(), b, note);
        write(root.path(), c, note);
        let (stale, results) = record_one(a);
        write(root.path(), b, concept);
        write(root.path(), c, concept);
        record(&session, &dirs, *ALL, &stale, results, u64::MAX).unwrap();
        assert!(recorded(a));
        assert!(
            recorded(b),
            "a page that reads as a subject keeps its assessment"
        );
        assert!(pending(c), "and its pending place");

        // A link at B keeps B's state and guards nothing, so it never refuses A's recording.
        #[cfg(unix)]
        {
            write(root.path(), "notes/other.md", note);
            std::fs::remove_file(root.path().join(b)).unwrap();
            std::os::unix::fs::symlink("../../notes/other.md", root.path().join(b)).unwrap();
            let (pages, results) = record_one(a);
            record(&session, &dirs, *ALL, &pages, results, u64::MAX).unwrap();
            assert!(recorded(b));
            std::fs::remove_file(root.path().join(b)).unwrap();
            write(root.path(), b, concept);
        }

        // A page that no longer holds a subject, or is gone, loses it.
        write(root.path(), b, note);
        let (pages, results) = record_one(a);
        record(&session, &dirs, *ALL, &pages, results, u64::MAX).unwrap();
        assert!(discarded(b));
        write(root.path(), b, concept);
        let (pages, results) = record_one(b);
        record(&session, &dirs, *ALL, &pages, results, u64::MAX).unwrap();
        assert!(recorded(b));
        std::fs::remove_file(root.path().join(b)).unwrap();
        std::fs::remove_file(root.path().join(c)).unwrap();
        let (pages, results) = record_one(a);
        record(&session, &dirs, *ALL, &pages, results, u64::MAX).unwrap();
        assert!(discarded(b));
        assert!(!pending(c));
    }

    #[test]
    fn unreadable_evidence_in_an_unselected_review_is_not_a_global_blocker() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for path in ["wiki/concepts/a.md", "wiki/concepts/b.md"] {
            write(root.path(), path, "---\ntype: concept\n---\nA claim.\n");
        }
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/unreadable.md"), [0xff]).unwrap();
        write(
            root.path(),
            "wiki/explorations/finding.md",
            &review_body("wiki/concepts/b.md", "notes/unreadable.md", &"0".repeat(32)),
        );
        let pages = scan(root.path());
        let selected = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            1,
            &["wiki/concepts/a.md".into()],
            u64::MAX,
        )
        .unwrap();
        assert!(selected.candidates[0].reviews.is_empty());
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &pages,
            AuditResults::from(vec![assessment(&selected.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        // The invalid dependency remains explicit for B; its unreadable bytes cannot be
        // represented as a ready complete footprint for an actual selected read.
        let (_, receipts) = load(root.path()).unwrap();
        let candidates = inputs(root.path(), &dirs, &pages, &receipts).unwrap();
        assert_eq!(candidates[1].reviews[0].state, AuditReviewState::Invalid);
        assert!(
            plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &pages,
                1,
                &["wiki/concepts/b.md".into()],
                u64::MAX
            )
            .is_err()
        );
    }

    #[test]
    fn archived_only_review_evidence_stays_valid_and_deleted_review_cannot_be_erased() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let review = "wiki/explorations/finding.md";
        let source = "wiki/documents/source.md";
        write(root.path(), path, "---\ntype: concept\n---\nA claim.\n");
        write(root.path(), source, "Historical evidence.\n");
        let archived = lk_vault::archive_evidence(root.path(), &[source.into()]).unwrap();
        write(
            root.path(),
            review,
            &review_body(path, source, &archived.citations[0].revision),
        );
        std::fs::remove_file(root.path().join(source)).unwrap();
        let ready = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        let dep = &ready.candidates[0].reviews[0];
        assert_eq!(dep.state, AuditReviewState::Open);
        assert!(dep.evidence[0].current.is_none());
        assert!(dep.evidence[0].archived.is_some());
        assert_review_checkpoint_parity(root.path(), &dirs, &[path]);
        assert_eq!(ready.input.pages, 3);
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut guarded = MutationPlan::default();
        guard_review_dependency(&mut guarded, root.path(), dep).unwrap();
        write(root.path(), source, "Newly appeared evidence.\n");
        assert!(session.apply(guarded).is_err());
        assert!(measure_inputs(root.path(), &ready.candidates, u64::MAX).is_err());
        assert!(!root.path().join(STATE).exists());
        std::fs::remove_file(root.path().join(source)).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&ready.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        std::fs::remove_file(root.path().join(review)).unwrap();
        assert_review_checkpoint_parity(root.path(), &dirs, &[path]);
        let missing = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(
            missing.candidates[0].reviews[0].state,
            AuditReviewState::Missing
        );
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(&missing.candidates[0])]),
                u64::MAX
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_archived_evidence_remains_readable_without_weakening_publication_guards() {
        let root = tempfile::tempdir().unwrap();
        let subject = "wiki/concepts/a.md";
        let body = "---\ntype: concept\n---\nA claim.\n";
        write(root.path(), subject, body);
        write(root.path(), "source.md", "Historical evidence.\n");
        std::os::unix::fs::symlink("source.md", root.path().join("alias.md")).unwrap();
        let archive = lk_vault::archive_evidence(root.path(), &["alias.md".into()]).unwrap();
        write(
            root.path(),
            "wiki/explorations/finding.md",
            &review_body(subject, "alias.md", &archive.citations[0].revision),
        );
        std::fs::remove_file(root.path().join("source.md")).unwrap();
        let reviews = review_dependencies(
            root.path(),
            &VaultDirs::default(),
            &BTreeMap::from([(subject.into(), lk_vault::parse_page(body).unwrap())]),
        )
        .unwrap();
        let dependency = &reviews[subject][0];
        assert_eq!(dependency.state, AuditReviewState::Open);
        assert!(dependency.evidence[0].current.is_none());
        assert!(dependency.evidence[0].archived.is_some());
        let mut plan = MutationPlan::default();
        guard_review_dependency(&mut plan, root.path(), dependency).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        assert!(session.apply(plan).is_err());
        assert!(!root.path().join(STATE).exists());
        assert!(
            std::fs::symlink_metadata(root.path().join("alias.md"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn scoped_review_read_guards_refuse_intervening_document_or_archive_edits() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let review = "wiki/explorations/finding.md";
        let source = "wiki/documents/source.md";
        write(root.path(), path, "---\ntype: concept\n---\nA claim.\n");
        write(root.path(), source, "Evidence.\n");
        let archive = lk_vault::archive_evidence(root.path(), &[source.into()]).unwrap();
        write(
            root.path(),
            review,
            &review_body(path, source, &archive.citations[0].revision),
        );
        write(root.path(), source, "Revised evidence.\n");
        let ready = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
        let dep = &ready.candidates[0].reviews[0];
        let session = MutationSession::acquire(root.path()).unwrap();
        for input in [
            dep.document().unwrap(),
            dep.evidence[0].current.clone().unwrap(),
            dep.evidence[0].archived.clone().unwrap(),
        ] {
            let mut guarded = MutationPlan::default();
            guard_page_input(&mut guarded, root.path(), &input).unwrap();
            let before = std::fs::read_to_string(root.path().join(&input.path)).unwrap();
            write(
                root.path(),
                &input.path,
                &format!("{before}External edit.\n"),
            );
            assert!(session.apply(guarded).is_err());
            let archived = input.path == dep.evidence[0].archived.as_ref().unwrap().path;
            let measured = measure_inputs(root.path(), &ready.candidates, u64::MAX);
            let guarded = guard_review_dependency(&mut MutationPlan::default(), root.path(), dep);
            for refused in [measured.map(|_| ()), guarded] {
                assert_eq!(
                    matches!(refused, Err(GraphError::AuditInputChanged(_))),
                    !archived,
                    "an edited page is drift, a changed archive an integrity failure: {}",
                    input.path
                );
            }
            write(root.path(), &input.path, &before);
        }
    }

    #[test]
    fn input_bound_counts_complete_distinct_pages_and_blocks_without_advancing_receipts() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let source = "---\ntype: document\ntitle: 근거\n---\nComplete source body.\n## Related Concepts\n- [A](../concepts/a.md)\n- [B](../concepts/b.md)\n";
        let concept =
            "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA claim.\n## Related\n- [B](b.md)\n";
        let related = "---\ntype: concept\ntitle: B\n---\n## Synthesis\nRelated claim.\n";
        write(root.path(), "wiki/documents/source.md", source);
        write(root.path(), "wiki/concepts/a.md", concept);
        write(root.path(), "wiki/concepts/b.md", related);
        let pages = scan(root.path());
        let expected = (source.len() + concept.len() + related.len()) as u64;
        let ready = plan(root.path(), &dirs, *ALL, &pages, 2, expected).unwrap();
        assert_eq!(ready.input.bytes, expected);
        assert_eq!(ready.input.pages, 3);
        assert_eq!(ready.input.rss_payloads, 0);
        assert_eq!(ready.input.status, AuditInputStatus::Ready);
        ready.input.ensure_ready().unwrap();
        let paths = ready
            .candidates
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>();
        let oversized =
            plan_selected(root.path(), &dirs, *ALL, &pages, 2, &paths, expected - 1).unwrap();
        assert_eq!(oversized.input.status, AuditInputStatus::Oversized);
        assert_eq!(oversized.blocked_count, 0);
        assert!(oversized.blocked.is_empty());
        assert!(oversized.input.ensure_ready().is_err());
        assert_eq!(oversized.candidates.len(), 2);
        assert_eq!(
            oversized
                .candidates
                .iter()
                .map(|value| &value.path)
                .collect::<Vec<_>>(),
            ready
                .candidates
                .iter()
                .map(|value| &value.path)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            oversized.candidates[0].input_revision, ready.candidates[0].input_revision,
            "changing the resource bound must not invalidate completed semantic receipts",
        );
        let selected = [
            "wiki/concepts/b.md".to_string(),
            "wiki/concepts/a.md".to_string(),
        ];
        let exact = plan_selected(root.path(), &dirs, *ALL, &pages, 2, &selected, 1).unwrap();
        assert_eq!(exact.candidates[0].path, selected[0]);
        assert_eq!(exact.candidates[1].path, selected[1]);
        assert_eq!(exact.input.bytes, expected);
        assert_eq!(exact.input.status, AuditInputStatus::Oversized);
        let session = MutationSession::acquire(root.path()).unwrap();
        let results =
            || AuditResults::from(ready.candidates.iter().map(assessment).collect::<Vec<_>>());
        let rejected = record(&session, &dirs, *ALL, &pages, results(), expected - 1).unwrap_err();
        assert!(rejected.to_string().contains("oversized"));
        assert!(!root.path().join(STATE).exists());
        record(&session, &dirs, *ALL, &pages, results(), expected).unwrap();
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        assert!(record(&session, &dirs, *ALL, &pages, results(), 1).is_err());
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
        let workflow = lk_core::execution::WorkflowId::from_bytes([1; 16]);
        verify_batch(root.path(), &dirs, &pages, &ready.candidates, &workflow).unwrap();
        assert!(plan(root.path(), &dirs, *ALL, &pages, 2, 0).is_err());
    }

    #[test]
    fn oversized_pending_inputs_do_not_block_later_work_or_gain_receipts() {
        for previously_reviewed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let large = "wiki/concepts/a.md";
            let small = "---\ntype: concept\ntitle: Topic\n---\nA scoped claim.\n";
            write(root.path(), large, small);
            let session = MutationSession::acquire(root.path()).unwrap();
            if previously_reviewed {
                let initial =
                    plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
                record(
                    &session,
                    &dirs,
                    *ALL,
                    &scan(root.path()),
                    AuditResults::from(vec![assessment(&initial.candidates[0])]),
                    u64::MAX,
                )
                .unwrap();
            }
            let large_body = format!("{small}{}", "Large evidence context.\n".repeat(100));
            write(root.path(), large, &large_body);
            for path in ["wiki/concepts/b.md", "wiki/concepts/c.md"] {
                write(root.path(), path, small);
            }
            let cap = small.len() as u64;
            for expected in ["wiki/concepts/b.md", "wiki/concepts/c.md"] {
                let before = std::fs::read(root.path().join(STATE)).ok();
                let selected = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, cap).unwrap();
                assert_eq!(selected.candidates.len(), 1);
                assert_eq!(selected.candidates[0].path, expected);
                assert_eq!(selected.input.status, AuditInputStatus::Ready);
                assert_eq!(selected.blocked_count, 1);
                assert_eq!(selected.blocked[0].path, large);
                assert_eq!(selected.blocked[0].input.bytes, large_body.len() as u64);
                let repeated = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, cap).unwrap();
                assert_eq!(repeated.candidates[0].path, expected);
                assert_eq!(
                    repeated.blocked[0].input_revision,
                    selected.blocked[0].input_revision
                );
                assert_eq!(std::fs::read(root.path().join(STATE)).ok(), before);
                record(
                    &session,
                    &dirs,
                    *ALL,
                    &scan(root.path()),
                    AuditResults::from(vec![assessment(&selected.candidates[0])]),
                    cap,
                )
                .unwrap();
            }
            let before = std::fs::read(root.path().join(STATE)).unwrap();
            let blocked = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, cap).unwrap();
            assert!(blocked.candidates.is_empty());
            assert_eq!(blocked.blocked_count, 1);
            assert_eq!(blocked.reviewed_current, 2);
            assert_eq!(blocked.changed, usize::from(previously_reviewed));
            assert_eq!(blocked.unreviewed, usize::from(!previously_reviewed));
            assert_eq!(blocked.input.bytes, 0);
            assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);

            let resumed = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, u64::MAX).unwrap();
            assert_eq!(resumed.candidates[0].path, large);
            assert_eq!(resumed.blocked_count, 0);
            assert_eq!(
                resumed.candidates[0].input_revision, blocked.blocked[0].input_revision,
                "resource policy changes cannot rebind semantic identities"
            );
        }
    }

    #[test]
    fn oversized_inputs_do_not_consume_the_preferred_class_turn() {
        for prefer_changed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let blocked = "wiki/concepts/a.md";
            let fitting = "wiki/concepts/c.md";
            let other_first = "wiki/concepts/u1.md";
            let other_second = "wiki/concepts/u2.md";
            let original = "---\ntype: concept\n---\nA scoped claim.\n";
            let changed = original.replace("scoped", "reread");
            let reviewed = if prefer_changed {
                [blocked, fitting]
            } else {
                [other_first, other_second]
            };
            for path in reviewed {
                write(root.path(), path, original);
            }
            let session = MutationSession::acquire(root.path()).unwrap();
            let complete = |candidate: &AuditCandidate| {
                record(
                    &session,
                    &dirs,
                    *ALL,
                    &scan(root.path()),
                    AuditResults::from(vec![assessment(candidate)]),
                    u64::MAX,
                )
                .unwrap();
            };
            let initial = plan(root.path(), &dirs, *ALL, &scan(root.path()), 2, u64::MAX).unwrap();
            for candidate in &initial.candidates {
                complete(candidate);
            }
            if !prefer_changed {
                // Recording an already assessed member makes unreviewed work next.
                complete(&initial.candidates[0]);
            }
            for path in reviewed {
                write(root.path(), path, &changed);
            }
            let new = if prefer_changed {
                [other_first, other_second]
            } else {
                [blocked, fitting]
            };
            for path in new {
                write(root.path(), path, original);
            }
            write(
                root.path(),
                blocked,
                &format!("{changed}{}", "Context.\n".repeat(100)),
            );
            let cap = changed.len() as u64;
            let first = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, cap).unwrap();
            assert_eq!(
                first.candidates[0].path, fitting,
                "an oversized member must not pass its class turn to the other class (prefer_changed={prefer_changed})"
            );
            assert_eq!(first.blocked_count, 1);
            assert_eq!(first.blocked[0].path, blocked);
            complete(&first.candidates[0]);
            let opposite = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, cap).unwrap();
            assert_eq!(opposite.candidates[0].path, other_first);
            complete(&opposite.candidates[0]);
            let exhausted = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, cap).unwrap();
            assert_eq!(exhausted.candidates[0].path, other_second);
            assert_eq!(exhausted.blocked[0].path, blocked);
        }
    }

    #[test]
    fn batch_capacity_defers_a_fitting_input_without_calling_it_oversized() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "---\ntype: concept\ntitle: Topic\n---\nA scoped claim.\n";
        for path in ["wiki/concepts/a.md", "wiki/concepts/b.md"] {
            write(root.path(), path, concept);
        }
        let cap = concept.len() as u64;
        let selected = plan(root.path(), &dirs, *ALL, &scan(root.path()), 2, cap).unwrap();
        assert_eq!(selected.candidates.len(), 1);
        assert_eq!(selected.candidates[0].path, "wiki/concepts/a.md");
        assert_eq!(selected.input.bytes, cap);
        assert_eq!(selected.input.pages, 1);
        assert_eq!(selected.blocked_count, 0);
        assert!(selected.blocked.is_empty());
        let exact = plan_selected(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            2,
            &["wiki/concepts/b.md".into(), "wiki/concepts/a.md".into()],
            cap,
        )
        .unwrap();
        assert_eq!(exact.candidates.len(), 2);
        assert_eq!(exact.candidates[0].path, "wiki/concepts/b.md");
        assert_eq!(exact.input.bytes, cap * 2);
        assert_eq!(exact.input.status, AuditInputStatus::Oversized);
        assert_eq!(exact.blocked_count, 0);
        assert!(!root.path().join(STATE).exists());
    }

    #[test]
    fn oversized_details_are_bounded_and_selection_stops_when_full() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "---\ntype: concept\n---\nA scoped claim.\n";
        for index in 0..102 {
            write(
                root.path(),
                &format!("wiki/concepts/{index:03}.md"),
                concept,
            );
        }
        let blocked = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 1).unwrap();
        assert!(blocked.candidates.is_empty());
        assert_eq!(blocked.blocked_count, 102);
        assert_eq!(blocked.blocked.len(), 100);
        assert_eq!(blocked.blocked[0].path, "wiki/concepts/000.md");
        assert_eq!(blocked.blocked[99].path, "wiki/concepts/099.md");
        assert_eq!(blocked.unreviewed, 102);

        let small = "---\ntype: concept\n---\n";
        write(root.path(), "wiki/concepts/000.md", small);
        let selected = plan(
            root.path(),
            &dirs,
            *ALL,
            &scan(root.path()),
            1,
            small.len() as u64,
        )
        .unwrap();
        assert_eq!(selected.candidates.len(), 1);
        assert_eq!(selected.candidates[0].path, "wiki/concepts/000.md");
        assert_eq!(selected.blocked_count, 0);
        assert!(!root.path().join(STATE).exists());
    }

    #[test]
    fn input_measurement_refuses_changed_and_missing_dependencies() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let source =
            "---\ntype: document\n---\nSource.\n## Related Concepts\n[A](../concepts/a.md)\n";
        let concept = "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA claim.\n";
        write(root.path(), "wiki/documents/source.md", source);
        write(root.path(), "wiki/concepts/a.md", concept);
        let candidates =
            inputs(root.path(), &dirs, &scan(root.path()), &Receipts::default()).unwrap();
        write(
            root.path(),
            "wiki/documents/source.md",
            &source.replace("Source.", "Changed."),
        );
        assert!(measure_inputs(root.path(), &candidates, u64::MAX).is_err());
        std::fs::remove_file(root.path().join("wiki/documents/source.md")).unwrap();
        assert!(measure_inputs(root.path(), &candidates, u64::MAX).is_err());
        write(root.path(), "wiki/documents/source.md", source);
        write(
            root.path(),
            "wiki/concepts/a.md",
            &concept.replace("A claim.", "Changed."),
        );
        assert!(measure_inputs(root.path(), &candidates, u64::MAX).is_err());
    }

    #[test]
    fn incremental_measurement_refuses_exact_drift_in_a_shared_dependency() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let source_path = "wiki/documents/shared.md";
        let source = "---\ntype: document\nupdated: 2026-01-01\n---\nShared evidence.\n## Related Concepts\n- [A](../concepts/a.md)\n- [B](../concepts/b.md)\n";
        let concept = "---\ntype: concept\n---\nA scoped claim.\n";
        write(root.path(), source_path, source);
        for path in ["wiki/concepts/a.md", "wiki/concepts/b.md"] {
            write(root.path(), path, concept);
        }
        let ready = plan(root.path(), &dirs, *ALL, &scan(root.path()), 2, u64::MAX).unwrap();
        let mut resources = InputResources::default();
        resources
            .include_candidate(root.path(), &ready.candidates[0])
            .unwrap();
        let changed = source.replace("2026-01-01", "2026-01-02");
        assert_eq!(
            source_revision(&lk_vault::parse_page(source).unwrap()),
            source_revision(&lk_vault::parse_page(&changed).unwrap()),
            "bookkeeping drift leaves the semantic source identity unchanged"
        );
        write(root.path(), source_path, &changed);
        let mut prospective = resources.clone();
        assert!(
            prospective
                .include_candidate(root.path(), &ready.candidates[1])
                .is_err()
        );
        assert_eq!(resources.bound(u64::MAX).unwrap().pages, 2);
    }

    #[cfg(unix)]
    #[test]
    fn input_resources_share_canonical_aliases_but_keep_hard_link_owners_distinct() {
        let root = tempfile::tempdir().unwrap();
        let text = "---\ntype: document\n---\nComplete evidence.\n";
        write(root.path(), "source.md", text);
        std::os::unix::fs::symlink("source.md", root.path().join("alias.md")).unwrap();
        std::fs::hard_link(root.path().join("source.md"), root.path().join("hard.md")).unwrap();
        let mut resources = InputResources::default();
        for path in ["source.md", "alias.md", "hard.md"] {
            resources
                .page(root.path(), path, Some(&file_revision(text)), None)
                .unwrap();
        }
        assert_eq!(resources.pages.len(), 2);
        assert_eq!(
            resources
                .pages
                .values()
                .map(|(_, bytes)| bytes)
                .sum::<u64>(),
            2 * text.len() as u64
        );
    }

    #[test]
    fn input_bound_includes_exact_rss_payloads_once_and_rejects_corruption() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let event: lk_core::event::Event = serde_json::from_value(json!({
            "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"보도", "body":"Complete original report.",
            "url":"https://example.test/report", "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        })).unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        let selected = &capture.manifest.events[0];
        let paths = ["wiki/concepts/a.md", "wiki/concepts/b.md"];
        let binding = paths
            .iter()
            .map(|concept| {
                json!({
                    "schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
                    "concept":concept, "manifest":reference,
                    "events":[{"event_id":selected.event_id, "revision":selected.revision}]
                })
            })
            .collect::<Vec<_>>();
        let source = format!(
            "---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {}\nconcept_evidence: {}\n---\n## Related Concepts\n- [A](../wiki/concepts/a.md)\n- [B](../wiki/concepts/b.md)\n",
            json!({"rss_original":reference}),
            json!(binding)
        );
        write(root.path(), "daily/report.md", &source);
        let concept = "---\ntype: concept\ntitle: Subject\n---\n## Synthesis\nScoped claim.\n";
        for path in paths {
            write(root.path(), path, concept);
        }
        let expected = (source.len() + 2 * concept.len() + capture.payloads[0].len()) as u64;
        let input = plan(root.path(), &dirs, *ALL, &scan(root.path()), 2, expected).unwrap();
        assert_eq!(input.input.status, AuditInputStatus::Ready);
        assert_eq!(input.input.bytes, expected);
        assert_eq!(input.input.pages, 3);
        assert_eq!(input.input.rss_payloads, 1);
        assert!(
            input
                .candidates
                .iter()
                .all(|candidate| candidate.evidence[0].rss_event.is_some())
        );
        let metadata = json!({"status":"open","subjects":paths,
            "evidence":[input.candidates[0].evidence[0]],"resolution":null});
        let review = format!(
            "---\ntype: exploration\ntitle: Finding\nreview: {metadata}\n---\nThe report disagrees.\n"
        );
        write(root.path(), "wiki/explorations/finding.md", &review);
        let reviewed = expected + review.len() as u64;
        let input = plan(root.path(), &dirs, *ALL, &scan(root.path()), 2, reviewed).unwrap();
        assert!(
            input.candidates[0].reviews[0].evidence[0]
                .archived
                .is_some()
        );
        assert_eq!(input.input.status, AuditInputStatus::Ready);
        assert_eq!(
            (input.input.bytes, input.input.rss_payloads),
            (reviewed, 1),
            "a payload a review pins and its subject cites is one input"
        );
        let payload_path = root.path().join(format!(
            "{}/events/{}.json",
            lk_core::rss_original::RSS_ORIGINAL_STORE,
            selected.revision
        ));
        std::fs::write(payload_path, "corrupt").unwrap();
        assert!(measure_inputs(root.path(), &input.candidates, u64::MAX).is_err());
        assert!(!root.path().join(STATE).exists());
    }

    /// One concept citing an RSS event its daily origin binds, planned through the graph.
    fn rss_cited_concept(root: &Path) -> (AuditCandidate, String) {
        let dirs = VaultDirs::default();
        let event: lk_core::event::Event = serde_json::from_value(json!({
            "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Report", "body":"Complete original report.",
            "url":"https://example.test/report", "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        })).unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let session = MutationSession::acquire(root).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        let selected = &capture.manifest.events[0];
        let binding = json!([{
            "schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept":"wiki/concepts/a.md", "manifest":reference,
            "events":[{"event_id":selected.event_id, "revision":selected.revision}]
        }]);
        let source = format!(
            "---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {}\nconcept_evidence: {}\n---\n## Related Concepts\n- [A](../wiki/concepts/a.md)\n",
            json!({"rss_original":reference}),
            binding
        );
        write(root, "daily/report.md", &source);
        write(
            root,
            "wiki/concepts/a.md",
            "---\ntype: concept\ntitle: A\n---\n## Synthesis\nScoped claim.\n",
        );
        let candidate = plan(root, &dirs, *ALL, &scan(root), 1, u64::MAX)
            .unwrap()
            .candidates
            .remove(0);
        assert!(candidate.evidence[0].rss_event.is_some());
        (candidate, source)
    }

    #[test]
    fn another_concepts_lost_rss_original_holds_that_concept_and_no_selected_subject() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let (planned, _) = rss_cited_concept(root.path());
        let event: lk_core::event::Event = serde_json::from_value(json!({
            "id":"rss:2026-10-18:0000000000000002", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Other", "body":"Another report.",
            "url":"https://example.test/other", "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        }))
        .unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let reference = lk_vault::publish_rss_original(
            &MutationSession::acquire(root.path()).unwrap(),
            &capture,
        )
        .unwrap();
        let other = &capture.manifest.events[0];
        let binding = json!([{
            "schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept":"wiki/concepts/b.md", "manifest":reference,
            "events":[{"event_id":other.event_id, "revision":other.revision}]
        }]);
        write(
            root.path(),
            "daily/other.md",
            &format!(
                "---\ntype: daily\ntitle: Other\nsource: rss\ncreated: 2026-10-18\nsource_record: {}\nconcept_evidence: {}\n---\n## Related Concepts\n- [B](../wiki/concepts/b.md)\n",
                json!({"rss_original":reference}),
                binding
            ),
        );
        write(
            root.path(),
            "wiki/concepts/b.md",
            "---\ntype: concept\ntitle: B\n---\n## Synthesis\nAnother claim.\n",
        );
        let admit = |pages: &[ScannedPage]| {
            admit_available_partitioned(
                &MutationSession::acquire(root.path()).unwrap(),
                &dirs,
                *ALL,
                pages,
                1,
                u64::MAX,
                &mut |_| Ok(false),
                &mut |_| Ok(false),
                |_, _| Ok(()),
            )
            .unwrap()
        };
        admit(&scan(root.path()));
        let pending = || {
            load_controlled(root.path(), &lk_vault::ReadControl::default())
                .unwrap()
                .1
                .pending
        };
        assert!(pending().contains(&"wiki/concepts/b.md".to_owned()));
        let capture = PathBuf::from(lk_core::rss_original::event_payload_path(&other.revision));
        std::fs::write(root.path().join(&capture), "corrupt").unwrap();
        let held = BTreeMap::from([(
            "wiki/concepts/b.md".to_owned(),
            BTreeSet::from([EvidenceHold {
                origin: "daily/other.md".into(),
                capture,
            }]),
        )]);
        let pages = scan(root.path());
        assert_eq!(
            crate::backlinks::concept_evidence(&pages, root.path(), &dirs)
                .unwrap()
                .held
                .into_iter()
                .map(|(path, holds)| (page_address(&path), holds))
                .collect::<BTreeMap<_, _>>(),
            held
        );
        let before = pending();
        assert_eq!(admit(&pages).held, held);
        assert_eq!(
            pending(),
            before,
            "the held subject keeps its pending position"
        );
        assert!(matches!(
            load_selected_inputs(root.path(), &dirs, &pages, &["wiki/concepts/b.md".into()]),
            Err(GraphError::EvidenceHeld { subject, .. }) if subject == Path::new("wiki/concepts/b.md")
        ));
        let synthesis = load_synthesis_inputs_controlled(
            root.path(),
            &dirs,
            &pages,
            &["wiki/concepts/b.md".into()],
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(synthesis.candidates.is_empty());
        assert!(synthesis.unavailable.contains_key("wiki/concepts/b.md"));
        let selected = load_selected_inputs(
            root.path(),
            &dirs,
            &pages,
            std::slice::from_ref(&planned.path),
        )
        .unwrap();
        assert_eq!(selected[0].evidence, planned.evidence);
        record(
            &MutationSession::acquire(root.path()).unwrap(),
            &dirs,
            *ALL,
            &pages,
            AuditResults::from(vec![assessment(&selected[0])]),
            u64::MAX,
        )
        .unwrap();
        let workflow = lk_core::execution::WorkflowId::from_bytes([7; 16]);
        let verified = verify_batch(root.path(), &dirs, &pages, &selected, &workflow).unwrap();
        assert_eq!(verified.completed.len(), 1);
        let covered = coverage(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(
            (covered.held, covered.total, covered.reviewed_current),
            (1, 1, 1)
        );
    }

    #[test]
    fn an_unbound_or_removed_rss_origin_is_input_drift_while_measuring_and_guarding() {
        let root = tempfile::tempdir().unwrap();
        let (candidate, source) = rss_cited_concept(root.path());
        let drifted = |root: &Path| {
            assert!(matches!(
                measure_inputs(root, std::slice::from_ref(&candidate), u64::MAX),
                Err(GraphError::AuditInputChanged(path)) if path == "daily/report.md"
            ));
            assert!(matches!(
                guard_candidate(&mut MutationPlan::default(), root, &candidate),
                Err(GraphError::AuditInputChanged(path)) if path == "daily/report.md"
            ));
        };
        write(
            root.path(),
            "daily/report.md",
            &lk_vault::write_bindings(&source, &[]).unwrap(),
        );
        drifted(root.path());
        std::fs::remove_file(root.path().join("daily/report.md")).unwrap();
        drifted(root.path());
    }

    #[test]
    fn a_publication_conflict_at_recording_keeps_its_vault_type() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/a.md";
        write(
            root.path(),
            concept,
            "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA claim.\n",
        );
        let guarded = "notes/guarded.md";
        write(root.path(), guarded, "Bytes a writer replaced.\n");
        let pages = scan(root.path());
        let planned = plan(root.path(), &dirs, *ALL, &pages, 1, u64::MAX).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let refused = record_with_guard(
            &session,
            &dirs,
            *ALL,
            &pages,
            AuditResults::from(vec![assessment(&planned.candidates[0])]),
            u64::MAX,
            |_, _, mutation| {
                mutation.require(
                    guarded,
                    "Bytes the guard read.\n".into(),
                    lk_vault::Pin::Editable,
                );
                Ok(AuditReadCoverage::WholeInput)
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                &refused,
                GraphError::Vault(lk_vault::VaultError::MutationConflict(path))
                    if path == Path::new(guarded)
            ),
            "a guard conflict stays the vault's typed conflict: {refused}"
        );
    }

    #[test]
    fn a_corpus_plan_returns_the_subjects_it_skipped_for_input_drift() {
        let root = tempfile::tempdir().unwrap();
        rss_cited_concept(root.path());
        let pages = scan(root.path());
        let plan = plan_available_partitioned(
            root.path(),
            &VaultDirs::default(),
            *ALL,
            &pages,
            1,
            u64::MAX,
            &mut |_| {
                write(
                    root.path(),
                    "wiki/concepts/a.md",
                    "---\ntype: concept\ntitle: A\n---\n## Synthesis\nAn edited claim.\n",
                );
                Ok(true)
            },
        )
        .unwrap();
        assert!(plan.candidates.is_empty());
        let [drift] = plan.input_changed.as_slice() else {
            panic!("one skipped subject: {:?}", plan.input_changed);
        };
        assert_eq!(
            (drift.path.as_str(), drift.input.as_str()),
            ("wiki/concepts/a.md", "wiki/concepts/a.md")
        );
    }

    #[test]
    fn a_selected_subject_edited_after_the_scan_is_that_subjects_drift() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA claim.\n";
        write(root.path(), "wiki/concepts/a.md", concept);
        let selection = ["wiki/concepts/a.md".to_owned()];
        let pages = scan(root.path());
        write(
            root.path(),
            "wiki/concepts/a.md",
            "---\ntype: concept\ntitle: A\n---\n## Synthesis\nAn edited claim.\n",
        );
        assert!(matches!(
            plan_selected(root.path(), &dirs, *ALL, &pages, 1, &selection, u64::MAX),
            Err(GraphError::AuditSubjectInputChanged { subject, input })
                if subject == selection[0] && input == selection[0]
        ));
        let empty = AuditPlan::empty_selection(3, u64::MAX).unwrap();
        assert!(empty.candidates.is_empty());
        assert_eq!(empty.coverage_scope, AuditCoverageScope::Selection);
    }

    #[test]
    fn an_exact_selection_names_the_subject_whose_input_changed_while_it_was_planned() {
        let root = tempfile::tempdir().unwrap();
        rss_cited_concept(root.path());
        let pages = scan(root.path());
        let selection = ["wiki/concepts/a.md".to_owned()];
        let planned = plan_selected_available_partitioned(
            root.path(),
            &VaultDirs::default(),
            *ALL,
            &pages,
            1,
            &selection,
            u64::MAX,
            &mut |_| {
                write(
                    root.path(),
                    "wiki/concepts/a.md",
                    "---\ntype: concept\ntitle: A\n---\n## Synthesis\nAn edited claim.\n",
                );
                Ok(true)
            },
        );
        assert!(matches!(
            planned,
            Err(GraphError::AuditSubjectInputChanged { subject, input })
                if subject == selection[0] && input == selection[0]
        ));
    }

    #[test]
    fn a_page_edited_after_derivation_is_input_drift_while_measuring() {
        let root = tempfile::tempdir().unwrap();
        let (candidate, _) = rss_cited_concept(root.path());
        write(
            root.path(),
            "wiki/concepts/a.md",
            "---\ntype: concept\ntitle: A\n---\n## Synthesis\nAn edited claim.\n",
        );
        assert!(matches!(
            measure_inputs(root.path(), std::slice::from_ref(&candidate), u64::MAX),
            Err(GraphError::AuditInputChanged(path)) if path == "wiki/concepts/a.md"
        ));
    }

    /// Concepts `a` and `b`, an RSS page binding an event to `b`, and an open review of both that
    /// cites that event. Returns the origin page, the event payload's store address and the
    /// concept text.
    fn rss_review_fixture(root: &Path) -> (&'static str, String, &'static str) {
        let event: lk_core::event::Event = serde_json::from_value(json!({
            "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Report", "body":"Complete original report.",
            "url":null, "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        })).unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let session = MutationSession::acquire(root).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        drop(session);
        let selected = &capture.manifest.events[0];
        let binding = json!([{"schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept":"wiki/concepts/b.md", "manifest":reference,
            "events":[{"event_id":selected.event_id, "revision":selected.revision}]}]);
        let origin = "daily/report.md";
        write(
            root,
            origin,
            &format!(
                "---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {}\nconcept_evidence: {binding}\n---\n## Related Concepts\n- [B](../wiki/concepts/b.md)\n",
                json!({"rss_original":reference})
            ),
        );
        let concept = "---\ntype: concept\ntitle: Subject\n---\n## Synthesis\nScoped claim.\n";
        for path in ["wiki/concepts/a.md", "wiki/concepts/b.md"] {
            write(root, path, concept);
        }
        let citation = lk_core::concept::Citation {
            path: origin.into(),
            revision: selected.revision.clone(),
            rss_event: Some(lk_core::rss_evidence::RssEventSelector {
                schema: lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA.into(),
                event_id: selected.event_id.clone(),
            }),
        };
        let metadata = json!({"status":"open","subjects":["wiki/concepts/a.md","wiki/concepts/b.md"],
            "evidence":[citation],"resolution":null});
        write(
            root,
            "wiki/explorations/finding.md",
            &format!(
                "---\ntype: exploration\ntitle: Finding\nreview: {metadata}\n---\nThe report disagrees.\n"
            ),
        );
        (
            origin,
            lk_core::rss_original::event_payload_path(&selected.revision),
            concept,
        )
    }

    /// A review whose RSS original is lost holds the subjects it scopes, in plans, coverage and
    /// exact selections alike, without making the review invalid.
    #[test]
    fn a_review_whose_rss_original_is_lost_holds_the_subjects_it_scopes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let (origin, payload, _) = rss_review_fixture(root.path());
        std::fs::write(root.path().join(&payload), "corrupt").unwrap();
        let reports = lk_vault::list_reviews(root.path(), &dirs).unwrap();
        let hold = EvidenceHold {
            origin: origin.into(),
            capture: payload.into(),
        };
        assert_eq!(
            reports[0].effective_state,
            lk_vault::ReviewEffectiveState::Held
        );
        assert_eq!(reports[0].held_evidence, BTreeSet::from([hold.clone()]));
        assert!(reports[0].errors.is_empty());

        let pages = scan(root.path());
        let planned = plan(root.path(), &dirs, *ALL, &pages, 10, u64::MAX).unwrap();
        assert!(planned.candidates.is_empty());
        assert_eq!(
            planned.held.keys().cloned().collect::<Vec<_>>(),
            ["wiki/concepts/a.md", "wiki/concepts/b.md"]
        );
        assert_eq!(
            planned.held["wiki/concepts/a.md"],
            BTreeSet::from([hold.clone()])
        );
        let covered = coverage(
            root.path(),
            &dirs,
            *ALL,
            &pages,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(json!(covered), json!(planned.coverage()));
        assert_eq!((covered.held, covered.total), (2, 0));
        assert!(matches!(
            load_selected_inputs(root.path(), &dirs, &pages, &["wiki/concepts/a.md".into()]),
            Err(GraphError::EvidenceHeld { subject, .. }) if subject == Path::new("wiki/concepts/a.md")
        ));

        // The payload stands in for a removed origin, and a link at its address is no capture.
        std::fs::remove_file(root.path().join(origin)).unwrap();
        let held = || lk_vault::list_reviews(root.path(), &dirs).unwrap()[0].effective_state;
        assert_eq!(held(), lk_vault::ReviewEffectiveState::Held);
        #[cfg(unix)]
        {
            let capture = root.path().join(&hold.capture);
            std::fs::remove_file(&capture).unwrap();
            std::os::unix::fs::symlink(root.path().join("wiki/concepts/a.md"), &capture).unwrap();
            assert_eq!(held(), lk_vault::ReviewEffectiveState::Held);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_held_subjects_dangling_discovery_match_leaves_its_peers_loadable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dirs = VaultDirs::default();
        let read = lk_vault::ReadControl::default();
        let (_, payload, concept) = rss_review_fixture(root);
        std::fs::write(root.join(&payload), "corrupt").unwrap();
        let held = "wiki/concepts/a.md";
        let peer = "wiki/concepts/c.md";
        let alias = "wiki/documents/report.md";
        let backing = "backing/report.md";
        let peer_document = "wiki/documents/peer.md";
        write(root, peer, concept);
        write(
            root,
            backing,
            "---\ntype: document\n---\n독점 자료를 검토한다.\n",
        );
        write(
            root,
            peer_document,
            "---\ntype: document\n---\n공유 자료를 검토한다.\n",
        );
        std::os::unix::fs::symlink("../../backing/report.md", root.join(alias)).unwrap();

        let pages = scan(root);
        let existence = crate::scan::VaultExistence::build_at(root, &pages, &dirs).unwrap();
        let evidence = crate::backlinks::concept_evidence_at(
            &pages,
            root,
            &dirs,
            &existence,
            crate::backlinks::ConceptScope::Only(&BTreeSet::from([
                Path::new(held),
                Path::new(peer),
            ])),
            &read,
        )
        .unwrap();
        let receipts = Receipts {
            discovery: [(held, "독점"), (peer, "공유")]
                .map(|(path, query)| {
                    (
                        path.into(),
                        DiscoveryPlan {
                            subject_revision: source_revision(
                                &lk_vault::parse_page(concept).unwrap(),
                            ),
                            queries: vec![lk_vault::DiscoveryQuery {
                                query: query.into(),
                                phrase: false,
                                spacing: false,
                            }],
                            selection: selection::SelectionPlan::default(),
                        },
                    )
                })
                .into(),
            ..Receipts::default()
        };
        let inputs = inputs_from_evidence(
            root,
            &dirs,
            &pages,
            &receipts,
            InputUse::Synthesis,
            &Scope::Selection(BTreeSet::from([held, peer])),
            &existence,
            &evidence,
            &read,
            |root, dirs, queries, read| {
                let discovered =
                    lk_vault::discover_ranked_query_matches_controlled(root, dirs, queries, read)?;
                assert_eq!(
                    discovered.matches[&receipts.discovery[held].queries[0]][0].path,
                    alias
                );
                std::fs::remove_file(root.join(backing))?;
                assert!(lk_vault::resolve_page_owner(root, Path::new(alias)).is_err());
                Ok(discovered)
            },
        )
        .unwrap();

        assert_eq!(
            inputs.held.keys().map(String::as_str).collect::<Vec<_>>(),
            [held]
        );
        assert_eq!(inputs.candidates.len(), 1);
        let candidate = &inputs.candidates[0];
        assert_eq!(candidate.path, peer);
        let discovered = candidate.discovery.as_ref().unwrap();
        assert_eq!(discovered.matches.len(), 1);
        assert_eq!(discovered.matches[0].path, peer_document);
    }

    #[test]
    fn review_dependencies_supply_the_retained_rss_payload_a_review_pins() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let (origin, payload, concept) = rss_review_fixture(root.path());
        let supplied = |root: &Path| {
            let pages = BTreeMap::from([(
                "wiki/concepts/a.md".to_owned(),
                lk_vault::parse_page(concept).unwrap(),
            )]);
            let dependencies = review_dependencies(root, &dirs, &pages).unwrap();
            let dependency = &dependencies["wiki/concepts/a.md"][0];
            assert_eq!(
                dependency.state,
                AuditReviewState::Open,
                "{:?}",
                dependency.errors
            );
            let evidence = &dependency.evidence[0];
            (
                evidence.current.is_some(),
                evidence.archived.as_ref().map(|input| input.path.clone()),
            )
        };
        assert_eq!(
            supplied(root.path()),
            (true, Some(payload.clone())),
            "a subject's audit reads the event another subject binds"
        );
        std::fs::remove_file(root.path().join(origin)).unwrap();
        assert_eq!(
            supplied(root.path()),
            (false, Some(payload)),
            "the retained payload outlives its origin"
        );
    }

    #[test]
    fn receipts_skip_unchanged_inputs_and_track_evidence_and_related_scope() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let source = "---\ntype: document\ntitle: Source\n---\n## Summary\nA uses B under condition X.\n\n## Related Concepts\n- [A](../concepts/a.md)\n";
        let concept = "---\ntype: concept\ntitle: A\nupdated: 2026-01-01\nsource_count: 1\n---\n## Synthesis\nA uses B under X.\n\n## Sources\n- [Source](../documents/source.md)\n\n## Related\n- [B](b.md) — used by A under X.\n";
        let related =
            "---\ntype: concept\ntitle: B\n---\n## Synthesis\nB supplies an implementation.\n";
        write(root.path(), "wiki/documents/source.md", source);
        write(root.path(), "wiki/concepts/a.md", concept);
        write(root.path(), "wiki/concepts/b.md", related);
        let first = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(first.total, 3);
        assert_eq!(first.unreviewed, 3);
        assert_eq!(
            first.counts_by_kind[&AuditSubjectKind::Concept].unreviewed,
            2
        );
        assert_eq!(
            first.counts_by_kind[&AuditSubjectKind::Document].unreviewed,
            1
        );
        assert_eq!(first.candidates.len(), 1);
        assert_eq!(first.candidates[0].evidence.len(), 1);
        assert_eq!(first.candidates[0].related_pages.len(), 1);
        assert!(!root.path().join(STATE).exists());
        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&first.candidates[0])]),
            262_144,
        )
        .unwrap();
        let next = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(next.reviewed_current, 1);
        assert_eq!(next.candidates[0].path, "wiki/concepts/b.md");
        write(
            root.path(),
            "wiki/concepts/a.md",
            &concept
                .replace("2026-01-01", "2026-10-19")
                .replace("source_count: 1", "source_count: 2"),
        );
        assert_eq!(
            plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144)
                .unwrap()
                .reviewed_current,
            1
        );
        // A citation is the audit's own input: an edit stales the receipt and refuses an
        // assessment of the earlier reads.
        write(
            root.path(),
            "wiki/documents/source.md",
            &source.replace("condition X", "condition Y"),
        );
        let stale = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(stale.changed, 1);
        assert_eq!(stale.candidates[0].reason, AuditReason::Changed);
        assert_eq!(stale.candidates[0].path, "wiki/concepts/a.md");
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(&first.candidates[0])]),
                262_144,
            )
            .is_err()
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
        write(root.path(), "wiki/documents/source.md", source);
        // A directly linked page is context: an edit to it leaves the receipt current, yet
        // an assessment of the earlier reads no longer records, since it did not read the
        // page as it is now.
        write(
            root.path(),
            "wiki/concepts/b.md",
            &related.replace("an implementation", "a different implementation"),
        );
        let current = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!((current.reviewed_current, current.changed), (1, 0));
        assert_ne!(current.candidates[0].path, "wiki/concepts/a.md");
        let before = std::fs::read(root.path().join(STATE)).unwrap();
        let refused = record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&first.candidates[0])]),
            262_144,
        )
        .unwrap_err();
        assert!(
            matches!(
                &refused,
                GraphError::AuditSubjectInputChanged { subject, .. } if subject == "wiki/concepts/a.md"
            ),
            "an assessment of earlier reads is an input change: {refused}"
        );
        assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
    }

    #[test]
    fn a_receipt_without_a_currency_key_is_due_even_for_its_exact_reads() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let source = "---\ntype: document\ntitle: Source\n---\n## Summary\nA uses B under condition X.\n\n## Related Concepts\n- [A](../concepts/a.md)\n";
        let concept = "---\ntype: concept\ntitle: A\nupdated: 2026-01-01\nsource_count: 1\n---\n## Synthesis\nA uses B under X.\n\n## Sources\n- [Source](../documents/source.md)\n\n## Related\n- [B](b.md) — used by A under X.\n";
        let related =
            "---\ntype: concept\ntitle: B\n---\n## Synthesis\nB supplies an implementation.\n";
        write(root.path(), "wiki/documents/source.md", source);
        write(root.path(), "wiki/concepts/a.md", concept);
        write(root.path(), "wiki/concepts/b.md", related);
        // An assessment for these exact reads, recorded without the currency key it was due
        // under: nothing says which scope it checked, so its subject is due.
        let mut receipts = Receipts::default();
        receipts.entries.insert(
            "wiki/concepts/a.md".into(),
            AuditAssessment {
                path: "wiki/concepts/a.md".into(),
                file_revision: "d2f6610c4ce312f5dc6d34ee92eb27fb8df9917e189e079820b71d87890a8b91"
                    .into(),
                input_revision: "08bf95944d718cb4ff8b97f79da2482461e33ce576ed73798cc93aa8f9c118e2"
                    .into(),
                disposition: AuditDisposition::Reviewed,
                reason: "Read the complete source and concept.".into(),
                reviews: vec![],
                review_refs: vec![],
                resolutions: vec![],
            },
        );
        write(
            root.path(),
            STATE,
            &serde_json::to_string(&receipts).unwrap(),
        );
        let candidate = load_selected_inputs(
            root.path(),
            &dirs,
            &scan(root.path()),
            &["wiki/concepts/a.md".into()],
        )
        .unwrap()
        .remove(0);
        assert_eq!(
            candidate.input_revision,
            "08bf95944d718cb4ff8b97f79da2482461e33ce576ed73798cc93aa8f9c118e2"
        );
        assert_eq!(candidate.reason, AuditReason::Changed);
    }

    #[test]
    fn automatic_scope_counts_excluded_kinds_and_exact_selection_still_audits_them() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concepts = AuditCorpus {
            kinds: &BTreeSet::from([AuditSubjectKind::Concept]),
            min_sources: 0,
        };
        let (concept, document) = ("wiki/concepts/a.md", "wiki/documents/a.md");
        write(root.path(), concept, "---\ntype: concept\n---\nA claim.\n");
        for path in [document, "wiki/documents/b.md"] {
            write(root.path(), path, "---\ntype: document\n---\nA source.\n");
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let admit = |subjects: AuditCorpus<'_>| {
            admit_available_partitioned(
                &session,
                &dirs,
                subjects,
                &scan(root.path()),
                100,
                u64::MAX,
                &mut |_| Ok(true),
                &mut |_| Ok(true),
                |_, _| Ok(()),
            )
            .unwrap()
        };
        let automatic = admit(concepts);
        assert_eq!(automatic.candidates.len(), 1);
        assert_eq!(automatic.candidates[0].path, concept);
        assert_eq!(
            json!(automatic.coverage()),
            json!({
                "coverage_scope": "corpus", "total": 1, "reviewed_current": 0,
                "follow_up_current": 0, "unreviewed": 1, "changed": 0,
                "counts_by_kind": {"concept": {
                    "total": 1, "reviewed_current": 0, "follow_up_current": 0,
                    "unreviewed": 1, "changed": 0,
                }},
                "excluded_by_kind": {"document": 2},
                "min_sources": 0,
                "below_min_sources": {
                    "total": 0, "reviewed_current": 0, "follow_up_current": 0,
                    "unreviewed": 0, "changed": 0,
                },
                "held": 0,
            })
        );
        assert_eq!(load(root.path()).unwrap().1.pending, [concept]);

        let selected = plan_selected(
            root.path(),
            &dirs,
            concepts,
            &scan(root.path()),
            1,
            &[document.into()],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(selected.candidates[0].kind, AuditSubjectKind::Document);
        assert!(selected.excluded_by_kind.is_empty());
        assert_eq!(
            selected.counts_by_kind[&AuditSubjectKind::Document].total,
            1
        );
        record(
            &session,
            &dirs,
            concepts,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&selected.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        record(
            &session,
            &dirs,
            concepts,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&automatic.candidates[0])]),
            u64::MAX,
        )
        .unwrap();
        let receipts = load(root.path()).unwrap().1;
        assert!(
            receipts.entries.contains_key(document),
            "an excluded kind keeps its exact assessment"
        );
        assert!(receipts.pending.is_empty());

        let read = lk_vault::ReadControl::default();
        let settled = plan(
            root.path(),
            &dirs,
            concepts,
            &scan(root.path()),
            100,
            u64::MAX,
        )
        .unwrap();
        assert!(settled.candidates.is_empty());
        assert_eq!((settled.reviewed_current, settled.total), (1, 1));
        for subjects in [concepts, *ALL] {
            assert_eq!(
                json!(coverage(root.path(), &dirs, subjects, &scan(root.path()), &read).unwrap()),
                json!(
                    plan(
                        root.path(),
                        &dirs,
                        subjects,
                        &scan(root.path()),
                        100,
                        u64::MAX
                    )
                    .unwrap()
                    .coverage()
                ),
            );
        }
        let included = admit(*ALL);
        assert_eq!(included.candidates[0].path, "wiki/documents/b.md");
        assert_eq!((included.reviewed_current, included.total), (2, 3));
        assert!(included.excluded_by_kind.is_empty());
    }

    #[test]
    fn each_class_plans_typed_risk_before_first_discovery_order() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = |name: &str| format!("wiki/concepts/{name}.md");
        let body = |claim: &str| format!("---\ntype: concept\n---\n## Synthesis\n{claim}\n");
        for name in ["a", "hub", "m", "n", "z"] {
            write(root.path(), &concept(name), &body("A scoped claim."));
        }
        let source = |links: &[&str]| {
            let links = links
                .iter()
                .map(|name| format!("- [{name}](../concepts/{name}.md)\n"))
                .collect::<String>();
            format!("---\ntype: document\n---\n## Related Concepts\n{links}")
        };
        let first_source = source(&["hub", "m", "n"]);
        write(root.path(), "wiki/documents/s1.md", &first_source);
        write(root.path(), "wiki/documents/s2.md", &source(&["hub"]));
        let review = "wiki/explorations/z-review.md";
        let metadata = json!({
            "status": "open", "subjects": [concept("z")],
            "evidence": [{"path": "wiki/documents/s1.md", "revision": source_revision(&lk_vault::parse_page(&first_source).unwrap())}],
            "resolution": null,
        });
        write(
            root.path(),
            review,
            &format!("---\ntype: exploration\nreview: {metadata}\n---\nThe claim is unsettled.\n"),
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        record_discovery(
            &session,
            &dirs,
            &scan(root.path()),
            AuditDiscoveryRequest {
                path: concept("n"),
                file_revision: file_revision(&body("A scoped claim.")),
                queries: vec![lk_vault::DiscoveryQuery {
                    query: "unrelated retention".into(),
                    phrase: false,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let order = |plan: &AuditPlan| {
            plan.candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>()
        };
        let unreviewed = plan(root.path(), &dirs, *ALL, &scan(root.path()), 100, u64::MAX).unwrap();
        assert_eq!(
            order(&unreviewed),
            [
                concept("z"),
                concept("hub"),
                concept("n"),
                concept("m"),
                concept("a"),
                "wiki/documents/s1.md".into(),
                "wiki/documents/s2.md".into(),
            ],
            "open review, citing pages, started discovery, then first-discovery order"
        );
        assert_eq!(
            json!(unreviewed.candidates[0].priority),
            json!({"review": "open", "follow_up": false, "evidence_pages": 0, "discovery": false})
        );
        assert_eq!(
            json!(unreviewed.candidates[2].priority),
            json!({"review": null, "follow_up": false, "evidence_pages": 1, "discovery": true})
        );

        let mut assessments = ["z", "hub", "m"].map(|name| {
            assessment(
                unreviewed
                    .candidates
                    .iter()
                    .find(|candidate| candidate.path == concept(name))
                    .unwrap(),
            )
        });
        assessments[0] = follow_up(
            unreviewed
                .candidates
                .iter()
                .find(|candidate| candidate.path == concept("z"))
                .unwrap(),
        );
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(assessments.to_vec()),
            u64::MAX,
        )
        .unwrap();
        let mut resolved = metadata;
        resolved["status"] = json!("resolved");
        resolved["resolution"] = json!("The source settles the claim.");
        write(
            root.path(),
            review,
            &format!("---\ntype: exploration\nreview: {resolved}\n---\nThe claim is settled.\n"),
        );
        for name in ["hub", "m"] {
            write(root.path(), &concept(name), &body("A changed claim."));
        }
        let rotated = plan(root.path(), &dirs, *ALL, &scan(root.path()), 100, u64::MAX).unwrap();
        assert_eq!(
            order(&rotated),
            [
                concept("z"),
                concept("n"),
                concept("hub"),
                concept("a"),
                concept("m"),
                "wiki/documents/s1.md".into(),
                "wiki/documents/s2.md".into(),
            ],
            "classes rotate; a lapsed follow-up precedes citing pages among changed work"
        );
        assert_eq!(
            json!(rotated.candidates[0].priority),
            json!({"review": null, "follow_up": true, "evidence_pages": 0, "discovery": false})
        );
    }

    #[test]
    fn min_sources_bounds_required_coverage_and_plans_required_subjects_first() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = |name: &str| format!("wiki/concepts/{name}.md");
        let body = |claim: &str| format!("---\ntype: concept\n---\n## Synthesis\n{claim}\n");
        for name in ["lone", "narrow", "wide"] {
            write(root.path(), &concept(name), &body("A scoped claim."));
        }
        let source = |links: &[&str]| {
            let links = links
                .iter()
                .map(|name| format!("- [{name}](../concepts/{name}.md)\n"))
                .collect::<String>();
            format!("---\ntype: document\n---\n## Related Concepts\n{links}")
        };
        write(
            root.path(),
            "wiki/documents/s1.md",
            &source(&["narrow", "wide"]),
        );
        write(root.path(), "wiki/documents/s2.md", &source(&["wide"]));
        let corpus = AuditCorpus {
            kinds: &BTreeSet::from([AuditSubjectKind::Concept]),
            min_sources: 2,
        };
        let read = lk_vault::ReadControl::default();
        let order = |plan: &AuditPlan| {
            plan.candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>()
        };
        let counts = |total, unreviewed, changed| {
            json!({
                "total": total, "reviewed_current": 0, "follow_up_current": 0,
                "unreviewed": unreviewed, "changed": changed,
            })
        };

        let first = plan(
            root.path(),
            &dirs,
            corpus,
            &scan(root.path()),
            100,
            u64::MAX,
        )
        .unwrap();
        assert_eq!(
            order(&first),
            [concept("wide"), concept("narrow"), concept("lone")]
        );
        assert_eq!(
            (first.total, first.unreviewed, first.min_sources),
            (1, 1, 2)
        );
        assert_eq!(json!(first.below_min_sources), counts(2, 2, 0));
        assert_eq!(
            json!(coverage(root.path(), &dirs, corpus, &scan(root.path()), &read).unwrap()),
            json!(first.coverage())
        );

        let session = MutationSession::acquire(root.path()).unwrap();
        record(
            &session,
            &dirs,
            corpus,
            &scan(root.path()),
            AuditResults::from(vec![assessment(&first.candidates[1])]),
            u64::MAX,
        )
        .unwrap();
        write(root.path(), &concept("narrow"), &body("A changed claim."));
        let next = plan(root.path(), &dirs, corpus, &scan(root.path()), 1, u64::MAX).unwrap();
        assert_eq!(
            order(&next),
            [concept("wide")],
            "the changed turn yields to an unreviewed required subject"
        );
        assert_eq!((next.total, next.unreviewed, next.changed), (1, 1, 0));
        assert_eq!(json!(next.below_min_sources), counts(2, 1, 1));
        assert_eq!(
            json!(coverage(root.path(), &dirs, corpus, &scan(root.path()), &read).unwrap()),
            json!(next.coverage())
        );

        let selected = plan_selected(
            root.path(),
            &dirs,
            corpus,
            &scan(root.path()),
            1,
            &[concept("lone")],
            u64::MAX,
        )
        .unwrap();
        assert_eq!(order(&selected), [concept("lone")]);
        assert_eq!((selected.total, selected.min_sources), (1, 0));
    }

    #[test]
    fn classes_rotate_under_continuous_changes_and_new_prefixes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let a = "wiki/concepts/a.md";
        let z = "wiki/concepts/z.md";
        let concept = "---\ntype: concept\ntitle: Topic\n---\n## Synthesis\nScoped claim.\n";
        write(root.path(), a, concept);
        write(root.path(), z, concept);
        let session = MutationSession::acquire(root.path()).unwrap();
        let complete = |candidate: &AuditCandidate| {
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(candidate)]),
                262_144,
            )
            .unwrap();
        };
        let first = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        complete(&first.candidates[0]);
        write(root.path(), a, &concept.replace("Scoped", "Changed"));
        write(root.path(), "wiki/concepts/aa.md", concept);
        let changed = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(changed.candidates[0].path, a);
        complete(&changed.candidates[0]);
        write(root.path(), a, &concept.replace("Scoped", "Changed again"));
        write(root.path(), "wiki/concepts/ab.md", concept);
        let waiting = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(waiting.candidates[0].path, z);
        complete(&waiting.candidates[0]);
        let changed = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(changed.candidates[0].path, a);
        complete(&changed.candidates[0]);
        write(root.path(), "wiki/concepts/aaa.md", concept);
        assert_eq!(
            plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144)
                .unwrap()
                .candidates[0]
                .path,
            "wiki/concepts/aa.md"
        );
    }

    #[test]
    fn follow_up_requires_an_open_review_for_concept_and_document_subjects() {
        for (path, format) in [
            ("wiki/concepts/subject.md", "concept"),
            ("wiki/documents/subject.md", "document"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let body = format!(
                "---\ntype: {format}\n---\nThe source declares a policy; deployment is unverified.\n"
            );
            let source = "wiki/documents/evidence.md";
            let evidence = "---\ntype: document\n---\nService X proposes the policy. Deployment is not reported.\n";
            let review = "wiki/explorations/scope-review.md";
            write(root.path(), path, &body);
            write(root.path(), source, evidence);
            let metadata = json!({
                "status": "resolved", "subjects": [path],
                "evidence": [{"path": source, "revision": source_revision(&lk_vault::parse_page(evidence).unwrap())}],
                "resolution": "The source's declared policy scope is confirmed; deployment was not assessed.",
            });
            write(
                root.path(),
                review,
                &format!(
                    "---\ntype: exploration\nreview: {metadata}\n---\nThe narrower source-scope question is settled. This judgment does not establish deployment.\n"
                ),
            );
            let selected = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap();
            assert_eq!(
                selected.candidates[0].reviews[0].state,
                AuditReviewState::Resolved
            );
            let session = MutationSession::acquire(root.path()).unwrap();
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![assessment(&selected.candidates[0])]),
                u64::MAX,
            )
            .unwrap();
            let before = std::fs::read(root.path().join(STATE)).unwrap();
            let mut result = assessment(&selected.candidates[0]);
            result.disposition = AuditDisposition::FollowUp;
            result.reason = "Whether the declared policy was deployed remains unresolved.".into();
            let rejected = record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![result.clone()]),
                u64::MAX,
            );
            assert!(
                rejected.is_err(),
                "resolved scope review cannot satisfy a new unresolved deployment finding for {path}"
            );
            assert_eq!(std::fs::read(root.path().join(STATE)).unwrap(), before);
            let mut receipts: Receipts = serde_json::from_slice(&before).unwrap();
            result.reviews = vec![review.into()];
            receipts.entries.insert(path.into(), result);
            write(
                root.path(),
                STATE,
                &serde_json::to_string(&receipts).unwrap(),
            );
            let reopened = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap();
            assert_eq!(
                reopened.candidates[0].reason,
                AuditReason::Changed,
                "prior follow-up without an open review cannot remain current"
            );
            let mut open = metadata;
            open["status"] = json!("open");
            open["resolution"] = serde_json::Value::Null;
            write(
                root.path(),
                review,
                &format!(
                    "---\ntype: exploration\nreview: {}\n---\nDeployment remains unresolved; an observed deployment record would settle it.\n",
                    open
                ),
            );
            let selected = plan_selected(
                root.path(),
                &dirs,
                *ALL,
                &scan(root.path()),
                1,
                &[path.into()],
                u64::MAX,
            )
            .unwrap();
            let result = follow_up(&selected.candidates[0]);
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![result]),
                u64::MAX,
            )
            .unwrap();
        }
    }

    #[test]
    fn follow_up_requires_a_current_scoped_durable_review() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        let body = "---\ntype: concept\ntitle: A\n---\n## Synthesis\nAn unsupported definition.\n";
        write(root.path(), path, body);
        let input = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        let mut result = assessment(&input.candidates[0]);
        result.disposition = AuditDisposition::FollowUp;
        let session = MutationSession::acquire(root.path()).unwrap();
        let copy = |value: &AuditAssessment| {
            serde_json::from_value::<AuditAssessment>(serde_json::to_value(value).unwrap()).unwrap()
        };
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![copy(&result)]),
                262_144,
            )
            .is_err()
        );
        assert!(!root.path().join(STATE).exists());
        let revision = source_revision(&lk_vault::parse_page(body).unwrap());
        let review = "wiki/explorations/gap.md";
        let content = format!(
            "---\ntype: exploration\ntitle: Gap\nreview: {}\n---\n## Question\nWhat supports this definition?\n",
            json!({"status":"open","subjects":[path],"evidence":[{"path":path,"revision":revision}],"resolution":null})
        );
        write(root.path(), review, &content);
        result.reviews = vec![review.into()];
        result.review_refs = vec![review.into()];
        write(
            root.path(),
            review,
            &content.replace(
                &format!("\"subjects\":[\"{path}\"]"),
                "\"subjects\":[\"wiki/concepts/b.md\"]",
            ),
        );
        assert!(
            record(
                &session,
                &dirs,
                *ALL,
                &scan(root.path()),
                AuditResults::from(vec![copy(&result)]),
                262_144,
            )
            .is_err()
        );
        assert!(!root.path().join(STATE).exists());
        write(root.path(), review, &content);
        let refreshed = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        result.file_revision = refreshed.candidates[0].file_revision.clone();
        result.input_revision = refreshed.candidates[0].input_revision.clone();
        record(
            &session,
            &dirs,
            *ALL,
            &scan(root.path()),
            AuditResults::from(vec![result]),
            262_144,
        )
        .unwrap();
        let current = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(current.reviewed_current, 1);
        assert_eq!(current.follow_up_current, 1);
        assert!(current.candidates.is_empty());
        std::fs::remove_file(root.path().join(review)).unwrap();
        let missing = plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).unwrap();
        assert_eq!(missing.reviewed_current, 0);
        assert_eq!(missing.changed, 1);
        assert_eq!(missing.candidates[0].path, path);
        write(
            root.path(),
            review,
            &content.replace(&revision, &"0".repeat(32)),
        );
        assert_eq!(
            plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144)
                .unwrap()
                .changed,
            1
        );
        write(root.path(), review, &content);
        assert_eq!(
            plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144)
                .unwrap()
                .reviewed_current,
            1
        );
        std::fs::write(root.path().join(STATE), "{invalid").unwrap();
        assert!(plan(root.path(), &dirs, *ALL, &scan(root.path()), 1, 262_144).is_err());
    }
}
