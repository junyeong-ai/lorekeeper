//! Durable assessments live in authored exploration pages, outside regenerated synthesis.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lk_core::concept::Citation;
use lk_core::config::VaultDirs;
use serde::{Deserialize, Serialize};

use crate::{VaultError, parse_page};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewStatus {
    Open,
    Resolved,
}

/// What a review records, when its author declares it. A synthesis keeps the defining claims an
/// open evidence-gap review of its concept names visible, marked as awaiting evidence.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewKind {
    /// Cited sources disagree on a claim under the same subject, scope and time.
    Conflict,
    /// Cited sources no longer support claims the subject depends on, such as its definition.
    EvidenceGap,
}

#[derive(Debug, Clone, Serialize)]
pub struct KnowledgeReview {
    pub status: ReviewStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ReviewKind>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
    pub evidence: Vec<Citation>,
    pub resolution: Option<String>,
    /// For a typed review of a concept a synthesis or an audit proposed, the digest of the
    /// concept's citations it was judged against (`lk_core::concept::citation_digest`). Until the
    /// citations change, its question cannot have been settled by new evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judged_citation_digest: Option<String>,
    /// Superseded by `judged_input_digest`: the digest of the other open reviews an earlier
    /// release recorded. It is kept and validated, but no longer shows the review loop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judged_review_digest: Option<String>,
    /// For a typed review a synthesis proposed, the digest of every input that synthesis read
    /// (its Work's resources and the open reviews naming the concept, by address and revision),
    /// unedited synthesis publications naming the concept aside. With the citation digest it
    /// tells a later synthesis whether anything but those publications changed since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judged_input_digest: Option<String>,
    /// For a typed review a synthesis or an audit published, its `publication_digest` as
    /// published, or as an audit resolved it. While the page's current digest equals it,
    /// the review is exactly what that automation wrote (`ReviewPublisher`); an edit makes it an
    /// ordinary input. A review without one is never treated as automation's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_digest: Option<String>,
}

/// The automation that published a review page still exactly as published. A synthesis's
/// publication records `judged_input_digest`; an audit's never does, and names the one subject
/// it assessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewPublisher {
    Synthesis,
    Audit,
}

/// The digest of a review page's frontmatter (its own `review.publication_digest` aside) and
/// body, which a review automation publishes records to tell its publication from a later edit.
pub fn publication_digest(page: &crate::VaultPage) -> String {
    let mut fields = page.frontmatter.fields.clone();
    if let Some(review) = fields
        .get_mut("review")
        .and_then(serde_json::Value::as_object_mut)
    {
        review.remove("publication_digest");
    }
    let bytes = serde_json::to_vec(&serde_json::json!({"fields": fields, "body": page.body}))
        .expect("review page fields serialize");
    blake3::hash(&bytes).to_hex()[..32].to_string()
}

impl<'de> Deserialize<'de> for KnowledgeReview {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            status: ReviewStatus,
            #[serde(default)]
            kind: Option<ReviewKind>,
            #[serde(default)]
            subjects: Vec<String>,
            #[serde(deserialize_with = "deserialize_evidence")]
            evidence: Vec<Citation>,
            resolution: Option<String>,
            #[serde(default)]
            judged_citation_digest: Option<String>,
            #[serde(default)]
            judged_review_digest: Option<String>,
            #[serde(default)]
            judged_input_digest: Option<String>,
            #[serde(default)]
            publication_digest: Option<String>,
        }
        let mapping = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let fields: Fields = serde_json::from_value(serde_json::Value::Object(mapping))
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            status: fields.status,
            kind: fields.kind,
            subjects: fields.subjects,
            evidence: fields.evidence,
            resolution: fields.resolution,
            judged_citation_digest: fields.judged_citation_digest,
            judged_review_digest: fields.judged_review_digest,
            judged_input_digest: fields.judged_input_digest,
            publication_digest: fields.publication_digest,
        })
    }
}

/// Review evidence cites authored pages by source revision, or an RSS event by the immutable
/// payload revision its origin page binds to a subject.
fn deserialize_evidence<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Citation>, D::Error> {
    let citations = Vec::<Citation>::deserialize(deserializer)?;
    for citation in &citations {
        if let Some(selector) = &citation.rss_event {
            selector
                .validate(&citation.revision)
                .map_err(serde::de::Error::custom)?;
        }
    }
    Ok(citations)
}

/// The exact payload of the RSS event the RSS citation `citation` selects, the archive of RSS
/// review evidence. The payload is an immutable capture the original store always retains, so
/// one that is gone, not a regular file or not that revision's canonical payload is
/// `VaultError::RetainedCaptureChanged`; an intact payload of another event is the citation's
/// error.
pub fn load_retained_rss_payload_controlled(
    root: &Path,
    citation: &Citation,
    read: &crate::ReadControl,
) -> Result<String, VaultError> {
    let selector = citation
        .rss_event
        .as_ref()
        .ok_or_else(|| VaultError::Original("not an RSS citation".into()))?;
    let (payload, bytes) = crate::rss_original::read_capture_controlled(
        root,
        &lk_core::rss_original::event_payload_path(&citation.revision),
        lk_core::rss_original::MAX_RSS_EVENT_BYTES,
        read,
        |bytes| {
            let payload = lk_core::rss_original::decode_event_payload(&bytes, &citation.revision)?;
            Ok((payload, bytes))
        },
    )?;
    if payload.event_id != selector.event_id {
        return Err(VaultError::Original(
            "RSS event differs from its selector".into(),
        ));
    }
    String::from_utf8(bytes).map_err(|error| VaultError::Original(error.to_string()))
}

/// The capture proving that `raw`, the current origin page, binds the RSS event `citation`
/// selects to one of the review's `subjects`: its dependencies are the origin, manifests and
/// payload that proof read, for a publication to guard. A subject whose binding names a lost
/// capture proves nothing, so the others are judged before that loss is reported.
pub fn find_rss_evidence_binding(
    root: &Path,
    subjects: &[String],
    citation: &Citation,
    raw: &str,
    read: &crate::ReadControl,
) -> Result<Option<crate::RssEvidenceCapture>, VaultError> {
    let mut capture = crate::RssEvidenceCapture::build(root, read)?;
    let mut lost = None;
    for subject in subjects {
        match capture.has_citation_in_page(Path::new(subject), citation, raw) {
            Ok(true) => {
                capture.load_citation(Path::new(subject), citation)?;
                return Ok(Some(capture));
            }
            Ok(false) => {}
            Err(VaultError::RetainedCaptureChanged(path)) => {
                lost.get_or_insert(path);
            }
            Err(error) => return Err(error),
        }
    }
    match lost {
        Some(path) => Err(VaultError::RetainedCaptureChanged(path)),
        None => Ok(None),
    }
}

impl KnowledgeReview {
    /// The automation that published `page`, this review's page, when the page is still exactly
    /// its publication.
    pub fn unedited_publisher(&self, page: &crate::VaultPage) -> Option<ReviewPublisher> {
        if self.publication_digest.as_deref() != Some(publication_digest(page).as_str()) {
            None
        } else if self.judged_input_digest.is_some() {
            Some(ReviewPublisher::Synthesis)
        } else {
            (self.subjects.len() == 1).then_some(ReviewPublisher::Audit)
        }
    }

    pub(crate) fn validation_errors(&self, path: &Path, page: &crate::VaultPage) -> Vec<String> {
        let mut errors = Vec::new();
        if page
            .frontmatter
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("exploration")
            || page.frontmatter.get("llm_inputs").is_some()
        {
            errors.push("knowledge reviews require complete authored exploration pages".into());
        }
        let valid_address = |address: &str| {
            lk_core::link::resolve_dest(Path::new(""), address).is_some_and(|resolved| {
                lk_core::vault_path::address(&resolved) == address
                    && resolved
                        .extension()
                        .is_some_and(|extension| extension == "md")
            })
        };
        let mut subjects = std::collections::BTreeSet::new();
        for subject in &self.subjects {
            if !valid_address(subject) || !subjects.insert(subject) {
                errors.push(format!("invalid or duplicate review subject: {subject}"));
            }
        }
        if self.evidence.is_empty() {
            errors.push("review requires evidence".into());
        }
        if self.status == ReviewStatus::Resolved
            && self
                .resolution
                .as_deref()
                .is_none_or(|resolution| resolution.trim().is_empty())
        {
            errors.push("resolved review requires a resolution".into());
        }
        let mut evidence = std::collections::BTreeSet::new();
        let mut origins = std::collections::BTreeMap::new();
        for citation in &self.evidence {
            if *origins
                .entry(&citation.path)
                .or_insert(citation.rss_event.is_some())
                != citation.rss_event.is_some()
            {
                errors.push(format!(
                    "review evidence cites {} both as a page and by its RSS events; cite one",
                    citation.path
                ));
            }
            let selected = citation
                .rss_event
                .as_ref()
                .map(|selector| &selector.event_id);
            if !valid_address(&citation.path) || !evidence.insert((&citation.path, selected)) {
                errors.push(format!(
                    "invalid or duplicate review evidence: {}",
                    citation.path
                ));
            }
            if Path::new(&citation.path) == path {
                errors.push("a review cannot serve as its own evidence".into());
            }
            if citation.rss_event.is_none()
                && let Err(error) = evidence_archive_path(&citation.revision)
            {
                errors.push(error.to_string());
            }
        }
        for (field, digest) in [
            ("judged_citation_digest", &self.judged_citation_digest),
            ("judged_review_digest", &self.judged_review_digest),
            ("judged_input_digest", &self.judged_input_digest),
            ("publication_digest", &self.publication_digest),
        ] {
            if let Some(digest) = digest
                && (self.kind.is_none() || !lk_core::concept::is_source_revision(digest))
            {
                errors.push(format!(
                    "{field} is a typed review's 32-digit lowercase digest"
                ));
            }
        }
        errors
    }

    /// Pages the review body links, resolved as graph reconciliation resolves citations.
    pub(crate) fn linked_pages(path: &Path, page: &crate::VaultPage) -> Vec<PathBuf> {
        lk_core::link::extract_dests(&page.body)
            .iter()
            .filter(|dest| Path::new(dest).extension().is_some_and(|ext| ext == "md"))
            .filter_map(|dest| lk_core::link::resolve_dest(path, dest))
            .collect()
    }

    /// Whether concept synthesis reads the pages citing this evidence: its verified owner is a
    /// declared concept in the concepts collection, as graph reconciliation selects synthesis
    /// targets. An evidence archive copy or a concept-typed page elsewhere is never one.
    pub(crate) fn is_synthesized_concept(
        root: &Path,
        dirs: &VaultDirs,
        evidence: &str,
        frontmatter: &lk_core::frontmatter::Frontmatter,
    ) -> Result<bool, VaultError> {
        if !frontmatter.is_declared_concept() {
            return Ok(false);
        }
        let owner = crate::resolve_page_owner(root, Path::new(evidence))?;
        Ok(lk_core::vault_path::is_concept_page(&owner, dirs))
    }

    /// Refuse pinning a concept this review links. The link makes the review one of the
    /// concept's citations, so the concept's next synthesis reads the review and changes the
    /// pinned revision: the review would need reassessment after every assessment.
    pub(crate) fn self_cited_concept_error(
        root: &Path,
        linked: &[PathBuf],
        evidence: &str,
        synthesized_concept: bool,
    ) -> Result<Option<String>, VaultError> {
        if !synthesized_concept {
            return Ok(None);
        }
        let evidence_path = Path::new(evidence);
        let mut entries = crate::ExistingEntryResolver::new(root);
        for link in linked {
            if link == evidence_path || entries.same_existing_entry(link, evidence_path)? {
                return Ok(Some(format!(
                    "{evidence}: a review cannot pin a concept it links, because the link makes \
                     the review an input to that concept's synthesis; name the concept in \
                     subjects and pin the sources it cites"
                )));
            }
        }
        Ok(None)
    }

