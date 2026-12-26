use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use lk_core::concept::{Citation, file_revision, source_revision};
use lk_core::config::Config;
use lk_core::semantic::{SemanticAuthority, SemanticResource};
use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Subject {
    Queue {
        task_id: String,
        cache_hash: String,
        target: String,
        target_revision: String,
    },
    Audit {
        path: String,
        file_revision: String,
        input_revision: String,
    },
}

/// How a preparation presents the context pages it read. Every context resource of one
/// preparation follows its reading, and either reading is rebuilt from the captured pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextReading {
    /// Parsed frontmatter without bookkeeping (`lk_core::concept::semantic_text`), so a
    /// citation or task-state update leaves the reading unchanged. A page whose frontmatter
    /// does not parse reads as its exact bytes. Every new Work reads this way.
    Semantic,
    /// The captured page's exact bytes, as Work planned before 0.144.0 read context pages.
    Exact,
}

impl ContextReading {
    fn text(self, raw: &str) -> String {
        match self {
            Self::Semantic => lk_vault::parse_page(raw).map_or_else(
                |_| raw.to_owned(),
                |page| lk_core::concept::semantic_text(&page),
            ),
            Self::Exact => raw.to_owned(),
        }
    }
}

/// The resource at `index` of `work`'s plan, read from that resource's current bytes alone:
/// the queue task's retained input, or the page at its address read exactly, in the semantic
/// reading, or composed with the request's context snapshot. A text is served only when its
/// digest is the one the plan recorded, so it is exactly what the Work planned; nothing else of
/// the Work's scope is read. A resource that changed since refuses as changed context.
pub(super) fn load_planned_controlled(
    root: &Path,
    work: &super::Work,
    index: usize,
    read: &lk_vault::ReadControl,
) -> miette::Result<SemanticResource> {
    read.check().into_diagnostic()?;
    let guard = &work.plan.resources[index];
    let subject: Subject =
        serde_json::from_value(work.context["subject"].clone()).into_diagnostic()?;
    let candidates = match (guard.authority, &subject) {
        (SemanticAuthority::RetainedInput, Subject::Queue { task_id, .. }) => {
            let task = super::work_task_controlled(root, task_id, read)?;
            task.input
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .into_iter()
                .collect::<Vec<_>>()
        }
        (SemanticAuthority::RetainedInput, Subject::Audit { .. }) => Vec::new(),
        (authority, _) => {
            let absolute =
                lk_vault::page_path(root, Path::new(&guard.address)).into_diagnostic()?;
            let raw = read.read_to_string(&absolute).into_diagnostic()?;
            let mut pages = vec![raw.clone()];
            if authority == SemanticAuthority::Context
                && let Subject::Queue {
                    task_id,
                    cache_hash,
                    ..
                } = &subject
            {
                let mut snapshot =
                    super::snapshot::ContextSnapshot::load(root, read, task_id, cache_hash)?;
                snapshot.bind(BTreeMap::from([(guard.address.clone(), raw)]));
                pages.extend(snapshot.page(&guard.address).map(str::to_owned));
            }
            pages
                .into_iter()
                .flat_map(|raw| [ContextReading::Semantic.text(&raw), raw])
                .collect()
        }
    };
    read.check().into_diagnostic()?;
    let text = candidates
        .into_iter()
        .find(|text| blake3::hash(text.as_bytes()).to_hex().as_str() == guard.text_digest)
        .ok_or_else(|| {
            super::publication_rejection(
                super::RejectionKind::SemanticContextChanged,
                format!(
                    "planned resource {} changed since this Work was planned; replan",
                    guard.address
                ),
            )
        })?;
    Ok(SemanticResource {
        address: guard.address.clone(),
        revision: guard.revision.clone(),
        authority: guard.authority,
        text,
    })
}

#[derive(Clone)]
pub(super) struct Prepared {
    read: lk_vault::ReadControl,
    reading: ContextReading,
    semantic_config_revision: Option<String>,
    pub subject: Subject,
    pub context: Value,
    pub resources: Vec<SemanticResource>,
    /// Every file the preparation read, by what it pins: an immutable capture
    /// (`SemanticAuthority::is_editable` false) is retained, so a change to it at publication
    /// is an integrity failure rather than a writer's conflict.
    pub pages: BTreeMap<PathBuf, lk_vault::Pinned>,
    /// Addresses read under an authority other than context: a subject, citation or review
    /// evidence stays a current read even where the same page is also context.
    strict_reads: BTreeSet<String>,
    /// Scoped reviews that no longer exist; publication requires them still absent.
    pub(super) absent: BTreeSet<PathBuf>,
    /// A synthesis request's context snapshot, which its context-only pages are read from.
    snapshot: Option<super::snapshot::ContextSnapshot>,
    audit_reviews: Option<Vec<lk_graph::audit::AuditReviewDependency>>,
    /// An audit subject's selected discovery owners beyond its read scope, shown to its
    /// assessment by address and title only. They are outside the Work's context, so they
    /// enter no inspection or Work identity.
    pub(super) audit_context_cards: Vec<lk_graph::audit::AuditContextCard>,
    /// An audit subject's citations, which map an RSS event the audit read to the citation
    /// selecting it.
    pub(super) audit_citations: Vec<lk_core::concept::Citation>,
    /// The indices of the resources a review an audit subject's follow-up proposes can rest on
    /// (`review::audit_review_evidence`), which its assessment request lists.
    pub(super) audit_review_evidence: Vec<usize>,
    /// Every page an assessment of an audit subject reads (`AuditCandidate::read_pages`), which
    /// a review it publishes may rest on.
    audit_read_pages: BTreeSet<String>,
    /// The vault layout an audit result's reviews are read under.
    dirs: lk_core::config::VaultDirs,
    /// Whether an audit subject's current input is assessed (`AuditReason::Current`).
    pub(super) is_assessed: bool,
    pub(super) selected_owners: Option<BTreeSet<String>>,
    /// The current candidate roster that admits this screened evidence. Result completion
    /// needs it; reading the evidence does not, so it is absent from a plain refresh.
    pub(super) roster: Option<super::selection::RosterBinding>,
    /// Digest of a synthesis target's graph citations when this context was captured.
    pub(super) graph_citations: Option<String>,
}

/// What Rust writes into a result beside the model's reply: an extraction's discovery recipes
/// and screening proof, and the open reviews a synthesis answers to.
pub(super) struct ResultBinding {
    pub discovery: Vec<lk_core::discovery::DiscoveryQuery>,
    pub selection: Option<lk_queue::ExtractionSelection>,
    pub open_reviews: Vec<super::open_review::OpenReview>,
}

impl ResultBinding {
    /// The bound roster's recipes and proof for screened evidence, the context's own
    /// recipes otherwise, and the open reviews the synthesis context captured.
    pub(super) fn build(
        context: &Value,
        roster: Option<&super::selection::RosterBinding>,
    ) -> miette::Result<Self> {
        let open_reviews = super::open_review::from_context(context)?;
        match roster {
            Some(roster) => Ok(Self {
                discovery: roster.queries(),
                selection: Some(roster.selection.clone()),
                open_reviews,
            }),
            None if is_screened(context) => Err(miette::miette!(
                "screened extraction evidence is not bound to its current candidate roster"
            )),
            None => Ok(Self {
                discovery: match context["purpose"].get("discovery") {
                    Some(discovery) => {
                        serde_json::from_value(discovery["queries"].clone()).into_diagnostic()?
                    }
                    None => Vec::new(),
                },
                selection: None,
                open_reviews,
            }),
        }
    }
}

/// Whether a context names screened extraction evidence.
pub(super) fn is_screened(context: &Value) -> bool {
    context["purpose"]["extraction_scope"]["policy"] == super::selection::POLICY
}

/// One extraction task's candidate roster beside its source: the retained input, the
/// target and the target's scoped reviews. Candidate pages are not guarded here; a
/// screening decision binds the card it judged.
pub(super) struct SelectionInventory {
    pub capture: lk_vault::DiscoveryCapture,
    pub source: Prepared,
}

impl Prepared {
    /// A synthesis request answers the citation set it was made for. Refuse drafting or
    /// publishing it once the concept's graph citations captured here differ, whatever order
    /// reconciliation and application run in. The refusal is a rejection, never a discard:
    /// its scope carries these citations, so they returning releases the held result.
    pub(super) fn require_requested_citations(&self) -> miette::Result<()> {
        let (Some(current), Subject::Queue { cache_hash, .. }) =
            (&self.graph_citations, &self.subject)
        else {
            return Ok(());
        };
        if current != cache_hash {
            return Err(super::publication_rejection(
                super::RejectionKind::CitationsChanged,
                "concept citations changed since this synthesis was requested; `lore graph backlinks-sync` records the current set and requests its synthesis",
            ));
        }
        Ok(())
    }

    /// Whether `address` is a reusable owner captured at the exact file revision `revision`.
    /// Reuse publication writes the owner, so it binds the file, not the context read.
    pub(super) fn is_reuse_owner(&self, address: &str, revision: &str) -> bool {
        self.resources.iter().any(|resource| {
            self.selected_owners
                .as_ref()
                .map_or(resource.authority == SemanticAuthority::Context, |owners| {
                    owners.contains(address)
                })
                && resource.address == address
        }) && self
            .page_file_revision(address)
            .is_some_and(|current| current == revision)
    }

    pub(super) fn page_file_revision(&self, address: &str) -> Option<String> {
        self.captured_page(address).map(file_revision)
    }

    /// The bytes a context resource is read from: its snapshot bytes when the request holds a
    /// snapshot of it, otherwise the captured page.
    fn context_page(&self, address: &str) -> Option<&str> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.page(address))
            .or_else(|| self.captured_page(address))
    }

    /// Reads every context-only page from `snapshot`, which binds them as captured now
    /// unless it already holds them.
    fn with_snapshot(
        mut self,
        mut snapshot: super::snapshot::ContextSnapshot,
    ) -> miette::Result<Self> {
        let mut captured = BTreeMap::new();
        for resource in &self.resources {
            if resource.authority != SemanticAuthority::Context
                || self.strict_reads.contains(&resource.address)
            {
                continue;
            }
            let raw = self.captured_page(&resource.address).ok_or_else(|| {
                miette::miette!("context page was not captured: {}", resource.address)
            })?;
            captured.insert(resource.address.clone(), raw.to_owned());
        }
        snapshot.bind(captured);
        self.snapshot = Some(snapshot);
        let reading = self.reading;
        for resource in &mut self.resources {
            if let Some(raw) = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.page(&resource.address))
            {
                resource.text = reading.text(raw);
                resource.revision = file_revision(&resource.text);
            }
        }
        Ok(self)
    }

    /// Records this request's context snapshot unless it already holds these pages, and the
    /// candidate roster a screened extraction admitted this evidence from.
    pub(super) fn plan_snapshot(
        &mut self,
        root: &Path,
        plan: &mut lk_vault::MutationPlan,
    ) -> miette::Result<bool> {
        if let Some(roster) = &self.roster {
            roster.seal.plan(root, plan)?;
            roster.capture.plan(root, plan)?;
        }
        match &mut self.snapshot {
            Some(snapshot) => snapshot.plan_record(root, plan),
            None => Ok(false),
        }
    }

    /// The exact bytes captured for a page, whatever reading its resource presents.
    pub(super) fn captured_page(&self, address: &str) -> Option<&str> {
        self.pages
            .iter()
            .find(|(path, _)| lk_core::vault_path::address(path) == address)
            .map(|(_, page)| page.raw.as_str())
    }

    pub(super) fn reading(&self) -> ContextReading {
        self.reading
    }

    /// This preparation with its context resources presented in `reading`, rebuilt from the
    /// pages it captured.
    pub(super) fn read_as(&self, reading: ContextReading) -> miette::Result<Self> {
        let mut read = self.clone();
        if reading == self.reading {
            return Ok(read);
        }
        read.reading = reading;
        for resource in &mut read.resources {
            if resource.authority != SemanticAuthority::Context {
                continue;
            }
            let raw = self.context_page(&resource.address).ok_or_else(|| {
                miette::miette!("context page was not captured: {}", resource.address)
            })?;
            resource.text = reading.text(raw);
            resource.revision = file_revision(&resource.text);
        }
        Ok(read)
    }

    /// The one assessment `result` holds for this subject, checked against the scoped reviews this
    /// capture read and the reviews `result` publishes with it, each planned and read as its
    /// recording would publish it.
    pub fn validate_audit_result(
        &self,
        root: &Path,
        result: &Value,
    ) -> miette::Result<lk_graph::audit::AuditAssessment> {
        let Subject::Audit {
            path,
            file_revision,
            input_revision,
        } = &self.subject
        else {
            return Err(miette::miette!("audit result requires an audit subject"));
        };
        let mut results: lk_graph::audit::AuditResults =
            serde_json::from_value(result.clone()).into_diagnostic()?;
        let [assessment] = results.assessments.as_slice() else {
            return Err(miette::miette!(
                "completed audit Work requires exactly one assessment"
            ));
        };
        if assessment.path != *path
            || assessment.file_revision != *file_revision
            || assessment.input_revision != *input_revision
            || assessment.reason.trim().is_empty()
        {
            return Err(miette::miette!(
                "audit assessment differs from its captured subject"
            ));
        }
        let dependencies: Vec<String> =
            serde_json::from_value(self.context["purpose"]["review_dependencies"].clone())
                .into_diagnostic()?;
        if assessment.reviews != dependencies {
            return Err(miette::miette!(
                "final assessment must list all exact current scoped review dependencies"
            ));
        }
        let scoped = self.scoped_audit_reviews()?;
        // Each review is judged where its recording beside what this capture read would place it.
        let addresses = if results.reviews.is_empty() {
            Vec::new()
        } else {
            let mut around = lk_vault::MutationPlan::default();
            self.guard_pages(&mut around);
            lk_graph::audit::plan_review_publications(root, &self.dirs, &results.reviews, &around)
                .map_err(crate::commands::typed_error)?
                .1
        };
        let published = results
            .reviews
            .iter()
            .zip(addresses)
            .map(|(review, path)| lk_vault::ReviewPublication {
                path,
                content: review.content.clone(),
            })
            .collect::<Vec<_>>();
        let follow_ups = (assessment.disposition == lk_graph::audit::AuditDisposition::FollowUp)
            .then_some(path.as_str());
        lk_graph::audit::validate_review_publications(
            root,
            &self.dirs,
            follow_ups.as_slice(),
            &published,
            &self.read,
        )
        .map_err(crate::commands::typed_error)?;
        let read_pages = self
            .audit_read_pages
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        let mut published_dependencies = Vec::new();
        for (_, dependency) in lk_graph::audit::published_review_dependencies(
            root, &self.dirs, assessment, &published, &self.read,
        )
        .map_err(crate::commands::typed_error)?
        {
            let subject_kind =
                serde_json::from_value(self.context["purpose"]["subject_kind"].clone())
                    .into_diagnostic()?;
            lk_graph::audit::check_review_evidence(
                root,
                &read_pages,
                (path, subject_kind),
                &self.audit_citations,
                &self.dirs,
                &dependency,
            )
            .map_err(crate::commands::typed_error)?;
            published_dependencies.push(dependency);
        }
        lk_graph::audit::validate_assessment_reviews(scoped, &published_dependencies, assessment)
            .map_err(lk_graph::GraphError::from)
            .map_err(miette::Report::msg)?;
        Ok(results.assessments.remove(0))
    }

    /// The reviews scoped to this audit subject, as its capture read them.
    pub(in crate::commands) fn scoped_audit_reviews(
        &self,
    ) -> miette::Result<&[lk_graph::audit::AuditReviewDependency]> {
        self.audit_reviews
            .as_deref()
            .ok_or_else(|| miette::miette!("audit capture has no scoped review inventory"))
    }

    pub fn read_control(&self) -> &lk_vault::ReadControl {
        &self.read
    }

    pub(super) fn result_binding(&self) -> miette::Result<ResultBinding> {
        ResultBinding::build(&self.context, self.roster.as_ref())
    }

    pub fn validate_context(self, context: &Value) -> miette::Result<Self> {
        let subject: Subject =
            serde_json::from_value(context["subject"].clone()).into_diagnostic()?;
        if self.subject != subject || self.context != *context {
            return Err(super::publication_rejection(
                super::RejectionKind::SemanticContextChanged,
                "semantic work inputs changed; replan and reread changed evidence",
            ));
        }
        Ok(self)
    }

    pub fn revision(&self, config_revision: &str) -> miette::Result<String> {
        self.legacy_revision(
            self.semantic_config_revision
                .as_deref()
                .unwrap_or(config_revision),
        )
    }

    pub fn legacy_revision(&self, config_revision: &str) -> miette::Result<String> {
        let resources = self
            .resources
            .iter()
            .map(|resource| (&resource.address, &resource.revision, resource.authority))
            .collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&(config_revision, &self.subject, &self.context, resources))
            .into_diagnostic()?;
        Ok(lk_core::rss_original::digest(&bytes))
    }

    /// Guards every captured page, each by what it pins, and the context snapshot the
    /// preparation read.
    pub fn guard_pages(&self, plan: &mut lk_vault::MutationPlan) {
        for (path, page) in &self.pages {
            plan.require_pinned(path, page.clone());
        }
        self.guard_beyond_pages(plan);
    }

    /// Guards what this preparation read beyond its page bytes: the absence of each removed
    /// scoped review and the context snapshot.
    pub(super) fn guard_beyond_pages(&self, plan: &mut lk_vault::MutationPlan) {
        for path in &self.absent {
            plan.require_absent(path);
        }
        if let Some(snapshot) = &self.snapshot {
            snapshot.guard(plan);
        }
    }
}

