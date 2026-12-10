use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use lk_core::concept::{
    ConceptIdentity, ConceptRegistry, Resolution, file_revision, identity_key, slugify,
    source_revision,
};
use lk_core::config::{ConceptCategory, VaultDirs};
use lk_core::frontmatter::KnowledgeStatus;
use serde::{Deserialize, Serialize};

use crate::{KnowledgeReview, MutationPlan, MutationSession, VaultError, resolve_page_owner};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurationPlan {
    #[serde(default)]
    pub evidence: Vec<PageRevision>,
    #[serde(default)]
    pub concepts: Vec<ConceptCuration>,
    #[serde(default)]
    pub reviews: Vec<ReviewCuration>,
    #[serde(default)]
    pub pages: Vec<AuthoredPage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageRevision {
    pub path: String,
    pub revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConceptCuration {
    pub path: String,
    pub revision: String,
    pub title: Option<String>,
    pub aliases: Option<Vec<String>>,
    #[serde(default)]
    pub category: CategoryUpdate,
    pub tags: Option<Vec<String>>,
    pub knowledge_status: Option<KnowledgeStatus>,
    pub knowledge_review: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(untagged)]
pub enum CategoryUpdate {
    Set(String),
    Clear,
    #[default]
    #[serde(skip)]
    Unchanged,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCuration {
    pub path: String,
    pub revision: Option<String>,
    pub content: String,
}

/// A complete directly authored document, exploration or concept: created where its address
/// is absent (`revision: null`) or replacing the authored page at that exact revision.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoredPage {
    pub path: String,
    pub revision: Option<String>,
    pub content: String,
}

#[derive(Serialize)]
pub struct CurationResult {
    pub concepts: Vec<String>,
    pub reviews: Vec<String>,
    pub pages: Vec<String>,
    pub evidence: usize,
}

fn invalid(message: impl Into<String>) -> VaultError {
    VaultError::Frontmatter(message.into())
}

fn address(value: &str, directory: Option<&Path>) -> Result<PathBuf, VaultError> {
    let path = lk_core::link::resolve_dest(Path::new(""), value)
        .filter(|path| {
            lk_core::vault_path::address(path) == value
                && path.extension().is_some_and(|extension| extension == "md")
        })
        .ok_or_else(|| {
            invalid(format!(
                "curation requires an exact vault-relative Markdown address: {value}"
            ))
        })?;
    if directory.is_some_and(|directory| !path.starts_with(directory)) {
        return Err(invalid(format!(
            "curation address is outside its configured collection: {value}"
        )));
    }
    Ok(path)
}

fn read(root: &Path, path: &Path, revision: Option<&str>) -> Result<Option<String>, VaultError> {
    let current = match std::fs::read_to_string(crate::page_path(root, path)?) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if current.as_deref().map(file_revision).as_deref() != revision {
        return Err(invalid(format!(
            "curation evidence changed: {}; read and reassess before publishing",
            path.display()
        )));
    }
    Ok(current)
}

fn retain_read(
    guarded: &mut BTreeMap<PathBuf, String>,
    path: PathBuf,
    raw: String,
) -> Result<(), VaultError> {
    if guarded
        .insert(path, raw.clone())
        .is_some_and(|before| before != raw)
    {
        return Err(invalid("curation evidence changed while planning"));
    }
    Ok(())
}

fn build_concept_names(
    path: &Path,
    directory: &Path,
    page: &crate::VaultPage,
) -> Result<(ConceptIdentity, Vec<String>), VaultError> {
    let title = page
        .frontmatter
        .get("title")
        .and_then(serde_json::Value::as_str)
        .or_else(|| path.file_stem().and_then(|stem| stem.to_str()))
        .ok_or_else(|| invalid("concept name is not UTF-8"))?
        .to_owned();
    let aliases = page
        .frontmatter
        .get("aliases")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(String::from)
        .collect();
    let slug = path
        .strip_prefix(directory)
        .map_err(|error| invalid(error.to_string()))?
        .with_extension("")
        .to_str()
        .ok_or_else(|| invalid("concept address is not UTF-8"))?
        .replace(std::path::MAIN_SEPARATOR, "/");
    Ok((ConceptIdentity { slug, title }, aliases))
}

fn set<T: Serialize>(text: &str, key: &str, value: &T) -> Result<String, VaultError> {
    let value = serde_json::to_string(value)
        .map_err(|error| VaultError::Serialization(error.to_string()))?;
    crate::set_frontmatter_field(text, key, &value)
        .ok_or_else(|| invalid("curation requires frontmatter"))
}

fn set_title(text: &str, title: &str) -> Result<String, VaultError> {
    let mut updated = set(text, "title", &title)?;
    let offset = lk_core::frontmatter::body_offset(&updated)
        .ok_or_else(|| invalid("curation requires closed frontmatter"))?;
    let heading_range = {
        let markdown = lk_core::markdown::MarkdownInput::from_text(&updated[offset..]);
        markdown
            .offset_events(pulldown_cmark::Options::empty())
            .next()
            .and_then(|(event, range)| {
                matches!(
                    event,
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Heading {
                        level: pulldown_cmark::HeadingLevel::H1,
                        ..
                    })
                )
                .then_some(range)
            })
    };
    if let Some(range) = heading_range {
        let heading = &updated[offset + range.start..offset + range.end];
        let ending = if heading.ends_with("\r\n") {
            "\r\n"
        } else if heading.ends_with('\n') {
            "\n"
        } else if heading.ends_with('\r') {
            "\r"
        } else {
            ""
        };
        updated.replace_range(
            offset + range.start..offset + range.end,
            &format!("# {}{ending}", crate::fragment::inline_text(title)),
        );
    }
    Ok(updated)
}

pub fn curate(
    session: &MutationSession,
    dirs: &VaultDirs,
    categories: &[ConceptCategory],
    request: CurationPlan,
) -> Result<CurationResult, VaultError> {
    check_uncited_reviews(session.root(), &request)?;
    let (plan, result) = plan_curation(session.root(), dirs, categories, request)?;
    session.apply(plan)?;
    Ok(result)
}

pub fn preview_curation(
    root: &Path,
    dirs: &VaultDirs,
    categories: &[ConceptCategory],
    request: CurationPlan,
) -> Result<CurationResult, VaultError> {
    check_uncited_reviews(root, &request)?;
    let (plan, result) = plan_curation(root, dirs, categories, request)?;
    plan.validate_addresses(root)?;
    Ok(result)
}

/// The pages a review's subjects name, by verified owner, so spelling and order do not matter.
fn subject_owners(root: &Path, review: &KnowledgeReview) -> Result<BTreeSet<PathBuf>, VaultError> {
    review
        .subjects
        .iter()
        .map(|subject| resolve_page_owner(root, &address(subject, None)?))
        .collect()
}

/// A review citing nothing is the evidence gap of a concept with no source to cite, which only an
/// audit recording publishes, since it alone knows the concept's citations. An authored curation
/// edits or closes one for the same subjects, and writes no other.
fn check_uncited_reviews(root: &Path, request: &CurationPlan) -> Result<(), VaultError> {
    let metadata = |raw: &str| {
        crate::parse_page(raw)
            .ok()
            .and_then(|page| page.frontmatter.get("review").cloned())
            .and_then(|value| serde_json::from_value::<KnowledgeReview>(value).ok())
    };
    for review in &request.reviews {
        let Some(proposed) = metadata(&review.content).filter(|review| review.evidence.is_empty())
        else {
            continue;
        };
        let prior = match &review.revision {
            Some(revision) => read(root, &address(&review.path, None)?, Some(revision))?,
            None => None,
        };
        let edits_uncited = match prior.as_deref().and_then(metadata) {
            Some(prior)
                if prior.kind == Some(crate::ReviewKind::EvidenceGap)
                    && prior.evidence.is_empty()
                    && !prior.subjects.is_empty() =>
            {
                subject_owners(root, &prior)? == subject_owners(root, &proposed)?
            }
            _ => false,
        };
        if !edits_uncited {
            return Err(invalid(format!(
                "an evidence gap citing nothing is published by an audit; curation only edits or closes one for the same subjects: {}",
                review.path
            )));
        }
    }
    Ok(())
}

/// The guarded plan a curation publishes, for `curate`, its preview and review publication, which
/// journals it beside the recording that carries it.
pub(crate) fn plan_curation(
    root: &Path,
    dirs: &VaultDirs,
    categories: &[ConceptCategory],
    request: CurationPlan,
) -> Result<(MutationPlan, CurationResult), VaultError> {
    let assesses = !request.concepts.is_empty() || !request.reviews.is_empty();
    if !assesses && request.pages.is_empty() {
        return Err(invalid(
            "curation requires at least one page, concept or review",
        ));
    }
    if assesses && request.evidence.is_empty() {
        return Err(invalid(
            "concept and review curation requires the evidence it assessed",
        ));
    }
    let mut plan = MutationPlan::default();
    let mut staged: BTreeMap<PathBuf, (Option<String>, String)> = BTreeMap::new();
    let mut guarded = BTreeMap::new();
    for evidence in &request.evidence {
        let path = address(&evidence.path, None)?;
        let text = read(root, &path, Some(&evidence.revision))?
            .ok_or_else(|| invalid("missing curation evidence"))?;
        if guarded.insert(path.clone(), text.clone()).is_some() {
            return Err(invalid("duplicate curation evidence"));
        }
    }
    let concepts_dir = lk_core::vault_path::concepts_dir(dirs);
    let explorations_dir = lk_core::vault_path::explorations_dir(dirs);
    for change in &request.concepts {
        let path = address(&change.path, Some(&concepts_dir))?;
        let before =
            read(root, &path, Some(&change.revision))?.ok_or_else(|| invalid("missing concept"))?;
        let page = crate::parse_page(&before).map_err(invalid)?;
        if page
            .frontmatter
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("concept")
        {
            return Err(invalid("concept curation requires a concept page"));
        }
        let mut after = before.clone();
        if let Some(title) = &change.title {
            if identity_key(title).is_none() || title.contains(['\n', '\r']) {
                return Err(invalid("concept title must be a nonblank single line"));
            }
            after = set_title(&after, title)?;
        }
        if let Some(aliases) = &change.aliases {
            if aliases.iter().any(|alias| identity_key(alias).is_none()) {
                return Err(invalid("concept aliases must not be blank"));
            }
            after = set(&after, "aliases", aliases)?;
        }
        match &change.category {
            CategoryUpdate::Unchanged => {}
            CategoryUpdate::Clear => after = set(&after, "category", &Option::<String>::None)?,
            CategoryUpdate::Set(category) => {
                if !categories
                    .iter()
                    .any(|configured| &configured.id == category)
                {
                    return Err(invalid(format!("unknown concept category: {category}")));
                }
                after = set(&after, "category", category)?;
            }
        }
        if let Some(tags) = &change.tags {
            let mut identities = BTreeSet::new();
            for tag in tags {
                let key = identity_key(tag)
                    .filter(|_| !tag.contains(['\n', '\r']))
                    .ok_or_else(|| invalid("concept tags must be nonblank single lines"))?;
                if !identities.insert(key.to_lowercase()) {
                    return Err(invalid("concept tags must be unique"));
                }
            }
            after = set(&after, "tags", tags)?;
        }
        if let Some(status) = change.knowledge_status {
            let review = change
                .knowledge_review
                .as_deref()
                .ok_or_else(|| invalid("publication status requires a durable review"))?;
            address(review, Some(&explorations_dir))?;
            after = set(&after, "knowledge_status", &status)?;
            after = set(&after, "knowledge_review", &review)?;
        } else if change.knowledge_review.is_some() {
            return Err(invalid("knowledge_review requires knowledge_status"));
        }
        if staged.insert(path, (Some(before), after)).is_some() {
            return Err(invalid("duplicate curation target"));
        }
    }
    for review in &request.reviews {
        let path = address(&review.path, Some(&explorations_dir))?;
        let before = read(root, &path, review.revision.as_deref())?;
        if let Some(raw) = &before {
            let previous = crate::parse_page(raw).map_err(invalid)?;
            if previous
                .frontmatter
                .get("type")
                .and_then(serde_json::Value::as_str)
                != Some("exploration")
                || previous.frontmatter.get("llm_inputs").is_some()
                || previous.frontmatter.get("review").is_none()
            {
                return Err(invalid(
                    "curation can replace only an existing authored review",
                ));
            }
        }
        let page = crate::parse_page(&review.content).map_err(invalid)?;
        if page
            .frontmatter
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("exploration")
            || page.frontmatter.get("llm_inputs").is_some()
        {
            return Err(invalid(
                "curation reviews must be complete authored explorations",
            ));
        }
        if staged
            .insert(path, (before, review.content.clone()))
            .is_some()
        {
            return Err(invalid("duplicate curation target"));
        }
    }
    let collections = [
        (lk_core::vault_path::documents_dir(dirs), "document"),
        (explorations_dir.clone(), "exploration"),
        (concepts_dir.clone(), "concept"),
    ];
    for authored in &request.pages {
        let path = address(&authored.path, None)?;
        let format = collections
            .iter()
            .find(|(directory, _)| path.starts_with(directory))
            .map(|(_, format)| *format)
            .ok_or_else(|| {
                invalid(format!(
                    "authored pages belong to the document, exploration or concept collection: {}",
                    authored.path
                ))
            })?;
        let directly_authored = |page: &crate::VaultPage| {
            page.frontmatter
                .get("type")
                .and_then(serde_json::Value::as_str)
                == Some(format)
                && page.frontmatter.get("llm_inputs").is_none()
                && page.frontmatter.get("review").is_none()
        };
        let before = read(root, &path, authored.revision.as_deref())?;
        if before.is_none()
            && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && let Some(slug) = slugify(stem).filter(|slug| slug != stem)
        {
            return Err(invalid(format!(
                "a new page's filename must be its slug: {slug}.md, not {stem}.md"
            )));
        }
        if let Some(raw) = &before
            && !directly_authored(&crate::parse_page(raw).map_err(invalid)?)
        {
            return Err(invalid(
                "curation can replace only an existing directly authored page",
            ));
        }
        let page = crate::parse_page(&authored.content).map_err(invalid)?;
        if page.frontmatter.get("review").is_some() {
            return Err(invalid("publish a knowledge review through `reviews`"));
        }
        if !directly_authored(&page) {
            return Err(invalid(format!(
                "an authored page must declare `type: {format}` and carry no llm_inputs: {}",
                authored.path
            )));
        }
        if staged
            .insert(path, (before, authored.content.clone()))
            .is_some()
        {
            return Err(invalid("duplicate curation target"));
        }
    }
    let mut owners = BTreeMap::new();
    for path in staged.keys() {
        crate::writable_page_path(root, path)?;
        if owners
            .insert(resolve_page_owner(root, path)?, path.clone())
            .is_some()
        {
            return Err(invalid("duplicate physical curation target"));
        }
    }
    let mut registry = ConceptRegistry::new();
    let mut identities = Vec::new();
    let mut registered = BTreeSet::new();
    // Only an edit of an existing page or a new page in the concepts collection can change a
    // concept's names; a curation that only adds pages elsewhere, as a review publication does,
    // has no concept vocabulary to check.
    let names_concepts = staged
        .iter()
        .any(|(path, (before, _))| before.is_some() || path.starts_with(&concepts_dir));
    let pages = if names_concepts {
        crate::search::load_pages(root, dirs, false)?
    } else {
        Vec::new()
    };
    for page in pages.into_iter().filter(|page| page.concept) {
        let owner = resolve_page_owner(root, &page.rel_path)?;
        let proposed = owners
            .get(&owner)
            .and_then(|path| staged.get(path))
            .map(|(_, after)| crate::parse_page(after).map_err(invalid))
            .transpose()?;
        let page_data = proposed.as_ref().unwrap_or(&page.page);
        let (identity, aliases) = build_concept_names(&page.rel_path, &concepts_dir, page_data)?;
        registry.register(identity.clone(), &aliases);
        if proposed.is_some() {
            registered.insert(owner);
            identities.push((identity, aliases));
        }
    }
    for (path, (_, after)) in staged
        .iter()
        .filter(|(path, _)| path.starts_with(&concepts_dir))
    {
        if !registered.insert(resolve_page_owner(root, path)?) {
            continue;
        }
        let page = crate::parse_page(after).map_err(invalid)?;
        let (identity, aliases) = build_concept_names(path, &concepts_dir, &page)?;
        registry.register(identity.clone(), &aliases);
        identities.push((identity, aliases));
    }
    for (identity, aliases) in identities {
        for name in std::iter::once(&identity.title).chain(&aliases) {
            if !matches!(registry.resolve(name), Resolution::Owned(owner) if owner.slug==identity.slug)
            {
                return Err(invalid(format!(
                    "curation introduces ambiguous concept name: {name}"
                )));
            }
        }
    }
    let mut archive_paths = BTreeSet::new();
    let mut absent_origins = BTreeSet::new();
    let mut assessments: BTreeSet<String> = request
        .reviews
        .iter()
        .map(|review| review.path.clone())
        .collect();
    assessments.extend(
        request
            .concepts
            .iter()
            .filter_map(|change| change.knowledge_review.clone()),
    );
    for review_path in assessments {
        let path = address(&review_path, Some(&explorations_dir))?;
        let staged_path = owners.get(&resolve_page_owner(root, &path)?);
        let (prior, raw) =
            if let Some((before, after)) = staged_path.and_then(|path| staged.get(path)) {
                (before.clone(), after.clone())
            } else {
                let raw = std::fs::read_to_string(crate::page_path(root, &path)?)?;
                retain_read(&mut guarded, path.clone(), raw.clone())?;
                (Some(raw.clone()), raw)
            };
        let prior = prior
            .and_then(|prior| crate::parse_page(&prior).ok())
            .and_then(|page| page.frontmatter.get("review").cloned())
            .and_then(|value| serde_json::from_value::<KnowledgeReview>(value).ok());
        let page = crate::parse_page(&raw).map_err(invalid)?;
        let assessment: KnowledgeReview = serde_json::from_value(
            page.frontmatter
                .get("review")
                .cloned()
                .ok_or_else(|| invalid("curation requires review metadata"))?,
        )
        .map_err(|error| invalid(error.to_string()))?;
        // Evidence this review already recorded for the same subjects, verified when pinned.
        let subjects =
            |review: &KnowledgeReview| review.subjects.iter().cloned().collect::<BTreeSet<_>>();
        let recorded = prior
            .filter(|prior| subjects(prior) == subjects(&assessment))
            .map(|prior| prior.evidence)
            .unwrap_or_default();
        let errors = assessment.validation_errors(&path, &page);
        if !errors.is_empty() {
            return Err(invalid(errors.join("; ")));
        }
        for subject in &assessment.subjects {
            crate::find_page_owner(root, Path::new(subject))?;
        }
        // A review citing nothing is judged on its subjects alone, each read by this plan.
        if assessment.evidence.is_empty() {
            if page.body.trim().is_empty() {
                return Err(invalid(
                    "an evidence gap citing nothing requires its judgment",
                ));
            }
            for subject in &assessment.subjects {
                let owner = resolve_page_owner(root, &address(subject, None)?)?;
                let mut pinned = false;
                for read in guarded.keys() {
                    if resolve_page_owner(root, read)? == owner {
                        pinned = true;
                        break;
                    }
                }
                if !pinned {
                    return Err(invalid(format!(
                        "an evidence gap citing nothing requires its subject in the plan's evidence: {subject}"
                    )));
                }
            }
        }
        let linked = KnowledgeReview::linked_pages(&path, &page);
        for change in request
            .concepts
            .iter()
            .filter(|change| change.knowledge_review.as_deref() == Some(&review_path))
        {
            let subject = resolve_page_owner(root, Path::new(&change.path))?;
            let declares_subject = assessment
                .subjects
                .iter()
                .map(|path| resolve_page_owner(root, Path::new(path)))
                .collect::<Result<BTreeSet<_>, _>>()?
                .contains(&subject);
            if !declares_subject {
                return Err(invalid(
                    "publication review must explicitly name its subject",
                ));
            }
        }
        for citation in &assessment.evidence {
            let path = address(&citation.path, None)?;
            let staged_path = owners.get(&resolve_page_owner(root, &path)?);
            let raw = if let Some((_, after)) = staged_path.and_then(|path| staged.get(path)) {
                after.clone()
            } else {
                match std::fs::read_to_string(crate::page_path(root, &path)?) {
                    Ok(raw) => {
                        retain_read(&mut guarded, path, raw.clone())?;
                        raw
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            && citation.rss_event.is_some() =>
                    {
                        // The payload proves the event, not that this origin bound it to a
                        // subject: only a pin recorded for these subjects while its origin
                        // did stands in for it.
                        if !recorded.contains(citation) {
                            return Err(invalid(format!(
                                "new RSS review evidence requires its current origin page: {}",
                                citation.path
                            )));
                        }
                        let payload = crate::load_retained_rss_payload_controlled(
                            root,
                            citation,
                            &crate::ReadControl::default(),
                        )?;
                        if absent_origins.insert(path.clone()) {
                            plan.require_absent(path);
                        }
                        let retained = PathBuf::from(lk_core::rss_original::event_payload_path(
                            &citation.revision,
                        ));
                        if archive_paths.insert(retained.clone()) {
                            plan.require(retained, payload, crate::Pin::Retained);
                        }
                        continue;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        plan.require_absent(path);
                        crate::load_archived_evidence(root, &citation.revision)?
                            .and_then(|page| page.original)
                            .ok_or_else(|| {
                                invalid("missing review evidence without a verified archive")
                            })?
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            let evidence = crate::parse_page(&raw).map_err(invalid)?;
            if let Some(error) = KnowledgeReview::self_cited_concept_error(
                root,
                &linked,
                &citation.path,
                KnowledgeReview::is_synthesized_concept(
                    root,
                    dirs,
                    &citation.path,
                    &evidence.frontmatter,
                )?,
            )? {
                return Err(invalid(error));
            }
            if citation.rss_event.is_some() {
                crate::find_rss_evidence_binding(
                    root,
                    &assessment.subjects,
                    citation,
                    &raw,
                    &crate::ReadControl::default(),
                )?
                .ok_or_else(|| {
                    invalid(format!(
                        "RSS review evidence must be an event its origin page binds to a subject: {}",
                        citation.path
                    ))
                })?
                .guard(&mut plan)?;
                continue;
            }
            if source_revision(&evidence) != citation.revision {
                return Err(invalid(format!(
                    "review evidence revision does not match proposed state: {}",
                    citation.path
                )));
            }
            let archive = crate::review::evidence_archive_path(&citation.revision)?;
            if archive_paths.insert(archive.clone()) {
                match crate::load_archived_evidence(root, &citation.revision)? {
                    Some(page) => plan.require(
                        archive,
                        page.original
                            .ok_or_else(|| invalid("archive must retain its bytes"))?,
                        crate::Pin::Retained,
                    ),
                    None => plan.create(archive, raw),
                }
            }
        }
    }
    let mut read_owners = BTreeMap::new();
    for (path, raw) in guarded {
        let owner = resolve_page_owner(root, &path)?;
        if let Some(target) = owners.get(&owner) {
            if staged[target].0.as_ref() != Some(&raw) {
                return Err(invalid("curation target differs from captured evidence"));
            }
        } else {
            retain_read(&mut read_owners, owner, raw)?;
        }
    }
    for (owner, raw) in read_owners {
        plan.require(owner, raw, crate::Pin::Editable);
    }
    for (path, (before, after)) in &staged {
        if let Some(before) = before {
            if before == after {
                plan.require(path, before.clone(), crate::Pin::Editable);
                continue;
            }
            let revision = source_revision(&crate::parse_page(before).map_err(invalid)?);
            let archive = crate::review::evidence_archive_path(&revision)?;
            if archive_paths.insert(archive.clone()) {
                match crate::load_archived_evidence(root, &revision)? {
                    Some(page) => plan.require(
                        archive,
                        page.original
                            .ok_or_else(|| invalid("archive must retain its bytes"))?,
                        crate::Pin::Retained,
                    ),
                    None => plan.create(archive, before.clone()),
                }
            }
        }
        plan.publish_expected(root, path.clone(), before.clone(), after.clone())?;
    }
    Ok((
        plan,
        CurationResult {
            concepts: request
                .concepts
                .into_iter()
                .map(|change| change.path)
                .collect(),
            reviews: request
                .reviews
                .into_iter()
                .map(|review| review.path)
                .collect(),
            pages: request.pages.into_iter().map(|page| page.path).collect(),
            evidence: request.evidence.len(),
        },
    ))
}

/// A new knowledge review: its complete page and the explorations address its author chose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPublication {
    pub path: String,
    pub content: String,
}

/// Review file names stay well inside common filename byte limits, whatever the title's script
/// and however far publication numbers them.
const MAX_REVIEW_STEM_BYTES: usize = 120;

/// The address a review titled `title` names in `directory`: the title's slug, or its kind's name
/// when the title has none. Publication numbers it from 2 while it is taken
/// (`plan_review_publications`).
pub fn review_address(directory: &Path, title: &str, kind: Option<crate::ReviewKind>) -> String {
    lk_core::vault_path::address(&directory.join(format!("{}.md", review_stem(title, kind))))
}

fn review_stem(title: &str, kind: Option<crate::ReviewKind>) -> String {
    let mut stem = slugify(title).unwrap_or_else(|| {
        match kind {
            Some(crate::ReviewKind::Conflict) => "conflict-review",
            Some(crate::ReviewKind::EvidenceGap) => "evidence-gap-review",
            None => "review",
        }
        .into()
    });
    let bound = MAX_REVIEW_STEM_BYTES - format!("-{}", u64::MAX).len();
    if stem.len() > bound {
        let mut end = bound;
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        stem.truncate(end);
        stem = stem.trim_end_matches('-').to_owned();
    }
    stem
}

/// The first vacant address in `directory` for a review titled `title`: its own address
/// (`review_address`), then numbered from 2. `searched` holds, by each title's own address, the
/// number its search goes on from, every lower one being taken for `entries`, so each review of
/// one placement that shares a title searches on from the last instead of from the start. `None`
/// when an entry `entries` plans is a directory above them, so none is vacant.
fn first_vacant(
    entries: &mut crate::mutation::PlannedEntries,
    root: &Path,
    directory: &Path,
    title: &str,
    kind: Option<crate::ReviewKind>,
    searched: &mut BTreeMap<PathBuf, u64>,
) -> Result<Option<String>, VaultError> {
    let stem = review_stem(title, kind);
    let own = directory.join(format!("{stem}.md"));
    let number = searched.entry(own.clone()).or_insert(1);
    // A page or a planned entry at or below one address takes only that one, so a vacant address
    // comes within one more attempt than there are.
    loop {
        let path = if *number == 1 {
            own.clone()
        } else {
            directory.join(format!("{stem}-{number}.md"))
        };
        let vacancy = vacancy(entries, root, &path)?;
        *number += 1;
        match vacancy {
            Vacancy::Vacant => return Ok(Some(lk_core::vault_path::address(&path))),
            Vacancy::Taken => {}
            Vacancy::Enclosed => return Ok(None),
        }
    }
}

/// What a new file at an address meets.
enum Vacancy {
    /// Nothing: the planned entries now include it.
    Vacant,
    /// A page, or a planned entry at it or below it.
    Taken,
    /// A planned entry that is a directory above it, which every address beside it meets too.
    Enclosed,
}

fn vacancy(
    entries: &mut crate::mutation::PlannedEntries,
    root: &Path,
    path: &Path,
) -> Result<Vacancy, VaultError> {
    match std::fs::symlink_metadata(root.join(path)) {
        Ok(_) => Ok(Vacancy::Taken),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(if entries.admit_new_file(path)? {
                Vacancy::Vacant
            } else if entries.is_enclosed(path)? {
                Vacancy::Enclosed
            } else {
                Vacancy::Taken
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// Plan publishing `reviews` together beside the steps of `around`, the journal they publish in:
/// each at its address, or at the first vacant address for its title in the same directory when a
/// page, an earlier review of `reviews` or an entry a step of `around` addresses took that address
/// since its author chose it. A review publishes at its collection address, through no linked
/// directory, which is the address the review inventory reads it at. A new review links no
/// concept: the link would make it that concept's citation, changing what the concept's synthesis
/// and audit read the moment it publishes. Each evidence page a review cites is pinned at the
/// bytes it holds now, and `plan_curation` checks every citation against them as it checks a
/// curator's. Returns the plan and each review's address; a review that cannot publish as it is
/// (its page, its address's collection or directory, a link to a concept) is
/// `VaultError::ReviewRefused`.
pub fn plan_review_publications(
    root: &Path,
    dirs: &VaultDirs,
    reviews: &[ReviewPublication],
    around: &MutationPlan,
) -> Result<(MutationPlan, Vec<String>), VaultError> {
    let mut entries = crate::mutation::PlannedEntries::around(root, around)?;
    let placed = place_reviews(&mut entries, root, dirs, reviews);
    entries.close()?;
    let (addresses, evidence) = placed?;
    let (plan, _) = plan_curation(
        root,
        dirs,
        &[],
        CurationPlan {
            evidence: evidence
                .into_iter()
                .map(|(path, revision)| PageRevision { path, revision })
                .collect(),
            concepts: Vec::new(),
            reviews: reviews
                .iter()
                .zip(&addresses)
                .map(|(review, path)| ReviewCuration {
                    path: path.clone(),
                    revision: None,
                    content: review.content.clone(),
                })
                .collect(),
            pages: Vec::new(),
        },
    )?;
    Ok((plan, addresses))
}

/// Each review's address and the current revision of every evidence page they cite, or of the
/// subjects an evidence gap citing nothing names. Every review is checked before any takes an
/// address: what refuses it does not depend on the address it takes (each candidate is in the
/// directory its author chose), and every evidence page that is gone is an absence the curation
/// guards, which no review can take.
fn place_reviews(
    entries: &mut crate::mutation::PlannedEntries,
    root: &Path,
    dirs: &VaultDirs,
    reviews: &[ReviewPublication],
) -> Result<(Vec<String>, BTreeMap<String, String>), VaultError> {
    let explorations = lk_core::vault_path::explorations_dir(dirs);
    let concepts = lk_core::vault_path::concepts_dir(dirs);
    let refused = |review: &ReviewPublication, reason: &dyn std::fmt::Display| {
        VaultError::ReviewRefused(format!("{}: {reason}", review.path))
    };
    // An address the submission names that is no page address of its collection.
    let as_refusal = |review: &ReviewPublication, failure: VaultError| match failure {
        VaultError::Frontmatter(reason) => refused(review, &reason),
        failure => failure,
    };
    let mut evidence = BTreeMap::new();
    let mut placements = Vec::new();
    for review in reviews {
        let page = crate::parse_page(&review.content).map_err(|error| refused(review, &error))?;
        if page
            .frontmatter
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("exploration")
            || page.frontmatter.get("llm_inputs").is_some()
        {
            return Err(refused(
                review,
                &"a review is a complete authored exploration",
            ));
        }
        let metadata: KnowledgeReview =
            serde_json::from_value(page.frontmatter.get("review").cloned().ok_or_else(|| {
                refused(review, &"a review publication requires review metadata")
            })?)
            .map_err(|error| refused(review, &error))?;
        let preferred = address(&review.path, Some(&explorations))
            .map_err(|error| as_refusal(review, error))?;
        let directory = preferred.parent().unwrap_or(&explorations).to_path_buf();
        if !is_collection_directory(root, &explorations, &directory)? {
            return Err(refused(
                review,
                &"a review publishes at its collection address, through real directories only",
            ));
        }
        for destination in lk_core::link::extract_dests(&page.body) {
            if let Some(linked) = lk_core::link::resolve_dest(&preferred, &destination)
                && reaches(root, &linked, &concepts)?
            {
                return Err(refused(
                    review,
                    &"a new review cannot link a concept: the link would make the review that concept's citation",
                ));
            }
        }
        // An evidence gap citing nothing assessed its subjects, which it guards in place of
        // evidence.
        let assessed = if metadata.evidence.is_empty() {
            metadata.subjects.clone()
        } else {
            metadata
                .evidence
                .iter()
                .map(|citation| citation.path.clone())
                .collect()
        };
        for assessed in assessed {
            let path = address(&assessed, None).map_err(|error| as_refusal(review, error))?;
            match std::fs::read_to_string(crate::page_path(root, &path)?) {
                Ok(raw) => {
                    evidence
                        .entry(assessed)
                        .or_insert_with(|| file_revision(&raw));
                }
                // What a missing evidence page needs is `plan_curation`'s to judge.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    entries.guard_absent(&path)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let title = page
            .frontmatter
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        placements.push((preferred, directory, title, metadata.kind));
    }
    let mut addresses = Vec::new();
    let mut searched = BTreeMap::new();
    for (review, (preferred, directory, title, kind)) in reviews.iter().zip(placements) {
        let address = match vacancy(entries, root, &preferred)? {
            Vacancy::Vacant => Some(review.path.clone()),
            Vacancy::Taken => first_vacant(entries, root, &directory, &title, kind, &mut searched)?,
            Vacancy::Enclosed => None,
        }
        .ok_or_else(|| {
            refused(
                review,
                &"an entry the journal it publishes in addresses is its directory or above it",
            )
        })?;
        addresses.push(address);
    }
    Ok((addresses, evidence))
}

/// Whether `directory`, at or below the collection `explorations`, is reached through real
/// directories below the collection: an inventory walks real directories and reads an alias's
/// pages at the directory it names.
fn is_collection_directory(
    root: &Path,
    explorations: &Path,
    directory: &Path,
) -> Result<bool, VaultError> {
    let Ok(below) = directory.strip_prefix(explorations) else {
        return Ok(false);
    };
    let mut current = explorations.to_path_buf();
    for component in below.components() {
        current.push(component);
        match std::fs::symlink_metadata(root.join(&current)) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

/// Whether a link destination names the concepts collection, by its address or through the
/// filesystem, so neither a symlinked concept address nor a case or symlink alias of the
/// collection passes for another directory. A destination that cannot resolve is judged by its
/// address alone.
fn reaches(root: &Path, linked: &Path, concepts: &Path) -> Result<bool, VaultError> {
    if linked.starts_with(concepts) {
        return Ok(true);
    }
    let collection = match std::fs::canonicalize(root.join(concepts)) {
        Ok(collection) => collection,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut probe = root.join(linked);
    loop {
        match std::fs::canonicalize(&probe) {
            Ok(resolved) => return Ok(resolved.starts_with(&collection)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !probe.pop() || !probe.starts_with(root) {
                    return Ok(false);
                }
            }
            Err(_) => return Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn new_reviews_take_distinct_vacant_addresses_and_link_no_concept() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            crate::VaultWriter::new(root.path())
                .write_page_sync(Path::new(path), text)
                .unwrap();
        };
        let source = "---\ntype: document\n---\nService X retries are advisory.\n";
        write("wiki/documents/source.md", source);
        write(
            "wiki/documents/subject.md",
            "---\ntype: document\n---\nSubject.\n",
        );
        write(
            "wiki/concepts/topic.md",
            "---\ntype: concept\ntitle: Topic\n---\nTopic.\n",
        );
        let review = |body: &str| ReviewPublication {
            path: "wiki/explorations/gap.md".into(),
            content: format!(
                "---\ntype: exploration\ntitle: Gap\nreview: {}\n---\n{body}\n",
                json!({"status":"open","kind":"evidence-gap","subjects":["wiki/documents/subject.md"],
                    "evidence":[{"path":"wiki/documents/source.md",
                        "revision":source_revision(&crate::parse_page(source).unwrap())}],
                    "resolution":null})
            ),
        };
        let dirs = VaultDirs::default();
        let (_, addresses) = plan_review_publications(
            root.path(),
            &dirs,
            &[review("No source states it."), review("Nor here.")],
            &MutationPlan::default(),
        )
        .unwrap();
        assert_eq!(
            addresses,
            ["wiki/explorations/gap.md", "wiki/explorations/gap-2.md"]
        );
        assert!(
            plan_review_publications(
                root.path(),
                &dirs,
                &[review("See [topic](../concepts/topic.md).")],
                &MutationPlan::default()
            )
            .is_err_and(|error| matches!(error, VaultError::ReviewRefused(_))),
            "the link would make the review the concept's citation"
        );
        let outside = ReviewPublication {
            path: "wiki/documents/gap.md".into(),
            ..review("No source states it.")
        };
        assert!(
            plan_review_publications(root.path(), &dirs, &[outside], &MutationPlan::default())
                .is_err_and(|error| matches!(error, VaultError::ReviewRefused(_))),
            "a review publishes in the explorations collection"
        );
        let explorations = root.path().join("wiki/explorations");
        std::fs::create_dir_all(&explorations).unwrap();
        for name in std::iter::once("gap.md".to_owned())
            .chain((2..=64).map(|number| format!("gap-{number}.md")))
        {
            std::fs::write(explorations.join(name), "Taken.\n").unwrap();
        }
        let place = |around: &MutationPlan| {
            plan_review_publications(
                root.path(),
                &dirs,
                &[review("No source states it."), review("Nor here.")],
                around,
            )
            .map(|(_, addresses)| addresses)
        };
        assert_eq!(
            place(&MutationPlan::default()).unwrap(),
            ["wiki/explorations/gap-65.md", "wiki/explorations/gap-66.md"]
        );
        std::fs::write(explorations.join("GAP-65.md"), "").unwrap();
        let folds = explorations.join("gap-65.md").exists();
        std::fs::remove_file(explorations.join("GAP-65.md")).unwrap();
        let mut around = MutationPlan::default();
        around.require_absent("wiki/explorations/GAP-65.md");
        assert_eq!(
            place(&around).unwrap()[0] != "wiki/explorations/gap-65.md",
            folds,
            "a spelling is the same absence exactly where the filesystem folds it"
        );
        let mut around = MutationPlan::default();
        around.require_absent("wiki/explorations");
        assert!(
            place(&around).is_err_and(|error| matches!(error, VaultError::ReviewRefused(_))),
            "no address below an entry the journal addresses is vacant"
        );
        std::fs::write(explorations.join("sub"), "").unwrap();
        let nested = ReviewPublication {
            path: "wiki/explorations/sub/gap.md".into(),
            ..review("No source states it.")
        };
        assert!(
            plan_review_publications(root.path(), &dirs, &[nested], &MutationPlan::default())
                .is_err_and(|error| matches!(error, VaultError::ReviewRefused(_))),
            "a review publishes through real directories only"
        );
    }

    #[test]
    fn a_long_title_in_any_script_keeps_every_numbered_review_filename_within_its_byte_bound() {
        let path = review_address(
            &lk_core::vault_path::explorations_dir(&VaultDirs::default()),
            &"검토".repeat(100),
            Some(crate::ReviewKind::Conflict),
        );
        let stem = Path::new(&path).file_stem().unwrap().to_str().unwrap();
        assert!(
            format!("{stem}-{}", u64::MAX).len() <= MAX_REVIEW_STEM_BYTES,
            "{stem}"
        );
        assert!(!stem.ends_with('-'));
    }

    #[test]
    fn curation_titles_preserve_bare_cr_before_adjacent_headings() {
        let path = "wiki/concepts/topic.md";
        for heading in ["# Old\r", "Old\r===\r"] {
            let root = tempfile::tempdir().unwrap();
            let before =
                format!("---\ntype: concept\ntitle: Old\n---\n{heading}## Synthesis\nKeep.\n");
            crate::VaultWriter::new(root.path())
                .write_page_sync(Path::new(path), &before)
                .unwrap();
            let request: CurationPlan = serde_json::from_value(json!({
                "evidence": [{"path":path,"revision":file_revision(&before)}],
                "concepts": [{"path":path,"revision":file_revision(&before),"title":"New"}]
            }))
            .unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            curate(&session, &VaultDirs::default(), &[], request).unwrap();
            let after = std::fs::read_to_string(root.path().join(path)).unwrap();
            assert_eq!(
                after,
                "---\ntype: concept\ntitle: \"New\"\n---\n# New\r## Synthesis\nKeep.\n"
            );
            let view = crate::inspect_document(
                root.path(),
                Path::new(path),
                &crate::DocumentOptions {
                    section: None,
                    offset: 0,
                    limit: 10,
                    revision: None,
                },
            )
            .unwrap();
            assert_eq!(view.sections[1].title, "New");
            assert_eq!(view.sections[2].title, "Synthesis");
        }
    }

    #[test]
    fn curation_titles_preserve_raw_boundaries_and_render_literal_names() {
        let path = "wiki/concepts/topic.md";
        let title = "새 [Literal](ghost.md) <b>HTML</b> &copy; `code`";
        for (bom, ending) in [("", "\n"), ("\u{feff}", "\r\n")] {
            let root = tempfile::tempdir().unwrap();
            let before = format!("{bom}---\ntype: concept\ntitle: Old\nnotes: |\n  # Metadata heading\n  ```\n---\n\n\n# 이전 제목\n\n## Synthesis\nKeep 한글🙂 and [real](../documents/real.md).\n\n```md\n# Literal heading\n```\n\n## Sources\n\n").replace('\n', ending);
            let writer = crate::VaultWriter::new(root.path());
            writer.write_page_sync(Path::new(path), &before).unwrap();
            let request: CurationPlan = serde_json::from_value(json!({
                "evidence": [{"path":path,"revision":file_revision(&before)}],
                "concepts": [{"path":path,"revision":file_revision(&before),"title":title}]
            }))
            .unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            curate(&session, &VaultDirs::default(), &[], request).unwrap();
            let after = std::fs::read_to_string(root.path().join(path)).unwrap();
            let expected = before
                .replace(
                    "title: Old",
                    &format!("title: {}", serde_json::to_string(title).unwrap()),
                )
                .replace(
                    "# 이전 제목",
                    &format!("# {}", crate::fragment::inline_text(title)),
                );
            assert_eq!(after, expected);
            let parsed = crate::parse_page(&after).unwrap();
            assert_eq!(
                parsed
                    .frontmatter
                    .get("title")
                    .and_then(serde_json::Value::as_str),
                Some(title)
            );
            let view = crate::inspect_document(
                root.path(),
                Path::new(path),
                &crate::DocumentOptions {
                    section: None,
                    offset: 0,
                    limit: 10,
                    revision: None,
                },
            )
            .unwrap();
            assert_eq!(view.sections[1].title, title);
            assert_eq!(view.sections[2].title, "Synthesis");
            assert_eq!(
                lk_core::link::extract_dests(&parsed.body),
                ["../documents/real.md"]
            );
            let revision = source_revision(&crate::parse_page(&before).unwrap());
            let archive = crate::load_archived_evidence(root.path(), &revision)
                .unwrap()
                .unwrap();
            assert_eq!(archive.original.as_deref(), Some(before.as_str()));
        }
        assert_eq!(
            set_title("---\ntype: concept\ntitle: Old\n---\n# Old", "New").unwrap(),
            "---\ntype: concept\ntitle: \"New\"\n---\n# New"
        );
    }

    #[test]
    fn curation_previews_new_addresses_with_the_publication_namespace_rules() {
        let root = tempfile::tempdir().unwrap();
        let raw = "---\ntype: document\n---\nA retained observation.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new("wiki/documents/source.md"), raw)
            .unwrap();
        let probe = tempfile::tempdir_in(root.path()).unwrap();
        std::fs::write(probe.path().join("Review.md"), "probe").unwrap();
        let aliases = probe.path().join("review.md").exists();
        probe.close().unwrap();
        let revision = source_revision(&crate::parse_page(raw).unwrap());
        let review = |name: &str| ReviewCuration {
            path: format!("wiki/explorations/{name}"),
            revision: None,
            content: format!(
                "---\ntype: exploration\ntitle: {name}\nreview: {}\n---\nA scoped assessment.\n",
                json!({
                    "status": "open",
                    "subjects": ["wiki/documents/source.md"],
                    "evidence": [{"path": "wiki/documents/source.md", "revision": revision}]
                })
            ),
        };
        let request = || CurationPlan {
            evidence: vec![PageRevision {
                path: "wiki/documents/source.md".into(),
                revision: file_revision(raw),
            }],
            concepts: vec![],
            reviews: ["Review.md", "review.md"].map(review).into(),
            pages: vec![],
        };
        assert_eq!(
            preview_curation(root.path(), &VaultDirs::default(), &[], request()).is_ok(),
            !aliases
        );
        assert!(!root.path().join("wiki/explorations").exists());
        assert!(!root.path().join(".lorekeeper").exists());
        let session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            curate(&session, &VaultDirs::default(), &[], request()).is_ok(),
            !aliases
        );
        assert!(
            !root
                .path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("wiki/documents/source.md")).unwrap(),
            raw
        );
    }

    fn recover_completed_curation(root: &Path, plan: MutationPlan) {
        let session = MutationSession::acquire(root).unwrap();
        let plan_revision = file_revision(&serde_json::to_string(&plan).unwrap());
        let journal = json!({"version": 1, "plan": plan});
        let steps = journal["plan"]["steps"].as_array().unwrap();
        let mutation = root.join(".lorekeeper/mutation");
        std::fs::write(mutation.join("pending.json"), journal.to_string()).unwrap();
        for step in steps {
            let destination = root.join(step["path"].as_str().unwrap());
            assert!(matches!(step["kind"].as_str(), Some("create" | "edit")));
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
            std::fs::write(destination, step["after"].as_str().unwrap()).unwrap();
        }
        let completed = steps.len();
        std::fs::write(
            mutation.join("progress.json"),
            json!({
                "plan_revision": plan_revision,
                "completed": completed,
                "checksum": file_revision(&format!("{plan_revision}:{completed}"))
            })
            .to_string(),
        )
        .unwrap();
        drop(session);
        let _recovered = MutationSession::acquire(root).unwrap();
        assert!(!mutation.join("pending.json").exists());
        assert!(!mutation.join("progress.json").exists());
    }

    #[cfg(unix)]
    fn alias_curation_fixture(root: &Path) -> &'static str {
        let before = "---\ntype: concept\ntitle: First\naliases: [First]\n---\n## Synthesis\nFirst meaning.\n";
        let writer = crate::VaultWriter::new(root);
        writer
            .write_page_sync(Path::new("wiki/concepts/real/first.md"), before)
            .unwrap();
        writer
            .write_page_sync(
                Path::new("wiki/concepts/second.md"),
                &before.replace("First", "Second"),
            )
            .unwrap();
        std::os::unix::fs::symlink("real", root.join("wiki/concepts/alias")).unwrap();
        before
    }

    #[cfg(unix)]
    #[test]
    fn curation_refuses_title_collision_through_a_directory_alias() {
        let root = tempfile::tempdir().unwrap();
        let before = alias_curation_fixture(root.path());
        let path = "wiki/concepts/alias/first.md";
        let request = || {
            serde_json::from_value::<CurationPlan>(json!({
                "evidence": [{"path": path, "revision": file_revision(before)}],
                "concepts": [{"path": path, "revision": file_revision(before), "title": "Second"}]
            }))
            .unwrap()
        };
        let error = preview_curation(root.path(), &VaultDirs::default(), &[], request())
            .err()
            .expect("title collision must refuse before publication");
        assert!(error.to_string().contains("ambiguous concept name"));
        let session = MutationSession::acquire(root.path()).unwrap();
        assert!(curate(&session, &VaultDirs::default(), &[], request()).is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            before
        );
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        assert!(
            !root
                .path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn curation_refuses_multiple_addresses_of_one_physical_target_before_publication() {
        let root = tempfile::tempdir().unwrap();
        let before = alias_curation_fixture(root.path());
        let request = || {
            serde_json::from_value::<CurationPlan>(json!({
                "evidence": [{"path": "wiki/concepts/real/first.md", "revision": file_revision(before)}],
                "concepts": [
                    {"path": "wiki/concepts/real/first.md", "revision": file_revision(before), "tags": ["first"]},
                    {"path": "wiki/concepts/alias/first.md", "revision": file_revision(before), "tags": ["second"]}
                ]
            }))
            .unwrap()
        };
        assert!(preview_curation(root.path(), &VaultDirs::default(), &[], request()).is_err());
        let session = MutationSession::acquire(root.path()).unwrap();
        assert!(curate(&session, &VaultDirs::default(), &[], request()).is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join("wiki/concepts/real/first.md")).unwrap(),
            before
        );
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        assert!(
            !root
                .path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn curation_accepts_single_directory_alias_and_recovers_alias_evidence() {
        let root = tempfile::tempdir().unwrap();
        let before = alias_curation_fixture(root.path());
        let path = "wiki/concepts/alias/first.md";
        let request = |raw: &str, tag: &str| {
            serde_json::from_value::<CurationPlan>(json!({
                "evidence": [{"path": "wiki/concepts/real/first.md", "revision": file_revision(raw)}],
                "concepts": [{"path": path, "revision": file_revision(raw), "tags": [tag]}]
            }))
            .unwrap()
        };
        preview_curation(
            root.path(),
            &VaultDirs::default(),
            &[],
            request(before, "first"),
        )
        .unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        curate(
            &session,
            &VaultDirs::default(),
            &[],
            request(before, "first"),
        )
        .unwrap();
        drop(session);
        let updated = std::fs::read_to_string(root.path().join(path)).unwrap();
        let (plan, _) = plan_curation(
            root.path(),
            &VaultDirs::default(),
            &[],
            request(&updated, "second"),
        )
        .unwrap();
        recover_completed_curation(root.path(), plan);
        let final_page = std::fs::read_to_string(root.path().join(path)).unwrap();
        assert_eq!(
            crate::parse_page(&final_page)
                .unwrap()
                .frontmatter
                .get("tags"),
            Some(&json!(["second"]))
        );
        assert_eq!(
            crate::parse_page(&final_page).unwrap().body,
            crate::parse_page(before).unwrap().body
        );
    }

    #[test]
    fn curation_recovers_when_its_evidence_is_the_edited_concept() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/subject.md";
        let before = "---\ntype: concept\ntitle: Subject\ntags: [old]\n---\n## Synthesis\nAuthored meaning.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new(path), before)
            .unwrap();
        let request = serde_json::from_value::<CurationPlan>(json!({
            "evidence": [{"path": path, "revision": file_revision(before)}],
            "concepts": [{"path": path, "revision": file_revision(before), "tags": ["reviewed"]}]
        }))
        .unwrap();
        let (plan, _) = plan_curation(root.path(), &dirs, &[], request).unwrap();
        let serialized = serde_json::to_value(&plan).unwrap();
        let after = serialized["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["path"] == path && step["before"] != step["after"])
            .unwrap()["after"]
            .as_str()
            .unwrap()
            .to_owned();
        recover_completed_curation(root.path(), plan);
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            after
        );
        let prior_revision = source_revision(&crate::parse_page(before).unwrap());
        assert_eq!(
            crate::load_archived_evidence(root.path(), &prior_revision)
                .unwrap()
                .unwrap()
                .original
                .as_deref(),
            Some(before)
        );
    }

    #[test]
    fn curation_keeps_unowned_and_unchanged_target_read_guards() {
        for changed_path in ["wiki/documents/source.md", "wiki/concepts/subject.md"] {
            let root = tempfile::tempdir().unwrap();
            let concept = "wiki/concepts/subject.md";
            let source = "wiki/documents/source.md";
            let review = "wiki/explorations/nested/assessment.md";
            let before =
                "---\ntype: concept\ntitle: Subject\n---\n## Synthesis\nAuthored meaning.\n";
            let evidence = "---\ntype: document\ntitle: Source\n---\nSource evidence.\n";
            let writer = crate::VaultWriter::new(root.path());
            writer.write_page_sync(Path::new(concept), before).unwrap();
            writer.write_page_sync(Path::new(source), evidence).unwrap();
            let content = format!(
                "---\ntype: exploration\ntitle: Assessment\nreview: {}\n---\n## Question\nWhat does this source establish?\n",
                json!({"status":"open","subjects":[concept],"evidence":[{"path":source,"revision":source_revision(&crate::parse_page(evidence).unwrap())}],"resolution":null})
            );
            let request = serde_json::from_value::<CurationPlan>(json!({
                "evidence": [{"path":source,"revision":file_revision(evidence)}],
                "concepts": [{"path":concept,"revision":file_revision(before)}],
                "reviews": [{"path":review,"revision":null,"content":content}]
            }))
            .unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (plan, _) =
                plan_curation(root.path(), &VaultDirs::default(), &[], request).unwrap();
            let previous = std::fs::read_to_string(root.path().join(changed_path)).unwrap();
            let changed = format!("{previous}\nExternal edit.\n");
            writer
                .write_page_sync(Path::new(changed_path), &changed)
                .unwrap();
            assert!(session.apply(plan).is_err());
            assert_eq!(
                std::fs::read_to_string(root.path().join(changed_path)).unwrap(),
                changed
            );
            assert!(!root.path().join(review).exists());
            assert!(!root.path().join(".lorekeeper/evidence").exists());
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn curation_supports_a_symlinked_collection_root_and_distinct_hardlink_entries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki")).unwrap();
        std::fs::create_dir(root.path().join("concept-pages")).unwrap();
        std::os::unix::fs::symlink("../concept-pages", root.path().join("wiki/concepts")).unwrap();
        let first = "wiki/concepts/first.md";
        let second = "wiki/concepts/second.md";
        let before = "---\ntype: concept\ntitle: Before\n---\n## Synthesis\nRetained meaning.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new(first), before)
            .unwrap();
        std::fs::hard_link(root.path().join(first), root.path().join(second)).unwrap();
        let request = serde_json::from_value::<CurationPlan>(json!({
            "evidence": [{"path":first,"revision":file_revision(before)}],
            "concepts": [
                {"path":first,"revision":file_revision(before),"title":"First"},
                {"path":second,"revision":file_revision(before),"title":"Second"}
            ]
        }))
        .unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        curate(&session, &VaultDirs::default(), &[], request).unwrap();
        for (path, title) in [(first, "First"), (second, "Second")] {
            let raw = std::fs::read_to_string(root.path().join(path)).unwrap();
            assert_eq!(
                crate::parse_page(&raw).unwrap().frontmatter.get("title"),
                Some(&json!(title))
            );
        }
    }

    #[test]
    fn metadata_curation_validates_vocabulary_and_preserves_semantic_sections() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/subject.md";
        let before = "---\ntype: concept\ntitle: Subject\ncategory: old\ntags: [old]\nllm_inputs: {synthesis_done: prior}\n---\n## Synthesis\nScoped judgment.\n\n## Sources\nRetained evidence.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new(path), before)
            .unwrap();
        let categories = [ConceptCategory {
            id: "engineering".into(),
            label: "Engineering".into(),
        }];
        let request = |raw: &str, fields: serde_json::Value| {
            let mut change = json!({"path":path,"revision":file_revision(raw)});
            change
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            serde_json::from_value::<CurationPlan>(json!({
                "evidence":[{"path":path,"revision":file_revision(raw)}],
                "concepts":[change]
            }))
            .unwrap()
        };
        for fields in [
            json!({"category":"missing"}),
            json!({"tags":[" "]}),
            json!({"tags":["line\nbreak"]}),
            json!({"tags":["API","api"]}),
        ] {
            assert!(
                preview_curation(root.path(), &dirs, &categories, request(before, fields)).is_err()
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                before
            );
            assert!(!root.path().join(".lorekeeper/evidence").exists());
        }
        let fields = json!({"category":"engineering","tags":["검색","knowledge graph"]});
        preview_curation(
            root.path(),
            &dirs,
            &categories,
            request(before, fields.clone()),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            before
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        curate(&session, &dirs, &categories, request(before, fields)).unwrap();
        let updated = std::fs::read_to_string(root.path().join(path)).unwrap();
        let page = crate::parse_page(&updated).unwrap();
        assert_eq!(
            page.frontmatter.get("category"),
            Some(&json!("engineering"))
        );
        assert_eq!(
            page.frontmatter.get("tags"),
            Some(&json!(["검색", "knowledge graph"]))
        );
        assert_eq!(page.body, crate::parse_page(before).unwrap().body);
        assert_eq!(
            page.frontmatter.get("llm_inputs"),
            crate::parse_page(before)
                .unwrap()
                .frontmatter
                .get("llm_inputs")
        );
        assert!(
            curate(
                &session,
                &dirs,
                &categories,
                request(before, json!({"tags":[]}))
            )
            .is_err()
        );
        curate(
            &session,
            &dirs,
            &categories,
            request(&updated, json!({"aliases":[]})),
        )
        .unwrap();
        let kept = std::fs::read_to_string(root.path().join(path)).unwrap();
        assert_eq!(
            crate::parse_page(&kept)
                .unwrap()
                .frontmatter
                .get("category"),
            Some(&json!("engineering"))
        );
        curate(
            &session,
            &dirs,
            &categories,
            request(&kept, json!({"category":null,"tags":[]})),
        )
        .unwrap();
        let cleared =
            crate::parse_page(&std::fs::read_to_string(root.path().join(path)).unwrap()).unwrap();
        assert_eq!(
            cleared.frontmatter.get("category"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(cleared.frontmatter.get("tags"), Some(&json!([])));
        let snapshot = crate::prepare_search(&session, &dirs).unwrap();
        assert_eq!(
            crate::search(
                root.path(),
                &dirs,
                &crate::SearchOptions {
                    snapshot: Some(&snapshot.snapshot),
                    ..Default::default()
                }
            )
            .unwrap()
            .hits[0]
                .tags,
            Vec::<String>::new()
        );
    }

    #[test]
    fn retirement_and_review_publish_atomically_without_changing_generated_evidence() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let path = "wiki/concepts/stored.md";
        let review_path = "wiki/explorations/gap.md";
        let before = "---\ntype: concept\ntitle: Stored\naliases: [Stored]\nsource_count: 0\nllm_inputs:\n  synthesis_done: old\n---\n# Stored\n\n## Summary\nUnverified old prose.\n\n## Sources\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new(path), before)
            .unwrap();
        let proposed = format!(
            "---\ntype: concept\ntitle: Stored\naliases: [Stored]\nsource_count: 0\nknowledge_status: retired\nknowledge_review: {review_path}\nllm_inputs:\n  synthesis_done: old\n---\n# Stored\n\n## Summary\nUnverified old prose.\n\n## Sources\n"
        );
        let revision = source_revision(&crate::parse_page(&proposed).unwrap());
        let review = format!(
            "---\ntype: exploration\ntitle: Evidence gap\nreview:\n  status: open\n  subjects: [{path}]\n  evidence:\n    - path: {path}\n      revision: {revision}\n  resolution: null\n---\n## Question\nCan this definition be supported?\n\n## Synthesis\nRetire pending direct evidence; this is not a falsehood verdict.\n"
        );
        let request:CurationPlan=serde_json::from_value(json!({"evidence":[{"path":path,"revision":file_revision(before)}],"concepts":[{"path":path,"revision":file_revision(before),"knowledge_status":"retired","knowledge_review":review_path}],"reviews":[{"path":review_path,"revision":null,"content":review}]})).unwrap();
        let preview:CurationPlan=serde_json::from_value(json!({"evidence":[{"path":path,"revision":file_revision(before)}],"concepts":[{"path":path,"revision":file_revision(before),"knowledge_status":"retired","knowledge_review":review_path}],"reviews":[{"path":review_path,"revision":null,"content":review}]})).unwrap();
        assert_eq!(
            preview_curation(root.path(), &VaultDirs::default(), &[], preview)
                .unwrap()
                .concepts,
            [path]
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(path)).unwrap(),
            before
        );
        assert!(!root.path().join(".lorekeeper/evidence").exists());
        assert!(!root.path().join(review_path).exists());
        let result = curate(&session, &VaultDirs::default(), &[], request).unwrap();
        assert_eq!(result.concepts, [path]);
        let after = std::fs::read_to_string(root.path().join(path)).unwrap();
        let parsed = crate::parse_page(&after).unwrap();
        assert_eq!(
            parsed.frontmatter.knowledge_status().unwrap(),
            KnowledgeStatus::Retired
        );
        assert_eq!(parsed.frontmatter.source_count(), Some(0));
        assert_eq!(
            parsed.frontmatter.get("llm_inputs"),
            crate::parse_page(before)
                .unwrap()
                .frontmatter
                .get("llm_inputs")
        );
        assert_eq!(parsed.body, crate::parse_page(before).unwrap().body);
        assert_eq!(
            crate::load_archived_evidence(
                root.path(),
                &source_revision(&crate::parse_page(before).unwrap())
            )
            .unwrap()
            .unwrap()
            .original
            .unwrap(),
            before
        );
        assert_eq!(
            crate::list_reviews(root.path(), &VaultDirs::default()).unwrap()[0].effective_state,
            crate::ReviewEffectiveState::Open
        );
        let prepared = crate::prepare_search(&session, &VaultDirs::default()).unwrap();
        let options = crate::SearchOptions {
            query: Some("Stored"),
            snapshot: Some(&prepared.snapshot),
            ..Default::default()
        };
        assert_eq!(
            crate::search(root.path(), &VaultDirs::default(), &options)
                .unwrap()
                .total,
            0
        );
        let options = crate::SearchOptions {
            knowledge_status: None,
            ..options
        };
        let hits = crate::search(root.path(), &VaultDirs::default(), &options)
            .unwrap()
            .hits;
        assert_eq!(hits[0].reviews.reviews[0].path, review_path);
    }

    #[test]
    fn review_curation_cannot_take_over_generated_or_other_authored_pages() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let writer = crate::VaultWriter::new(root.path());
        let source = "wiki/documents/source.md";
        let evidence = "---\ntype: document\ntitle: Source\n---\nOriginal observation.\n";
        writer.write_page_sync(Path::new(source), evidence).unwrap();
        let target = "wiki/explorations/review.md";
        let content = format!(
            "---\ntype: exploration\ntitle: Assessment\nreview: {}\n---\n## Question\nWhat does the source support?\n",
            json!({"status":"open","evidence":[{"path":source,"revision":source_revision(&crate::parse_page(evidence).unwrap())}],"resolution":null})
        );
        for metadata in [
            "type: document\nreview: {}",
            "type: concept\nreview: {}",
            "type: exploration\nllm_inputs: {synthesis: pending}\nreview: {}",
            "type: exploration",
        ] {
            let before = format!(
                "---\n{metadata}\ntitle: Protected\n---\nProtected authored or generated content.\n"
            );
            std::fs::create_dir_all(root.path().join("wiki/explorations")).unwrap();
            std::fs::write(root.path().join(target), &before).unwrap();
            let request = serde_json::from_value::<CurationPlan>(json!({"evidence":[{"path":source,"revision":file_revision(evidence)}],"concepts":[],"reviews":[{"path":target,"revision":file_revision(&before),"content":content}]})).unwrap();
            assert!(
                preview_curation(root.path(), &dirs, &[], request)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("existing authored review")
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(target)).unwrap(),
                before
            );
            assert!(!root.path().join(".lorekeeper/evidence").exists());
        }
    }

    #[test]
    fn lifecycle_review_requires_the_concept_as_subject_not_as_evidence() {
        let root = tempfile::tempdir().unwrap();
        let concept = "wiki/concepts/a.md";
        let review = "wiki/explorations/assesses-b.md";
        let before =
            "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA supports another assessment.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new(concept), before)
            .unwrap();
        let after = set(
            &set(before, "knowledge_status", &KnowledgeStatus::Retired).unwrap(),
            "knowledge_review",
            &review,
        )
        .unwrap();
        let content = format!(
            "---\ntype: exploration\ntitle: Assessment of B\nreview: {}\n---\n## Question\nWhat does A tell us about B?\n",
            json!({"status":"open","subjects":["wiki/concepts/b.md"],"evidence":[{"path":concept,"revision":source_revision(&crate::parse_page(&after).unwrap())}],"resolution":null})
        );
        let request = serde_json::from_value::<CurationPlan>(json!({"evidence":[{"path":concept,"revision":file_revision(before)}],"concepts":[{"path":concept,"revision":file_revision(before),"knowledge_status":"retired","knowledge_review":review}],"reviews":[{"path":review,"revision":null,"content":content}]})).unwrap();
        assert!(
            preview_curation(root.path(), &VaultDirs::default(), &[], request)
                .err()
                .unwrap()
                .to_string()
                .contains("explicitly name its subject")
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(concept)).unwrap(),
            before
        );
        assert!(!root.path().join(review).exists());
    }

    #[test]
    fn review_curation_refuses_pinning_a_concept_the_review_links() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/a.md";
        let source = "wiki/documents/source.md";
        let concept_raw = "---\ntype: concept\ntitle: A\n---\n## Synthesis\nA claims something.\n";
        let source_raw = "---\ntype: document\ntitle: Source\n---\n## Summary\nThe observation.\n";
        let writer = crate::VaultWriter::new(root.path());
        writer
            .write_page_sync(Path::new(concept), concept_raw)
            .unwrap();
        writer
            .write_page_sync(Path::new(source), source_raw)
            .unwrap();
        let pin = |path: &str, raw: &str| json!([{"path":path,"revision":source_revision(&crate::parse_page(raw).unwrap())}]);
        let plan = |evidence: serde_json::Value| {
            let content = format!(
                "---\ntype: exploration\ntitle: Review of A\nreview: {}\n---\n## Question\nDoes [A](../concepts/a.md) hold?\n",
                json!({"status":"open","subjects":[concept],"evidence":evidence,"resolution":null})
            );
            serde_json::from_value::<CurationPlan>(json!({"evidence":[{"path":concept,"revision":file_revision(concept_raw)},{"path":source,"revision":file_revision(source_raw)}],"concepts":[],"reviews":[{"path":"wiki/explorations/review-of-a.md","revision":null,"content":content}]})).unwrap()
        };
        let refused = preview_curation(root.path(), &dirs, &[], plan(pin(concept, concept_raw)))
            .err()
            .unwrap()
            .to_string();
        assert!(
            refused.contains("cannot pin a concept it links"),
            "{refused}"
        );
        preview_curation(root.path(), &dirs, &[], plan(pin(source, source_raw))).unwrap();
    }

    #[test]
    fn curation_edits_or_closes_an_evidence_gap_citing_nothing_but_never_writes_one() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/uncited.md";
        let other = "wiki/concepts/other.md";
        let review = "wiki/explorations/gap.md";
        let concept_raw = "---\ntype: concept\ntitle: Uncited\nsource_count: 0\n---\n## Synthesis\nRetries finish within ten seconds.\n";
        let other_raw = "---\ntype: concept\ntitle: Other\n---\n## Synthesis\nOther.\n";
        let gap = |subject: &str, status: &str, body: &str| {
            format!(
                "---\ntype: exploration\ntitle: Gap\nreview: {}\n---\n{body}",
                json!({"status":status,"kind":"evidence-gap","subjects":[subject],"evidence":[],"resolution":(status == "resolved").then_some("Sourced.")})
            )
        };
        let open = gap(concept, "open", "No source supports the retry bound.\n");
        let writer = crate::VaultWriter::new(root.path());
        for (path, raw) in [
            (concept, concept_raw),
            (other, other_raw),
            (review, open.as_str()),
        ] {
            writer.write_page_sync(Path::new(path), raw).unwrap();
        }
        let plan = |revision: Option<String>, content: String, pinned: &[(&str, &str)]| {
            let evidence = pinned
                .iter()
                .map(|(path, raw)| json!({"path":path,"revision":file_revision(raw)}))
                .collect::<Vec<_>>();
            serde_json::from_value::<CurationPlan>(json!({"evidence":evidence,"concepts":[],"reviews":[{"path":review,"revision":revision,"content":content}]})).unwrap()
        };
        let current = Some(file_revision(&open));
        let closed = gap(
            concept,
            "resolved",
            "A source now supports the retry bound.\n",
        );
        preview_curation(
            root.path(),
            &dirs,
            &[],
            plan(current.clone(), closed.clone(), &[(concept, concept_raw)]),
        )
        .unwrap();
        for (refused, expected) in [
            (
                plan(
                    None,
                    open.replace("Gap", "New gap"),
                    &[(concept, concept_raw)],
                ),
                "published by an audit",
            ),
            (
                plan(
                    current.clone(),
                    gap(other, "open", "Moved.\n"),
                    &[(other, other_raw)],
                ),
                "published by an audit",
            ),
            (
                plan(current.clone(), closed.clone(), &[(other, other_raw)]),
                "requires its subject in the plan's evidence",
            ),
            (
                plan(
                    current,
                    gap(concept, "open", "\n"),
                    &[(concept, concept_raw)],
                ),
                "requires its judgment",
            ),
        ] {
            let error = preview_curation(root.path(), &dirs, &[], refused)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        // The subjects compare as pages, whatever their order; an invalid review citing nothing is
        // no gap to edit.
        let pair = |status: &str, subjects: [&str; 2], kind: &str| {
            format!(
                "---\ntype: exploration\ntitle: Pair\nreview: {}\n---\nNo source supports either.\n",
                json!({"status":status,"kind":kind,"subjects":subjects,"evidence":[],"resolution":(status == "resolved").then_some("Sourced.")})
            )
        };
        let pinned = [(concept, concept_raw), (other, other_raw)];
        for (kind, accepted) in [("evidence-gap", true), ("conflict", false)] {
            let stored = pair("open", [concept, other], kind);
            writer.write_page_sync(Path::new(review), &stored).unwrap();
            let closing = plan(
                Some(file_revision(&stored)),
                pair("resolved", [other, concept], "evidence-gap"),
                &pinned,
            );
            assert_eq!(
                preview_curation(root.path(), &dirs, &[], closing).is_ok(),
                accepted,
                "{kind}"
            );
        }
    }

    #[test]
    fn curation_accepts_verified_archived_evidence_only_when_the_live_page_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let evidence = "wiki/documents/deleted.md";
        let raw = "---\ntype: document\ntitle: Deleted source\n---\n## Summary\nThe historical observation.\n";
        let revision = source_revision(&crate::parse_page(raw).unwrap());
        let archive = crate::review::evidence_archive_path(&revision).unwrap();
        crate::VaultWriter::new(root.path())
            .write_page_sync(&archive, raw)
            .unwrap();
        let review = "wiki/explorations/historical.md";
        let content = format!(
            "---\ntype: exploration\ntitle: Historical assessment\nreview: {}\n---\n## Question\nWhat did the retained observation support?\n",
            json!({"status":"open","evidence":[{"path":evidence,"revision":revision}],"resolution":null})
        );
        let request = || {
            serde_json::from_value::<CurationPlan>(json!({"evidence":[{"path":archive.to_str().unwrap(),"revision":file_revision(raw)}],"concepts":[],"reviews":[{"path":review,"revision":null,"content":content}]})).unwrap()
        };
        preview_curation(root.path(), &dirs, &[], request()).unwrap();
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new(evidence), &raw.replace("historical", "changed"))
            .unwrap();
        assert!(preview_curation(root.path(), &dirs, &[], request()).is_err());
        assert!(!root.path().join(review).exists());
        std::fs::remove_file(root.path().join(evidence)).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        curate(&session, &dirs, &[], request()).unwrap();
        let reviews = crate::list_reviews(root.path(), &dirs).unwrap();
        assert_eq!(
            reviews[0].effective_state,
            crate::ReviewEffectiveState::Open
        );
        assert_eq!(reviews[0].archived_evidence, [evidence]);
    }

    #[test]
    fn curation_refuses_stale_evidence_and_name_collisions_before_any_write() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let writer = crate::VaultWriter::new(root.path());
        let first = "---\ntype: concept\ntitle: First\naliases: [First]\n---\n# First\n\n## Summary\nFirst meaning.\n";
        let second = first.replace("First", "Second");
        writer
            .write_page_sync(Path::new("wiki/concepts/first.md"), first)
            .unwrap();
        writer
            .write_page_sync(Path::new("wiki/concepts/second.md"), &second)
            .unwrap();
        for (evidence_revision, aliases) in [
            ("stale".to_owned(), vec!["Allowed"]),
            (file_revision(first), vec!["Second"]),
        ] {
            let request:CurationPlan=serde_json::from_value(json!({"evidence":[{"path":"wiki/concepts/first.md","revision":evidence_revision}],"concepts":[{"path":"wiki/concepts/first.md","revision":file_revision(first),"aliases":aliases}]})).unwrap();
            assert!(curate(&session, &VaultDirs::default(), &[], request).is_err());
            assert_eq!(
                std::fs::read_to_string(root.path().join("wiki/concepts/first.md")).unwrap(),
                first
            );
            assert!(!root.path().join(".lorekeeper/evidence").exists());
        }
        let request:CurationPlan=serde_json::from_value(json!({"evidence":[{"path":"wiki/concepts/first.md","revision":file_revision(first)}],"concepts":[{"path":"wiki/concepts/first.md","revision":file_revision(first),"title":"Renamed","aliases":["First"]}]})).unwrap();
        curate(&session, &VaultDirs::default(), &[], request).unwrap();
        let after = std::fs::read_to_string(root.path().join("wiki/concepts/first.md")).unwrap();
        assert!(after.contains("# Renamed\n"));
        assert!(after.contains("First meaning."));
        assert!(!root.path().join("wiki/concepts/renamed.md").exists());
    }

    #[test]
    fn authored_pages_publish_together_and_refuse_names_owned_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        let existing = "---\ntype: concept\ntitle: Retry policy\naliases: [Backoff]\n---\n## Synthesis\nBounded retries.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new("wiki/concepts/retry-policy.md"), existing)
            .unwrap();
        let document = "---\ntype: document\ntitle: Capture\n---\n## Summary\nJitter spreads retries.\n\n## Related\n- [Jitter](../concepts/jitter.md)\n";
        let plan = |alias: &str| {
            let concept = format!(
                "---\ntype: concept\ntitle: Jitter\naliases: [{alias}]\n---\n## Synthesis\nRandomized delay.\n"
            );
            serde_json::from_value::<CurationPlan>(json!({"pages":[
                {"path":"wiki/documents/capture.md","revision":null,"content":document},
                {"path":"wiki/concepts/jitter.md","revision":null,"content":concept}]}))
            .unwrap()
        };
        let error = curate(&session, &dirs, &[], plan("Backoff"))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("ambiguous concept name: Backoff"), "{error}");
        assert!(!root.path().join("wiki/documents/capture.md").exists());

        let result = curate(&session, &dirs, &[], plan("Random delay")).unwrap();
        assert_eq!(
            result.pages,
            ["wiki/documents/capture.md", "wiki/concepts/jitter.md"]
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("wiki/documents/capture.md")).unwrap(),
            document
        );
        assert!(
            curate(&session, &dirs, &[], plan("Random delay")).is_err(),
            "a created page is no longer absent"
        );
    }

    #[test]
    fn authored_pages_refuse_generated_targets_reviews_and_unowned_addresses() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let generated = "---\ntype: document\ntitle: Ingested\nllm_inputs: {summary: abc}\n---\n## Summary\nGenerated.\n";
        crate::VaultWriter::new(root.path())
            .write_page_sync(Path::new("wiki/documents/ingested.md"), generated)
            .unwrap();
        let authored = "---\ntype: document\ntitle: Mine\n---\nBody.\n";
        for (path, revision, content, refusal) in [
            (
                "wiki/documents/ingested.md",
                Some(file_revision(generated)),
                authored,
                "directly authored page",
            ),
            ("wiki/documents/Mine.md", None, authored, "mine.md"),
            (
                "wiki/explorations/answer.md",
                None,
                "---\ntype: exploration\ntitle: A\nreview: {}\n---\nBody.\n",
                "through `reviews`",
            ),
            (
                "wiki/explorations/answer.md",
                None,
                authored,
                "type: exploration",
            ),
            ("daily/note.md", None, authored, "collection"),
        ] {
            let plan = serde_json::from_value::<CurationPlan>(
                json!({"pages":[{"path":path,"revision":revision,"content":content}]}),
            )
            .unwrap();
            let error = preview_curation(root.path(), &dirs, &[], plan)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(refusal), "{path}: {error}");
        }
        assert_eq!(
            std::fs::read_to_string(root.path().join("wiki/documents/ingested.md")).unwrap(),
            generated
        );
    }
}