    /// Refuse removing historical evidence unless its exact recorded revision is
    /// verified in the archive. A surviving concept cannot substitute for it.
    pub fn ensure_evidence_paths_preserved(
        root: &Path,
        page_paths: &[std::path::PathBuf],
        removed_paths: &[std::path::PathBuf],
    ) -> Result<(), VaultError> {
        for path in page_paths {
            // Destructive preflight needs proof of absence, not a guess from
            // raw text. An illegible page may carry historical review metadata.
            let raw = crate::page_path(root, path).and_then(std::fs::read_to_string).map_err(|error| {
                VaultError::Io(std::io::Error::new(error.kind(), format!(
                    "cannot establish review evidence safety for {}: {error}; repair the page before merging or renaming",
                    path.display()
                )))
            })?;
            let page = parse_page(&raw).map_err(|error| VaultError::Frontmatter(format!(
                "cannot establish review evidence safety for {}: {error}; repair the page before merging or renaming",
                path.display()
            )))?;
            let Some(value) = page.frontmatter.get("review") else {
                continue;
            };
            let review: Self = serde_json::from_value(value.clone())
                .map_err(|e| VaultError::Frontmatter(format!("{}: {e}", path.display())))?;
            for citation in review.evidence {
                let evidence = lk_core::link::resolve_dest(Path::new(""), &citation.path)
                    .ok_or_else(|| {
                        VaultError::Frontmatter(format!(
                            "{}: invalid evidence path {}",
                            path.display(),
                            citation.path
                        ))
                    })?;
                let mut removed = false;
                for path in removed_paths {
                    removed |=
                        path == &evidence || crate::same_existing_entry(root, path, &evidence)?;
                }
                let archived = || -> Result<bool, VaultError> {
                    if citation.rss_event.is_some() {
                        match load_retained_rss_payload_controlled(
                            root,
                            &citation,
                            &crate::ReadControl::default(),
                        ) {
                            Ok(_) => Ok(true),
                            Err(VaultError::RetainedCaptureChanged(_)) => Ok(false),
                            Err(error) => Err(error),
                        }
                    } else {
                        Ok(load_archived_evidence(root, &citation.revision)?.is_some())
                    }
                };
                if removed && !archived()? {
                    return Err(VaultError::Frontmatter(format!(
                        "refusing to remove {}: review {} records it as historical evidence without a verified archive; archive its recorded revision before merging or renaming",
                        evidence.display(),
                        path.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Plan current subject/pointer migration separately from immutable historical citations.
/// Returned snapshots include the exact inputs needed to compose each caller's page edits.
pub fn plan_review_repointing(
    root: &Path,
    page_paths: &[PathBuf],
    redirects: &[(PathBuf, PathBuf)],
    plan: &mut crate::MutationPlan,
) -> Result<BTreeMap<PathBuf, (String, String)>, VaultError> {
    fn address(value: &str) -> Result<PathBuf, VaultError> {
        lk_core::link::resolve_dest(Path::new(""), value)
            .filter(|path| {
                lk_core::vault_path::address(path) == value
                    && path.extension().is_some_and(|extension| extension == "md")
            })
            .ok_or_else(|| {
                VaultError::Frontmatter(format!("invalid knowledge review address: {value}"))
            })
    }

    fn destination(
        resolver: &mut crate::ExistingPageResolver,
        path: &Path,
        redirects: &BTreeMap<PathBuf, PathBuf>,
    ) -> Result<Option<PathBuf>, VaultError> {
        Ok(resolver
            .resolve(path)?
            .and_then(|owner| redirects.get(&owner).cloned()))
    }

    fn set<T: Serialize>(raw: &str, key: &str, value: &T) -> Result<String, VaultError> {
        let value = serde_json::to_string(value)
            .map_err(|error| VaultError::Serialization(error.to_string()))?;
        crate::set_frontmatter_field(raw, key, &value)
            .ok_or_else(|| VaultError::Frontmatter("review migration requires frontmatter".into()))
    }

    let mut destinations = BTreeMap::new();
    for (from, into) in redirects {
        if destinations
            .insert(from.clone(), into.clone())
            .is_some_and(|prior| prior != *into)
        {
            return Err(VaultError::Frontmatter(
                "review address has conflicting destinations".into(),
            ));
        }
    }
    let mut resolver = crate::ExistingPageResolver::new(root, destinations.keys().cloned())?;
    let mut reviews = BTreeMap::new();
    let mut pointer_subjects: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    let mut updates = BTreeMap::new();
    for path in page_paths {
        let raw = std::fs::read_to_string(crate::page_path(root, path)?)?;
        let page = parse_page(&raw).map_err(VaultError::Frontmatter)?;
        if let Some(value) = page.frontmatter.get("review") {
            let review: KnowledgeReview = serde_json::from_value(value.clone())
                .map_err(|error| VaultError::Frontmatter(error.to_string()))?;
            reviews.insert(
                path.clone(),
                (lk_core::concept::file_revision(&raw), review),
            );
        }
        let Some(pointer) = page.frontmatter.get("knowledge_review") else {
            continue;
        };
        let moved_subject = destination(&mut resolver, path, &destinations)?;
        let review_path = pointer.as_str().and_then(|pointer| address(pointer).ok());
        let Some(review_path) = review_path else {
            if moved_subject.is_some() {
                return Err(VaultError::Frontmatter(
                    "moved subject requires an exact knowledge_review address".into(),
                ));
            }
            continue;
        };
        let moved_review = destination(&mut resolver, &review_path, &destinations)?;
        if moved_subject.is_some() {
            pointer_subjects
                .entry(review_path)
                .or_default()
                .insert(lk_core::vault_path::address(path));
        }
        if moved_subject.is_some() || moved_review.is_some() {
            let after = match moved_review {
                Some(review) => set(
                    &raw,
                    "knowledge_review",
                    &lk_core::vault_path::address(&review),
                )?,
                None => raw.clone(),
            };
            updates.insert(path.clone(), (raw, after));
        }
    }
    let mut review_resolver = crate::ExistingPageResolver::new(root, reviews.keys().cloned())?;
    for (pointer, subjects) in pointer_subjects {
        let owner = review_resolver.resolve(&pointer)?.ok_or_else(|| {
            VaultError::Frontmatter(format!(
                "moved subject's knowledge_review is not an available authored review: {}",
                pointer.display()
            ))
        })?;
        let declared = reviews[&owner]
            .1
            .subjects
            .iter()
            .map(|subject| crate::resolve_page_owner(root, &address(subject)?))
            .collect::<Result<BTreeSet<_>, _>>()?;
        let requested = subjects
            .iter()
            .map(|subject| crate::resolve_page_owner(root, &address(subject)?))
            .collect::<Result<BTreeSet<_>, _>>()?;
        if !requested.is_subset(&declared) {
            return Err(VaultError::Frontmatter(format!(
                "knowledge_review does not declare the moved subject: {}; explicitly reassess its scope before moving or merging the subject",
                owner.display()
            )));
        }
    }
    let mut archives = BTreeSet::new();
    for (path, (revision, mut review)) in reviews {
        let mut subjects = Vec::new();
        let mut unique = BTreeSet::new();
        let mut changed = false;
        for subject in &review.subjects {
            let target = match address(subject) {
                Ok(path) => destination(&mut resolver, &path, &destinations)?
                    .map(|path| lk_core::vault_path::address(&path))
                    .unwrap_or_else(|| subject.clone()),
                Err(_) => subject.clone(),
            };
            changed |= target != *subject;
            if unique.insert(target.clone()) {
                subjects.push(target);
            }
        }
        if !changed {
            continue;
        }
        let raw = std::fs::read_to_string(crate::page_path(root, &path)?)?;
        if lk_core::concept::file_revision(&raw) != revision {
            return Err(VaultError::Frontmatter(format!(
                "review changed during address migration: {}",
                path.display()
            )));
        }
        let page = parse_page(&raw).map_err(VaultError::Frontmatter)?;
        let errors = review.validation_errors(&path, &page);
        if !errors.is_empty() {
            return Err(VaultError::Frontmatter(errors.join("; ")));
        }
        let authored_revision = lk_core::concept::source_revision(&page);
        let archive = evidence_archive_path(&authored_revision)?;
        if archives.insert(archive.clone()) {
            match load_archived_evidence(root, &authored_revision)? {
                Some(page) => plan.require(
                    archive,
                    page.original.expect("parsed archive retains exact bytes"),
                    crate::Pin::Retained,
                ),
                None => plan.create(archive, raw.clone()),
            }
        }
        review.subjects = subjects;
        let current = updates
            .remove(&path)
            .map(|(_, after)| after)
            .unwrap_or_else(|| raw.clone());
        updates.insert(path, (raw, set(&current, "review", &review)?));
    }
    Ok(updates)
}

/// Plans an audit's resolving the open review `raw` at `path`, still exactly what automation
/// published, with `resolution`, and returns the resolved page, sealed with its own
/// `publication_digest` so it stays automation's. The edit takes the place of the plan's pins of
/// `raw`. As in any rewrite of a review, its prior revision is archived first, so evidence pinned
/// to it stays retrievable.
pub fn plan_review_resolution(
    root: &Path,
    path: &str,
    raw: &str,
    resolution: &str,
    plan: &mut crate::MutationPlan,
) -> Result<String, VaultError> {
    let page = parse_page(raw).map_err(VaultError::Frontmatter)?;
    let mut review = page
        .frontmatter
        .get("review")
        .cloned()
        .and_then(|value| serde_json::from_value::<KnowledgeReview>(value).ok())
        .ok_or_else(|| VaultError::ReviewRefused(format!("{path} is not a knowledge review")))?;
    if review.status != ReviewStatus::Open || review.unedited_publisher(&page).is_none() {
        return Err(VaultError::ReviewRefused(format!(
            "{path} is not an open review exactly as automation published it"
        )));
    }
    if resolution.trim().is_empty() {
        return Err(VaultError::ReviewRefused(format!(
            "resolving {path} requires a resolution"
        )));
    }
    review.status = ReviewStatus::Resolved;
    review.resolution = Some(resolution.trim().to_owned());
    let render = |review: &KnowledgeReview| {
        let value = serde_json::to_string(review)
            .map_err(|error| VaultError::Serialization(error.to_string()))?;
        crate::set_frontmatter_field(raw, "review", &value)
            .ok_or_else(|| VaultError::Frontmatter("review resolution requires frontmatter".into()))
    };
    let unsealed = parse_page(&render(&review)?).map_err(VaultError::Frontmatter)?;
    review.publication_digest = Some(publication_digest(&unsealed));
    let resolved = render(&review)?;
    let authored_revision = lk_core::concept::source_revision(&page);
    let archive = evidence_archive_path(&authored_revision)?;
    match load_archived_evidence(root, &authored_revision)? {
        Some(archived) => plan.require(
            archive,
            archived
                .original
                .expect("parsed archive retains exact bytes"),
            crate::Pin::Retained,
        ),
        None => plan.create(archive, raw.to_owned()),
    }
    plan.edit_pinned(path, raw.to_owned(), resolved.clone());
    Ok(resolved)
}

/// Current usability of an authored judgment; never rewrites its historical status.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewEffectiveState {
    Open,
    Resolved,
    NeedsReassessment,
    /// Valid, but RSS evidence it cites is bound to an original that is gone or altered: it is
    /// neither judged nor relied on until the original is restored.
    Held,
    Invalid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewPreview {
    pub path: String,
    pub effective_state: ReviewEffectiveState,
    pub relation: String,
}

pub(crate) fn review_previews_from_reports_controlled(
    root: &Path,
    reports: &[ReviewReport],
    read: &crate::ReadControl,
) -> Result<BTreeMap<String, Vec<ReviewPreview>>, VaultError> {
    let mut result: BTreeMap<String, Vec<ReviewPreview>> = BTreeMap::new();
    let mut owners = BTreeMap::new();
    for report in reports {
        let evidence = report
            .review
            .iter()
            .flat_map(|review| &review.evidence)
            .map(|citation| citation.path.clone())
            .collect::<Vec<_>>();
        let associations = review_associations(
            root,
            report.subjects(),
            &evidence,
            &mut owners,
            || Ok(report.effective_state == ReviewEffectiveState::Invalid),
            read,
        )?;
        for (path, subject) in associations {
            result.entry(path).or_default().push(ReviewPreview {
                path: report.path.clone(),
                effective_state: report.effective_state,
                relation: if subject { "subject" } else { "evidence" }.into(),
            });
        }
    }
    read.check()?;
    Ok(result)
}

fn review_associations(
    root: &Path,
    subjects: &[String],
    evidence: &[String],
    owners: &mut BTreeMap<String, Option<String>>,
    mut is_invalid: impl FnMut() -> Result<bool, VaultError>,
    read: &crate::ReadControl,
) -> Result<BTreeMap<String, bool>, VaultError> {
    let mut result = BTreeMap::new();
    for (address, subject) in subjects
        .iter()
        .map(|path| (path, true))
        .chain(evidence.iter().map(|path| (path, false)))
    {
        read.check()?;
        let Some(path) = lk_core::link::resolve_dest(Path::new(""), address).filter(|path| {
            lk_core::vault_path::address(path) == *address
                && path.extension().is_some_and(|extension| extension == "md")
        }) else {
            continue;
        };
        let owner = match owners.get(address) {
            Some(owner) => owner.clone(),
            None => {
                let found = crate::find_page_owner(root, &path);
                read.check()?;
                let owner = match found {
                    Ok(owner) => owner.map(|path| lk_core::vault_path::address(&path)),
                    Err(_) if is_invalid()? => continue,
                    Err(error) => return Err(error),
                };
                owners.insert(address.clone(), owner.clone());
                owner
            }
        };
        if let Some(owner) = owner {
            result
                .entry(owner)
                .and_modify(|is_subject| *is_subject |= subject)
                .or_insert(subject);
        }
    }
    read.check()?;
    Ok(result)
}

impl ReviewEffectiveState {
    pub fn requires_attention(self) -> bool {
        matches!(self, Self::NeedsReassessment | Self::Held | Self::Invalid)
    }
}

/// Review records counted by effective state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReviewHealth {
    pub open: usize,
    pub resolved: usize,
    pub needs_reassessment: usize,
    pub held: usize,
    pub invalid: usize,
}

impl ReviewHealth {
    pub fn from_reports(reports: &[ReviewReport]) -> Self {
        let mut health = Self::default();
        for report in reports {
            match report.effective_state {
                ReviewEffectiveState::Open => health.open += 1,
                ReviewEffectiveState::Resolved => health.resolved += 1,
                ReviewEffectiveState::NeedsReassessment => health.needs_reassessment += 1,
                ReviewEffectiveState::Held => health.held += 1,
                ReviewEffectiveState::Invalid => health.invalid += 1,
            }
        }
        health
    }

    pub fn requires_attention(&self) -> bool {
        self.needs_reassessment > 0 || self.held > 0 || self.invalid > 0
    }
}

#[derive(Default, Clone)]
struct ReviewScope {
    subjects: Vec<String>,
}

impl ReviewScope {
    fn from_metadata(value: &serde_json::Value) -> Self {
        let subjects = value
            .as_object()
            .and_then(|mapping| mapping.get("subjects"))
            .and_then(|value| serde_json::from_value::<Vec<String>>(value.clone()).ok())
            .unwrap_or_default();
        Self { subjects }
    }
}

#[derive(Clone, Serialize)]
pub struct ReviewReport {
    pub path: String,
    pub review: Option<KnowledgeReview>,
    pub effective_state: ReviewEffectiveState,
    pub changed_evidence: Vec<String>,
    pub archived_evidence: Vec<String>,
    pub missing_evidence: Vec<String>,
    /// RSS evidence bound to an original that is gone or altered.
    pub held_evidence: std::collections::BTreeSet<crate::EvidenceHold>,
    pub errors: Vec<String>,
    #[serde(skip)]
    scope: ReviewScope,
    #[serde(skip)]
    unedited_publisher: Option<ReviewPublisher>,
}

impl ReviewReport {
    /// Explicit subjects from the same parsed metadata as this report's diagnostics.
    /// Other invalid fields do not erase scope or establish a valid assessment.
    pub fn subjects(&self) -> &[String] {
        &self.scope.subjects
    }

    /// The automation that published the page, while it records a `publication_digest` its
    /// current content still matches. An edit, or a review recorded without that digest, makes
    /// it an ordinary review.
    pub fn unedited_publisher(&self) -> Option<ReviewPublisher> {
        self.unedited_publisher
    }

    fn classify(&self) -> ReviewEffectiveState {
        let Some(review) = &self.review else {
            return ReviewEffectiveState::Invalid;
        };
        if !self.errors.is_empty() {
            ReviewEffectiveState::Invalid
        } else if !self.held_evidence.is_empty() {
            ReviewEffectiveState::Held
        } else if review.status == ReviewStatus::Resolved && self.unedited_publisher.is_some() {
            // An audit's resolution records its judgment of a subject that any later change
            // brings back to the audit, so a change in what it cited reopens nothing.
            ReviewEffectiveState::Resolved
        } else if !self.changed_evidence.is_empty() {
            ReviewEffectiveState::NeedsReassessment
        } else {
            match review.status {
                ReviewStatus::Open => ReviewEffectiveState::Open,
                ReviewStatus::Resolved => ReviewEffectiveState::Resolved,
            }
        }
    }
}

#[derive(Serialize)]
pub struct EvidenceReport {
    pub citations: Vec<Citation>,
    /// Exact file snapshots, including bookkeeping, for guarded publication.
    pub file_revisions: BTreeMap<String, String>,
    /// Equal recorded addresses, not a count of independent observations.
    pub origins: BTreeMap<String, Vec<String>>,
    pub unknown_origins: Vec<String>,
}

fn read_source_snapshot(root: &Path, path: &str) -> Result<(String, crate::VaultPage), VaultError> {
    read_source_snapshot_controlled(root, path, &crate::ReadControl::default())
}

fn read_source_snapshot_controlled(
    root: &Path,
    path: &str,
    read: &crate::ReadControl,
) -> Result<(String, crate::VaultPage), VaultError> {
    #[cfg(test)]
    tests::record_source_read();
    read.check()?;
    let path = lk_core::link::resolve_dest(Path::new(""), path)
        .ok_or_else(|| VaultError::Frontmatter("invalid evidence path".into()))?;
    let text = read.read_to_string(&crate::page_path(root, &path)?)?;
    let page = parse_page(&text).map_err(|e| VaultError::Frontmatter(e.to_string()));
    read.check()?;
    Ok((text, page?))
}

pub fn evidence_archive_path(revision: &str) -> Result<std::path::PathBuf, VaultError> {
    if revision.len() != 32
        || !revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(VaultError::Frontmatter(
            "invalid evidence revision: expected BLAKE3-128 lowercase hex".into(),
        ));
    }
    Ok(Path::new(".lorekeeper/evidence").join(format!("{revision}.md")))
}

/// Whether an exact vault address names an available, verified evidence archive.
pub fn is_archived_evidence(root: &Path, path: &Path) -> Result<bool, VaultError> {
    let Some(revision) = path.file_stem().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    if evidence_archive_path(revision).ok().as_deref() != Some(path) {
        return Ok(false);
    }
    Ok(load_archived_evidence(root, revision)?.is_some())
}

/// Retrieve a historical source only after verifying its authored revision.
/// Missing archives are distinct from corrupt or unreadable archives.
pub fn load_archived_evidence(
    root: &Path,
    revision: &str,
) -> Result<Option<crate::VaultPage>, VaultError> {
    load_archived_evidence_controlled(root, revision, &crate::ReadControl::default())
}

pub fn load_archived_evidence_controlled(
    root: &Path,
    revision: &str,
    read: &crate::ReadControl,
) -> Result<Option<crate::VaultPage>, VaultError> {
    #[cfg(test)]
    tests::record_archive_read();
    read.check()?;
    let path = evidence_archive_path(revision)?;
    let raw = match read.read_to_string(&crate::page_path(root, &path)?) {
        Ok(raw) => raw,
        Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let page = parse_page(&raw).map_err(|error| {
        VaultError::Frontmatter(format!(
            "corrupt evidence archive {}: {error}",
            path.display()
        ))
    });
    read.check()?;
    let page = page?;
    if lk_core::concept::source_revision(&page) != revision {
        return Err(VaultError::Frontmatter(format!(
            "corrupt evidence archive {}: authored revision mismatch",
            path.display()
        )));
    }
    read.check()?;
    Ok(Some(page))
}

fn evidence_report(snapshots: &[(String, String, crate::VaultPage)]) -> EvidenceReport {
    let mut report = EvidenceReport {
        citations: Vec::new(),
        file_revisions: BTreeMap::new(),
        origins: BTreeMap::new(),
        unknown_origins: Vec::new(),
    };
    for (path, raw, page) in snapshots {
        report
            .file_revisions
            .insert(path.clone(), lk_core::concept::file_revision(raw));
        report.citations.push(Citation::new(Path::new(path), page));
        if let Some(origin) = page
            .frontmatter
            .get("source_url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            report
                .origins
                .entry(origin.to_string())
                .or_default()
                .push(path.clone());
        } else {
            report.unknown_origins.push(path.clone());
        }
    }
    report
}

fn read_snapshots(
    root: &Path,
    paths: &[String],
) -> Result<Vec<(String, String, crate::VaultPage)>, VaultError> {
    paths
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|path| {
            let (raw, page) = read_source_snapshot(root, path)?;
            Ok((path.clone(), raw, page))
        })
        .collect()
}

/// Inspect exactly the requested current pages. Missing provenance stays unknown.
pub fn inspect_evidence(root: &Path, paths: &[String]) -> Result<EvidenceReport, VaultError> {
    Ok(evidence_report(&read_snapshots(root, paths)?))
}

/// Preserve the exact source bytes read, addressed by authored revision. Every input
/// and existing archive is validated before publishing any new snapshot.
pub fn archive_evidence(root: &Path, paths: &[String]) -> Result<EvidenceReport, VaultError> {
    let snapshots = read_snapshots(root, paths)?;
    let report = evidence_report(&snapshots);
    for citation in &report.citations {
        load_archived_evidence(root, &citation.revision)?;
    }
    for ((_, raw, _), citation) in snapshots.iter().zip(&report.citations) {
        if load_archived_evidence(root, &citation.revision)?.is_some() {
            continue;
        }
        publish_archive(root, &citation.revision, raw)?;
    }
    Ok(report)
}

/// Publish an imported document without discarding its previous authored evidence.
/// The archive is durable before the exact-byte guarded target edit is attempted.
pub fn publish_document(
    session: &crate::MutationSession,
    path: &Path,
    content: &str,
) -> Result<(), VaultError> {
    publish_document_expected(session, path, content, None)
}

/// Retain the derivation snapshot through evidence capture and publication.
pub fn publish_document_expected(
    session: &crate::MutationSession,
    path: &Path,
    content: &str,
    expected: Option<&Option<String>>,
) -> Result<(), VaultError> {
    publish_document_expected_with_plan(
        session,
        path,
        content,
        expected,
        crate::MutationPlan::default(),
    )
}

/// Extend an archive-before-edit publication with already validated immutable dependencies.
pub fn publish_document_expected_with_plan(
    session: &crate::MutationSession,
    path: &Path,
    content: &str,
    expected: Option<&Option<String>>,
    mut plan: crate::MutationPlan,
) -> Result<(), VaultError> {
    plan_document_publication(session, path, content, expected, &mut plan)?;
    session.apply(plan)
}

/// Append an archive-before-edit publication to a caller-owned guarded mutation.
pub fn plan_document_publication(
    session: &crate::MutationSession,
    path: &Path,
    content: &str,
    expected: Option<&Option<String>>,
    plan: &mut crate::MutationPlan,
) -> Result<(), VaultError> {
    let full = crate::writable_page_path(session.root(), path)?;
    crate::writer::refuse_format_change(&full, content)?;
    let current = match std::fs::read_to_string(&full) {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if expected.is_some_and(|expected| expected != &current) {
        return Err(std::io::Error::other(format!(
            "document changed since it was read: {}",
            path.display()
        ))
        .into());
    }
    let after = parse_page(content).map_err(VaultError::Frontmatter)?;
    match current {
        Some(before) => {
            if before == content {
                plan.require(path, before, crate::Pin::Editable);
                return Ok(());
            }
            let old = parse_page(&before).map_err(VaultError::Frontmatter)?;
            if lk_core::concept::source_revision(&old) != lk_core::concept::source_revision(&after)
            {
                let address = path
                    .to_str()
                    .ok_or_else(|| VaultError::Frontmatter("document path is not UTF-8".into()))?;
                let address = lk_core::vault_path::address(Path::new(address));
                let report = archive_evidence(session.root(), std::slice::from_ref(&address))?;
                if report.file_revisions.get(&address)
                    != Some(&lk_core::concept::file_revision(&before))
                {
                    return Err(VaultError::Frontmatter(format!(
                        "document changed while archiving: {}",
                        path.display()
                    )));
                }
                let revision = lk_core::concept::source_revision(&old);
                let archived = load_archived_evidence(session.root(), &revision)?
                    .and_then(|page| page.original)
                    .ok_or_else(|| {
                        VaultError::Frontmatter("archived evidence disappeared".into())
                    })?;
                plan.require(
                    evidence_archive_path(&revision)?,
                    archived,
                    crate::Pin::Retained,
                );
            }
            // MutationPlan compares the exact captured bytes again before writing.
            plan.edit(path, before, content.to_owned());
        }
        None => {
            plan.create(path, content.to_owned());
        }
    }
    Ok(())
}

fn publish_archive(root: &Path, revision: &str, raw: &str) -> Result<(), VaultError> {
    // Publish durable bytes through VaultWriter, then a no-clobber hard link.
    // Even concurrent archivers cannot silently replace an existing snapshot.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let destination = crate::writable_page_path(root, &evidence_archive_path(revision)?)?;
    let directory = destination
        .parent()
        .expect("archive has an evidence directory");
    std::fs::create_dir_all(directory)?;
    let staging = loop {
        let candidate = directory.join(format!(
            ".archive-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| {
        crate::VaultWriter::new(&staging).write_page_sync(Path::new("snapshot.md"), raw)?;
        match std::fs::hard_link(staging.join("snapshot.md"), &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                load_archived_evidence(root, revision)?.ok_or_else(|| {
                    VaultError::Frontmatter(
                        "evidence archive disappeared during publication".into(),
                    )
                })?;
            }
            Err(error) => return Err(VaultError::Io(error)),
        }
        #[cfg(unix)]
        lk_core::fs::sync_directory(directory)?;
        Ok(())
    })();
    let cleanup = std::fs::remove_dir_all(staging);
    result?;
    cleanup?;
    Ok(())
}

/// What a review page's own text says.
struct ReviewMetadata {
    review: Option<KnowledgeReview>,
    errors: Vec<String>,
    scope: ReviewScope,
    linked: Vec<PathBuf>,
    unedited_publisher: Option<ReviewPublisher>,
}

/// One evidence page's state as review evaluation compares it, read once per capture.
struct CurrentEvidence {
    revision: String,
    synthesized_concept: bool,
}

/// The evidence one capture compared reviews with, each page and archive read once.
#[derive(Default)]
struct EvidenceStates {
    revisions: BTreeMap<String, Result<CurrentEvidence, VaultError>>,
    archives: BTreeMap<String, Result<bool, String>>,
}

enum ReviewEntry {
    Metadata(Arc<ReviewMetadata>),
    Evaluated(Box<ReviewReport>),
}

/// The metadata of each page the last inventory read, none for a page that is no review. It
/// answers for a page whose text is still the one it was parsed from.
struct ParsedReviews(BTreeMap<PathBuf, (Arc<str>, Option<Arc<ReviewMetadata>>)>);

/// The owner of each page reviews declare as a subject, or why its address establishes none.
#[derive(Default)]
struct SubjectOwners(BTreeMap<String, Result<Option<PathBuf>, String>>);

impl SubjectOwners {
    fn resolve(
        &mut self,
        vault: &crate::VaultRoot,
        metadata: &ReviewMetadata,
        read: &crate::ReadControl,
    ) -> Result<(), VaultError> {
        for subject in &metadata.scope.subjects {
            if !self.0.contains_key(subject) {
                read.check()?;
                let owner = vault
                    .find_owner(Path::new(subject))
                    .map_err(|error| VaultError::from(error).to_string());
                self.0.insert(subject.clone(), owner);
            }
        }
        Ok(())
    }

    fn errors<'a>(&'a self, metadata: &'a ReviewMetadata) -> impl Iterator<Item = String> + 'a {
        metadata.scope.subjects.iter().filter_map(|subject| {
            let error = self.0.get(subject)?.as_ref().err()?;
            Some(format!("{subject}: {error}"))
        })
    }
}

/// Fresh review membership with evidence evaluated only for requested paths.
/// Keep this view within one capture; external editors do not hold the writer lock.
pub struct ReviewInventory {
    root: PathBuf,
    dirs: VaultDirs,
    entries: BTreeMap<String, ReviewEntry>,
    /// Each entry's owner.
    owners: BTreeMap<String, PathBuf>,
    subjects: SubjectOwners,
    evidence: EvidenceStates,
    associations: Option<BTreeMap<String, Vec<(String, bool)>>>,
}

impl ReviewInventory {
    pub fn load(root: &Path, dirs: &VaultDirs) -> Result<Self, VaultError> {
        Self::load_controlled(root, dirs, &crate::ReadControl::default())
    }

    pub fn load_controlled(
        root: &Path,
        dirs: &VaultDirs,
        read: &crate::ReadControl,
    ) -> Result<Self, VaultError> {
        read.check()?;
        let root = lk_core::fs::canonicalize(root)?;
        let inventory = crate::store::load_markdown_inventory_controlled(
            &root,
            &lk_core::vault_path::explorations_dir(dirs),
            read,
        )?;
        let vault = crate::VaultRoot::new(&root)?;
        let known = read.derived::<ParsedReviews>();
        let mut parsed = BTreeMap::new();
        let mut entries = BTreeMap::new();
        let mut owners = BTreeMap::new();
        let mut subjects = SubjectOwners::default();
        for (path, owner) in inventory.owners {
            read.check()?;
            let metadata = match read.page_text(&root.join(&path)) {
                Ok((text, _)) => {
                    let metadata = match known.as_ref().and_then(|known| known.0.get(&path)) {
                        Some((parsed, metadata)) if *parsed == text => metadata.clone(),
                        _ => review_metadata(&path, &text).map(Arc::new),
                    };
                    parsed.insert(path.clone(), (text, metadata.clone()));
                    metadata
                }
                Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
                Err(error) => Some(Arc::new(ReviewMetadata::unreadable(error))),
            };
            if let Some(metadata) = metadata {
                subjects.resolve(&vault, &metadata, read)?;
                let address = lk_core::vault_path::address(&path);
                entries.insert(address.clone(), ReviewEntry::Metadata(metadata));
                owners.insert(address, owner);
            }
        }
        read.check()?;
        read.keep_derived(Arc::new(ParsedReviews(parsed)));
        Ok(Self {
            root,
            dirs: dirs.clone(),
            entries,
            owners,
            subjects,
            evidence: EvidenceStates::default(),
            associations: None,
        })
    }

    pub fn validate_root(&self, root: &Path) -> Result<(), VaultError> {
        if lk_core::fs::canonicalize(root)? != self.root {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "review inventory belongs to another vault",
            )
            .into());
        }
        Ok(())
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn subjects(&self, path: &str) -> Option<&[String]> {
        self.entries.get(path).map(|entry| match entry {
            ReviewEntry::Metadata(metadata) => metadata.scope.subjects.as_slice(),
            ReviewEntry::Evaluated(report) => report.subjects(),
        })
    }

    /// The owner of the review at `path`.
    pub fn owner(&self, path: &str) -> Option<&Path> {
        self.owners.get(path).map(PathBuf::as_path)
    }

    /// The owner of a page some review here declares as `subject`, none while it is missing, or
    /// why its address establishes none.
    pub fn subject_owner(&self, subject: &str) -> Result<Option<&Path>, &str> {
        match self.subjects.0.get(subject) {
            Some(Ok(owner)) => Ok(owner.as_deref()),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }

    /// The automation that published the review at `path`, while it is unedited
    /// (`ReviewReport::unedited_publisher`).
    pub fn unedited_publisher(&self, path: &str) -> Option<ReviewPublisher> {
        self.entries.get(path).and_then(|entry| match entry {
            ReviewEntry::Metadata(metadata) => metadata.unedited_publisher,
            ReviewEntry::Evaluated(report) => report.unedited_publisher,
        })
    }

    pub fn has_errors(&self, path: &str) -> Option<bool> {
        self.entries.get(path).map(|entry| match entry {
            ReviewEntry::Metadata(metadata) => {
                !metadata.errors.is_empty() || self.subjects.errors(metadata).next().is_some()
            }
            ReviewEntry::Evaluated(report) => !report.errors.is_empty(),
        })
    }

    /// Reviews associated through evidence alone, preserving declared-subject precedence.
    pub fn evidence_review_paths_controlled(
        &mut self,
        owner: &str,
        read: &crate::ReadControl,
    ) -> Result<Vec<String>, VaultError> {
        self.prepare_previews(read)?;
        Ok(self
            .associations
            .as_ref()
            .expect("prepared review associations")
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|(_, subject)| !subject)
            .map(|(path, _)| path.clone())
            .collect())
    }

    pub fn load_report(&mut self, path: &str) -> Option<ReviewReport> {
        self.load_report_controlled(path, &crate::ReadControl::default())
            .expect("default review evaluation cannot be cancelled")
    }

    pub fn load_report_controlled(
        &mut self,
        path: &str,
        read: &crate::ReadControl,
    ) -> Result<Option<ReviewReport>, VaultError> {
        read.check()?;
        let Some(entry) = self.entries.get_mut(path) else {
            return Ok(None);
        };
        if let ReviewEntry::Metadata(metadata) = entry {
            let report = evaluate_review(
                &self.root,
                &self.dirs,
                path,
                metadata,
                &self.subjects,
                &mut self.evidence,
                read,
            )?;
            read.check()?;
            *entry = ReviewEntry::Evaluated(Box::new(report));
        }
        read.check()?;
        Ok(match entry {
            ReviewEntry::Evaluated(report) => Some(ReviewReport::clone(report)),
            ReviewEntry::Metadata(_) => unreachable!("review was evaluated"),
        })
    }

    pub(crate) fn prepare_previews(&mut self, read: &crate::ReadControl) -> Result<(), VaultError> {
        read.check()?;
        if self.associations.is_some() {
            return Ok(());
        }
        let root = self.root.clone();
        let paths = self.paths().map(str::to_owned).collect::<Vec<_>>();
        let mut owners = BTreeMap::new();
        let mut result: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
        for path in paths {
            let (subjects, evidence) = match &self.entries[&path] {
                ReviewEntry::Metadata(metadata) => {
                    (metadata.scope.subjects.clone(), metadata.review.as_ref())
                }
                ReviewEntry::Evaluated(report) => {
                    (report.subjects().to_vec(), report.review.as_ref())
                }
            };
            let evidence = evidence
                .iter()
                .flat_map(|review| &review.evidence)
                .map(|citation| citation.path.clone())
                .collect::<Vec<_>>();
            let associations = review_associations(
                &root,
                &subjects,
                &evidence,
                &mut owners,
                || {
                    if self.has_errors(&path) == Some(true) {
                        return Ok(true);
                    }
                    Ok(self
                        .load_report_controlled(&path, read)?
                        .expect("captured review path")
                        .effective_state
                        == ReviewEffectiveState::Invalid)
                },
                read,
            )?;
            for (owner, subject) in associations {
                result
                    .entry(owner)
                    .or_default()
                    .push((path.clone(), subject));
            }
        }
        read.check()?;
        self.associations = Some(result);
        Ok(())
    }

    pub(crate) fn previews_for_owner(
        &mut self,
        owner: &str,
        read: &crate::ReadControl,
    ) -> Result<Vec<ReviewPreview>, VaultError> {
        self.prepare_previews(read)?;
        let paths = self
            .associations
            .as_ref()
            .expect("prepared review associations")
            .get(owner)
            .cloned()
            .unwrap_or_default();
        paths
            .into_iter()
            .map(|(path, subject)| {
                let report = self
                    .load_report_controlled(&path, read)?
                    .expect("captured review path");
                Ok(ReviewPreview {
                    path,
                    effective_state: report.effective_state,
                    relation: if subject { "subject" } else { "evidence" }.into(),
                })
            })
            .collect()
    }
}

impl ReviewMetadata {
    fn unreadable(error: VaultError) -> Self {
        Self {
            review: None,
            errors: vec![error.to_string()],
            scope: ReviewScope::default(),
            linked: Vec::new(),
            unedited_publisher: None,
        }
    }
}

/// The review metadata of the page at `path` holding `content`, none when it declares no review.
fn review_metadata(path: &Path, content: &str) -> Option<ReviewMetadata> {
    let page = match parse_page(content) {
        Ok(page) => page,
        Err(error) => {
            let error = VaultError::Frontmatter(error.to_string());
            return Some(ReviewMetadata::unreadable(error));
        }
    };
    let value = page.frontmatter.get("review")?;
    let mut metadata = ReviewMetadata {
        review: None,
        errors: Vec::new(),
        scope: ReviewScope::from_metadata(value),
        linked: KnowledgeReview::linked_pages(path, &page),
        unedited_publisher: None,
    };
    match serde_json::from_value::<KnowledgeReview>(value.clone()) {
        Err(error) => metadata.errors.push(error.to_string()),
        Ok(review) => {
            metadata
                .errors
                .extend(review.validation_errors(path, &page));
            metadata.unedited_publisher = review.unedited_publisher(&page);
            metadata.review = Some(review);
        }
    }
    Some(metadata)
}

/// The report the review page `content` gives once published at `path`: its metadata read from
/// `content`, its evidence as the vault holds it now. `None` when `content` declares no review.
pub fn evaluate_review_publication(
    root: &Path,
    dirs: &VaultDirs,
    path: &str,
    content: &str,
    read: &crate::ReadControl,
) -> Result<Option<ReviewReport>, VaultError> {
    read.check()?;
    let Some(metadata) = review_metadata(Path::new(path), content) else {
        return Ok(None);
    };
    let mut subjects = SubjectOwners::default();
    subjects.resolve(&crate::VaultRoot::new(root)?, &metadata, read)?;
    evaluate_review(
        root,
        dirs,
        path,
        &metadata,
        &subjects,
        &mut EvidenceStates::default(),
        read,
    )
    .map(Some)
}

fn evaluate_review(
    root: &Path,
    dirs: &VaultDirs,
    path: &str,
    metadata: &ReviewMetadata,
    subjects: &SubjectOwners,
    evidence: &mut EvidenceStates,
    read: &crate::ReadControl,
) -> Result<ReviewReport, VaultError> {
    read.check()?;
    let mut report = ReviewReport {
        path: path.into(),
        review: metadata.review.clone(),
        effective_state: ReviewEffectiveState::Invalid,
        changed_evidence: Vec::new(),
        archived_evidence: Vec::new(),
        missing_evidence: Vec::new(),
        held_evidence: std::collections::BTreeSet::new(),
        errors: subjects
            .errors(metadata)
            .chain(metadata.errors.iter().cloned())
            .collect(),
        scope: metadata.scope.clone(),
        unedited_publisher: metadata.unedited_publisher,
    };
    if let Some(review) = &metadata.review {
        for citation in &review.evidence {
            read.check()?;
            if lk_core::link::resolve_dest(Path::new(""), &citation.path).as_deref()
                == Some(Path::new(path))
            {
                report
                    .errors
                    .push("a review cannot serve as its own evidence".into());
                continue;
            }
            if citation.rss_event.is_some() {
                evaluate_rss_evidence(root, &review.subjects, citation, &mut report, read)?;
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) =
                evidence.archives.entry(citation.revision.clone())
            {
                let value = match load_archived_evidence_controlled(root, &citation.revision, read)
                {
                    Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
                    result => result,
                }
                .map(|archive| archive.is_some())
                .map_err(|error| error.to_string());
                entry.insert(value);
            }
            let archived = evidence
                .archives
                .get(&citation.revision)
                .expect("captured archive result");
            let archived = match archived {
                Ok(true) => {
                    report.archived_evidence.push(citation.path.clone());
                    true
                }
                Ok(false) => false,
                Err(error) => {
                    report.errors.push(format!("{}: {error}", citation.path));
                    false
                }
            };
            if let std::collections::btree_map::Entry::Vacant(entry) =
                evidence.revisions.entry(citation.path.clone())
            {
                let value = match read_source_snapshot_controlled(root, &citation.path, read) {
                    Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
                    result => result,
                }
                .and_then(|(_, page)| {
                    Ok(CurrentEvidence {
                        revision: lk_core::concept::source_revision(&page),
                        synthesized_concept: KnowledgeReview::is_synthesized_concept(
                            root,
                            dirs,
                            &citation.path,
                            &page.frontmatter,
                        )?,
                    })
                });
                entry.insert(value);
            }
            let current = evidence
                .revisions
                .get(&citation.path)
                .expect("captured source result");
            match current {
                Ok(current) => {
                    if current.revision != citation.revision {
                        report.changed_evidence.push(citation.path.clone());
                    }
                    match KnowledgeReview::self_cited_concept_error(
                        root,
                        &metadata.linked,
                        &citation.path,
                        current.synthesized_concept,
                    ) {
                        Ok(Some(error)) => report.errors.push(error),
                        Ok(None) => {}
                        Err(error) => report.errors.push(format!("{}: {error}", citation.path)),
                    }
                }
                Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    report.missing_evidence.push(citation.path.clone());
                    if !archived {
                        report.errors.push(format!(
                            "{}: current evidence missing without a verified archive",
                            citation.path
                        ));
                    }
                }
                Err(error) => report.errors.push(format!("{}: {error}", citation.path)),
            }
        }
    }
    report.effective_state = report.classify();
    read.check()?;
    Ok(report)
}

/// RSS evidence is current while its origin page still binds the event to a subject; a payload
/// the original store retains stands in for a removed origin.
fn evaluate_rss_evidence(
    root: &Path,
    subjects: &[String],
    citation: &Citation,
    report: &mut ReviewReport,
    read: &crate::ReadControl,
) -> Result<(), VaultError> {
    let retained = match load_retained_rss_payload_controlled(root, citation, read) {
        Ok(_) => true,
        Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
        Err(VaultError::RetainedCaptureChanged(capture)) => {
            report.held_evidence.insert(crate::EvidenceHold {
                origin: citation.path.clone().into(),
                capture,
            });
            false
        }
        Err(error) => {
            report.errors.push(format!("{}: {error}", citation.path));
            false
        }
    };
    if retained {
        report.archived_evidence.push(citation.path.clone());
    }
    match read_source_snapshot_controlled(root, &citation.path, read) {
        Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
        Ok((raw, _)) => match find_rss_evidence_binding(root, subjects, citation, &raw, read) {
            Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
            Ok(Some(_)) => {}
            Ok(None) => report.changed_evidence.push(citation.path.clone()),
            Err(VaultError::RetainedCaptureChanged(capture)) => {
                report.held_evidence.insert(crate::EvidenceHold {
                    origin: citation.path.clone().into(),
                    capture,
                });
            }
            Err(error) => report.errors.push(format!("{}: {error}", citation.path)),
        },
        // The retained payload stands in for a removed origin; one that is not retained was
        // already reported held or failed above.
        Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            report.missing_evidence.push(citation.path.clone());
        }
        Err(error) => report.errors.push(format!("{}: {error}", citation.path)),
    }
    Ok(())
}

/// Report open assessments and evidence drift without changing a recorded judgment.
pub fn list_reviews(root: &Path, dirs: &VaultDirs) -> Result<Vec<ReviewReport>, VaultError> {
    list_reviews_controlled(root, dirs, &crate::ReadControl::default())
}

pub fn list_reviews_controlled(
    root: &Path,
    dirs: &VaultDirs,
    read: &crate::ReadControl,
) -> Result<Vec<ReviewReport>, VaultError> {
    let mut inventory = ReviewInventory::load_controlled(root, dirs, read)?;
    let paths = inventory.paths().map(str::to_owned).collect::<Vec<_>>();
    paths
        .iter()
        .map(|path| {
            inventory
                .load_report_controlled(path, read)
                .map(|report| report.expect("captured review path"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    std::thread_local! {
        static REVIEW_READS: std::cell::Cell<(usize, usize)> = const {
            std::cell::Cell::new((0, 0))
        };
        static CANCEL_ARCHIVE_READ: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const {
            std::cell::RefCell::new(None)
        };
    }

    pub(super) fn record_source_read() {
        REVIEW_READS.with(|reads| {
            let (sources, archives) = reads.get();
            reads.set((sources + 1, archives));
        });
    }

    pub(super) fn record_archive_read() {
        REVIEW_READS.with(|reads| {
            let (sources, archives) = reads.get();
            reads.set((sources, archives + 1));
        });
        CANCEL_ARCHIVE_READ.with(|flag| {
            if let Some(flag) = flag.borrow_mut().take() {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }

    fn bound_rss_review_evidence(root: &Path) -> Vec<Citation> {
        use lk_core::rss_evidence::{
            ConceptEvidence, RSS_EVIDENCE_SCHEMA, RssEventSelection, RssEventSelector,
        };
        let session = crate::MutationSession::acquire(root).unwrap();
        let events = (0..2).map(|index| serde_json::from_value::<lk_core::event::Event>(serde_json::json!({
            "id":format!("rss:2026-10-18:{index:016x}"),"source_id":"rss","source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z","date":"2026-10-18","title":format!("Title {index}"),"body":format!("Evidence {index}."),
            "url":null,"author":null,"labels":[],"category":null,"performance_category":null,"is_self":false,"is_personal":false,"metadata":{}
        })).unwrap()).collect::<Vec<_>>();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(
            &events.iter().collect::<Vec<_>>(),
        )
        .unwrap();
        let reference = crate::publish_rss_original(&session, &capture).unwrap();
        drop(session);
        let selections = capture
            .manifest
            .events
            .iter()
            .map(|event| RssEventSelection {
                event_id: event.event_id.clone(),
                revision: event.revision.clone(),
            })
            .collect::<Vec<_>>();
        let declarations = vec![ConceptEvidence {
            schema: RSS_EVIDENCE_SCHEMA.into(),
            concept: "wiki/concepts/topic.md".into(),
            manifest: reference.clone(),
            events: selections.clone(),
        }];
        let write = |path: &str, raw: &str| {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, raw).unwrap();
        };
        write(
            "daily/rss.md",
            &format!(
                "---\ntype: daily\nsource: rss\ncreated: 2026-10-18\nsource_record: {{rss_original: {}}}\nconcept_evidence: {}\n---\n## Related Concepts\n- [Topic](../wiki/concepts/topic.md)\n",
                serde_json::to_string(&reference).unwrap(),
                serde_json::to_string(&declarations).unwrap()
            ),
        );
        write(
            "wiki/concepts/topic.md",
            "---\ntype: concept\n---\nA scoped claim.\n",
        );
        selections
            .into_iter()
            .map(|event| Citation {
                path: "daily/rss.md".into(),
                revision: event.revision,
                rss_event: Some(RssEventSelector {
                    schema: RSS_EVIDENCE_SCHEMA.into(),
                    event_id: event.event_id,
                }),
            })
            .collect()
    }

    #[test]
    fn rss_event_evidence_holds_while_its_origin_binds_a_subject() {
        let root = tempfile::tempdir().unwrap();
        let evidence = bound_rss_review_evidence(root.path());
        let write = |path: &str, raw: &str| {
            let full = root.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, raw).unwrap();
        };
        let review_of = |subject: &str, evidence: &[Citation]| {
            let metadata = serde_json::json!({"status":"open","subjects":[subject],
                "evidence":evidence,"resolution":null});
            format!(
                "---\ntype: exploration\ntitle: Disagreement\nreview: {metadata}\n---\nTwo events disagree.\n"
            )
        };
        let review = |subject: &str| review_of(subject, &evidence);
        let dirs = VaultDirs::default();
        let report_of = |raw: String| {
            write("wiki/explorations/disagreement.md", &raw);
            list_reviews(root.path(), &dirs)
                .unwrap()
                .into_iter()
                .find(|report| report.path == "wiki/explorations/disagreement.md")
                .unwrap()
        };
        let report = |subject: &str| {
            write("wiki/explorations/disagreement.md", &review(subject));
            list_reviews(root.path(), &dirs)
                .unwrap()
                .into_iter()
                .find(|report| report.path == "wiki/explorations/disagreement.md")
                .unwrap()
        };

        let bound = report("wiki/concepts/topic.md");
        assert!(bound.errors.is_empty(), "{:?}", bound.errors);
        assert!(bound.changed_evidence.is_empty());
        assert_eq!(
            bound.archived_evidence.len(),
            2,
            "the payload is the archive"
        );
        assert_eq!(bound.effective_state, ReviewEffectiveState::Open);

        let unbound = report("wiki/concepts/other.md");
        assert_eq!(
            unbound.changed_evidence.len(),
            2,
            "no subject binds the events"
        );

        let mut mixed = evidence.clone();
        mixed.push(Citation::at_revision(
            Path::new("daily/rss.md"),
            "b".repeat(32),
        ));
        let mixed = report_of(review_of("wiki/concepts/topic.md", &mixed));
        assert!(
            mixed
                .errors
                .iter()
                .any(|error| error.contains("both as a page and by its RSS events")),
            "{:?}",
            mixed.errors
        );

        std::fs::remove_file(root.path().join("daily/rss.md")).unwrap();
        let removed = report("wiki/concepts/topic.md");
        assert_eq!(removed.missing_evidence.len(), 2);
        assert!(
            removed.errors.is_empty(),
            "a retained payload stands in for a removed origin: {:?}",
            removed.errors
        );
        let raw = review("wiki/concepts/topic.md");
        crate::plan_curation(
            root.path(),
            &dirs,
            &[],
            crate::CurationPlan {
                evidence: vec![crate::PageRevision {
                    path: "wiki/concepts/topic.md".into(),
                    revision: lk_core::concept::file_revision(
                        "---\ntype: concept\n---\nA scoped claim.\n",
                    ),
                }],
                concepts: Vec::new(),
                reviews: vec![crate::ReviewCuration {
                    path: "wiki/explorations/disagreement.md".into(),
                    revision: Some(lk_core::concept::file_revision(&raw)),
                    content: raw.clone(),
                }],
                pages: Vec::new(),
            },
        )
        .expect("curation accepts a removed origin whose payload the store retains");
        let refused = crate::plan_curation(
            root.path(),
            &dirs,
            &[],
            crate::CurationPlan {
                evidence: vec![crate::PageRevision {
                    path: "wiki/concepts/topic.md".into(),
                    revision: lk_core::concept::file_revision(
                        "---\ntype: concept\n---\nA scoped claim.\n",
                    ),
                }],
                concepts: Vec::new(),
                reviews: vec![crate::ReviewCuration {
                    path: "wiki/explorations/new-finding.md".into(),
                    revision: None,
                    content: raw.clone(),
                }],
                pages: Vec::new(),
            },
        );
        assert!(
            refused.is_err_and(|error| error.to_string().contains("new RSS review evidence")),
            "a payload alone cannot prove a binding no origin recorded"
        );
        write(
            "wiki/concepts/other.md",
            "---\ntype: concept\n---\nAnother claim.\n",
        );
        let moved = review("wiki/concepts/other.md");
        let transferred = crate::plan_curation(
            root.path(),
            &dirs,
            &[],
            crate::CurationPlan {
                evidence: vec![crate::PageRevision {
                    path: "wiki/concepts/other.md".into(),
                    revision: lk_core::concept::file_revision(
                        "---\ntype: concept\n---\nAnother claim.\n",
                    ),
                }],
                concepts: Vec::new(),
                reviews: vec![crate::ReviewCuration {
                    path: "wiki/explorations/disagreement.md".into(),
                    revision: Some(lk_core::concept::file_revision(&raw)),
                    content: moved,
                }],
                pages: Vec::new(),
            },
        );
        assert!(
            transferred.is_err_and(|error| error.to_string().contains("new RSS review evidence")),
            "a recorded pin does not transfer to another subject"
        );

        let mut swapped = evidence.clone();
        let first = swapped[0].rss_event.clone();
        swapped[0].rss_event = swapped[1].rss_event.clone();
        swapped[1].rss_event = first;
        let swapped = report_of(review_of("wiki/concepts/topic.md", &swapped));
        assert!(
            swapped.archived_evidence.is_empty()
                && swapped.held_evidence.is_empty()
                && swapped
                    .errors
                    .iter()
                    .all(|error| error.contains("RSS event differs from its selector"))
                && swapped.errors.len() == 2,
            "a payload of another event is no archive of this selector: {:?}",
            swapped.errors
        );
    }

    fn discovery_review_fixture() -> (tempfile::TempDir, VaultDirs) {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concepts = lk_core::vault_path::concepts_dir(&dirs);
        let reviews = lk_core::vault_path::explorations_dir(&dirs);
        std::fs::create_dir_all(root.path().join(&concepts)).unwrap();
        std::fs::create_dir_all(root.path().join(&reviews)).unwrap();
        for (name, body) in [
            ("selected", "Focus evidence."),
            ("unrelated", "Other evidence."),
        ] {
            let path = concepts.join(format!("{name}.md"));
            std::fs::write(
                root.path().join(&path),
                format!("---\ntype: concept\ntitle: {name}\n---\n{body}\n"),
            )
            .unwrap();
            let address = lk_core::vault_path::address(&path);
            let evidence = archive_evidence(root.path(), std::slice::from_ref(&address)).unwrap();
            let review = serde_json::json!({"status":"open", "subjects":[address], "evidence":evidence.citations});
            std::fs::write(
                root.path().join(&reviews).join(format!("{name}.md")),
                format!("---\ntype: exploration\nreview: {review}\n---\nA scoped assessment.\n"),
            )
            .unwrap();
        }
        (root, dirs)
    }

    #[test]
    fn discovery_hydrates_only_matching_review_evidence_with_exact_capture_parity() {
        let (root, dirs) = discovery_review_fixture();
        let queries = [crate::DiscoveryRecipe::complete(vec![
            crate::DiscoveryQuery {
                query: "Focus".into(),
                phrase: false,
                spacing: false,
            },
        ])];
        REVIEW_READS.with(|reads| reads.set((0, 0)));
        let (actual, _) = crate::capture_discovery_batch_controlled(
            root.path(),
            &dirs,
            &queries,
            None,
            &crate::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(actual[0].candidates.len(), 1);
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (1, 1));
        let reports = list_reviews(root.path(), &dirs).unwrap();
        let (expected, _) = crate::capture_discovery_batch_controlled(
            root.path(),
            &dirs,
            &queries,
            Some(&reports),
            &crate::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(actual[0].guarded_pages(), expected[0].guarded_pages());
    }

    #[test]
    fn controlled_discovery_stops_review_reads_at_cancellation() {
        let (root, dirs) = discovery_review_fixture();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let read = crate::ReadControl::new(cancelled.clone());
        CANCEL_ARCHIVE_READ.with(|flag| *flag.borrow_mut() = Some(cancelled));
        REVIEW_READS.with(|reads| reads.set((0, 0)));
        let queries = [crate::DiscoveryRecipe::complete(vec![
            crate::DiscoveryQuery {
                query: "Focus".into(),
                phrase: false,
                spacing: false,
            },
        ])];
        let result =
            crate::capture_discovery_batch_controlled(root.path(), &dirs, &queries, None, &read);
        assert!(matches!(result, Err(VaultError::Cancelled)));
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (0, 1));
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_review_is_read_again_once_edited_and_its_subjects_are_always_current() {
        let (root, dirs) = discovery_review_fixture();
        let read = crate::ReadControl::default().with_immediate_page_reuse();
        let review = lk_core::vault_path::address(
            &lk_core::vault_path::explorations_dir(&dirs).join("selected.md"),
        );
        let subject = lk_core::vault_path::address(
            &lk_core::vault_path::concepts_dir(&dirs).join("selected.md"),
        );
        let load = || ReviewInventory::load_controlled(root.path(), &dirs, &read).unwrap();
        let first = load();
        assert_eq!(first.has_errors(&review), Some(false));
        assert_eq!(first.subject_owner(&subject), Ok(Some(Path::new(&subject))));

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("page.md"), "outside").unwrap();
        std::fs::remove_file(root.path().join(&subject)).unwrap();
        assert_eq!(load().subject_owner(&subject), Ok(None));
        std::os::unix::fs::symlink(outside.path().join("page.md"), root.path().join(&subject))
            .unwrap();
        let escaped = load();
        assert_eq!(escaped.has_errors(&review), Some(true));
        assert!(escaped.subject_owner(&subject).is_err());

        std::fs::write(root.path().join(&review), "No review any more.\n").unwrap();
        assert!(load().subjects(&review).is_none());
    }

    #[test]
    fn cancelled_review_evaluation_never_becomes_a_cached_invalid_report() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let (root, dirs) = discovery_review_fixture();
        let cancelled = Arc::new(AtomicBool::new(false));
        let read = crate::ReadControl::new(cancelled.clone());
        let mut inventory = ReviewInventory::load_controlled(root.path(), &dirs, &read).unwrap();
        let path = lk_core::vault_path::address(
            &lk_core::vault_path::explorations_dir(&dirs).join("selected.md"),
        );
        REVIEW_READS.with(|reads| reads.set((0, 0)));
        CANCEL_ARCHIVE_READ.with(|flag| *flag.borrow_mut() = Some(cancelled.clone()));
        assert!(matches!(
            inventory.load_report_controlled(&path, &read),
            Err(VaultError::Cancelled)
        ));
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (0, 1));
        cancelled.store(false, Ordering::Relaxed);
        assert_eq!(
            inventory
                .load_report_controlled(&path, &read)
                .unwrap()
                .unwrap()
                .effective_state,
            ReviewEffectiveState::Open
        );
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (1, 2));
        cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            inventory.load_report_controlled(&path, &read),
            Err(VaultError::Cancelled)
        ));
        assert!(matches!(
            inventory.load_report_controlled("missing.md", &read),
            Err(VaultError::Cancelled)
        ));
        assert!(matches!(
            ReviewInventory::load_controlled(root.path(), &dirs, &read),
            Err(VaultError::Cancelled)
        ));
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (1, 2));
    }

    #[test]
    fn unrelated_corrupt_archives_stay_unread_until_selected_or_globally_checked() {
        let (root, dirs) = discovery_review_fixture();
        let path = lk_core::vault_path::explorations_dir(&dirs).join("unrelated.md");
        let page = parse_page(&std::fs::read_to_string(root.path().join(&path)).unwrap()).unwrap();
        let review: KnowledgeReview =
            serde_json::from_value(page.frontmatter.get("review").unwrap().clone()).unwrap();
        std::fs::write(
            root.path()
                .join(evidence_archive_path(&review.evidence[0].revision).unwrap()),
            "Corrupt retained evidence.",
        )
        .unwrap();
        let query = |query: &str| crate::DiscoveryQuery {
            query: query.into(),
            phrase: false,
            spacing: false,
        };
        REVIEW_READS.with(|reads| reads.set((0, 0)));
        let selected = crate::capture_discovery(root.path(), &dirs, &[query("Focus")]).unwrap();
        assert_eq!(selected.candidates[0].card.reviews.open, 1);
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (1, 1));
        let unrelated = crate::capture_discovery(root.path(), &dirs, &[query("Other")]).unwrap();
        assert_eq!(unrelated.candidates[0].card.reviews.invalid, 1);
        assert!(
            list_reviews(root.path(), &dirs)
                .unwrap()
                .iter()
                .any(|report| report.effective_state == ReviewEffectiveState::Invalid)
        );
    }

    #[test]
    fn review_inventory_reads_only_selected_evidence_once_per_capture() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let directory = lk_core::vault_path::explorations_dir(&dirs);
        std::fs::create_dir_all(root.path().join(&directory)).unwrap();
        let source = "---\ntype: document\n---\nCurrent evidence.\n";
        std::fs::write(root.path().join("source.md"), source).unwrap();
        let evidence = archive_evidence(root.path(), &["source.md".into()]).unwrap();
        for name in ["a", "b", "unrelated"] {
            let citations = if name == "unrelated" {
                serde_json::json!([{"path":"missing.md","revision":"0".repeat(32)}])
            } else {
                serde_json::to_value(&evidence.citations).unwrap()
            };
            let metadata = serde_json::json!({
                "status":"open","subjects":["source.md"],"evidence":citations
            });
            std::fs::write(
                root.path().join(&directory).join(format!("{name}.md")),
                format!("---\ntype: exploration\nreview: {metadata}\n---\nReview.\n"),
            )
            .unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("cyclic.md", root.path().join("cyclic.md")).unwrap();
            let metadata = serde_json::json!({
                "status":"open","subjects":["cyclic.md"],"evidence":evidence.citations
            });
            std::fs::write(
                root.path().join(&directory).join("invalid-subject.md"),
                format!("---\ntype: exploration\nreview: {metadata}\n---\nReview.\n"),
            )
            .unwrap();
        }
        REVIEW_READS.with(|reads| reads.set((0, 0)));
        let mut inventory = ReviewInventory::load(root.path(), &dirs).unwrap();
        let expected_count = if cfg!(unix) { 4 } else { 3 };
        assert_eq!(inventory.paths().count(), expected_count);
        #[cfg(unix)]
        assert_eq!(
            inventory.has_errors(&lk_core::vault_path::address(
                &directory.join("invalid-subject.md")
            )),
            Some(true)
        );
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (0, 0));
        for name in ["a", "b", "a"] {
            let path = lk_core::vault_path::address(&directory.join(format!("{name}.md")));
            assert_eq!(inventory.subjects(&path).unwrap(), ["source.md"]);
            let report = inventory.load_report(&path).unwrap();
            assert_eq!(report.effective_state, ReviewEffectiveState::Open);
            assert!(report.errors.is_empty());
        }
        assert_eq!(REVIEW_READS.with(std::cell::Cell::get), (1, 1));
        let all = list_reviews(root.path(), &dirs).unwrap();
        assert_eq!(all.len(), expected_count);
        assert_eq!(
            all.last().unwrap().effective_state,
            ReviewEffectiveState::Invalid
        );
    }