struct Capture<'a> {
    rss: Option<lk_vault::RssEvidenceCapture>,
    read: lk_vault::ReadControl,
    reading: ContextReading,
    root: &'a Path,
    pages: BTreeMap<PathBuf, lk_vault::Pinned>,
    resources: BTreeMap<String, SemanticResource>,
    strict_reads: BTreeSet<String>,
    absent: BTreeSet<PathBuf>,
}

/// A page a capture expected at a revision read differently, or an editable page it expected
/// no longer exists: a writer edited or removed it after the inputs naming it were derived. The capture describes nothing current; callers that can wait treat it as drift,
/// never as a fault of the vault. A retained capture (an RSS payload, an archive, a retained
/// input) that disappears, and any other failure to read a page, are not drift.
#[derive(Clone, Debug)]
pub(in crate::commands) struct SourceChanged(String);

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl SourceChanged {
    pub(in crate::commands) fn new(detail: impl Into<String>) -> Self {
        Self(detail.into())
    }
}

impl std::error::Error for SourceChanged {}
impl miette::Diagnostic for SourceChanged {}

/// What a read under `authority` pins: an immutable capture is retained.
fn pin_for(authority: SemanticAuthority) -> lk_vault::Pin {
    if authority.is_editable() {
        lk_vault::Pin::Editable
    } else {
        lk_vault::Pin::Retained
    }
}

/// A capture read that differs from the bytes its inputs pinned: an editable page's drift
/// (`SourceChanged`), or an integrity failure for a retained capture.
fn changed(pin: lk_vault::Pin, detail: String) -> miette::Report {
    match pin {
        lk_vault::Pin::Editable => miette::Report::new(SourceChanged(detail)),
        lk_vault::Pin::Retained => {
            miette::miette!("immutable capture differs from its pinned bytes; {detail}")
        }
    }
}

impl<'a> Capture<'a> {
    fn new(root: &'a Path, read: &lk_vault::ReadControl) -> Self {
        Self {
            root,
            rss: None,
            read: read.clone(),
            reading: ContextReading::Semantic,
            pages: BTreeMap::new(),
            resources: BTreeMap::new(),
            strict_reads: BTreeSet::new(),
            absent: BTreeSet::new(),
        }
    }

    /// Continue a finished capture with its pages and resources as the starting state.
    fn resume(root: &'a Path, prepared: &Prepared) -> Self {
        Self {
            root,
            rss: None,
            read: prepared.read.clone(),
            reading: prepared.reading,
            pages: prepared.pages.clone(),
            resources: prepared
                .resources
                .iter()
                .cloned()
                .map(|resource| (resource.address.clone(), resource))
                .collect(),
            strict_reads: prepared.strict_reads.clone(),
            absent: prepared.absent.clone(),
        }
    }

    fn page(
        &mut self,
        path: &str,
        expected_file: Option<&str>,
        expected_authored: Option<&str>,
        authority: SemanticAuthority,
    ) -> miette::Result<String> {
        let pinned = expected_file.is_some() || expected_authored.is_some();
        self.read_page(path, expected_file, expected_authored, pinned, authority)
    }

    /// Reads a page whose presence earlier evidence established (a selected owner, a target
    /// its audit candidate describes) without pinning its bytes: its removal is drift.
    fn present_page(&mut self, path: &str, authority: SemanticAuthority) -> miette::Result<String> {
        self.read_page(path, None, None, true, authority)
    }

    fn read_page(
        &mut self,
        path: &str,
        expected_file: Option<&str>,
        expected_authored: Option<&str>,
        expected_present: bool,
        authority: SemanticAuthority,
    ) -> miette::Result<String> {
        self.read.check().into_diagnostic()?;
        let removal_is_drift = expected_present && authority.is_editable();
        let removed =
            || miette::Report::new(SourceChanged(format!("semantic source removed: {path}")));
        let absolute = lk_vault::page_path(self.root, Path::new(path)).into_diagnostic()?;
        let canonical = match lk_core::fs::canonicalize(&absolute) {
            Ok(canonical) => canonical,
            Err(error) if removal_is_drift && error.kind() == std::io::ErrorKind::NotFound => {
                return Err(removed());
            }
            Err(error) => return Err(error).into_diagnostic(),
        };
        let relative = canonical
            .strip_prefix(self.root)
            .into_diagnostic()?
            .to_path_buf();
        let raw = match self.read.read_to_string(&absolute) {
            Ok(raw) => raw,
            Err(lk_vault::VaultError::Io(error))
                if removal_is_drift && error.kind() == std::io::ErrorKind::NotFound =>
            {
                return Err(removed());
            }
            Err(error) => return Err(error).into_diagnostic(),
        };
        let exact = file_revision(&raw);
        if expected_file.is_some_and(|expected| expected != exact) {
            return Err(changed(
                pin_for(authority),
                format!("semantic source changed: {path}"),
            ));
        }
        if let Some(expected) = expected_authored {
            let parsed = lk_vault::parse_page(&raw).map_err(|e| miette::miette!("{path}: {e}"))?;
            if source_revision(&parsed) != expected {
                return Err(changed(
                    pin_for(authority),
                    format!("semantic authored source changed: {path}"),
                ));
            }
        }
        self.insert_page(relative, raw.clone(), authority)?;
        Ok(raw)
    }

    fn insert_page(
        &mut self,
        relative: PathBuf,
        raw: String,
        authority: SemanticAuthority,
    ) -> miette::Result<()> {
        let address = lk_core::vault_path::address(&relative);
        let text = match authority {
            SemanticAuthority::Context => self.reading.text(&raw),
            _ => raw.clone(),
        };
        self.pin(relative, lk_vault::Pinned::new(raw, pin_for(authority)))?;
        if authority != SemanticAuthority::Context {
            self.strict_reads.insert(address.clone());
        }
        self.resources
            .entry(address.clone())
            .or_insert_with(|| SemanticResource {
                address,
                revision: file_revision(&text),
                authority,
                text,
            });
        Ok(())
    }

    /// Keeps bytes the capture read for its guards, each by what it pins. Bytes read again
    /// differently are an editable page's drift or a retained capture's integrity failure.
    fn pin(&mut self, relative: PathBuf, pinned: lk_vault::Pinned) -> miette::Result<()> {
        if let Some(prior) = self.pages.get(&relative)
            && prior.raw != pinned.raw
        {
            let detail = format!(
                "semantic source changed during capture: {}",
                relative.display()
            );
            return Err(changed(pinned.pin, detail));
        }
        self.pages.insert(relative, pinned);
        Ok(())
    }

    fn citation(&mut self, subject: &str, citation: &Citation) -> miette::Result<()> {
        self.read.check().into_diagnostic()?;
        if citation.rss_event.is_some() {
            if self.rss.is_none() {
                self.rss = Some(
                    lk_vault::RssEvidenceCapture::build(self.root, &self.read).into_diagnostic()?,
                );
            }
            let input = match self
                .rss
                .as_mut()
                .expect("RSS capture initialized")
                .load_citation(Path::new(subject), citation)
            {
                Ok(input) => input,
                Err(lk_vault::VaultError::RssOriginChanged(path)) => {
                    return Err(miette::Report::new(SourceChanged(format!(
                        "semantic source changed: {path} no longer carries the cited event"
                    ))));
                }
                Err(error) => return Err(error).into_diagnostic(),
            };
            let pins = input.pins();
            self.insert_page(
                input.origin_owner,
                input.origin.as_str().to_owned(),
                SemanticAuthority::Page,
            )?;
            self.insert_page(
                input.payload_path,
                input.payload.as_str().to_owned(),
                SemanticAuthority::RssEvent,
            )?;
            // The manifests that proved the binding are read but never presented as a resource.
            for (path, pinned) in pins {
                self.pin(path, pinned)?;
            }
        } else {
            self.page(
                &citation.path,
                None,
                Some(&citation.revision),
                SemanticAuthority::Page,
            )?;
        }
        Ok(())
    }

    /// Reads a scoped review. A review that no longer exists is not read: its dependency
    /// inventory still names it, but nothing a synthesis or audit could cite remains, and its
    /// absence is guarded so a review restored before publication refuses the stale scope.
    /// Evidence a read review cites that is gone is guarded absent the same way.
    fn review(&mut self, review: &lk_graph::audit::AuditReviewDependency) -> miette::Result<()> {
        if review.state == lk_graph::audit::AuditReviewState::Missing {
            lk_vault::page_path(self.root, Path::new(&review.path)).into_diagnostic()?;
            self.absent.insert(PathBuf::from(&review.path));
            return Ok(());
        }
        let expected = review
            .file_revision
            .as_deref()
            .ok_or_else(|| miette::miette!("unreadable scoped review: {}", review.path))?;
        self.page(
            &review.path,
            Some(expected),
            review.source_revision.as_deref(),
            SemanticAuthority::Review,
        )?;
        for evidence in &review.evidence {
            if evidence.current.is_none() {
                lk_vault::page_path(self.root, Path::new(&evidence.recorded.path))
                    .into_diagnostic()?;
                self.absent.insert(PathBuf::from(&evidence.recorded.path));
            }
            for current in evidence.current.iter().chain(&evidence.archived) {
                let authority = match evidence.archived.as_ref() {
                    Some(archive) if archive.path == current.path => {
                        if evidence.recorded.rss_event.is_some() {
                            SemanticAuthority::RssEvent
                        } else {
                            SemanticAuthority::Archive
                        }
                    }
                    _ => SemanticAuthority::Page,
                };
                self.page(
                    &current.path,
                    Some(&current.file_revision),
                    current.source_revision.as_deref(),
                    authority,
                )?;
            }
        }
        Ok(())
    }

    fn finish(self, subject: Subject, context: Value, config: &Config) -> Prepared {
        Prepared {
            read: self.read,
            reading: self.reading,
            semantic_config_revision: config.semantic_work_revision().map(str::to_owned),
            subject,
            context,
            resources: self.resources.into_values().collect(),
            pages: self.pages,
            strict_reads: self.strict_reads,
            absent: self.absent,
            snapshot: None,
            audit_reviews: None,
            audit_context_cards: Vec::new(),
            audit_citations: Vec::new(),
            audit_review_evidence: Vec::new(),
            audit_read_pages: BTreeSet::new(),
            dirs: config.vault.dirs.clone(),
            is_assessed: false,
            selected_owners: None,
            roster: None,
            graph_citations: None,
        }
    }
}

fn capture_reviews(
    captured: &mut Capture<'_>,
    context: &mut Value,
    reviews: &BTreeMap<String, Vec<lk_graph::audit::AuditReviewDependency>>,
) -> miette::Result<()> {
    let mut paths = BTreeSet::new();
    for review in reviews.values().flatten() {
        if paths.insert(review.path.clone()) {
            captured.review(review)?;
        }
    }
    context["purpose"]["review_dependencies"] = json!({
        "subject_count":reviews.len(),
        "review_count":paths.len(),
        "revision":file_revision(&serde_json::to_string(reviews).into_diagnostic()?),
    });
    Ok(())
}

pub(super) fn task(root: &Path, config: &Config, task_id: &str) -> miette::Result<Prepared> {
    task_with_audit(root, config, task_id, None)
}

pub(super) fn task_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    task_with_audit_controlled(root, config, task_id, None, read)
}

pub(super) fn section_task_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let mut prepared = task_controlled(root, config, task_id, read)?;
    let Subject::Queue { target, .. } = &prepared.subject else {
        return Err(miette::miette!("section requires a queue subject"));
    };
    let owner = lk_vault::resolve_page_owner(root, Path::new(target)).into_diagnostic()?;
    let raw = prepared
        .pages
        .get(&owner)
        .map(|page| &page.raw)
        .ok_or_else(|| miette::miette!("section owner is absent from its scope"))?;
    let subjects = BTreeMap::from([(
        target.clone(),
        lk_vault::parse_page(raw).map_err(|error| miette::miette!("{target}: {error}"))?,
    )]);
    let reviews =
        lk_graph::audit::review_dependencies_controlled(root, &config.vault.dirs, &subjects, read)
            .into_diagnostic()?;
    let mut captured = Capture::resume(root, &prepared);
    capture_reviews(&mut captured, &mut prepared.context, &reviews)?;
    Ok(captured.finish(prepared.subject, prepared.context, config))
}

pub(super) fn task_with_audit(
    root: &Path,
    config: &Config,
    task_id: &str,
    audit: Option<&lk_graph::audit::AuditCandidate>,
) -> miette::Result<Prepared> {
    task_with_audit_controlled(
        root,
        config,
        task_id,
        audit,
        &lk_vault::ReadControl::default(),
    )
}

pub(super) fn task_with_audit_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    audit: Option<&lk_graph::audit::AuditCandidate>,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    read.check().into_diagnostic()?;
    let task = super::work_task_controlled(root, task_id, read)?;
    let extraction = task.kind == lk_queue::TaskKind::ExtractConcepts;
    let queries = if extraction {
        super::discovery::current(root, &task)?.unwrap_or_default()
    } else {
        Vec::new()
    };
    let prepared = capture_task_with_audit_controlled(root, config, task, audit, read)?;
    prepared.require_requested_citations()?;
    if extraction {
        with_discovery_controlled(root, config, prepared, &queries, read)
    } else {
        Ok(prepared)
    }
}

pub(super) fn task_with_discovery(
    root: &Path,
    config: &Config,
    task_id: &str,
    queries: &[lk_core::discovery::DiscoveryQuery],
) -> miette::Result<Prepared> {
    task_with_discovery_controlled(
        root,
        config,
        task_id,
        queries,
        &lk_vault::ReadControl::default(),
    )
}

pub(super) fn task_with_discovery_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    queries: &[lk_core::discovery::DiscoveryQuery],
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let task = super::work_task_controlled(root, task_id, read)?;
    with_discovery_controlled(
        root,
        config,
        capture_task_with_audit_controlled(root, config, task, None, read)?,
        queries,
        read,
    )
}

pub(super) fn source_task(root: &Path, config: &Config, task_id: &str) -> miette::Result<Prepared> {
    source_task_controlled(root, config, task_id, &lk_vault::ReadControl::default())
}

pub(super) fn source_task_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    read.check().into_diagnostic()?;
    let mut reviews = lk_vault::ReviewInventory::load_controlled(root, &config.vault.dirs, read)
        .into_diagnostic()?;
    extraction_source_controlled(root, config, task_id, &mut reviews, read)
}

#[cfg(test)]
pub(super) fn selection_inventory(
    root: &Path,
    config: &Config,
    task_id: &str,
    queries: &[lk_core::discovery::DiscoveryQuery],
) -> miette::Result<SelectionInventory> {
    selection_inventory_controlled(
        root,
        config,
        task_id,
        queries,
        &lk_vault::ReadControl::default(),
    )
}

/// The ranked candidate roster one extraction task screens: each query contributes its
/// identity matches and the configured number of best other pages, never the target.
pub(super) fn extraction_recipe(
    config: &Config,
    task: &lk_queue::QueueTask,
    queries: Vec<lk_core::discovery::DiscoveryQuery>,
) -> miette::Result<lk_vault::DiscoveryRecipe> {
    Ok(lk_vault::DiscoveryRecipe {
        queries,
        roster: lk_vault::DiscoveryRoster::Ranked(
            config
                .execution
                .effective_work()
                .into_diagnostic()?
                .max_query_candidates,
        ),
        subject: Some(PathBuf::from(&task.target.vault_path)),
    })
}

pub(super) fn selection_inventory_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    queries: &[lk_core::discovery::DiscoveryQuery],
    read: &lk_vault::ReadControl,
) -> miette::Result<SelectionInventory> {
    read.check().into_diagnostic()?;
    let task = super::work_task_controlled(root, task_id, read)?;
    let mut reviews = lk_vault::ReviewInventory::load_controlled(root, &config.vault.dirs, read)
        .into_diagnostic()?;
    let (mut captures, _) = lk_vault::capture_discovery_batch_with_inventory(
        root,
        &config.vault.dirs,
        &[extraction_recipe(config, &task, queries.to_vec())?],
        &mut reviews,
        read,
    )
    .into_diagnostic()?;
    let capture = captures.remove(0);
    read.check().into_diagnostic()?;
    selection_inventory_with_capture(root, config, task_id, capture, &mut reviews, read)
}

pub(super) fn selection_inventory_with_capture(
    root: &Path,
    config: &Config,
    task_id: &str,
    capture: lk_vault::DiscoveryCapture,
    reviews: &mut lk_vault::ReviewInventory,
    read: &lk_vault::ReadControl,
) -> miette::Result<SelectionInventory> {
    let source = extraction_source_controlled(root, config, task_id, reviews, read)?;
    let Subject::Queue { target, .. } = &source.subject else {
        return Err(miette::miette!(
            "extraction inventory requires a queue subject"
        ));
    };
    let target_owner = lk_vault::resolve_page_owner(root, Path::new(target)).into_diagnostic()?;
    if capture
        .candidates
        .iter()
        .any(|candidate| Path::new(&candidate.owner) == target_owner.as_path())
    {
        return Err(miette::miette!(
            "extraction capture lists its own target as a candidate"
        ));
    }
    Ok(SelectionInventory { capture, source })
}

/// The source an extraction is judged against: its retained input, its target and the
/// target's scoped reviews, without any candidate.
pub(super) fn extraction_source_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    reviews: &mut lk_vault::ReviewInventory,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let task = super::work_task_controlled(root, task_id, read)?;
    read.check().into_diagnostic()?;
    let mut source = capture_task_with_audit_controlled(root, config, task, None, read)?;
    if source.context["purpose"]["task_kind"]
        != serde_json::to_value(lk_queue::TaskKind::ExtractConcepts).into_diagnostic()?
    {
        return Err(miette::miette!(
            "discovery recipes require concept extraction"
        ));
    }
    let (target, subjects) = review_subjects(root, &source, &BTreeSet::new())?;
    let mut reviews =
        lk_graph::audit::review_dependencies_with_inventory(root, &subjects, reviews, read)
            .into_diagnostic()?;
    let target_reviews =
        BTreeMap::from([(target.clone(), reviews.remove(&target).unwrap_or_default())]);
    let mut captured = Capture::resume(root, &source);
    capture_reviews(&mut captured, &mut source.context, &target_reviews)?;
    source.context["purpose"]["discovery"] = json!({
        "queries":[],
        "match_count":0,
        "match_revision":lk_core::concept::citation_digest(&[]),
    });
    source.context["purpose"]["extraction_scope"] = json!({"policy":"source-proposals-v1"});
    Ok(captured.finish(source.subject, source.context, config))
}

/// The target and the selected owners as review subjects, parsed from captured bytes.
fn review_subjects(
    root: &Path,
    prepared: &Prepared,
    selected: &BTreeSet<String>,
) -> miette::Result<(String, BTreeMap<String, lk_vault::VaultPage>)> {
    let Subject::Queue { target, .. } = &prepared.subject else {
        return Err(miette::miette!(
            "extraction evidence requires a queue subject"
        ));
    };
    let mut subjects = BTreeMap::new();
    for address in std::iter::once(target).chain(selected) {
        let owner = lk_vault::resolve_page_owner(root, Path::new(address)).into_diagnostic()?;
        let raw = prepared
            .pages
            .get(&owner)
            .map(|page| &page.raw)
            .ok_or_else(|| miette::miette!("captured extraction page is missing: {address}"))?;
        subjects.insert(
            address.clone(),
            lk_vault::parse_page(raw).map_err(|error| miette::miette!("{address}: {error}"))?,
        );
    }
    Ok((target.clone(), subjects))
}

/// Whether a screened owner is still the page at its address: present, and not an alias
/// retargeted to another owner.
pub(super) fn is_present_owner(root: &Path, owner: &str) -> miette::Result<bool> {
    let exists =
        lk_core::fs::try_exists(&lk_vault::page_path(root, Path::new(owner)).into_diagnostic()?)
            .into_diagnostic()?;
    Ok(exists
        && lk_vault::resolve_page_owner(root, Path::new(owner)).into_diagnostic()?
            == Path::new(owner))
}

/// The evidence a screened extraction reads: its source, in full or through its completed
/// observations, plus each selected owner and the scoped reviews of those owners, captured
/// from current bytes. Its context names exactly that, so the Work it identifies is
/// unchanged by candidates that were not selected: those stay bound to their judged cards.
pub(super) fn task_with_selected(
    root: &Path,
    config: &Config,
    source: &Prepared,
    selected: &BTreeSet<String>,
    source_observations: Option<&Value>,
    reviews: &mut lk_vault::ReviewInventory,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let mut captured = Capture::resume(root, source);
    for owner in selected {
        if !is_present_owner(root, owner)? {
            return Err(super::publication_rejection(
                super::RejectionKind::EvidenceScopeChanged,
                "a selected candidate owner is missing or was retargeted; rescreen and regenerate the extraction result",
            ));
        }
        captured.present_page(owner, SemanticAuthority::Context)?;
    }
    let mut prepared = captured.finish(source.subject.clone(), source.context.clone(), config);
    let (_, subjects) = review_subjects(root, &prepared, selected)?;
    let reviews =
        lk_graph::audit::review_dependencies_with_inventory(root, &subjects, reviews, read)
            .into_diagnostic()?;
    let mut captured = Capture::resume(root, &prepared);
    capture_reviews(&mut captured, &mut prepared.context, &reviews)?;
    let purpose = prepared.context["purpose"]
        .as_object_mut()
        .ok_or_else(|| miette::miette!("extraction context has no purpose"))?;
    purpose.remove("discovery");
    purpose.insert(
        "extraction_scope".into(),
        json!({"policy":super::selection::POLICY, "selected":selected}),
    );
    if let Some(observations) = source_observations {
        purpose.insert("source_observations".into(), observations.clone());
    }
    let mut prepared = captured.finish(prepared.subject, prepared.context, config);
    prepared.selected_owners = Some(selected.clone());
    // Selected owners are context, sealed like a synthesis's: a resynthesis of an owner's
    // Lore-owned sections leaves the request's Work as planned, while an authored edit to an
    // owner is read at once.
    let Subject::Queue {
        task_id,
        cache_hash,
        ..
    } = &prepared.subject
    else {
        return Err(miette::miette!(
            "extraction evidence requires a queue subject"
        ));
    };
    let snapshot = super::snapshot::ContextSnapshot::load(root, read, task_id, cache_hash)?;
    prepared.with_snapshot(snapshot)
}

/// Rebuild screened evidence from what its Work context names, without consulting the
/// candidate roster.
fn screened_evidence_controlled(
    root: &Path,
    config: &Config,
    config_revision: &str,
    task_id: &str,
    context: &Value,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let selected: BTreeSet<String> =
        serde_json::from_value(context["purpose"]["extraction_scope"]["selected"].clone())
            .into_diagnostic()?;
    let mut reviews = lk_vault::ReviewInventory::load_controlled(root, &config.vault.dirs, read)
        .into_diagnostic()?;
    let mut source = extraction_source_controlled(root, config, task_id, &mut reviews, read)?;
    let observations = if context["purpose"]["source_observations"].is_null() {
        None
    } else {
        let Some((observation, guards)) =
            super::completed_source_observation(root, config, config_revision, &source)?
        else {
            return Err(super::publication_rejection(
                super::RejectionKind::SemanticContextChanged,
                "source observations are no longer complete; replan and reread changed evidence",
            ));
        };
        source.pages.extend(guards);
        Some(observation)
    };
    task_with_selected(
        root,
        config,
        &source,
        &selected,
        observations.as_ref(),
        &mut reviews,
        read,
    )
}

pub(super) fn with_discovery_controlled(
    root: &Path,
    config: &Config,
    mut prepared: Prepared,
    queries: &[lk_core::discovery::DiscoveryQuery],
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    if prepared.context["purpose"]["task_kind"]
        != serde_json::to_value(lk_queue::TaskKind::ExtractConcepts).into_diagnostic()?
    {
        return Err(miette::miette!(
            "discovery recipes require concept extraction"
        ));
    }
    let queries = super::discovery::validate_queries(queries)?;
    let matches = lk_vault::discover_queries_controlled(root, &config.vault.dirs, &queries, read)
        .into_diagnostic()?;
    let target_address = match &prepared.subject {
        Subject::Queue { target, .. } => target,
        _ => return Err(miette::miette!("discovery requires a queue subject")),
    }
    .clone();
    let target = lk_core::fs::canonicalize(
        &lk_vault::page_path(root, Path::new(&target_address)).into_diagnostic()?,
    )
    .into_diagnostic()?;
    let mut selected = Vec::new();
    for citation in matches.into_values().flatten() {
        if lk_core::fs::canonicalize(
            &lk_vault::page_path(root, Path::new(&citation.path)).into_diagnostic()?,
        )
        .into_diagnostic()?
            != target
        {
            selected.push(citation);
        }
    }
    selected.sort();
    selected.dedup();
    let mut captured = Capture::resume(root, &prepared);
    let mut review_subjects = BTreeMap::from([(
        target_address,
        lk_vault::parse_page(
            captured
                .pages
                .get(target.strip_prefix(root).into_diagnostic()?)
                .map(|page| &page.raw)
                .ok_or_else(|| miette::miette!("captured extraction target is missing"))?,
        )
        .map_err(|error| miette::miette!("extraction target: {error}"))?,
    )]);
    for candidate in &selected {
        let raw = captured.page(
            &candidate.path,
            None,
            Some(&candidate.revision),
            SemanticAuthority::Context,
        )?;
        review_subjects.insert(
            candidate.path.clone(),
            lk_vault::parse_page(&raw)
                .map_err(|error| miette::miette!("{}: {error}", candidate.path))?,
        );
    }
    let reviews = lk_graph::audit::review_dependencies_controlled(
        root,
        &config.vault.dirs,
        &review_subjects,
        read,
    )
    .into_diagnostic()?;
    capture_reviews(&mut captured, &mut prepared.context, &reviews)?;
    prepared.context["purpose"]["discovery"] = json!({
        "queries":queries,
        "match_count":selected.len(),
        "match_revision":lk_core::concept::citation_digest(&selected),
    });
    Ok(captured.finish(prepared.subject, prepared.context, config))
}

pub(super) fn task_for_publication_controlled(
    root: &Path,
    config: &Config,
    task_id: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let task = super::work_task_controlled(root, task_id, read)?;
    capture_task_with_audit_controlled(root, config, task, None, read)
}