    #[test]
    fn fresh_review_inventory_detects_same_metadata_evidence_and_archive_edits() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let directory = lk_core::vault_path::explorations_dir(&dirs);
        std::fs::create_dir_all(root.path().join(&directory)).unwrap();
        let original = "---\ntype: document\n---\nAlpha.\n";
        let changed = original.replace("Alpha", "Omega");
        let source = root.path().join("source.md");
        std::fs::write(&source, original).unwrap();
        let evidence = archive_evidence(root.path(), &["source.md".into()]).unwrap();
        let metadata = serde_json::json!({
            "status":"open","subjects":["source.md"],"evidence":evidence.citations
        });
        let review = lk_core::vault_path::address(&directory.join("review.md"));
        std::fs::write(
            root.path().join(&review),
            format!("---\ntype: exploration\nreview: {metadata}\n---\nReview.\n"),
        )
        .unwrap();
        assert_eq!(
            ReviewInventory::load(root.path(), &dirs)
                .unwrap()
                .load_report(&review)
                .unwrap()
                .effective_state,
            ReviewEffectiveState::Open
        );

        let source_before = std::fs::metadata(&source).unwrap();
        std::fs::write(&source, &changed).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(source_before.modified().unwrap()))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&source).unwrap().len(),
            source_before.len()
        );
        assert_eq!(
            std::fs::metadata(&source).unwrap().modified().unwrap(),
            source_before.modified().unwrap()
        );
        let drifted = ReviewInventory::load(root.path(), &dirs)
            .unwrap()
            .load_report(&review)
            .unwrap();
        assert_eq!(
            drifted.effective_state,
            ReviewEffectiveState::NeedsReassessment
        );
        assert_eq!(drifted.changed_evidence, ["source.md"]);

        std::fs::write(&source, original).unwrap();
        let archive = root
            .path()
            .join(evidence_archive_path(&evidence.citations[0].revision).unwrap());
        let archive_before = std::fs::metadata(&archive).unwrap();
        std::fs::write(&archive, &changed).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(archive_before.modified().unwrap()))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&archive).unwrap().len(),
            archive_before.len()
        );
        assert_eq!(
            std::fs::metadata(&archive).unwrap().modified().unwrap(),
            archive_before.modified().unwrap()
        );
        let corrupt = ReviewInventory::load(root.path(), &dirs)
            .unwrap()
            .load_report(&review)
            .unwrap();
        assert_eq!(corrupt.effective_state, ReviewEffectiveState::Invalid);
        assert!(corrupt.changed_evidence.is_empty());
        assert!(
            corrupt
                .errors
                .iter()
                .any(|error| error.contains("corrupt evidence archive"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_repointing_accepts_symlink_subject_scope_but_keeps_hardlinks_distinct() {
        for hardlink in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let before = "---\ntype: concept\nknowledge_review: review-alias.md\n---\nOld claim.\n";
            std::fs::write(root.path().join("old.md"), before).unwrap();
            let evidence = "---\ntype: concept\n---\nSurvivor.\n";
            std::fs::write(root.path().join("new.md"), evidence).unwrap();
            if hardlink {
                std::fs::hard_link(root.path().join("old.md"), root.path().join("alias.md"))
                    .unwrap();
            } else {
                std::os::unix::fs::symlink("old.md", root.path().join("alias.md")).unwrap();
            }
            let metadata = serde_json::json!({
                "status":"open", "subjects":["alias.md"],
                "evidence":[{"path":"new.md","revision":lk_core::concept::source_revision(&parse_page(evidence).unwrap())}]
            });
            let review = format!("---\ntype: exploration\nreview: {metadata}\n---\nOpen review.\n");
            std::fs::write(root.path().join("review.md"), &review).unwrap();
            std::os::unix::fs::symlink("review.md", root.path().join("review-alias.md")).unwrap();
            let result = plan_review_repointing(
                root.path(),
                &["old.md".into(), "new.md".into(), "review.md".into()],
                &[("old.md".into(), "new.md".into())],
                &mut crate::MutationPlan::default(),
            );
            if hardlink {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("does not declare the moved subject")
                );
            } else {
                let updates = result.unwrap();
                let migrated = parse_page(&updates[Path::new("review.md")].1).unwrap();
                let metadata_after = migrated.frontmatter.get("review").unwrap();
                assert_eq!(metadata_after["subjects"], serde_json::json!(["new.md"]));
                assert_eq!(metadata_after["evidence"], metadata["evidence"]);
            }
            assert_eq!(
                std::fs::read_to_string(root.path().join("review.md")).unwrap(),
                review
            );
        }
    }

    #[test]
    fn unchanged_document_publication_keeps_composed_work_and_guards_target() {
        let root = tempfile::tempdir().unwrap();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let document = "---\ntype: document\n---\nUnchanged source.\n";
        std::fs::write(root.path().join("document.md"), document).unwrap();
        let mut plan = crate::MutationPlan::default();
        plan.create("work.json", "pending work".into());
        publish_document_expected_with_plan(
            &session,
            Path::new("document.md"),
            document,
            Some(&Some(document.into())),
            plan,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("work.json")).unwrap(),
            "pending work"
        );
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        let mut plan = crate::MutationPlan::default();
        plan_document_publication(
            &session,
            Path::new("document.md"),
            document,
            Some(&Some(document.into())),
            &mut plan,
        )
        .unwrap();
        plan.create("next-work.json", "next work".into());
        std::fs::write(
            root.path().join("document.md"),
            document.replace("Unchanged", "Changed"),
        )
        .unwrap();
        assert!(session.apply(plan).is_err());
        assert!(!root.path().join("next-work.json").exists());
        assert!(
            !root
                .path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn planned_document_edit_and_work_share_recoverable_publication() {
        let root = tempfile::tempdir().unwrap();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let before = "---\ntype: document\n---\nOriginal source.\n";
        let after = "---\ntype: document\n---\nUpdated source.\n";
        std::fs::write(root.path().join("document.md"), before).unwrap();
        let mut plan = crate::MutationPlan::default();
        plan_document_publication(
            &session,
            Path::new("document.md"),
            after,
            Some(&Some(before.into())),
            &mut plan,
        )
        .unwrap();
        plan.create("work.json", "pending work".into());
        let journal = serde_json::json!({"version":1,"plan":plan});
        std::fs::write(
            root.path().join(".lorekeeper/mutation/pending.json"),
            journal.to_string(),
        )
        .unwrap();
        std::fs::write(root.path().join("document.md"), after).unwrap();
        drop(session);
        let _session = crate::MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("document.md")).unwrap(),
            after
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("work.json")).unwrap(),
            "pending work"
        );
        let revision = lk_core::concept::source_revision(&parse_page(before).unwrap());
        assert_eq!(
            load_archived_evidence(root.path(), &revision)
                .unwrap()
                .unwrap()
                .original
                .as_deref(),
            Some(before)
        );
        assert!(
            !root
                .path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn document_publication_preserves_prior_evidence_and_bounds_noops() {
        let root = tempfile::tempdir().unwrap();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let path = Path::new("document.md");
        let before =
            "---\ntitle: Source\nsource_record:\n  status: active\n---\nOriginal evidence\n";
        let after =
            "---\ntitle: Source\nsource_record:\n  status: archived\n---\nCorrected evidence\n";
        publish_document(&session, path, before).unwrap();
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        publish_document(&session, path, after).unwrap();
        let revision = lk_core::concept::source_revision(&parse_page(before).unwrap());
        let archived = load_archived_evidence(root.path(), &revision)
            .unwrap()
            .unwrap();
        assert_eq!(archived.body, parse_page(before).unwrap().body);
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            after
        );
        publish_document(&session, path, after).unwrap();
        assert_eq!(
            std::fs::read_dir(root.path().join(".lorekeeper/evidence"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn corrupt_prior_archive_prevents_document_replacement() {
        let root = tempfile::tempdir().unwrap();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let path = Path::new("document.md");
        let before = "---\ntitle: Source\n---\nOriginal evidence\n";
        publish_document(&session, path, before).unwrap();
        let revision = lk_core::concept::source_revision(&parse_page(before).unwrap());
        let archive = root.path().join(evidence_archive_path(&revision).unwrap());
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(archive, "corrupt evidence").unwrap();
        assert!(publish_document(&session, path, "---\ntitle: Source\n---\nChanged\n").is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            before
        );
    }

    #[cfg(unix)]
    #[test]
    fn evidence_reports_preserve_literal_posix_backslash_owners() {
        let root = tempfile::tempdir().unwrap();
        let paths = [
            r"wiki/documents/a\b.md".to_owned(),
            "wiki/documents/a/b.md".to_owned(),
        ];
        let raw = "---\ntype: document\ntitle: Source\n---\nExact authored evidence.\n";
        std::fs::create_dir_all(root.path().join("wiki/documents/a")).unwrap();
        for path in &paths {
            std::fs::write(root.path().join(path), raw).unwrap();
        }
        let inspected = inspect_evidence(root.path(), &paths).unwrap();
        let expected = paths.iter().cloned().collect::<BTreeSet<_>>();
        assert_eq!(
            inspected
                .citations
                .iter()
                .map(|citation| citation.path.clone())
                .collect::<BTreeSet<_>>(),
            expected
        );
        assert_eq!(
            inspected
                .file_revisions
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            expected
        );
        for citation in &inspected.citations {
            assert_eq!(
                crate::resolve_page_owner(root.path(), Path::new(&citation.path)).unwrap(),
                PathBuf::from(&citation.path)
            );
        }
        let archived = archive_evidence(root.path(), &paths).unwrap();
        assert_eq!(archived.citations, inspected.citations);
        assert_eq!(archived.file_revisions, inspected.file_revisions);
        for citation in archived.citations {
            let page = load_archived_evidence(root.path(), &citation.revision)
                .unwrap()
                .unwrap();
            assert_eq!(page.original.as_deref(), Some(raw));
        }
    }

    #[cfg(unix)]
    #[test]
    fn evidence_reads_reject_sources_outside_the_vault_through_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("source.md"), "External evidence.").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("alias")).unwrap();
        assert!(inspect_evidence(root.path(), &["alias/source.md".into()]).is_err());
        assert!(archive_evidence(root.path(), &["alias/source.md".into()]).is_err());
        assert!(
            KnowledgeReview::ensure_evidence_paths_preserved(
                root.path(),
                &["alias/source.md".into()],
                &[],
            )
            .is_err()
        );
        let dirs = VaultDirs::default();
        std::fs::create_dir(root.path().join(&dirs.wiki)).unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            root.path()
                .join(lk_core::vault_path::explorations_dir(&dirs)),
        )
        .unwrap();
        assert!(list_reviews(root.path(), &dirs).is_err());
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        std::fs::write(root.path().join("local.md"), "Local evidence.").unwrap();
        std::fs::create_dir(root.path().join(".lorekeeper")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(".lorekeeper/evidence"))
            .unwrap();
        assert!(archive_evidence(root.path(), &["local.md".into()]).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn removal_checks_evidence_entry_aliases_without_conflating_hard_links() {
        let root = tempfile::tempdir().unwrap();
        let source = "---\ntype: document\n---\nHistorical evidence.\n";
        std::fs::write(root.path().join("old.md"), source).unwrap();
        std::os::unix::fs::symlink("old.md", root.path().join("alias.md")).unwrap();
        std::fs::hard_link(root.path().join("old.md"), root.path().join("distinct.md")).unwrap();
        let revision = lk_core::concept::source_revision(&parse_page(source).unwrap());
        let review = format!(
            "---\ntype: exploration\nreview: {{status: open, evidence: [{{path: alias.md, revision: {revision}}}]}}\n---\nJudgment.\n"
        );
        std::fs::write(root.path().join("review.md"), review).unwrap();
        KnowledgeReview::ensure_evidence_paths_preserved(
            root.path(),
            &["review.md".into()],
            &["distinct.md".into()],
        )
        .unwrap();
        assert!(
            KnowledgeReview::ensure_evidence_paths_preserved(
                root.path(),
                &["review.md".into()],
                &["old.md".into()]
            )
            .is_err()
        );
        archive_evidence(root.path(), &["alias.md".into()]).unwrap();
        KnowledgeReview::ensure_evidence_paths_preserved(
            root.path(),
            &["review.md".into()],
            &["old.md".into()],
        )
        .unwrap();
    }

    #[test]
    fn archive_preserves_past_evidence_and_reports_current_drift_and_missing_sources() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let original = "---\ntype: document\ntitle: Contract\n---\nTimeout is 30 seconds.\n";
        std::fs::write(root.path().join("source.md"), original).unwrap();
        let report = archive_evidence(root.path(), &["source.md".into()]).unwrap();
        let citation = &report.citations[0];
        let archived = root
            .path()
            .join(evidence_archive_path(&citation.revision).unwrap());
        assert_eq!(std::fs::read_to_string(&archived).unwrap(), original);
        let directory = root
            .path()
            .join(lk_core::vault_path::explorations_dir(&dirs));
        std::fs::create_dir_all(&directory).unwrap();
        let review = serde_json::json!({"status":"open", "evidence":report.citations});
        std::fs::write(
            directory.join("review.md"),
            format!("---\ntype: exploration\nreview: {review}\n---\n"),
        )
        .unwrap();
        std::fs::write(
            root.path().join("source.md"),
            original.replace("30 seconds", "5 seconds"),
        )
        .unwrap();
        let reports = list_reviews(root.path(), &dirs).unwrap();
        assert_eq!(reports[0].archived_evidence, vec!["source.md"]);
        assert_eq!(reports[0].changed_evidence, vec!["source.md"]);
        assert!(reports[0].errors.is_empty());
        let page = load_archived_evidence(root.path(), &citation.revision)
            .unwrap()
            .unwrap();
        assert!(page.body.contains("30 seconds"));
        KnowledgeReview::ensure_evidence_paths_preserved(
            root.path(),
            &[directory
                .join("review.md")
                .strip_prefix(root.path())
                .unwrap()
                .to_path_buf()],
            &["source.md".into()],
        )
        .unwrap();
        std::fs::remove_file(root.path().join("source.md")).unwrap();
        let reports = list_reviews(root.path(), &dirs).unwrap();
        assert_eq!(reports[0].archived_evidence, vec!["source.md"]);
        assert_eq!(reports[0].missing_evidence, vec!["source.md"]);
        assert!(reports[0].errors.is_empty());
        assert_eq!(reports[0].effective_state, ReviewEffectiveState::Open);
        assert!(!reports[0].effective_state.requires_attention());
        std::fs::write(&archived, original.replace("30 seconds", "tampered")).unwrap();
        assert!(load_archived_evidence(root.path(), &citation.revision).is_err());
        let reports = list_reviews(root.path(), &dirs).unwrap();
        assert!(reports[0].archived_evidence.is_empty());
        assert!(
            reports[0]
                .errors
                .iter()
                .any(|error| error.contains("corrupt evidence archive"))
        );
        assert!(
            KnowledgeReview::ensure_evidence_paths_preserved(
                root.path(),
                &[directory
                    .join("review.md")
                    .strip_prefix(root.path())
                    .unwrap()
                    .to_path_buf()],
                &["source.md".into()]
            )
            .is_err()
        );
    }

    #[test]
    fn archiving_validates_whole_batch_and_never_overwrites_existing_content() {
        let root = tempfile::tempdir().unwrap();
        let original = "---\ntitle: Contract\nupdated: old\n---\nFact.\n";
        std::fs::write(root.path().join("a.md"), original).unwrap();
        assert!(archive_evidence(root.path(), &["a.md".into(), "missing.md".into()]).is_err());
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        let first = archive_evidence(root.path(), &["a.md".into()]).unwrap();
        let archive = root
            .path()
            .join(evidence_archive_path(&first.citations[0].revision).unwrap());
        std::fs::write(
            root.path().join("a.md"),
            original.replace("updated: old", "updated: new"),
        )
        .unwrap();
        archive_evidence(root.path(), &["a.md".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(&archive).unwrap(), original);
        std::fs::write(&archive, "corruption").unwrap();
        assert!(archive_evidence(root.path(), &["a.md".into()]).is_err());
        assert_eq!(std::fs::read_to_string(&archive).unwrap(), "corruption");
        assert!(load_archived_evidence(root.path(), "../../outside").is_err());
        assert!(
            load_archived_evidence(root.path(), &"0".repeat(32))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn destructive_preflight_requires_parseable_pages_without_text_heuristics() {
        let root = tempfile::tempdir().unwrap();
        let pages = vec!["review.md".into()];
        let removed = vec!["wiki/old.md".into()];
        for raw in [
            "---\n\"review\": {status: open, evidence: [{path: wiki/old.md, revision: past}]}\n---\n",
            "---\nreview: [\n---\n",
            "---\ntitle: unclosed\n",
        ] {
            std::fs::write(root.path().join("review.md"), raw).unwrap();
            assert!(
                KnowledgeReview::ensure_evidence_paths_preserved(root.path(), &pages, &removed)
                    .is_err()
            );
        }
        std::fs::write(
            root.path().join("review.md"),
            "---\ntitle: Ordinary\n---\nreview: this is body prose, not metadata\n",
        )
        .unwrap();
        KnowledgeReview::ensure_evidence_paths_preserved(root.path(), &pages, &removed).unwrap();
        std::fs::write(root.path().join("review.md"), [0xff]).unwrap();
        assert!(
            KnowledgeReview::ensure_evidence_paths_preserved(root.path(), &pages, &removed)
                .is_err()
        );
    }

    #[test]
    fn malformed_explorations_do_not_hide_valid_reviews() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let directory = root
            .path()
            .join(lk_core::vault_path::explorations_dir(&dirs));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("bad.md"), "---\nreview: [\n---\n").unwrap();
        std::fs::write(directory.join("unreadable.md"), [0xff, 0xfe]).unwrap();
        std::fs::write(
            directory.join("valid.md"),
            "---\ntype: exploration\nreview: {status: open, evidence: []}\n---\n",
        )
        .unwrap();
        let reports = list_reviews(root.path(), &dirs).unwrap();
        assert_eq!(reports.len(), 3);
        assert!(reports[0].review.is_none());
        assert!(!reports[0].errors.is_empty());
        assert!(!reports[1].errors.is_empty());
        assert!(reports[2].review.is_some());
        assert!(reports.iter().all(|report| {
            report.effective_state == ReviewEffectiveState::Invalid
                && report.effective_state.requires_attention()
        }));
    }

    #[test]
    fn a_review_pinning_a_concept_it_links_is_invalid() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let writer = crate::VaultWriter::new(root.path());
        let concept = "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA claims something.\n";
        writer
            .write_page_sync(Path::new("wiki/concepts/a.md"), concept)
            .unwrap();
        let revision = lk_core::concept::source_revision(&parse_page(concept).unwrap());
        archive_evidence(root.path(), &["wiki/concepts/a.md".into()]).unwrap();
        let archive = format!(".lorekeeper/evidence/{revision}.md");
        for (name, evidence, body) in [
            (
                "linked.md",
                "wiki/concepts/a.md",
                "Does [A](../concepts/a.md) hold?".to_owned(),
            ),
            (
                "named.md",
                "wiki/concepts/a.md",
                "Does `A` hold?".to_owned(),
            ),
            // An archive copy declares the concept's type, but synthesis never reads its citers.
            (
                "archived.md",
                archive.as_str(),
                format!("Did [A as assessed](../../{archive}) hold?"),
            ),
        ] {
            let raw = format!(
                "---\ntype: exploration\nreview: {{status: open, subjects: [wiki/concepts/a.md], evidence: [{{path: {evidence}, revision: {revision}}}]}}\n---\n{body}\n"
            );
            writer
                .write_page_sync(&Path::new("wiki/explorations").join(name), &raw)
                .unwrap();
        }
        let reports = list_reviews(root.path(), &dirs).unwrap();
        let report = |name: &str| reports.iter().find(|r| r.path.ends_with(name)).unwrap();
        assert_eq!(
            report("linked.md").effective_state,
            ReviewEffectiveState::Invalid
        );
        assert!(report("linked.md").errors[0].contains("cannot pin a concept it links"));
        for name in ["named.md", "archived.md"] {
            assert_eq!(
                report(name).effective_state,
                ReviewEffectiveState::Open,
                "{:?}",
                report(name).errors
            );
        }
    }

    #[test]
    fn historical_evidence_blocks_removal_without_rewriting_revision() {
        let root = tempfile::tempdir().unwrap();
        let raw = "---\ntype: exploration\nreview: {status: resolved, evidence: [{path: wiki/old.md, revision: historical}], resolution: compared}\n---\n";
        std::fs::write(root.path().join("review.md"), raw).unwrap();
        let pages = vec!["review.md".into()];
        assert!(
            KnowledgeReview::ensure_evidence_paths_preserved(
                root.path(),
                &pages,
                &["wiki/old.md".into()]
            )
            .is_err()
        );
        KnowledgeReview::ensure_evidence_paths_preserved(
            root.path(),
            &pages,
            &["wiki/other.md".into()],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("review.md")).unwrap(),
            raw
        );
    }

    #[test]
    fn recorded_origins_and_review_evidence_do_not_claim_independence_or_silent_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for name in ["a.md", "b.md"] {
            std::fs::write(
                dir.path().join(name),
                "---\nsource_url: https://example.com/spec\n---\nTimeout is 30 seconds.\n",
            )
            .unwrap();
        }
        let evidence = inspect_evidence(dir.path(), &["a.md".into(), "b.md".into()]).unwrap();
        assert_eq!(evidence.origins.len(), 1);
        assert_eq!(evidence.citations.len(), 2);
        let path = dir
            .path()
            .join(lk_core::vault_path::explorations_dir(&dirs));
        std::fs::create_dir_all(&path).unwrap();
        let review = serde_json::json!({"status": "resolved", "evidence": evidence.citations, "resolution": "Different environments."});
        std::fs::write(
            path.join("timeout.md"),
            format!(
                "---\ntype: exploration\nreview: {review}\n---\nCompared production with staging.\n"
            ),
        )
        .unwrap();
        assert_eq!(
            list_reviews(dir.path(), &dirs).unwrap()[0].effective_state,
            ReviewEffectiveState::Resolved
        );
        assert!(
            list_reviews(dir.path(), &dirs).unwrap()[0]
                .changed_evidence
                .is_empty()
        );
        std::fs::write(
            dir.path().join("a.md"),
            "---\nsource_url: https://example.com/spec\n---\nTimeout is 5 seconds.\n",
        )
        .unwrap();
        let reports = list_reviews(dir.path(), &dirs).unwrap();
        assert_eq!(reports[0].changed_evidence, vec!["a.md"]);
        assert_eq!(
            reports[0].effective_state,
            ReviewEffectiveState::NeedsReassessment
        );
        assert!(reports[0].effective_state.requires_attention());
        assert_eq!(
            reports[0].review.as_ref().unwrap().status,
            ReviewStatus::Resolved
        );
        std::fs::remove_file(dir.path().join("b.md")).unwrap();
        let reports = list_reviews(dir.path(), &dirs).unwrap();
        assert_eq!(reports[0].missing_evidence, vec!["b.md"]);
        assert_eq!(reports[0].errors.len(), 1);
        assert_eq!(reports[0].effective_state, ReviewEffectiveState::Invalid);
    }

    fn sealed_review(title: &str, body: &str, mut review: serde_json::Value) -> String {
        let render = |review: &serde_json::Value| {
            format!("---\ntype: exploration\ntitle: {title}\nreview: {review}\n---\n{body}\n")
        };
        review["publication_digest"] =
            publication_digest(&parse_page(&render(&review)).unwrap()).into();
        render(&review)
    }

    #[test]
    fn a_resolved_audit_review_is_held_when_its_bound_rss_payload_is_lost() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dirs = VaultDirs::default();
        let evidence = bound_rss_review_evidence(root);
        let pin = &evidence[0];
        let payload = lk_core::rss_original::event_payload_path(&pin.revision);
        let metadata = serde_json::json!({"status":"resolved","kind":"conflict",
            "subjects":["wiki/concepts/topic.md"],"evidence":[pin],
            "resolution":"The observation and the claim agree."});
        let explorations = root.join(lk_core::vault_path::explorations_dir(&dirs));
        std::fs::create_dir_all(&explorations).unwrap();
        std::fs::write(
            explorations.join("disagreement.md"),
            sealed_review("Disagreement", "The source answers the question.", metadata),
        )
        .unwrap();

        let report = || list_reviews(root, &dirs).unwrap().remove(0);
        let bound = report();
        assert_eq!(bound.unedited_publisher(), Some(ReviewPublisher::Audit));
        assert_eq!(bound.effective_state, ReviewEffectiveState::Resolved);
        assert!(bound.changed_evidence.is_empty());
        assert_eq!(bound.archived_evidence, [pin.path.as_str()]);

        std::fs::remove_file(root.join(&payload)).unwrap();
        let held = report();
        assert_eq!(held.unedited_publisher(), Some(ReviewPublisher::Audit));
        assert_eq!(held.review.as_ref().unwrap().status, ReviewStatus::Resolved);
        assert_eq!(held.effective_state, ReviewEffectiveState::Held);
        assert!(held.held_evidence.contains(&crate::EvidenceHold {
            origin: pin.path.clone().into(),
            capture: payload.into(),
        }));
    }

    /// An audit resolves a review exactly as automation published it, and that resolution stays
    /// settled when what the review cited later changes; an edit makes it its author's.
    #[test]
    fn an_audits_resolution_stays_settled_when_its_evidence_changes() {
        for publisher in [ReviewPublisher::Audit, ReviewPublisher::Synthesis] {
            assert_resolution_stays_settled(publisher);
        }
    }

    fn assert_resolution_stays_settled(publisher: ReviewPublisher) {
        let dir = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let source = |timeout: &str| format!("---\ntype: document\n---\nTimeout is {timeout}.\n");
        std::fs::write(dir.path().join("a.md"), source("30 seconds")).unwrap();
        let evidence = inspect_evidence(dir.path(), &["a.md".into()]).unwrap();
        let explorations = lk_core::vault_path::explorations_dir(&dirs);
        std::fs::create_dir_all(dir.path().join(&explorations)).unwrap();
        let path = lk_core::vault_path::address(&explorations.join("timeout.md"));
        let publish =
            |review| sealed_review("Timeout", "The summary overstates the timeout.", review);
        let review = serde_json::json!({"status":"open","kind":"conflict","subjects":["a.md"],
            "evidence":evidence.citations,"resolution":null});
        std::fs::write(dir.path().join("b.md"), source("30 seconds")).unwrap();
        let mut shared = review.clone();
        shared["subjects"] = serde_json::json!(["a.md", "b.md"]);
        let mut published = review;
        if publisher == ReviewPublisher::Synthesis {
            published["judged_input_digest"] = "0".repeat(32).into();
        }
        let published = publish(published);
        for (raw, owner) in [
            (
                publish(shared),
                "an audit's review names the one subject it assessed",
            ),
            (
                published.replace("overstates", "misstates"),
                "an edited review is its author's",
            ),
        ] {
            assert!(
                matches!(
                    plan_review_resolution(
                        dir.path(),
                        &path,
                        &raw,
                        "Settled.",
                        &mut crate::MutationPlan::default()
                    ),
                    Err(VaultError::ReviewRefused(_))
                ),
                "{owner}"
            );
        }
        std::fs::write(dir.path().join(&path), &published).unwrap();
        let mut plan = crate::MutationPlan::default();
        let resolved = plan_review_resolution(
            dir.path(),
            &path,
            &published,
            "The summary states 30 seconds.",
            &mut plan,
        )
        .unwrap();
        crate::MutationSession::acquire(dir.path())
            .unwrap()
            .apply(plan)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&path)).unwrap(),
            resolved
        );

        std::fs::write(dir.path().join("a.md"), source("5 seconds")).unwrap();
        let reports = list_reviews(dir.path(), &dirs).unwrap();
        assert_eq!(reports[0].changed_evidence, vec!["a.md"]);
        assert_eq!(reports[0].unedited_publisher(), Some(publisher));
        assert_eq!(reports[0].effective_state, ReviewEffectiveState::Resolved);
        std::fs::write(
            dir.path().join(&path),
            resolved.replace("states 30 seconds", "states thirty seconds"),
        )
        .unwrap();
        assert_eq!(
            list_reviews(dir.path(), &dirs).unwrap()[0].effective_state,
            ReviewEffectiveState::NeedsReassessment
        );
    }

    #[test]
    fn explicit_reassessment_can_replace_current_evidence_without_losing_prior_judgment() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        std::fs::write(
            root.path().join("source.md"),
            "---\ntype: document\n---\nOld claim.\n",
        )
        .unwrap();
        let old_evidence = archive_evidence(root.path(), &["source.md".into()]).unwrap();
        let review_path = lk_core::vault_path::explorations_dir(&dirs).join("review.md");
        std::fs::create_dir_all(root.path().join(review_path.parent().unwrap())).unwrap();
        let review = serde_json::json!({"status":"resolved", "evidence":old_evidence.citations,"resolution":"Initial judgment."});
        let old_review =
            format!("---\ntype: exploration\nreview: {review}\n---\nOriginal judgment.\n");
        std::fs::write(root.path().join(&review_path), &old_review).unwrap();
        let prior =
            archive_evidence(root.path(), &[lk_core::vault_path::address(&review_path)]).unwrap();
        let prior_revision = &prior.citations[0].revision;
        std::fs::write(
            root.path().join("source.md"),
            "---\ntype: document\n---\nNew claim.\n",
        )
        .unwrap();
        assert_eq!(
            list_reviews(root.path(), &dirs).unwrap()[0].effective_state,
            ReviewEffectiveState::NeedsReassessment
        );
        let current = archive_evidence(root.path(), &["source.md".into()]).unwrap();
        let reassessed = serde_json::json!({"status":"resolved", "evidence":current.citations,"resolution":"Reassessed changed evidence."});
        std::fs::write(root.path().join(review_path), format!("---\ntype: exploration\nreview: {reassessed}\n---\n2026-10-17: reassessed; prior judgment: .lorekeeper/evidence/{prior_revision}.md\n")).unwrap();
        let reports = list_reviews(root.path(), &dirs).unwrap();
        assert_eq!(reports[0].effective_state, ReviewEffectiveState::Resolved);
        assert!(reports[0].changed_evidence.is_empty());
        let preserved = load_archived_evidence(root.path(), prior_revision)
            .unwrap()
            .unwrap();
        assert_eq!(preserved.frontmatter.get("review").unwrap(), &review);
        assert!(preserved.body.contains("Original judgment."));
        assert!(
            load_archived_evidence(root.path(), &old_evidence.citations[0].revision)
                .unwrap()
                .is_some()
        );
    }
}