fn capture_task_with_audit_controlled(
    root: &Path,
    config: &Config,
    task: lk_queue::QueueTask,
    audit_input: Option<&lk_graph::audit::AuditCandidate>,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    if audit_input.is_some_and(|candidate| {
        task.kind != lk_queue::TaskKind::SynthesizeConcept
            || candidate.kind != lk_graph::audit::AuditSubjectKind::Concept
            || candidate.path != task.target.vault_path
    }) {
        return Err(miette::miette!(
            "synthesis audit input belongs to another target"
        ));
    }
    let mut captured = Capture::new(root, read);
    let mut graph_citations = None;
    let target = if audit_input.is_some() {
        captured.present_page(&task.target.vault_path, SemanticAuthority::Subject)?
    } else {
        captured.page(
            &task.target.vault_path,
            None,
            None,
            SemanticAuthority::Subject,
        )?
    };
    if task.kind != lk_queue::TaskKind::SynthesizeConcept {
        captured.resources.clear();
    }
    let subject = Subject::Queue {
        task_id: task.task_id.clone(),
        cache_hash: task.cache_hash.clone(),
        target: task.target.vault_path.clone(),
        target_revision: file_revision(&target),
    };
    let mut purpose = task.input.clone();
    if let Some(text) = purpose.remove("text") {
        let text = text
            .as_str()
            .ok_or_else(|| miette::miette!("retained task text must be a string"))?;
        let address = format!(
            "retained-input://{}/{}",
            task.target.vault_path,
            task.target.kind.llm_inputs_key()
        );
        captured.resources.insert(
            address.clone(),
            SemanticResource {
                address,
                revision: file_revision(text),
                authority: SemanticAuthority::RetainedInput,
                text: text.to_owned(),
            },
        );
    }
    if let Some(citations) = purpose.remove("citations") {
        for citation in serde_json::from_value::<Vec<Citation>>(citations).into_diagnostic()? {
            captured.citation(&task.target.vault_path, &citation)?;
        }
    }
    if let Some(manifest) = task.input.get("rss_original") {
        let manifest: lk_core::rss_original::RssOriginalManifest =
            serde_json::from_value(manifest.clone()).into_diagnostic()?;
        let mut normalized = BTreeMap::new();
        for event in &manifest.events {
            let path = format!(
                "{}/events/{}.json",
                lk_core::rss_original::RSS_ORIGINAL_STORE,
                event.revision
            );
            let raw = captured.page(
                &path,
                Some(&event.revision),
                None,
                SemanticAuthority::RssEvent,
            )?;
            lk_core::rss_original::verify_payload(&manifest, event, raw.as_bytes())
                .map_err(|e| miette::miette!("{e}"))?;
            normalized.insert(event.event_id.clone(), event.revision.clone());
        }
        purpose.remove("rss_original");
        purpose.insert("rss_evidence".into(), json!({"manifest_revision": manifest.reference().map_err(|e| miette::miette!("{e}"))?, "events": normalized.len()}));
    }
    if task.kind == lk_queue::TaskKind::SynthesizeConcept {
        let loaded;
        let candidate = match audit_input {
            Some(candidate) => candidate,
            None => {
                loaded =
                    load_synthesis_input_controlled(root, config, &task.target.vault_path, read)?;
                &loaded
            }
        };
        graph_citations = Some(lk_core::concept::citation_digest(&candidate.evidence));
        let scoped = knowledge_candidate_controlled(root, config, candidate, read)?;
        captured.strict_reads.extend(scoped.strict_reads);
        captured.absent.extend(scoped.absent);
        for resource in scoped.resources {
            captured
                .resources
                .entry(resource.address.clone())
                .or_insert(resource);
        }
        for (path, raw) in scoped.pages {
            if captured.pages.get(&path).is_some_and(|prior| prior != &raw) {
                return Err(miette::miette!(
                    "synthesis dependency changed during capture: {}",
                    path.display()
                ));
            }
            captured.pages.insert(path, raw);
        }
        let scoped_reviews: Vec<String> =
            serde_json::from_value(scoped.context["purpose"]["review_dependencies"].clone())
                .into_diagnostic()?;
        let reviews = super::open_review::open_reviews(
            root,
            &task.target.vault_path,
            &task.cache_hash,
            &scoped_reviews,
            |path| captured.pages.get(path).map(|page| page.raw.as_str()),
        )?;
        purpose.insert("knowledge_scope".into(), scoped.context["purpose"].clone());
        if !reviews.is_empty() {
            purpose.insert("open_reviews".into(), json!(reviews));
        }
    }
    let context = json!({
        "subject": subject,
        "purpose": {"operation":"queue", "task_kind":task.kind, "target":task.target, "parameters":purpose},
        "authority": "Retained input is the task source; the current target is publication context. Source/page/RSS evidence retains its declared authority. A read or part receipt is not factual verification.",
    });
    let mut prepared = captured.finish(subject, context, config);
    prepared.graph_citations = graph_citations;
    if task.kind == lk_queue::TaskKind::SynthesizeConcept {
        let snapshot =
            super::snapshot::ContextSnapshot::load(root, read, &task.task_id, &task.cache_hash)?;
        prepared = prepared.with_snapshot(snapshot)?;
    }
    Ok(prepared)
}

pub(super) fn audit(root: &Path, config: &Config, path: &str) -> miette::Result<Prepared> {
    audit_controlled(root, config, path, &lk_vault::ReadControl::default())
}

pub(super) fn audit_controlled(
    root: &Path,
    config: &Config,
    path: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let candidate = load_audit_candidate_controlled(root, config, path, read)?;
    audit_candidate_controlled(root, config, &candidate, read)
}

/// Digest of a concept's current graph citations: the set a synthesis request for it must
/// answer (`lk_core::concept::citation_digest`, as backlinks records it).
pub(in crate::commands) fn graph_citation_digest(
    root: &Path,
    config: &Config,
    concept: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<String> {
    let candidate = load_synthesis_input_controlled(root, config, concept, read)?;
    Ok(lk_core::concept::citation_digest(&candidate.evidence))
}

/// A failure to read a subject's inputs: what a writer changed or removed beneath the read is
/// that subject's drift.
pub(super) fn subject_error(error: lk_graph::GraphError) -> miette::Report {
    let error = crate::commands::typed_error(error);
    if crate::commands::drift::is_input_drift(&error) {
        miette::Report::new(SourceChanged::new(error.to_string()))
    } else {
        error
    }
}

fn load_synthesis_input_controlled(
    root: &Path,
    config: &Config,
    concept: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<lk_graph::audit::AuditCandidate> {
    let pages = lk_graph::scan::scan_vault_controlled(root, config.graph.scope.follow_links, read)
        .map_err(subject_error)?;
    let mut inputs = lk_graph::audit::load_synthesis_inputs_controlled(
        root,
        &config.vault.dirs,
        &pages,
        &[concept.to_owned()],
        read,
    )
    .map_err(subject_error)?;
    if let Some(reason) = inputs.unavailable.remove(concept) {
        return Err(miette::Report::new(super::super::queue::SynthesisHeld {
            concept: concept.to_owned(),
            reason,
        }));
    }
    inputs
        .candidates
        .pop()
        .ok_or_else(|| miette::miette!("synthesis concept not found: {concept}"))
}

fn load_audit_candidate_controlled(
    root: &Path,
    config: &Config,
    path: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<lk_graph::audit::AuditCandidate> {
    let pages = lk_graph::scan::scan_vault_controlled(root, config.graph.scope.follow_links, read)
        .map_err(subject_error)?;
    audit_candidates_controlled(root, config, &pages, &[path.to_owned()], read)?
        .into_iter()
        .next()
        .ok_or_else(|| miette::miette!("audit subject not found: {path}"))
}

fn audit_candidates_controlled(
    root: &Path,
    config: &Config,
    pages: &[lk_graph::scan::ScannedPage],
    paths: &[String],
    read: &lk_vault::ReadControl,
) -> miette::Result<Vec<lk_graph::audit::AuditCandidate>> {
    let plan = lk_graph::audit::plan_selected_controlled(
        root,
        &config.vault.dirs,
        lk_graph::audit::AuditCorpus::from(&config.graph.audit),
        pages,
        paths.len(),
        paths,
        u64::MAX,
        read,
    )
    .map_err(subject_error)?;
    Ok(plan.candidates)
}

/// What the subjects of Works loaded together derive from the whole vault: their citations,
/// links, scoped reviews and discovery. One pass over the vault derives them for every subject
/// it holds; each Work still reads the pages these name and refuses a revision that differs.
#[derive(Default)]
pub(super) struct SubjectInputs {
    syntheses: BTreeMap<String, lk_graph::audit::AuditCandidate>,
    audits: BTreeMap<String, lk_graph::audit::AuditCandidate>,
}

#[cfg(any(unix, test))]
impl SubjectInputs {
    /// The inputs of the syntheses and audits among `contexts`. A subject it leaves out is
    /// derived by its own Work: a lone one, a synthesis that is held, and every subject when one
    /// of them fails the shared derivation, so each Work reports its own failure and a peer's
    /// never becomes its own.
    pub(super) fn load<'a>(
        root: &Path,
        config: &Config,
        contexts: impl Iterator<Item = &'a Value>,
        read: &lk_vault::ReadControl,
    ) -> miette::Result<Self> {
        let synthesis = json!(lk_queue::TaskKind::SynthesizeConcept);
        let mut syntheses = BTreeSet::new();
        let mut audits = BTreeSet::new();
        for context in contexts {
            match context_subject(context) {
                Ok(Subject::Queue { target, .. })
                    if context["purpose"]["task_kind"] == synthesis =>
                {
                    syntheses.insert(target);
                }
                Ok(Subject::Audit { path, .. }) => {
                    audits.insert(path);
                }
                Ok(Subject::Queue { .. }) | Err(_) => {}
            }
        }
        if syntheses.len() + audits.len() < 2 {
            return Ok(Self::default());
        }
        let derived = Self::derive(
            root,
            config,
            &syntheses.into_iter().collect::<Vec<_>>(),
            &audits.into_iter().collect::<Vec<_>>(),
            read,
        );
        read.check().into_diagnostic()?;
        Ok(derived.unwrap_or_default())
    }

    fn derive(
        root: &Path,
        config: &Config,
        syntheses: &[String],
        audits: &[String],
        read: &lk_vault::ReadControl,
    ) -> miette::Result<Self> {
        let by_path = |candidates: Vec<lk_graph::audit::AuditCandidate>| {
            candidates
                .into_iter()
                .map(|candidate| (candidate.path.clone(), candidate))
                .collect()
        };
        let pages =
            lk_graph::scan::scan_vault_controlled(root, config.graph.scope.follow_links, read)
                .map_err(subject_error)?;
        let mut inputs = Self::default();
        if !syntheses.is_empty() {
            inputs.syntheses = by_path(
                lk_graph::audit::load_synthesis_inputs_controlled(
                    root,
                    &config.vault.dirs,
                    &pages,
                    syntheses,
                    read,
                )
                .map_err(subject_error)?
                .candidates,
            );
        }
        if !audits.is_empty() {
            inputs.audits = by_path(audit_candidates_controlled(
                root, config, &pages, audits, read,
            )?);
        }
        Ok(inputs)
    }
}

/// A synthesis reads its citations and direct links in full, and of its discovery matches
/// the ranked roster `lk_graph::audit::SYNTHESIS_CANDIDATES_PER_QUERY` bounds.
fn knowledge_candidate_controlled(
    root: &Path,
    config: &Config,
    candidate: &lk_graph::audit::AuditCandidate,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let mut related = candidate.linked_pages.clone();
    if let Some(discovery) = &candidate.discovery {
        let ranked = discovery.ranked.as_ref().ok_or_else(|| {
            miette::miette!("synthesis discovery was loaded without its ranked roster")
        })?;
        related.extend(
            ranked
                .iter()
                .flat_map(|(_, roster)| roster)
                .map(|matched| matched.citation.clone()),
        );
    }
    related.sort();
    related.dedup();
    capture_audit_scope_controlled(root, config, candidate, &related, None, read)
}

/// Preliminary capture from the controller's selected plan; publication rederives scope.
#[cfg(test)]
pub(super) fn audit_candidate(
    root: &Path,
    config: &Config,
    candidate: &lk_graph::audit::AuditCandidate,
) -> miette::Result<Prepared> {
    audit_candidate_controlled(root, config, candidate, &lk_vault::ReadControl::default())
}

pub(super) fn audit_candidate_controlled(
    root: &Path,
    config: &Config,
    candidate: &lk_graph::audit::AuditCandidate,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let selection = lk_graph::audit::selection::state_reference(candidate)
        .map_err(|error| miette::miette!("{error}"))?;
    let prepared = capture_audit_scope_controlled(
        root,
        config,
        candidate,
        &candidate.related_pages,
        selection,
        read,
    )?;
    #[cfg(unix)]
    let prepared = Prepared {
        audit_review_evidence: super::review::audit_review_evidence(root, config, &prepared)?,
        ..prepared
    };
    Ok(prepared)
}

fn capture_audit_scope_controlled(
    root: &Path,
    config: &Config,
    candidate: &lk_graph::audit::AuditCandidate,
    related: &[Citation],
    selection: Option<lk_graph::audit::selection::StateReference>,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    let path = candidate.path.as_str();
    let mut captured = Capture::new(root, read);
    captured.page(
        path,
        Some(&candidate.file_revision),
        None,
        SemanticAuthority::Subject,
    )?;
    for citation in &candidate.evidence {
        captured.citation(path, citation)?;
    }
    for related in related {
        captured.page(
            &related.path,
            None,
            Some(&related.revision),
            SemanticAuthority::Context,
        )?;
    }
    for review in &candidate.reviews {
        captured.review(review)?;
    }
    let subject = Subject::Audit {
        path: path.to_owned(),
        file_revision: candidate.file_revision.clone(),
        input_revision: candidate.input_revision.clone(),
    };
    let mut context = json!({
        "subject": subject,
        "purpose": {"operation":"audit", "subject_kind":candidate.kind, "path":path, "title":candidate.title, "locale":config.vault.locale,
            "discovery_queries":candidate.discovery.as_ref().map(|discovery| &discovery.queries),
            "review_dependencies":candidate.reviews.iter().map(|review| &review.path).collect::<Vec<_>>()},
        "authority": "The selected page is the audit subject. Concept citations are evidence; a document is its own subject without a self-citation. Related pages are context, not automatically support. Reviews and historical archives are assessments/history, not independent corroboration. Join source-declared scope, time and attribution before judging contradictions; unknown context stays unknown.",
    });
    if let Some(reference) = selection {
        context["purpose"]["audit_selection"] =
            serde_json::to_value(reference).into_diagnostic()?;
    }
    let mut prepared = captured.finish(subject, context, config);
    prepared.audit_reviews = Some(candidate.reviews.clone());
    prepared.audit_context_cards = candidate.context_cards.clone();
    prepared.audit_citations = candidate.evidence.clone();
    prepared.audit_read_pages = candidate
        .read_pages()
        .into_iter()
        .map(str::to_owned)
        .collect();
    prepared.is_assessed = candidate.reason == lk_graph::audit::AuditReason::Current;
    Ok(prepared)
}

#[cfg(test)]
pub(super) fn refresh(
    root: &Path,
    config: &Config,
    config_revision: &str,
    context: &Value,
) -> miette::Result<Prepared> {
    refresh_controlled(
        root,
        config,
        config_revision,
        context,
        &lk_vault::ReadControl::default(),
    )
}

pub(super) fn refresh_controlled(
    root: &Path,
    config: &Config,
    config_revision: &str,
    context: &Value,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    refresh_with_inputs(
        root,
        config,
        config_revision,
        context,
        &SubjectInputs::default(),
        read,
    )
}

fn context_subject(context: &Value) -> miette::Result<Subject> {
    serde_json::from_value(
        context
            .get("subject")
            .cloned()
            .ok_or_else(|| miette::miette!("semantic work has no subject"))?,
    )
    .into_diagnostic()
}

/// `refresh_controlled` reading the subject's derived inputs from `inputs` where they hold it.
pub(super) fn refresh_with_inputs(
    root: &Path,
    config: &Config,
    config_revision: &str,
    context: &Value,
    inputs: &SubjectInputs,
    read: &lk_vault::ReadControl,
) -> miette::Result<Prepared> {
    read.check().into_diagnostic()?;
    let subject = context_subject(context)?;
    let prepared = match &subject {
        Subject::Queue {
            task_id, target, ..
        } => {
            if context["purpose"]["extraction_scope"]["policy"] == "source-proposals-v1" {
                source_task_controlled(root, config, task_id, read)?
            } else if is_screened(context) {
                screened_evidence_controlled(root, config, config_revision, task_id, context, read)?
            } else if context["purpose"]["extraction_scope"]
                .get("selection")
                .is_some()
            {
                return Err(super::publication_rejection(
                    super::RejectionKind::SemanticContextChanged,
                    "this Work was planned under the retired packet selection; replan it from current screening decisions",
                ));
            } else if let Some(discovery) = context["purpose"].get("discovery") {
                let queries: Vec<lk_core::discovery::DiscoveryQuery> =
                    serde_json::from_value(discovery["queries"].clone()).into_diagnostic()?;
                task_with_discovery_controlled(root, config, task_id, &queries, read)?
            } else {
                task_with_audit_controlled(
                    root,
                    config,
                    task_id,
                    inputs.syntheses.get(target),
                    read,
                )?
            }
        }
        Subject::Audit {
            path,
            file_revision,
            input_revision,
        } => {
            let loaded;
            let candidate = match inputs.audits.get(path) {
                Some(candidate) => candidate,
                None => {
                    loaded = load_audit_candidate_controlled(root, config, path, read)?;
                    &loaded
                }
            };
            if candidate.file_revision != *file_revision
                || candidate.input_revision != *input_revision
            {
                return Err(super::publication_rejection(
                    super::RejectionKind::SemanticContextChanged,
                    "audit subject inputs changed; replan and reread its current scope",
                ));
            }
            audit_candidate_controlled(root, config, candidate, read)?
        }
    };
    read.check().into_diagnostic()?;
    prepared.validate_context(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, raw: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, raw).unwrap();
    }

    fn assert_same_prepared(expected: &Prepared, actual: &Prepared) {
        let encoded = |prepared: &Prepared| {
            serde_json::to_vec(&(
                &prepared.subject,
                &prepared.context,
                &prepared.resources,
                prepared
                    .pages
                    .iter()
                    .map(|(path, page)| (path, &page.raw, page.pin == lk_vault::Pin::Retained))
                    .collect::<Vec<_>>(),
            ))
            .unwrap()
        };
        assert_eq!(encoded(expected), encoded(actual));
    }

    #[test]
    fn selected_evidence_reads_and_guards_only_the_source_and_selected_owners() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path, "vault:\n  root: .\n  locale: en\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes:\n    type: manual\n    params: {inbox_dir: inbox}\n    concept_policy: supported-new\n").unwrap();
        let config = Config::load(&config_path).unwrap();
        let target = "wiki/documents/source.md";
        let selected = "wiki/concepts/selected.md";
        let excluded = "wiki/documents/excluded.md";
        let client = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue"));
        let task = client.build_task(
            "ext",
            lk_queue::TaskKind::ExtractConcepts,
            lk_queue::ExtractConceptsRequest {
                concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
                rss_original: None,
                text: "Candidate has directly attributed source support.".into(),
                source_id: "notes".into(),
                source_type: lk_core::config::SourceType::Manual,
                date: jiff::civil::date(2026, 10, 22),
                focus: None,
                locale: lk_core::i18n::Locale::En,
                categories: vec![],
                target: lk_queue::TaskTarget {
                    vault_path: target.into(),
                    kind: lk_queue::TargetKind::DocumentConcepts,
                    anchor: "## Related Concepts".into(),
                },
            },
        );
        write(
            &root,
            target,
            &format!(
                "---\ntype: document\nllm_inputs:\n  concepts: {}\n---\n## Content\nCandidate is source material.\n\n## Related Concepts\n",
                task.cache_hash
            ),
        );
        write(
            &root,
            selected,
            "---\ntype: concept\ntitle: Candidate owner\n---\n## Synthesis\nCandidate has a declared scope.\n",
        );
        let excluded_raw = "---\ntype: document\n---\nCandidate has different context.\n";
        write(&root, excluded, excluded_raw);
        write(
            &root,
            ".lorekeeper/queue/fixture.jsonl",
            &serde_json::to_string(&task).unwrap(),
        );
        let mut review_paths = Vec::new();
        let mut evidence_paths = Vec::new();
        for (name, subject) in [
            ("source", target),
            ("selected", selected),
            ("excluded", excluded),
        ] {
            let evidence = format!("wiki/documents/{name}-evidence.md");
            let raw = "---\ntype: document\n---\nDirect scoped evidence.\n";
            write(&root, &evidence, raw);
            let revision = source_revision(&lk_vault::parse_page(raw).unwrap());
            let review = format!("wiki/explorations/{name}-review.md");
            write(
                &root,
                &review,
                &format!(
                    "---\ntype: exploration\nreview:\n  status: open\n  subjects: [{subject}]\n  evidence: [{{path: {evidence}, revision: {revision}}}]\n---\nA scoped assessment.\n"
                ),
            );
            review_paths.push(review);
            evidence_paths.push(evidence);
        }
        let queries = vec![lk_core::discovery::DiscoveryQuery {
            query: "Candidate".into(),
            phrase: true,
            spacing: false,
        }];
        let has = |prepared: &Prepared, path: &str| {
            prepared
                .resources
                .iter()
                .any(|resource| resource.address == path)
        };
        let source = source_task(&root, &config, &task.task_id).unwrap();
        assert_eq!(
            source.context["purpose"]["extraction_scope"]["policy"],
            "source-proposals-v1"
        );
        for path in [&review_paths[0], &evidence_paths[0]] {
            assert!(has(&source, path));
        }
        for path in [selected, excluded, &review_paths[1], &review_paths[2]] {
            assert!(!has(&source, path));
        }
        let inventory = selection_inventory(&root, &config, &task.task_id, &queries).unwrap();
        assert_same_prepared(&source, &inventory.source);
        assert_eq!(
            inventory
                .capture
                .candidates
                .iter()
                .map(|candidate| candidate.owner.as_str())
                .collect::<Vec<_>>(),
            [selected, excluded],
            "the target is never its own candidate"
        );
        let admit = |owners: &[&str]| {
            let read = lk_vault::ReadControl::default();
            let mut reviews =
                lk_vault::ReviewInventory::load_controlled(&root, &config.vault.dirs, &read)
                    .into_diagnostic()?;
            task_with_selected(
                &root,
                &config,
                &source_task(&root, &config, &task.task_id)?,
                &owners.iter().map(|owner| (*owner).to_owned()).collect(),
                None,
                &mut reviews,
                &read,
            )
        };
        let admitted = admit(&[selected]).unwrap();
        let owner_raw = std::fs::read_to_string(root.join(selected)).unwrap();
        let bookkept = owner_raw.replacen(
            "title: Candidate owner\n",
            "title: Candidate owner\nsource_count: 3\nupdated: 2026-11-21\nllm_inputs:\n  synthesis: \"a\"\n",
            1,
        );
        write(&root, selected, &bookkept);
        let cited = admit(&[selected]).unwrap();
        assert_eq!(
            cited.revision("config").unwrap(),
            admitted.revision("config").unwrap(),
            "a citation or task-state update to a context page leaves the work that read it current"
        );
        assert!(cited.is_reuse_owner(selected, &file_revision(&bookkept)));
        assert!(
            !cited.is_reuse_owner(selected, &file_revision(&owner_raw)),
            "reuse binds the exact file it will write"
        );
        write(
            &root,
            selected,
            &bookkept.replace("declared scope", "narrower scope"),
        );
        assert_ne!(
            admit(&[selected]).unwrap().revision("config").unwrap(),
            admitted.revision("config").unwrap()
        );
        write(
            &root,
            selected,
            &owner_raw.replacen(
                "title: Candidate owner\n",
                "title: Candidate owner\nsource_count: &cited 3\npriority: *cited\n",
                1,
            ),
        );
        let anchored = admit(&[selected]).unwrap();
        let reading = &anchored
            .resources
            .iter()
            .find(|resource| resource.address == selected)
            .unwrap()
            .text;
        let reread = lk_vault::parse_page(reading).unwrap();
        assert_eq!(
            reread.frontmatter.fields["priority"],
            json!(3),
            "a context page that anchors a value on its bookkeeping reads as valid YAML"
        );
        assert!(!reread.frontmatter.fields.contains_key("source_count"));
        write(&root, selected, &owner_raw);

        // Once its Work is planned, an owner's sections whose bodies Lore recorded writing are
        // read from the request's context snapshot, while anything authored is read as it is
        // now. Publication compares the result's context revision with this reading, so a
        // reused owner is published against the scope its admission judged.
        let mut planned = admit(&[selected]).unwrap();
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        super::super::persist_prepared(&session, &config, "config", &mut planned).unwrap();
        drop(session);
        let resynthesized = lk_vault::record_generated_sections(
            &owner_raw.replace("declared scope", "resynthesized scope"),
            &["Synthesis"],
        )
        .unwrap();
        write(&root, selected, &resynthesized);
        assert_eq!(
            admit(&[selected]).unwrap().revision("config").unwrap(),
            planned.revision("config").unwrap(),
            "an owner's resynthesis leaves the extraction's Work as planned"
        );
        for corrected in [
            owner_raw.replace("declared scope", "corrected scope"),
            resynthesized.replace("resynthesized scope", "corrected scope"),
        ] {
            write(&root, selected, &corrected);
            assert_ne!(
                admit(&[selected]).unwrap().revision("config").unwrap(),
                planned.revision("config").unwrap(),
                "an authored correction of an owner's synthesis needs a fresh judgment"
            );
        }
        write(
            &root,
            selected,
            &format!("{owner_raw}\n## Notes\nAn authored correction.\n"),
        );
        assert_ne!(
            admit(&[selected]).unwrap().revision("config").unwrap(),
            planned.revision("config").unwrap(),
            "an authored edit to an owner is read at once"
        );
        write(&root, selected, &owner_raw);
        #[cfg(unix)]
        {
            let roster = |prepared: &Prepared| {
                super::super::generation::Owners::build(&config, prepared)
                    .unwrap()
                    .presentation()
            };
            let owners = roster(&admitted);
            assert_eq!(owners.as_array().unwrap().len(), 1);
            assert_eq!(owners[0]["path"], selected);
            let mut other_authority = admitted.clone();
            other_authority
                .resources
                .iter_mut()
                .find(|resource| resource.address == selected)
                .unwrap()
                .authority = SemanticAuthority::Page;
            assert_eq!(roster(&other_authority), owners);
            let revision = admitted.revision("config").unwrap();
            let mut empty = admitted.clone();
            empty.selected_owners = Some(BTreeSet::new());
            assert_eq!(roster(&empty), json!([]));
            assert_eq!(empty.revision("config").unwrap(), revision);
            let mut extra = admitted.clone();
            extra.resources.push(SemanticResource {
                address: "wiki/concepts/unselected-review-evidence.md".into(),
                revision: "a".repeat(64),
                authority: SemanticAuthority::Context,
                text: "---\ntype: concept\n---\nUnselected review evidence.\n".into(),
            });
            assert_eq!(roster(&extra), owners);
        }
        for path in [
            target,
            selected,
            &review_paths[0],
            &evidence_paths[0],
            &review_paths[1],
            &evidence_paths[1],
        ] {
            assert!(has(&admitted, path) || path == target);
            assert!(admitted.pages.contains_key(Path::new(path)));
        }
        for path in [excluded, &review_paths[2], &evidence_paths[2]] {
            assert!(!has(&admitted, path));
            assert!(
                !admitted.pages.contains_key(Path::new(path)),
                "a candidate that was not selected is bound by its judged card, not its page"
            );
        }
        assert!(admitted.resources.iter().any(|resource| {
            resource.address == selected && resource.authority == SemanticAuthority::Context
        }));
        assert!(has(
            &task_with_discovery(&root, &config, &task.task_id, &queries).unwrap(),
            excluded
        ));

        let revision = admitted.revision("config").unwrap();
        assert!(admitted.context["purpose"].get("discovery").is_none());
        assert_eq!(
            admitted.context["purpose"]["extraction_scope"],
            json!({"policy":"independent-screening-v1","selected":[selected]}),
            "the context names what the Work reads, not the roster it was admitted from"
        );
        let refresh = || {
            refresh_controlled(
                &root,
                &config,
                "config",
                &admitted.context,
                &lk_vault::ReadControl::default(),
            )
        };
        let refreshed = refresh().unwrap();
        assert_same_prepared(&admitted, &refreshed);
        assert!(refreshed.roster.is_none());
        for path in [excluded, &review_paths[2], &evidence_paths[2]] {
            let raw = std::fs::read_to_string(root.join(path)).unwrap();
            write(&root, path, &format!("{raw}\nExternally edited.\n"));
            assert_eq!(
                admit(&[selected]).unwrap().revision("config").unwrap(),
                revision
            );
        }
        write(&root, "wiki/documents/new.md", excluded_raw);
        assert_eq!(
            refresh().unwrap().revision("config").unwrap(),
            revision,
            "unread candidates leave the Work's identity unchanged"
        );
        std::fs::remove_file(root.join("wiki/documents/new.md")).unwrap();
        for path in [selected, &review_paths[1], &evidence_paths[1]] {
            let raw = std::fs::read_to_string(root.join(path)).unwrap();
            // An authored section: the owner's own sections are read through its snapshot.
            write(
                &root,
                path,
                &format!("{raw}\n## Notes\nExternally edited.\n"),
            );
            assert_ne!(
                admit(&[selected]).unwrap().revision("config").unwrap(),
                revision
            );
            assert_ne!(
                refresh()
                    .ok()
                    .map(|current| current.revision("config").unwrap()),
                Some(revision.clone())
            );
            write(&root, path, &raw);
        }
        let mut retired = admitted.context.clone();
        retired["purpose"]["extraction_scope"] =
            json!({"policy":"progressive-evidence-v1","selection":{}});
        assert!(
            refresh_controlled(
                &root,
                &config,
                "config",
                &retired,
                &lk_vault::ReadControl::default(),
            )
            .err()
            .unwrap()
            .to_string()
            .contains("retired packet selection")
        );
        assert_eq!(
            admit(&[selected]).unwrap().revision("config").unwrap(),
            revision
        );
        let missing = admit(&[selected, "wiki/concepts/retired.md"])
            .err()
            .unwrap();
        assert_eq!(
            missing
                .downcast_ref::<crate::commands::queue::application::PublicationRejection>()
                .map(|rejection| rejection.kind),
            Some(super::super::RejectionKind::EvidenceScopeChanged)
        );

        let selected_raw = std::fs::read_to_string(root.join(selected)).unwrap();
        let selected_revision = source_revision(&lk_vault::parse_page(&selected_raw).unwrap());
        write(
            &root,
            &review_paths[0],
            &format!(
                "---\ntype: exploration\nreview:\n  status: open\n  subjects: [{target}, {selected}]\n  evidence: [{{path: {selected}, revision: {selected_revision}}}]\n---\nA shared source assessment.\n"
            ),
        );
        let invalid_review = std::fs::read_to_string(root.join(&review_paths[1])).unwrap();
        write(
            &root,
            &review_paths[1],
            &invalid_review.replace("status: open", "status: unresolved"),
        );
        let archive = lk_vault::archive_evidence(&root, &[selected.into()]).unwrap();
        write(
            &root,
            selected,
            &format!("{selected_raw}\nChanged evidence.\n"),
        );
        let shared = selection_inventory(&root, &config, &task.task_id, &queries).unwrap();
        assert_same_prepared(
            &source_task(&root, &config, &task.task_id).unwrap(),
            &shared.source,
        );
        let card = &shared
            .capture
            .candidates
            .iter()
            .find(|candidate| candidate.owner == selected)
            .unwrap()
            .card;
        assert_eq!(card.reviews.invalid, 1);
        assert_eq!(card.reviews.needs_reassessment, 1);
        let archived = lk_vault::evidence_archive_path(&archive.citations[0].revision).unwrap();
        assert!(shared.source.resources.iter().any(|resource| {
            resource.address == lk_core::vault_path::address(&archived)
                && resource.authority == SemanticAuthority::Archive
        }));
        let archive_raw = std::fs::read_to_string(root.join(&archived)).unwrap();
        std::fs::write(root.join(&archived), format!("{archive_raw}\nRewritten.\n")).unwrap();
        let mut guarded = lk_vault::MutationPlan::default();
        shared.source.guard_pages(&mut guarded);
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        assert!(
            matches!(
                session.apply(guarded),
                Err(lk_vault::VaultError::RetainedCaptureChanged(path)) if path == archived
            ),
            "a rewritten archive is an integrity failure at publication, never a conflict"
        );
        let mut queued = lk_vault::MutationPlan::default();
        super::super::QueuePublicationGuard {
            work: lk_vault::MutationPlan::default(),
            pages: shared.source.pages.clone(),
            owned_pages: BTreeSet::new(),
            bounded: false,
            reviews: Default::default(),
        }
        .append_to(&mut queued, &BTreeMap::new())
        .unwrap();
        assert!(
            matches!(
                session.apply(queued),
                Err(lk_vault::VaultError::RetainedCaptureChanged(path)) if path == archived
            ),
            "queue publication guards the archive it captured as retained too"
        );
        drop(session);
        std::fs::write(root.join(&archived), archive_raw).unwrap();
        assert!(
            admit(&[selected])
                .unwrap()
                .resources
                .iter()
                .any(|resource| {
                    resource.address == selected && resource.authority == SemanticAuthority::Page
                }),
            "a selected owner that is also mandatory source evidence keeps its page authority"
        );
        let empty = selection_inventory(&root, &config, &task.task_id, &[]).unwrap();
        assert!(empty.capture.candidates.is_empty());
        assert_same_prepared(&shared.source, &empty.source);
    }

    #[test]
    fn audit_result_dependencies_are_validated_before_semantic_review_holds() {
        let path = "wiki/documents/subject.md";
        let review = "wiki/explorations/review.md";
        let prepared = Prepared {
            read: lk_vault::ReadControl::default(),
            reading: ContextReading::Semantic,
            semantic_config_revision: None,
            subject: Subject::Audit {
                path: path.into(),
                file_revision: "file".into(),
                input_revision: "input".into(),
            },
            context: json!({"purpose":{"review_dependencies":[review]}}),
            resources: Vec::new(),
            pages: BTreeMap::new(),
            strict_reads: BTreeSet::new(),
            absent: BTreeSet::new(),
            snapshot: None,
            roster: None,
            graph_citations: None,
            audit_context_cards: Vec::new(),
            audit_citations: Vec::new(),
            audit_review_evidence: Vec::new(),
            audit_read_pages: BTreeSet::new(),
            dirs: Default::default(),
            is_assessed: false,
            audit_reviews: Some(vec![lk_graph::audit::AuditReviewDependency {
                path: review.into(),
                owner: Some(review.into()),
                file_revision: None,
                source_revision: None,
                state: lk_graph::audit::AuditReviewState::NeedsReassessment,
                errors: Vec::new(),
                evidence: Vec::new(),
                unedited_publisher: None,
            }]),
            selected_owners: None,
        };
        let mut result = json!({"assessments":[{
            "path":path, "file_revision":"file", "input_revision":"input",
            "disposition":"reviewed", "reason":"Captured scoped assessment.", "reviews":[]
        }]});
        let error = prepared
            .validate_audit_result(Path::new(""), &result)
            .err()
            .unwrap();
        assert!(error.downcast_ref::<lk_graph::GraphError>().is_none());
        assert!(
            error
                .to_string()
                .contains("must list all exact current scoped review dependencies")
        );
        result["assessments"][0]["reviews"] = json!([review]);
        let error = prepared
            .validate_audit_result(Path::new(""), &result)
            .err()
            .unwrap();
        assert!(matches!(
            error.downcast_ref::<lk_graph::GraphError>(),
            Some(lk_graph::GraphError::AuditAssessment(
                lk_graph::audit::AuditAssessmentError::ReviewNotCurrent {
                    state: lk_graph::audit::AuditReviewState::NeedsReassessment,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn selected_audit_capture_matches_live_input_and_refuses_dependency_drift() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let documents = root.join("wiki/documents");
        std::fs::create_dir_all(&documents).unwrap();
        std::fs::write(
            documents.join("a.md"),
            "---\ntype: document\ntitle: A\n---\nSubject. [Context](b.md)\n",
        )
        .unwrap();
        std::fs::write(
            documents.join("b.md"),
            "---\ntype: document\ntitle: B\n---\nContext.\n",
        )
        .unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(
            &config_path,
            "vault:\n  root: .\nidentity:\n  name: Test\n  email: test@example.com\nsources:\n  notes:\n    type: manual\n    enabled: false\n    params: {inbox_dir: inbox}\n",
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let plan = lk_graph::audit::plan_selected(
            &root,
            &config.vault.dirs,
            lk_graph::audit::AuditCorpus::from(&config.graph.audit),
            &pages,
            1,
            &["wiki/documents/a.md".into()],
            u64::MAX,
        )
        .unwrap();
        let candidate = &plan.candidates[0];
        let live = audit(&root, &config, &candidate.path).unwrap();
        let selected = audit_candidate(&root, &config, candidate).unwrap();
        assert_eq!(live.subject, selected.subject);
        assert_eq!(live.context, selected.context);
        assert_eq!(live.resources, selected.resources);
        assert_eq!(live.pages, selected.pages);
        std::fs::write(documents.join("unrelated.md"), "---\ninvalid: [\n---\n").unwrap();
        assert!(audit_candidate(&root, &config, candidate).is_ok());
        std::fs::write(
            documents.join("b.md"),
            "---\ntype: document\ntitle: B\n---\nChanged context.\n",
        )
        .unwrap();
        assert!(audit_candidate(&root, &config, candidate).is_err());
    }

    fn synthesis_batch_fixture() -> (
        tempfile::TempDir,
        Config,
        Vec<lk_queue::QueueTask>,
        Vec<lk_graph::audit::AuditCandidate>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path, "vault:\n  root: .\n  locale: en\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes:\n    type: manual\n    enabled: false\n    params: {inbox_dir: inbox}\n").unwrap();
        let config = Config::load(&config_path).unwrap();
        let source = "daily/source.md";
        let raw = "---\ntype: daily\ntitle: Source\n---\n## Summary\nOne scoped source statement.\n\n## Related Concepts\n[A](../wiki/concepts/a.md) and [B](../wiki/concepts/b.md).\n";
        write(&root, source, raw);
        write(
            &root,
            "wiki/concepts/context.md",
            "---\ntype: concept\ntitle: Context\n---\n## Synthesis\nContext with a distinct authority.\n",
        );
        let citation =
            lk_core::concept::Citation::new(Path::new(source), &lk_vault::parse_page(raw).unwrap());
        let digest = lk_core::concept::citation_digest(std::slice::from_ref(&citation));
        let client = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue"));
        let mut tasks = Vec::new();
        for name in ["a", "b"] {
            let path = format!("wiki/concepts/{name}.md");
            write(
                &root,
                &path,
                &format!(
                    "---\ntype: concept\ntitle: {name}\nsource_count: 1\nllm_inputs: {{synthesis: {digest}}}\n---\n## Synthesis\nAn earlier scoped statement.\n\n## Sources\n\n## Related Concepts\n[Context](context.md)\n"
                ),
            );
            tasks.push(client.build_task(
                &digest,
                lk_queue::TaskKind::SynthesizeConcept,
                lk_queue::ConceptSynthesisRequest {
                    citations: vec![citation.clone()],
                    locale: lk_core::i18n::Locale::En,
                    related_anchor: Some("## Related Concepts".into()),
                    target: lk_queue::TaskTarget {
                        vault_path: path,
                        kind: lk_queue::TargetKind::ConceptSynthesis,
                        anchor: "## Synthesis".into(),
                    },
                },
            ));
        }
        write(
            &root,
            ".lorekeeper/queue/tasks.jsonl",
            &tasks
                .iter()
                .map(|task| serde_json::to_string(task).unwrap() + "\n")
                .collect::<String>(),
        );
        write(
            &root,
            "wiki/explorations/review.md",
            &format!(
                "---\ntype: exploration\ntitle: Shared assessment\nreview:\n  status: open\n  subjects: [wiki/concepts/a.md, wiki/concepts/b.md]\n  evidence: [{{path: {source}, revision: {}}}]\n---\n## Question\nDoes the source support these conditions?\n",
                citation.revision
            ),
        );
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let candidates = lk_graph::audit::load_synthesis_inputs_controlled(
            &root,
            &config.vault.dirs,
            &pages,
            &tasks
                .iter()
                .map(|task| task.target.vault_path.clone())
                .collect::<Vec<_>>(),
            &lk_vault::ReadControl::default(),
        )
        .unwrap()
        .candidates;
        (directory, config, tasks, candidates)
    }

    #[cfg(unix)]
    #[test]
    fn an_audit_review_rests_only_on_the_source_pages_its_concept_subject_read() {
        let (directory, config, _, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        write(
            &root,
            "daily/zeta.md",
            "---\ntype: daily\ntitle: Zeta\n---\n## Summary\nAnother scoped statement.\n\n## Related Concepts\n[A](../wiki/concepts/a.md).\n",
        );
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let plan = lk_graph::audit::plan_selected(
            &root,
            &config.vault.dirs,
            lk_graph::audit::AuditCorpus::from(&config.graph.audit),
            &pages,
            1,
            &["wiki/concepts/a.md".into()],
            u64::MAX,
        )
        .unwrap();
        let prepared = audit_candidate(&root, &config, &plan.candidates[0]).unwrap();
        let read = prepared
            .resources
            .iter()
            .map(|resource| resource.address.as_str())
            .collect::<BTreeSet<_>>();
        for address in [
            "wiki/concepts/a.md",
            "wiki/concepts/context.md",
            "wiki/explorations/review.md",
        ] {
            assert!(read.contains(address), "{address} is read: {read:?}");
        }
        let citable = prepared
            .audit_review_evidence
            .iter()
            .map(|index| prepared.resources[*index].address.as_str())
            .collect::<Vec<_>>();
        assert_eq!(citable, ["daily/source.md", "daily/zeta.md"]);
    }

    #[test]
    fn batched_synthesis_capture_matches_standalone_scope_and_rejects_wrong_audit_subjects() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let (directory, config, tasks, candidates) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        assert_eq!(candidates.len(), 2);
        for (task, candidate) in tasks.iter().zip(&candidates) {
            assert_eq!(candidate.path, task.target.vault_path);
            assert_eq!(candidate.evidence.len(), 1);
            assert_eq!(candidate.evidence[0].path, "daily/source.md");
            assert_eq!(candidate.reviews.len(), 1);
            let standalone = task_with_audit(&root, &config, &task.task_id, None).unwrap();
            let batched = task_with_audit(&root, &config, &task.task_id, Some(candidate)).unwrap();
            assert_same_prepared(&standalone, &batched);
            let cancelled = Arc::new(AtomicBool::new(false));
            let read = lk_vault::ReadControl::new(cancelled.clone());
            let controlled =
                task_with_audit_controlled(&root, &config, &task.task_id, Some(candidate), &read)
                    .unwrap();
            assert_same_prepared(&batched, &controlled);
            assert_eq!(
                batched.revision("config-revision").unwrap(),
                controlled.revision("config-revision").unwrap()
            );
            cancelled.store(true, Ordering::Relaxed);
            assert!(controlled.clone().read_control().is_cancelled());
            assert!(task_controlled(&root, &config, &task.task_id, &read).is_err());
            assert!(section_task_controlled(&root, &config, &task.task_id, &read).is_err());
            assert!(source_task_controlled(&root, &config, &task.task_id, &read).is_err());
            assert!(audit_candidate_controlled(&root, &config, candidate, &read).is_err());
            assert!(
                refresh_controlled(
                    &root,
                    &config,
                    "config-revision",
                    &controlled.context,
                    &read
                )
                .is_err()
            );
            assert_eq!(
                standalone.revision("config-revision").unwrap(),
                batched.revision("config-revision").unwrap()
            );
            assert!(batched.resources.iter().any(|resource| {
                resource.address == "wiki/concepts/context.md"
                    && resource.authority == SemanticAuthority::Context
            }));
            #[cfg(unix)]
            assert_eq!(
                super::super::generation::Owners::build(&config, &batched)
                    .unwrap()
                    .presentation(),
                json!([])
            );
        }
        assert!(task_with_audit(&root, &config, &tasks[0].task_id, Some(&candidates[1])).is_err());
        let mut wrong_kind = candidates[0].clone();
        wrong_kind.kind = lk_graph::audit::AuditSubjectKind::Document;
        assert!(task_with_audit(&root, &config, &tasks[0].task_id, Some(&wrong_kind)).is_err());
    }

    #[test]
    fn batched_synthesis_capture_refuses_drift_and_posthost_refresh_rederives_membership() {
        let (directory, config, tasks, candidates) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let task = &tasks[0];
        let candidate = &candidates[0];
        let prepared = task_with_audit(&root, &config, &task.task_id, Some(candidate)).unwrap();
        assert_same_prepared(
            &prepared,
            &refresh(&root, &config, "config-revision", &prepared.context).unwrap(),
        );
        let assert_invalidated = || {
            if let Ok(current) = refresh(&root, &config, "config-revision", &prepared.context) {
                assert_ne!(
                    current.revision("config-revision").unwrap(),
                    prepared.revision("config-revision").unwrap(),
                    "fresh capture must invalidate the stored work input"
                );
            }
        };
        for path in [
            task.target.vault_path.as_str(),
            "daily/source.md",
            "wiki/concepts/context.md",
            "wiki/explorations/review.md",
        ] {
            let before = std::fs::read_to_string(root.join(path)).unwrap();
            write(&root, path, &format!("{before}\nChanged interpretation.\n"));
            assert!(
                task_with_audit(&root, &config, &task.task_id, Some(candidate)).is_err(),
                "old batch must refuse changed {path}"
            );
            assert_invalidated();
            write(&root, path, &before);
        }
        write(
            &root,
            "daily/added.md",
            "---\ntype: daily\ntitle: Added evidence\n---\nAnother scoped source. [A](../wiki/concepts/a.md)\n",
        );
        assert_invalidated();
        std::fs::remove_file(root.join("daily/added.md")).unwrap();
        write(
            &root,
            "wiki/explorations/added.md",
            &format!(
                "---\ntype: exploration\ntitle: Newly scoped review\nreview:\n  status: open\n  subjects: [wiki/concepts/a.md]\n  evidence: [{{path: daily/source.md, revision: {}}}]\n---\n## Question\nA separate assessment.\n",
                candidate.evidence[0].revision
            ),
        );
        assert_invalidated();
        std::fs::remove_file(root.join("wiki/explorations/added.md")).unwrap();
        assert_same_prepared(
            &prepared,
            &refresh(&root, &config, "config-revision", &prepared.context).unwrap(),
        );
    }
    #[test]
    fn a_removed_review_is_not_read_while_an_unreadable_one_refuses() {
        let directory = tempfile::tempdir().unwrap();
        let read = lk_vault::ReadControl::default();
        let mut captured = Capture::new(directory.path(), &read);
        let dependency = |state| lk_graph::audit::AuditReviewDependency {
            path: "wiki/explorations/gone.md".into(),
            owner: None,
            file_revision: None,
            source_revision: None,
            state,
            errors: Vec::new(),
            evidence: Vec::new(),
            unedited_publisher: None,
        };
        captured
            .review(&dependency(lk_graph::audit::AuditReviewState::Missing))
            .unwrap();
        assert!(captured.pages.is_empty());
        assert_eq!(
            captured.absent,
            BTreeSet::from([PathBuf::from("wiki/explorations/gone.md")]),
            "its absence is guarded"
        );
        assert!(
            captured
                .review(&dependency(lk_graph::audit::AuditReviewState::Invalid))
                .is_err()
        );
    }

    #[test]
    fn a_planned_resource_is_read_alone_and_served_only_as_planned() {
        let (directory, config, tasks, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let context = "wiki/concepts/context.md";
        let mut prepared = task_with_audit(&root, &config, &tasks[0].task_id, None).unwrap();
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        let work =
            super::super::persist_prepared(&session, &config, "config", &mut prepared).unwrap();
        drop(session);
        let read = lk_vault::ReadControl::default();
        let load = |index| load_planned_controlled(&root, &work, index, &read);
        let planned = work
            .plan
            .resources
            .iter()
            .map(|guard| {
                prepared
                    .resources
                    .iter()
                    .find(|resource| resource.address == guard.address)
                    .unwrap()
                    .text
                    .clone()
            })
            .collect::<Vec<_>>();
        for (index, text) in planned.iter().enumerate() {
            assert_eq!(&load(index).unwrap().text, text);
        }
        let index = work
            .plan
            .resources
            .iter()
            .position(|guard| guard.address == context)
            .unwrap();

        // A neighbor's resynthesis is read through the request's context snapshot.
        let original = std::fs::read_to_string(root.join(context)).unwrap();
        let resynthesized = lk_vault::record_generated_sections(
            &lk_vault::replace_section(
                &original,
                "Synthesis",
                "Context with a distinct authority.\nA resynthesized neighbor body.",
            ),
            &["Synthesis"],
        )
        .unwrap();
        write(&root, context, &resynthesized);
        assert_eq!(load(index).unwrap().text, planned[index]);

        // An authored change to that page refuses it alone; the other resources still read.
        write(
            &root,
            context,
            &format!("{resynthesized}\n## Notes\nThe limit is 9.\n"),
        );
        let refused = load(index).unwrap_err();
        assert!(
            crate::commands::queue::application::is_semantic_context_changed(&refused),
            "{refused}"
        );
        for (other, text) in planned
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
        {
            assert_eq!(&load(other).unwrap().text, text);
        }
    }

    #[test]
    fn an_rss_citation_keeps_the_manifests_proving_its_binding_as_retained_guards() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path, "vault:\n  root: .\n  locale: en\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes:\n    type: manual\n    enabled: false\n    params: {inbox_dir: inbox}\n").unwrap();
        let config = Config::load(&config_path).unwrap();
        let event: lk_core::event::Event = serde_json::from_value(json!({
            "id":"rss:2026-10-18:0000000000000001","source_id":"rss","source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z","date":"2026-10-18","title":"Title","body":"Original evidence.",
            "url":"https://example.com","author":null,"labels":[],"category":null,
            "performance_category":null,"is_self":false,"is_personal":false,"metadata":{}
        }))
        .unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        drop(session);
        let (origin, concept) = ("daily/rss.md", "wiki/concepts/topic.md");
        let selected = &capture.manifest.events[0];
        let bindings = json!([{"schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept":concept,"manifest":reference,
            "events":[{"event_id":selected.event_id,"revision":selected.revision}]}]);
        let raw = format!(
            "---\ntype: daily\nsource: rss\ncreated: 2026-10-18\nsource_record: {{rss_original: {}}}\nconcept_evidence: {bindings}\n---\n## Related Concepts\n- [Topic](../wiki/concepts/topic.md)\n",
            serde_json::to_string(&reference).unwrap()
        );
        write(&root, origin, &raw);
        let citation = lk_vault::rss_concept_citations(&root, Path::new(origin), &raw).unwrap()
            [concept][0]
            .clone();
        let digest = lk_core::concept::citation_digest(std::slice::from_ref(&citation));
        write(
            &root,
            concept,
            &format!(
                "---\ntype: concept\ntitle: Topic\nsource_count: 1\nllm_inputs: {{synthesis: {digest}}}\n---\n## Synthesis\nAn earlier scoped statement.\n\n## Related Concepts\n"
            ),
        );
        let request = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            &digest,
            lk_queue::TaskKind::SynthesizeConcept,
            lk_queue::ConceptSynthesisRequest {
                citations: vec![citation],
                locale: lk_core::i18n::Locale::En,
                related_anchor: Some("## Related Concepts".into()),
                target: lk_queue::TaskTarget {
                    vault_path: concept.into(),
                    kind: lk_queue::TargetKind::ConceptSynthesis,
                    anchor: "## Synthesis".into(),
                },
            },
        );
        write(
            &root,
            ".lorekeeper/queue/tasks.jsonl",
            &(serde_json::to_string(&request).unwrap() + "\n"),
        );

        let prepared = task(&root, &config, &request.task_id).unwrap();
        let manifest = PathBuf::from(&reference.manifest_path);
        assert_eq!(
            prepared.pages.get(&manifest).map(|page| page.pin),
            Some(lk_vault::Pin::Retained),
            "the manifest that proved the binding is a retained read"
        );
        assert!(
            prepared
                .resources
                .iter()
                .all(|resource| resource.address != reference.manifest_path),
            "a manifest is read for its proof, never presented as evidence"
        );
        let mut plan = lk_vault::MutationPlan::default();
        prepared.guard_pages(&mut plan);
        let stored = std::fs::read_to_string(root.join(&manifest)).unwrap();
        std::fs::write(root.join(&manifest), format!("{stored}\n")).unwrap();
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        assert!(matches!(
            session.apply(plan),
            Err(lk_vault::VaultError::RetainedCaptureChanged(path)) if path == manifest
        ));
    }

    #[test]
    fn a_synthesis_request_reads_context_from_its_snapshot_and_everything_else_current() {
        let (directory, config, tasks, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let (context, source, revision) = ("wiki/concepts/context.md", "daily/source.md", "config");
        let persist = |task: &lk_queue::QueueTask| {
            let mut prepared = task_with_audit(&root, &config, &task.task_id, None).unwrap();
            let session = lk_vault::MutationSession::acquire(&root).unwrap();
            super::super::persist_prepared(&session, &config, revision, &mut prepared).unwrap()
        };
        let resumed =
            |task: &lk_queue::QueueTask| -> miette::Result<(super::super::Work, Prepared)> {
                let mut prepared = task_with_audit(&root, &config, &task.task_id, None)?;
                let work = super::super::expected(&root, &mut prepared, &config, revision)?;
                Ok((work, prepared))
            };
        let work = persist(&tasks[0]);
        let original = std::fs::read_to_string(root.join(context)).unwrap();
        let resynthesized = lk_vault::record_generated_sections(
            &lk_vault::replace_section(
                &original,
                "Synthesis",
                "Context with a distinct authority.\nA resynthesized neighbor body.",
            ),
            &["Synthesis"],
        )
        .unwrap();
        write(&root, context, &resynthesized);

        let (continued, prepared) = resumed(&tasks[0]).unwrap();
        assert_eq!(
            continued, work,
            "a neighbor's resynthesis keeps the request's Work"
        );
        assert_eq!(
            prepared.captured_page(context),
            Some(resynthesized.as_str()),
            "publication still guards the live page"
        );
        write(
            &root,
            context,
            &format!("{resynthesized}\n## Notes\nThe limit is 9.\n"),
        );
        let (read_now, prepared) = resumed(&tasks[0]).unwrap();
        assert_ne!(
            read_now, work,
            "an authored correction is read as it is now"
        );
        assert!(prepared.resources.iter().any(|resource| {
            resource.address == context
                && resource.text.contains("The limit is 9.")
                && !resource.text.contains("A resynthesized neighbor body.")
        }));
        write(&root, context, &resynthesized);
        let (unsnapshotted, _) = resumed(&tasks[1]).unwrap();
        assert!(
            !unsnapshotted.is_planned(&root).unwrap(),
            "a request without a snapshot reads the page as it is now"
        );

        let cited = std::fs::read_to_string(root.join(source)).unwrap();
        write(
            &root,
            source,
            &format!("{cited}\nA changed source claim.\n"),
        );
        assert!(
            !resumed(&tasks[0]).is_ok_and(|(current, _)| current == work),
            "a changed citation is a current read"
        );
        write(&root, source, &cited);
        assert_eq!(resumed(&tasks[0]).unwrap().0, work);

        let citation = lk_core::concept::Citation::new(
            Path::new(context),
            &lk_vault::parse_page(&resynthesized).unwrap(),
        );
        write(
            &root,
            "wiki/explorations/neighbor.md",
            &format!(
                "---\ntype: exploration\ntitle: Neighbor assessment\nreview:\n  status: open\n  subjects: [wiki/concepts/a.md]\n  evidence: [{{path: {context}, revision: {}}}]\n---\n## Question\nDoes the neighbor hold?\n",
                citation.revision
            ),
        );
        let (strict, prepared) = resumed(&tasks[0]).unwrap();
        assert_ne!(
            strict, work,
            "review evidence is a current read even where it is context"
        );
        assert!(prepared.resources.iter().any(|resource| {
            resource.address == context && resource.text.contains("A resynthesized neighbor body.")
        }));
        std::fs::remove_file(root.join("wiki/explorations/neighbor.md")).unwrap();

        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        let pending = |task: &lk_queue::QueueTask| {
            BTreeSet::from([(task.task_id.clone(), task.cache_hash.clone())])
        };
        let mut plan = lk_vault::MutationPlan::default();
        let kept =
            super::super::snapshot::plan_prune(&root, &pending(&tasks[0]), &mut plan).unwrap();
        assert_eq!(kept, 0);
        let removed =
            super::super::snapshot::plan_prune(&root, &pending(&tasks[1]), &mut plan).unwrap();
        assert_eq!(removed, 1);
        session.apply(plan).unwrap();
        drop(session);
        assert!(
            !resumed(&tasks[0]).unwrap().0.is_planned(&root).unwrap(),
            "without its snapshot the request reads the neighbor as it is now"
        );
    }

    #[test]
    fn a_page_edited_or_removed_after_its_audit_candidate_was_derived_is_typed_source_drift() {
        let (directory, config, _, candidates) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let candidate = &candidates[0];
        let capture = || {
            audit_candidate_controlled(&root, &config, candidate, &lk_vault::ReadControl::default())
        };
        let raw = std::fs::read_to_string(root.join(&candidate.path)).unwrap();
        write(
            &root,
            &candidate.path,
            &format!("{raw}\nAn authored addition.\n"),
        );
        let Err(error) = capture() else {
            panic!("an edited subject captures nothing current");
        };
        assert!(error.downcast_ref::<SourceChanged>().is_some(), "{error}");
        std::fs::write(root.join(&candidate.path), [0xff, 0xfe]).unwrap();
        let Err(error) = capture() else {
            panic!("an unreadable subject captures nothing");
        };
        assert!(
            error.downcast_ref::<SourceChanged>().is_none(),
            "a page that is present but unreadable is a fault, not drift: {error}"
        );
        std::fs::remove_file(root.join(&candidate.path)).unwrap();
        let Err(error) = capture() else {
            panic!("a removed subject captures nothing current");
        };
        assert!(error.downcast_ref::<SourceChanged>().is_some(), "{error}");
        let read = lk_vault::ReadControl::default();
        let Err(error) = Capture::new(&root, &read).page(
            &candidate.path,
            Some(&candidate.file_revision),
            None,
            SemanticAuthority::Archive,
        ) else {
            panic!("a removed archive captures nothing");
        };
        assert!(
            error.downcast_ref::<SourceChanged>().is_none(),
            "a retained capture that disappears is lost evidence, not drift: {error}"
        );
        write(&root, &candidate.path, &raw);
        let stale = "0".repeat(candidate.file_revision.len());
        for authority in [
            SemanticAuthority::Subject,
            SemanticAuthority::Context,
            SemanticAuthority::RetainedInput,
            SemanticAuthority::Page,
            SemanticAuthority::RssEvent,
            SemanticAuthority::Review,
            SemanticAuthority::Archive,
        ] {
            let Err(error) =
                Capture::new(&root, &read).page(&candidate.path, Some(&stale), None, authority)
            else {
                panic!("bytes other than the pinned ones capture nothing");
            };
            assert_eq!(
                error.downcast_ref::<SourceChanged>().is_some(),
                authority.is_editable(),
                "{authority:?}: only an editable page that changed is drift: {error}"
            );
        }
    }

    #[test]
    fn a_removed_page_earlier_evidence_placed_is_drift_and_an_unexpected_one_is_not() {
        let (directory, _, _, candidates) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let path = &candidates[0].path;
        std::fs::remove_file(root.join(path)).unwrap();
        let read = lk_vault::ReadControl::default();
        let Err(error) = Capture::new(&root, &read).present_page(path, SemanticAuthority::Context)
        else {
            panic!("a removed page captures nothing");
        };
        assert!(error.downcast_ref::<SourceChanged>().is_some(), "{error}");
        let Err(error) =
            Capture::new(&root, &read).page(path, None, None, SemanticAuthority::Context)
        else {
            panic!("a removed page captures nothing");
        };
        assert!(
            error.downcast_ref::<SourceChanged>().is_none(),
            "a read nothing placed keeps its error: {error}"
        );
    }

    #[test]
    fn a_scoped_reviews_missing_evidence_is_captured_as_absent() {
        let (directory, _, _, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let review = "wiki/explorations/review.md";
        let raw = "---\ntype: exploration\ntitle: Review\n---\nAn open question.\n";
        write(&root, review, raw);
        let dependency = lk_graph::audit::AuditReviewDependency {
            path: review.into(),
            owner: Some(review.into()),
            file_revision: Some(file_revision(raw)),
            source_revision: None,
            state: lk_graph::audit::AuditReviewState::Open,
            errors: vec![],
            evidence: vec![lk_graph::audit::AuditReviewEvidence {
                recorded: Citation {
                    path: "wiki/documents/gone.md".into(),
                    revision: "0".repeat(64),
                    rss_event: None,
                },
                current: None,
                archived: None,
            }],
            unedited_publisher: None,
        };
        let read = lk_vault::ReadControl::default();
        let mut capture = Capture::new(&root, &read);
        capture.review(&dependency).unwrap();
        assert!(
            capture.absent.contains(Path::new("wiki/documents/gone.md")),
            "evidence a review cites that is gone must stay gone until publication"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_candidate_edited_before_the_processing_check_is_typed_source_drift() {
        let (directory, config, _, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let path = "wiki/concepts/a.md";
        let candidate_page = "wiki/documents/match-000.md";
        write(
            &root,
            candidate_page,
            "---\ntype: document\ntitle: Match 0\n---\nScreen candidate 0.\n",
        );
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let raw = std::fs::read_to_string(root.join(path)).unwrap();
        lk_graph::audit::record_discovery(
            &lk_vault::MutationSession::acquire(&root).unwrap(),
            &config.vault.dirs,
            &pages,
            lk_graph::audit::AuditDiscoveryRequest {
                path: path.into(),
                file_revision: file_revision(&raw),
                queries: vec![lk_core::discovery::DiscoveryQuery {
                    query: "screen candidate".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let read = lk_vault::ReadControl::default();
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let candidate = lk_graph::audit::load_selected_inputs_controlled(
            &root,
            &config.vault.dirs,
            &pages,
            &[path.to_owned()],
            &read,
        )
        .unwrap()
        .pop()
        .unwrap();
        // Its candidate is unscreened, so the check prepares the packet it would send.
        write(
            &root,
            candidate_page,
            "---\ntype: document\ntitle: Match 0\n---\nScreen candidate 0, corrected.\n",
        );
        let Err(error) = crate::commands::work::audit_processing_hold_controlled(
            &root, &config, "test", &candidate, &read,
        ) else {
            panic!("an edited candidate prepares no current packet");
        };
        assert!(error.downcast_ref::<SourceChanged>().is_some(), "{error}");
    }

    #[test]
    fn a_review_a_synthesis_published_takes_no_place_in_the_next_synthesis_roster() {
        let (directory, config, tasks, candidates) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let task = &tasks[0];
        let path = task.target.vault_path.as_str();
        let limit = lk_graph::audit::SYNTHESIS_CANDIDATES_PER_QUERY;
        let discovered = (0..limit)
            .map(|index| format!("wiki/documents/match-{index:03}.md"))
            .collect::<Vec<_>>();
        for (index, address) in discovered.iter().enumerate() {
            write(
                &root,
                address,
                &format!(
                    "---\ntype: document\ntitle: Match {index}\n---\nScreen candidate {index}.\n"
                ),
            );
        }
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let raw = std::fs::read_to_string(root.join(path)).unwrap();
        lk_graph::audit::record_discovery(
            &lk_vault::MutationSession::acquire(&root).unwrap(),
            &config.vault.dirs,
            &pages,
            lk_graph::audit::AuditDiscoveryRequest {
                path: path.into(),
                file_revision: file_revision(&raw),
                queries: vec![lk_core::discovery::DiscoveryQuery {
                    query: "screen candidate".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let read_matches = |prepared: &Prepared| {
            discovered
                .iter()
                .filter(|address| {
                    prepared
                        .resources
                        .iter()
                        .any(|resource| &resource.address == *address)
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read_matches(&task_with_audit(&root, &config, &task.task_id, None).unwrap()),
            discovered
        );

        // The review's title matches the query, so it ranks ahead of every page in the roster.
        let review = "wiki/explorations/published.md";
        let metadata = json!({"status":"open","kind":"evidence-gap","subjects":[path],
            "evidence":[{"path":"daily/source.md","revision":candidates[0].evidence[0].revision}],
            "resolution":null,"judged_input_digest":"0".repeat(32)});
        let render = |metadata: &serde_json::Value, extra: &str| {
            format!(
                "---\ntype: exploration\ntitle: Screen candidate gap\nreview: {metadata}\n---\nAn open question.{extra}\n"
            )
        };
        let mut published = metadata.clone();
        published["publication_digest"] =
            lk_vault::publication_digest(&lk_vault::parse_page(&render(&metadata, "")).unwrap())
                .into();
        write(&root, review, &render(&published, ""));
        let prepared = task_with_audit(&root, &config, &task.task_id, None).unwrap();
        assert_eq!(read_matches(&prepared), discovered);
        assert!(
            prepared
                .resources
                .iter()
                .any(|resource| resource.address == review),
            "the publication is still read as the concept's review"
        );

        // Edited, it is an ordinary input and ranks like any other page.
        write(&root, review, &render(&published, " Edited."));
        assert_eq!(
            read_matches(&task_with_audit(&root, &config, &task.task_id, None).unwrap()),
            discovered[..limit - 1]
        );
    }

    #[test]
    fn subjects_derived_together_read_as_each_derived_alone() {
        let (directory, config, tasks, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let read = lk_vault::ReadControl::default();
        let contexts = tasks
            .iter()
            .flat_map(|task| {
                [
                    task_with_audit(&root, &config, &task.task_id, None).unwrap(),
                    audit(&root, &config, &task.target.vault_path).unwrap(),
                ]
            })
            .map(|prepared| prepared.context)
            .collect::<Vec<_>>();
        let load = || SubjectInputs::load(&root, &config, contexts.iter(), &read).unwrap();
        let together = |inputs: &SubjectInputs, context: &Value| {
            refresh_with_inputs(&root, &config, "policy", context, inputs, &read)
        };
        let alone = |context: &Value| refresh(&root, &config, "policy", context);

        let inputs = load();
        assert_eq!((inputs.syntheses.len(), inputs.audits.len()), (2, 2));
        for context in &contexts {
            assert_same_prepared(
                &alone(context).unwrap(),
                &together(&inputs, context).unwrap(),
            );
        }

        // A subject that cannot be read fails the shared derivation, and only its own Works.
        let broken = &tasks[1].target.vault_path;
        write(&root, broken, "---\ntype: concept\ntitle: [\n---\n");
        let inputs = load();
        assert_eq!((inputs.syntheses.len(), inputs.audits.len()), (0, 0));
        for (index, context) in contexts.iter().enumerate() {
            assert_eq!(together(&inputs, context).is_ok(), index < 2, "{context}");
        }
    }

    #[test]
    fn synthesis_reads_a_fixed_ranked_roster_and_only_its_own_audit_records() {
        let (directory, config, tasks, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let task = &tasks[0];
        let path = task.target.vault_path.as_str();
        let limit = lk_graph::audit::SYNTHESIS_CANDIDATES_PER_QUERY;
        let discovered = (0..limit + 2)
            .map(|index| format!("wiki/documents/match-{index:03}.md"))
            .collect::<Vec<_>>();
        for (index, address) in discovered.iter().enumerate() {
            write(
                &root,
                address,
                &format!(
                    "---\ntype: document\ntitle: Match {index}\n---\nScreen candidate {index}.\n"
                ),
            );
        }
        let pages = lk_graph::scan::scan_vault(&root, false).unwrap();
        let raw = std::fs::read_to_string(root.join(path)).unwrap();
        lk_graph::audit::record_discovery(
            &lk_vault::MutationSession::acquire(&root).unwrap(),
            &config.vault.dirs,
            &pages,
            lk_graph::audit::AuditDiscoveryRequest {
                path: path.into(),
                file_revision: file_revision(&raw),
                queries: vec![lk_core::discovery::DiscoveryQuery {
                    query: "screen candidate".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let prepared = task_with_audit(&root, &config, &task.task_id, None).unwrap();
        let read = discovered
            .iter()
            .filter(|address| {
                prepared
                    .resources
                    .iter()
                    .any(|resource| &resource.address == *address)
            })
            .collect::<Vec<_>>();
        assert_eq!(read, discovered[..limit].iter().collect::<Vec<_>>());

        let config_path = root.join("config.yaml");
        let yaml = std::fs::read_to_string(&config_path).unwrap();
        std::fs::write(
            &config_path,
            format!("{yaml}execution:\n  work: {{max_query_candidates: 1}}\n"),
        )
        .unwrap();
        let paced = Config::load(&config_path).unwrap();
        assert_same_prepared(
            &prepared,
            &task_with_audit(&root, &paced, &task.task_id, None).unwrap(),
        );

        let store = root.join(".lorekeeper/knowledge-audit.json");
        let mut audit: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
        audit["entries"]["wiki/concepts/unrelated.md"] = json!({"unreadable": true});
        std::fs::write(&store, audit.to_string()).unwrap();
        assert!(
            lk_graph::audit::load_selected_inputs(
                &root,
                &config.vault.dirs,
                &pages,
                &[path.into()]
            )
            .is_err(),
            "the audit still reports its unreadable record"
        );
        assert_same_prepared(
            &prepared,
            &task_with_audit(&root, &config, &task.task_id, None).unwrap(),
        );

        let recipe = audit["discovery"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        recipe["queries"] = json!([]);
        std::fs::write(&store, audit.to_string()).unwrap();
        let inputs = lk_graph::audit::load_synthesis_inputs_controlled(
            &root,
            &config.vault.dirs,
            &pages,
            &[path.to_owned()],
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(inputs.candidates.is_empty());
        assert!(inputs.unavailable[path].contains("discovery recipe"));
        assert!(
            graph_citation_digest(&root, &config, path, &lk_vault::ReadControl::default())
                .unwrap_err()
                .downcast_ref::<super::super::super::queue::SynthesisHeld>()
                .is_some()
        );

        let recipe = audit["discovery"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        recipe["subject_revision"] = json!("an earlier revision");
        recipe["queries"] = json!("unreadable");
        std::fs::write(&store, audit.to_string()).unwrap();
        let inputs = lk_graph::audit::load_synthesis_inputs_controlled(
            &root,
            &config.vault.dirs,
            &pages,
            &[path.to_owned()],
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(
            inputs.unavailable.is_empty(),
            "a recipe for an earlier revision is not read"
        );
        assert_eq!(inputs.candidates.len(), 1);

        let raw = std::fs::read_to_string(&store).unwrap();
        std::fs::write(&store, raw.replacen("{", "{\"pending\":[],", 1)).unwrap();
        assert!(
            lk_graph::audit::load_synthesis_inputs_controlled(
                &root,
                &config.vault.dirs,
                &pages,
                &[path.to_owned()],
                &lk_vault::ReadControl::default(),
            )
            .is_err(),
            "a duplicate field leaves the store ambiguous"
        );
    }

    #[test]
    fn synthesis_reads_discovery_context_without_audit_screening_state() {
        let (directory, config, tasks, _) = synthesis_batch_fixture();
        let root = directory.path().canonicalize().unwrap();
        let task = &tasks[0];
        let path = task.target.vault_path.as_str();
        let discovered = "wiki/documents/discovered.md";
        let discovered_raw = "---\ntype: document\ntitle: Discovered scope\n---\nScreen candidate has a distinct condition.\n";
        write(&root, discovered, discovered_raw);
        let pages = || lk_graph::scan::scan_vault(&root, false).unwrap();
        let candidate = || {
            lk_graph::audit::load_selected_inputs(
                &root,
                &config.vault.dirs,
                &pages(),
                &[path.into()],
            )
            .unwrap()
            .remove(0)
        };
        let synthesis_input = || {
            lk_graph::audit::load_synthesis_inputs_controlled(
                &root,
                &config.vault.dirs,
                &pages(),
                &[path.into()],
                &lk_vault::ReadControl::default(),
            )
            .unwrap()
            .candidates
            .remove(0)
        };
        let raw = std::fs::read_to_string(root.join(path)).unwrap();
        lk_graph::audit::record_discovery(
            &lk_vault::MutationSession::acquire(&root).unwrap(),
            &config.vault.dirs,
            &pages(),
            lk_graph::audit::AuditDiscoveryRequest {
                path: path.into(),
                file_revision: file_revision(&raw),
                queries: vec![lk_core::discovery::DiscoveryQuery {
                    query: "screen candidate".into(),
                    phrase: true,
                    spacing: false,
                }],
            },
        )
        .unwrap();
        let pending = candidate();
        assert_eq!(
            pending
                .discovery
                .as_ref()
                .unwrap()
                .selection
                .as_ref()
                .unwrap()
                .unknown,
            1
        );
        assert!(audit_candidate(&root, &config, &pending).is_err());
        let mut readiness = crate::commands::audit::InputAvailability::load_controlled(
            &root,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(
            !readiness.check(&pending).unwrap(),
            "the synthesis prerequisite blocks audit"
        );
        let before =
            task_with_audit(&root, &config, &task.task_id, Some(&synthesis_input())).unwrap();
        assert_same_prepared(
            &before,
            &task_with_audit(&root, &config, &task.task_id, None).unwrap(),
        );
        assert!(
            before
                .resources
                .iter()
                .any(|resource| resource.address == discovered)
        );
        assert_eq!(before.pages[Path::new(discovered)].raw, discovered_raw);
        assert!(
            before.context["purpose"]["parameters"]["knowledge_scope"]
                .get("audit_selection")
                .is_none()
        );
        let limits = lk_graph::audit::selection::ScreeningLimits {
            max_input_bytes: 65536,
            max_result_bytes: 32768,
            max_candidates: 20,
            max_batches: None,
        };
        let packet = lk_graph::audit::selection::candidates(
            &root,
            &config.vault.dirs,
            &pages(),
            path,
            limits,
            false,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        let request = packet.request.unwrap();
        assert_eq!(request.candidates.len(), 1);
        lk_graph::audit::selection::record(
            &lk_vault::MutationSession::acquire(&root).unwrap(),
            &config.vault.dirs,
            &pages(),
            lk_graph::audit::selection::ScreeningOutput::Record {
                path: path.into(),
                purpose_revision: request.purpose_revision,
                packet_revision: packet.request_revision.unwrap(),
                reassess: false,
                decisions: request
                    .candidates
                    .iter()
                    .map(|card| lk_graph::audit::selection::CandidateDecision {
                        candidate_key: card.candidate_key.clone(),
                        decision: lk_core::discovery::ScreeningDecision::NotSelected,
                        reason: "The declared condition is outside this audit.".into(),
                    })
                    .collect(),
            },
            limits,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        let ready = candidate();
        let audit = audit_candidate(&root, &config, &ready).unwrap();
        assert!(
            !audit
                .resources
                .iter()
                .any(|resource| resource.address == discovered)
        );
        assert_same_prepared(
            &before,
            &task_with_audit(&root, &config, &task.task_id, Some(&synthesis_input())).unwrap(),
        );
        let state = root.join(lk_graph::audit::selection::DIRECTORY);
        let parked = root.join("parked-audit-selection");
        std::fs::rename(&state, &parked).unwrap();
        assert!(
            lk_graph::audit::load_selected_inputs(
                &root,
                &config.vault.dirs,
                &pages(),
                &[path.into()]
            )
            .is_err(),
            "missing screening state stays the audit's error"
        );
        assert_same_prepared(
            &before,
            &task_with_audit(&root, &config, &task.task_id, None).unwrap(),
        );
        std::fs::rename(&parked, &state).unwrap();
        write(
            &root,
            discovered,
            &(discovered_raw.to_owned() + "\nA changed condition.\n"),
        );
        let changed = task_with_audit(&root, &config, &task.task_id, None).unwrap();
        assert_ne!(
            before.revision("policy").unwrap(),
            changed.revision("policy").unwrap()
        );
        let error = refresh_controlled(
            &root,
            &config,
            "policy",
            &audit.context,
            &lk_vault::ReadControl::default(),
        )
        .err()
        .unwrap();
        assert!(
            matches!(error.downcast_ref::<crate::commands::queue::application::PublicationRejection>(),
            Some(rejection) if rejection.kind == crate::commands::queue::application::RejectionKind::SemanticContextChanged)
        );
    }
}
