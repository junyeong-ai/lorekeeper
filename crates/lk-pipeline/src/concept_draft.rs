use std::collections::{BTreeMap, BTreeSet};

use lk_core::concept::{
    Citation, ConceptIdentity, ConceptRegistry, ExtractedConcept, Resolution, citation_digest,
    slugify,
};
use lk_core::config::{ConceptPolicy, VaultDirs};
use lk_core::frontmatter::field;
use lk_core::i18n::Locale;
use lk_core::vault_path::VaultPath;
use lk_vault::{TemplateEngine, VaultStore, replace_section_checked};

use crate::PipelineError;
use crate::render::RenderResult;

/// In-memory aggregator for concept page state across multiple dates in a single run.
/// Reads existing vault pages on first encounter, then merges further mentions.
/// An extraction that named a concept an established page already answers to, minted beside
/// it anyway. The convergence contract forbids the draft: an agent asks the resolver for every
/// form the material writes, so a hit on any of them routes the extraction to the owner. When
/// one arrives regardless, the vault gains a rival that no later check can see — the two pages
/// share no name, so `lore graph lint` reports nothing — and this is the only moment it is
/// knowable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedAlias {
    /// The name the extraction claimed, which the owner already answers to.
    pub alias: String,
    /// The page that already answers to it.
    pub owner: String,
    /// The page the extraction minted instead.
    pub minted: String,
}

pub struct ConceptDrafts {
    drafts: BTreeMap<String, ConceptDraft>,
    /// Recorded at [`Self::commit`] rather than where the refusal happens, so a batch
    /// abandoned before it commits names no page. [`Self::render_pages`] hands each record to
    /// the page whose write establishes it, and both writers of a concept page report what
    /// the page carries. The ingest writer never has anything to report: no shipped provider
    /// extracts a concept during ingest — `queue` and `noop` both answer `extract_concepts`
    /// with nothing — so the records are the queue applier's in practice, and the call on the
    /// ingest side is what a third provider would need rather than a path to test end to end.
    refused: Vec<RefusedAlias>,
    /// Slugs this run claimed for a name nothing answered to. A claim routes every later
    /// spelling of that name to one page; whether the page is ever WRITTEN is a separate
    /// question, and one a refusal naming such a slug as the owner has to ask.
    claimed: BTreeSet<String>,
    /// Slugs a read found on disk. A refusal is only a rival where this run created the page
    /// the extraction's own name resolved to — a source that conflates two ESTABLISHED
    /// concepts minted nothing, and offering to merge them would delete one on the strength
    /// of one source's confusion.
    established: BTreeSet<String>,
    /// Every name the vault's concept pages answer to: read once from disk, then extended
    /// by each new name this run resolves, so a decision made for one spelling is the answer
    /// every other spelling of it gets.
    ///
    /// A concept page's id is NOT always `slugify(title)`: a page renamed or merged keeps
    /// its original id and records the other names as aliases, which is what makes every
    /// existing citation to it keep resolving. Extractions arrive under any of those names,
    /// so resolving by slug alone would mint a second page beside the canonical one
    /// — splitting a concept's citations in two and leaving the synthesis on the old page.
    registry: Option<ConceptRegistry>,
}

/// The sentence an extraction wrote to ground a concept it is introducing, and the page whose
/// material produced it.
///
/// The two travel together because the sentence is only an answer for that one page. Carried
/// as far as the render, which records it as the concept's synthesis input — the same digest
/// `lore graph backlinks-sync` derives. A changed source revision makes a rewrite owed.
pub struct Grounding<'a> {
    pub text: &'a str,
    pub citation: Citation,
}

/// A grounding sentence resolved against the evidence it answers.
#[derive(Clone)]
struct GroundedSynthesis {
    text: String,
    evidence: String,
}

impl GroundedSynthesis {
    fn build(grounding: Grounding<'_>) -> Option<Self> {
        let text = grounding.text.trim();
        (!text.is_empty()).then(|| Self {
            text: text.to_string(),
            evidence: citation_digest(&[grounding.citation]),
        })
    }
}

/// One extraction with everything the vault could tell us about it already read: the page
/// identity its name resolves to, and the existing page at that slug if there is one.
/// Produced by [`ConceptDrafts::stage`] (fallible, reads) and consumed by
/// [`ConceptDrafts::commit`] (pure, mutates).
pub struct StagedConcept {
    concept: ExtractedConcept,
    identity: ConceptIdentity,
    existing: Option<lk_core::frontmatter::VaultPage>,
    category: ConceptCategory,
    grounding: Option<GroundedSynthesis>,
    /// The extraction's aliases this vault can actually adopt, decided in [`ConceptDrafts::stage`]
    /// and already registered there.
    aliases: Vec<String>,
    /// Names this extraction claimed that another page already answers to, carried to
    /// [`ConceptDrafts::commit`] so an abandoned batch records none.
    refused: Vec<(String, String)>,
}

impl StagedConcept {
    pub fn identity(&self) -> ConceptIdentity {
        self.identity.clone()
    }

    /// Refuses a grounding `body` that, seeded into the established page's empty synthesis,
    /// would resolve a link or footnote through a definition elsewhere on that page, whose
    /// other sections a re-render carries. A page this run creates holds only its template's
    /// text; any other failure to place the body is the page's, which rendering meets.
    pub fn check_grounding(&self, body: &str) -> Result<(), PipelineError> {
        let Some(original) = self
            .existing
            .as_ref()
            .and_then(|page| page.original.as_deref())
        else {
            return Ok(());
        };
        let Some(section) = lk_vault::resolve_section(original, |s| s.concept_synthesis) else {
            return Ok(());
        };
        if !section.body.trim().is_empty() {
            return Ok(());
        }
        match lk_vault::replace_generated_sections(original, &[(section.heading, body)]) {
            Err(lk_vault::VaultError::SectionBody(error)) => {
                Err(PipelineError::RejectedResult(error.to_string()))
            }
            _ => Ok(()),
        }
    }

    pub fn ground(&mut self, grounding: Grounding<'_>) {
        self.grounding = GroundedSynthesis::build(grounding);
    }
}

struct ConceptDraft {
    original: Option<String>,
    slug: String,
    name: String,
    category: ConceptCategory,
    first_seen: jiff::civil::Date,
    last_seen: jiff::civil::Date,
    /// Last `source_count` written to the page, preserved verbatim across this
    /// ingest re-render. `lore graph backlinks-sync` is the sole *computer* of the
    /// citation count; ingest must not reset it to 0 (that would blank an
    /// established count until the next sync), so it carries the on-disk value
    /// through unchanged. A brand-new page starts at 0.
    source_count: u64,
    /// The page's `llm_inputs` markers, carried verbatim. A concept's synthesis is owed
    /// against the set of pages citing it, which only `lore graph backlinks-sync` derives —
    /// so this render has no way to compute the input and no standing to judge the marker.
    /// Re-emitting both unchanged is what keeps an answered section answered and a section
    /// awaiting a drain still awaiting it; dropping them would re-enqueue every concept the
    /// run touched and, once answered again, freeze the page against an input nothing
    /// recorded.
    preserved_llm_inputs: BTreeMap<String, String>,
    preserved_metadata: BTreeMap<String, serde_json::Value>,
    /// Bodies of LLM-authored or graph-maintained sections, captured from the existing
    /// concept page so a re-render can splice them back. Each has a writer of its own —
    /// `/lore-process` for `## Synthesis`, `lore graph backlinks-sync` for `## Sources`,
    /// `/lore-process` for `## Related` — and none should ever be wiped by an ingest
    /// re-render.
    preserved_synthesis: Option<String>,
    /// The citation digest a grounding sentence seeded into `## Synthesis` this run answers:
    /// the single page whose material produced it.
    ///
    /// Recorded on the page so the sentence states what it was written from. Without it the
    /// sentence is indistinguishable from an authored synthesis, and `lore graph
    /// backlinks-sync` adopts it as the answer for however many pages cite the concept by the
    /// time it first sees the page — one sentence from one source standing as the answer for
    /// thirty, with nothing left to say the rewrite is owed.
    synthesis_evidence: Option<String>,
    preserved_sources: Option<String>,
    preserved_related: Option<String>,
    /// Every name this page answers to beyond its own title: the ones already on disk, plus
    /// the ones this run's extractions contributed. Aliases are established identity, not
    /// regenerated content — a re-render that re-emitted only `[title]` would erase a synonym
    /// a human registered and break every citation relying on it. Only ever added to, never
    /// dropped. The title seed is kept out here and re-added first at render.
    aliases: Vec<String>,
}

#[derive(Default)]
enum ConceptCategory {
    #[default]
    Unassigned,
    Uncategorized,
    Assigned(String),
}

impl ConceptCategory {
    fn from_field(value: Option<&serde_json::Value>) -> Result<Self, PipelineError> {
        match value {
            None => Ok(Self::Unassigned),
            Some(serde_json::Value::Null) => Ok(Self::Uncategorized),
            Some(serde_json::Value::String(value)) => Ok(Self::Assigned(value.clone())),
            Some(_) => Err(PipelineError::Render(
                "concept category must be a string or null".into(),
            )),
        }
    }

    fn as_deref(&self) -> Option<&str> {
        match self {
            Self::Assigned(value) => Some(value),
            Self::Unassigned | Self::Uncategorized => None,
        }
    }

    fn observe(&mut self, incoming: Option<&str>) {
        if matches!(self, Self::Unassigned)
            && let Some(value) = incoming
        {
            *self = Self::Assigned(value.into());
        }
    }
}

impl ConceptDrafts {
    async fn ensure_registry(
        &mut self,
        reader: &dyn VaultStore,
        dirs: &VaultDirs,
    ) -> Result<(), PipelineError> {
        if self.registry.is_none() {
            let mut registry = lk_vault::load_concept_registry(reader, dirs).await?;
            for draft in self.drafts.values() {
                registry.register(
                    ConceptIdentity {
                        slug: draft.slug.clone(),
                        title: draft.name.clone(),
                    },
                    &draft.aliases,
                );
            }
            self.registry = Some(registry);
        }
        Ok(())
    }

    pub fn discard_staging(&mut self) {
        self.registry = None;
        self.claimed = self
            .drafts
            .values()
            .filter(|draft| draft.original.is_none())
            .map(|draft| draft.slug.clone())
            .collect();
        self.established = self
            .drafts
            .values()
            .filter(|draft| draft.original.is_some())
            .map(|draft| draft.slug.clone())
            .collect();
    }

    /// Resolve a declared name, refusing ambiguous ownership before staging any writes.
    pub async fn resolve_identity(
        &mut self,
        name: &str,
        reader: &dyn VaultStore,
        dirs: &VaultDirs,
        policy: ConceptPolicy,
    ) -> Result<ConceptIdentity, PipelineError> {
        if !policy.is_enabled() {
            return Err(PipelineError::Render(
                "concept extraction is disabled".into(),
            ));
        }
        self.ensure_registry(reader, dirs).await?;
        let registry = self.registry.as_mut().unwrap();
        match registry.resolve(name) {
            Resolution::Owned(identity) => {
                if policy == ConceptPolicy::ExistingOnly
                    && reader
                        .read_page(VaultPath::concept(dirs, &identity.slug).as_ref())
                        .await?
                        .is_none()
                {
                    return Err(PipelineError::Render(format!(
                        "existing-only concept policy requires a published owner for `{name}`"
                    )));
                }
                Ok(identity)
            }
            Resolution::Ambiguous { claimants, .. } => Err(PipelineError::Render(format!(
                "ambiguous concept `{name}`: {}",
                claimants
                    .iter()
                    .map(|c| c.slug.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
            Resolution::Absent => {
                if policy == ConceptPolicy::ExistingOnly {
                    return Err(PipelineError::Render(format!(
                        "existing-only concept policy refuses new concept `{name}`"
                    )));
                }
                let slug = registry.available_slug(name).ok_or_else(|| {
                    PipelineError::Render(format!("no unoccupied concept address for `{name}`"))
                })?;
                let identity = ConceptIdentity {
                    slug: slug.clone(),
                    title: name.to_string(),
                };
                registry.register(identity.clone(), &[]);
                self.claimed.insert(slug);
                Ok(identity)
            }
        }
    }

    pub fn new() -> Self {
        Self {
            drafts: BTreeMap::new(),
            refused: Vec::new(),
            claimed: BTreeSet::new(),
            established: BTreeSet::new(),
            registry: None,
        }
    }

    /// Every extraction this run minted beside a page that already answered to one of its
    /// names.
    #[cfg(test)]
    fn refused_aliases(&self) -> &[RefusedAlias] {
        &self.refused
    }

    /// Read everything a fold needs from the vault, without folding it into the drafts.
    ///
    /// Splitting the read from the fold is what lets a caller with several concepts stage
    /// them all before committing any: the reads are the only fallible part, so a failure on
    /// the third concept cannot leave the first two in the run's drafts. That matters because
    /// [`Self::render_pages`] emits the accumulator unconditionally — a half-folded result
    /// would write concept pages whose origin page was never updated to cite them.
    ///
    /// Staging reserves names before all reads complete. An aborted extraction calls
    /// `discard_staging`; its next lookup rebuilds from published pages and committed
    /// drafts without retaining the abandoned result's names or aliases.
    pub async fn stage(
        &mut self,
        concept: &ExtractedConcept,
        reader: &dyn VaultStore,
        dirs: &VaultDirs,
        policy: ConceptPolicy,
    ) -> Result<StagedConcept, PipelineError> {
        let identity = self
            .resolve_identity(&concept.name, reader, dirs, policy)
            .await?;
        // A slug already staged this run needs no read: the draft in hand is newer than the
        // page on disk, and `commit` folds into it.
        let existing = if self.drafts.contains_key(&identity.slug) {
            None
        } else {
            reader
                .read_page(VaultPath::concept(dirs, &identity.slug).as_ref())
                .await?
        };
        self.stage_loaded(concept, identity, existing)
    }

    pub async fn stage_new(
        &mut self,
        concept: &ExtractedConcept,
        reader: &dyn VaultStore,
        dirs: &VaultDirs,
        policy: ConceptPolicy,
    ) -> Result<StagedConcept, PipelineError> {
        if policy != ConceptPolicy::SupportedNew {
            return Err(PipelineError::RejectedResult(
                "existing-only concept policy refuses new concept admission".into(),
            ));
        }
        self.ensure_registry(reader, dirs).await?;
        let resolution = self.registry.as_ref().unwrap().resolve(&concept.name);
        if !matches!(resolution, Resolution::Absent) {
            return Err(PipelineError::RejectedResult(format!(
                "new admission requires an unowned name; select an exact existing owner for `{}`",
                concept.name
            )));
        }
        for alias in &concept.aliases {
            match self.registry.as_ref().unwrap().resolve(alias) {
                Resolution::Absent => {}
                _ => {
                    return Err(PipelineError::RejectedResult(format!(
                        "new concept alias `{alias}` has another owner; resolve it before admission"
                    )));
                }
            }
        }
        self.stage(concept, reader, dirs, policy).await
    }

    pub async fn stage_reuse(
        &mut self,
        concept: &ExtractedConcept,
        owner: &lk_queue::ConceptOwner,
        reader: &dyn VaultStore,
        dirs: &VaultDirs,
    ) -> Result<StagedConcept, PipelineError> {
        let path = std::path::Path::new(&owner.path);
        let directory = lk_core::vault_path::concepts_dir(dirs);
        let relative = path.strip_prefix(&directory).map_err(|_| {
            PipelineError::RejectedResult(
                "concept owner must be an exact address in the configured concepts collection"
                    .into(),
            )
        })?;
        if path.extension().is_none_or(|extension| extension != "md")
            || relative
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(PipelineError::RejectedResult(
                "invalid concept owner address".into(),
            ));
        }
        let page = reader.read_page(path).await?.ok_or_else(|| {
            PipelineError::RejectedResult(format!(
                "selected concept owner is absent: {}",
                owner.path
            ))
        })?;
        let original = page.original.as_ref().ok_or_else(|| {
            PipelineError::Render("concept reader omitted its original input snapshot".into())
        })?;
        if lk_core::concept::file_revision(original) != owner.revision {
            return Err(PipelineError::RejectedResult(
                "selected concept owner changed; rediscover before reuse".into(),
            ));
        }
        if page
            .frontmatter
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("concept")
        {
            return Err(PipelineError::RejectedResult(
                "selected owner is not a concept page".into(),
            ));
        }
        let slug = relative
            .with_extension("")
            .to_str()
            .ok_or_else(|| PipelineError::Render("concept owner address is not UTF-8".into()))?
            .replace(std::path::MAIN_SEPARATOR, "/");
        let title = page
            .frontmatter
            .get("title")
            .and_then(serde_json::Value::as_str)
            .or_else(|| path.file_stem().and_then(|stem| stem.to_str()))
            .ok_or_else(|| PipelineError::Render("concept owner has no declared name".into()))?
            .to_owned();
        self.ensure_registry(reader, dirs).await?;
        self.stage_loaded(concept, ConceptIdentity { slug, title }, Some(page))
    }

    fn stage_loaded(
        &mut self,
        concept: &ExtractedConcept,
        identity: ConceptIdentity,
        existing: Option<lk_core::frontmatter::VaultPage>,
    ) -> Result<StagedConcept, PipelineError> {
        if existing
            .as_ref()
            .is_some_and(|page| page.original.is_none())
        {
            return Err(PipelineError::Render(
                "concept reader omitted its original input snapshot".into(),
            ));
        }
        if let Some(page) = &existing {
            page.frontmatter
                .knowledge_status()
                .map_err(PipelineError::Render)?;
        }
        let category = ConceptCategory::from_field(
            existing
                .as_ref()
                .and_then(|page| page.frontmatter.get("category")),
        )?;
        let (aliases, refused) = self.adopt_aliases(&identity, &concept.aliases);
        if existing.is_some() {
            self.established.insert(identity.slug.clone());
        }
        Ok(StagedConcept {
            concept: concept.clone(),
            identity,
            existing,
            category,
            grounding: None,
            aliases,
            refused,
        })
    }

    /// Register the aliases this vault can answer with, and report which they were.
    ///
    /// An alias is adopted only where nothing else claims it. A name another page already
    /// answers to is the vault's duplicate-concept defect if registered here, and the
    /// extraction is the weaker claim: the established page earned the name by being cited
    /// under it, while this is one source's reading of what a term also means. So the
    /// conflict is reported and the alias dropped — never routed by preference, and never
    /// matched approximately, since an alias exists precisely to make an exact lookup succeed.
    ///
    /// Within ONE extraction the outcome therefore depends on the order it reports concepts in:
    /// `{name: X, aliases: [Y]}` ahead of `{name: Y}` converges both on X, while the reverse
    /// order mints `y.md` first and then refuses the alias. Deterministic for a given result
    /// and the same rule either way — a name is kept by whoever answered to it first — but it
    /// means two spellings of one concept converge or split by where the extraction happened
    /// to put them, which is what a reader looking at a split concept has to know.
    fn adopt_aliases(
        &mut self,
        identity: &ConceptIdentity,
        proposed: &[String],
    ) -> (Vec<String>, Vec<(String, String)>) {
        let registry = self
            .registry
            .as_mut()
            .expect("stage resolves the name first, which builds the registry");
        let mut adopted = Vec::new();
        let mut refused = Vec::new();
        for alias in proposed {
            let alias = alias.trim();
            if alias.is_empty() || slugify(alias).is_none() {
                continue;
            }
            match registry.resolve(alias) {
                Resolution::Absent => {}
                held if held.routed().is_some_and(|r| r.slug == identity.slug) => continue,
                held => {
                    // Only `Absent` routes nowhere and the arm above took it, so this is
                    // unreachable — but a record carrying an empty owner would print a merge
                    // with a missing argument, and a variant added to `Resolution` later is
                    // how it would get one. The alias is simply not adopted.
                    let Some(owner) = held.routed().map(|r| r.slug.clone()) else {
                        tracing::warn!(
                            alias,
                            proposed_for = %identity.slug,
                            "alias resolves to no page and is not adopted"
                        );
                        continue;
                    };
                    tracing::warn!(
                        alias,
                        proposed_for = %identity.slug,
                        answered_by = %owner,
                        "alias already answers to another concept page; not adopted"
                    );
                    refused.push((alias.to_string(), owner));
                    continue;
                }
            }
            let alias = alias.to_string();
            registry.register(identity.clone(), std::slice::from_ref(&alias));
            adopted.push(alias);
        }
        (adopted, refused)
    }

    /// Fold a staged concept into the run's drafts and return the page identity it resolved
    /// to — the established title and slug. Pure and infallible: every read it could need
    /// already happened in [`Self::stage`].
    ///
    /// A link is rendered from a RESOLVED identity, never from the extraction's own name:
    /// an alias resolves to a different slug than it would produce itself, so re-deriving
    /// one would point the citation at a page that does not exist. `apply_concept_result`
    /// takes that identity from here; `Pipeline::plan` and `plan_documents` render a page
    /// before staging anything and so take it from [`Self::resolve_identity`], discarding
    /// this return. The two agree because resolution records its decision — which is what
    /// makes rendering-before-folding safe at all.
    pub fn commit(&mut self, staged: StagedConcept, date: jiff::civil::Date) -> ConceptIdentity {
        let StagedConcept {
            concept,
            identity,
            existing,
            mut category,
            grounding,
            aliases,
            refused,
        } = staged;
        let safe_slug = identity.slug;

        // Only where this run created the page the extraction's own name resolved to. A
        // source that conflates two established concepts minted nothing, and the same record
        // there would offer to delete one of them.
        if !self.established.contains(&safe_slug) {
            for (alias, owner) in refused {
                let record = RefusedAlias {
                    alias,
                    owner,
                    minted: safe_slug.clone(),
                };
                if !self.refused.contains(&record) {
                    self.refused.push(record);
                }
            }
        }

        if let Some(draft) = self.drafts.get_mut(&safe_slug) {
            draft.observe(date);
            draft.seed_synthesis(grounding);
            draft.adopt_aliases(aliases);
            warn_category_conflict(
                &safe_slug,
                draft.category.as_deref(),
                concept.category.as_deref(),
            );
            draft.category.observe(concept.category.as_deref());
            return ConceptIdentity {
                slug: safe_slug,
                title: draft.name.clone(),
            };
        }

        let original = existing.as_ref().map(|page| {
            page.original
                .clone()
                .expect("concept staging requires the parsed input snapshot")
        });
        let mut draft = match existing.as_ref() {
            Some(page) => {
                // The persisted page stores these as `created`/`updated` (the keys the template
                // writes). Reading `first_seen`/`last_seen` would always miss and reset the
                // origin date to today on every re-ingest.
                let first_seen = page
                    .frontmatter
                    .get("created")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<jiff::civil::Date>().ok())
                    .unwrap_or(date);
                let last_seen = page
                    .frontmatter
                    .get("updated")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<jiff::civil::Date>().ok())
                    .unwrap_or(date);
                // Preserve the established page identity: keep the existing title rather
                // than letting the newest extraction's casing/spelling overwrite it.
                let name = page
                    .frontmatter
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| concept.name.clone());
                warn_category_conflict(
                    &safe_slug,
                    category.as_deref(),
                    concept.category.as_deref(),
                );
                category.observe(concept.category.as_deref());
                let source_count = page.frontmatter.source_count().unwrap_or(0);
                // Keep every alias except the title seed (`render` re-adds the title first),
                // so a synonym a human/audit registered survives this re-render.
                let aliases = page
                    .frontmatter
                    .get("aliases")
                    .and_then(|v| v.as_array())
                    .map(|seq| {
                        seq.iter()
                            .filter_map(|x| x.as_str())
                            .filter(|a| *a != name.as_str())
                            .map(String::from)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                ConceptDraft {
                    original: original.clone(),
                    slug: safe_slug.clone(),
                    name,
                    category,
                    first_seen,
                    last_seen,
                    source_count,
                    preserved_llm_inputs: capture_llm_inputs(page),
                    preserved_metadata: page
                        .frontmatter
                        .fields
                        .iter()
                        .filter(|(key, _)| {
                            !matches!(
                                key.as_str(),
                                "id" | "type"
                                    | "title"
                                    | "aliases"
                                    | "created"
                                    | "updated"
                                    | "category"
                                    | "source_count"
                                    | "llm_inputs"
                            )
                        })
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                    preserved_synthesis: capture_section(&page.body, |s| s.concept_synthesis),
                    synthesis_evidence: None,
                    preserved_sources: capture_section(&page.body, |s| s.concept_sources),
                    preserved_related: capture_section(&page.body, |s| s.related),
                    aliases,
                }
            }
            None => ConceptDraft {
                original,
                slug: safe_slug.clone(),
                name: concept.name.clone(),
                category: {
                    category.observe(concept.category.as_deref());
                    category
                },
                first_seen: date,
                last_seen: date,
                source_count: 0,
                preserved_llm_inputs: BTreeMap::new(),
                preserved_metadata: BTreeMap::new(),
                preserved_synthesis: None,
                synthesis_evidence: None,
                preserved_sources: None,
                preserved_related: None,
                aliases: Vec::new(),
            },
        };

        draft.observe(date);
        draft.seed_synthesis(grounding);
        draft.adopt_aliases(aliases);
        let identity = ConceptIdentity {
            slug: safe_slug.clone(),
            title: draft.name.clone(),
        };
        self.drafts.insert(safe_slug, draft);
        identity
    }

    pub fn render_pages(
        &self,
        engine: &TemplateEngine,
        dirs: &VaultDirs,
        locale: Locale,
    ) -> Result<Vec<RenderResult>, PipelineError> {
        self.drafts
            .iter()
            .map(|(slug, draft)| {
                let refused = self
                    .refused
                    .iter()
                    .filter(|record| {
                        // The line a record becomes names two pages and offers to fold one
                        // into the other, so it is carried only where both exist. An owner
                        // this run claimed and never drafted is a name an abandoned batch
                        // resolved: no page was written under it and the merge could not run.
                        let owner_minted_here = self.drafts.contains_key(&record.owner);
                        if self.claimed.contains(&record.owner) && !owner_minted_here {
                            return false;
                        }
                        // It rides on whichever of the two this run writes LAST, so neither
                        // is missing when the line prints. That is the greater key, because
                        // the order returned is this `BTreeMap`'s — but only where the owner
                        // is one this run WRITES. An owner read from disk is written by
                        // nobody and is already there, which is what `drafts` alone could not
                        // tell: a page cited again this run is a draft too, and waiting for
                        // it put the rival on disk first.
                        //
                        // The order is load-bearing and the callers are the only ones who can
                        // break it: `commands::ingest` and `commands::queue::apply` each
                        // iterate this `Vec` in order and report after each write. Made
                        // concurrent, or reordered, the line prints before the page it names
                        // exists — which is the defect the filter above removes, returning
                        // through a door no test watches.
                        let owner_awaits_its_own_write =
                            owner_minted_here && !self.established.contains(&record.owner);
                        let anchor = if owner_awaits_its_own_write {
                            std::cmp::max(&record.minted, &record.owner)
                        } else {
                            &record.minted
                        };
                        anchor == slug
                    })
                    .cloned()
                    .collect();
                draft
                    .render(engine, dirs, locale)
                    .map(|page| page.with_refused(refused))
            })
            .collect()
    }
}

impl Default for ConceptDrafts {
    fn default() -> Self {
        Self::new()
    }
}

impl ConceptDraft {
    /// Widen the observed [first_seen, last_seen] window. Citation counting is not
    /// done here — `lore graph backlinks-sync` is the sole owner of `source_count`,
    /// re-deriving it exactly from the link graph.
    fn observe(&mut self, date: jiff::civil::Date) {
        self.first_seen = self.first_seen.min(date);
        self.last_seen = self.last_seen.max(date);
    }

    /// Fill `## Synthesis` from a grounding sentence, but only when there is nothing there
    /// yet — an established synthesis is accumulated meaning across every source that cited
    /// the concept, so one new mention never overwrites it.
    ///
    /// Applied on every fold, not just the one that creates the draft: two results in a run
    /// can name the same new concept and only one of them carry a grounding. Seeding solely
    /// on the fold that creates it would leave the page's synthesis empty or filled
    /// depending on which result the run happened to read first — and the evidence recorded
    /// beside it is that one result's page, never the others, because the sentence answers
    /// only the material it was written from.
    fn seed_synthesis(&mut self, grounding: Option<GroundedSynthesis>) {
        if self.preserved_synthesis.is_some() {
            return;
        }
        if let Some(grounding) = grounding {
            self.preserved_synthesis = Some(grounding.text);
            self.synthesis_evidence = Some(grounding.evidence);
        }
    }

    /// Add names the page did not already answer to. A name is only ever added, because a
    /// citation somewhere may already address the page through it.
    fn adopt_aliases(&mut self, aliases: Vec<String>) {
        for alias in aliases {
            if alias != self.name && !self.aliases.contains(&alias) {
                self.aliases.push(alias);
            }
        }
    }

    /// The `llm_inputs` markers the page carries out of this render.
    ///
    /// Established ones pass through untouched: a concept's synthesis is owed against the set
    /// of pages citing it, which only `lore graph backlinks-sync` derives, so a render has
    /// nothing to say about a marker that sweep recorded. What it does know is the sentence it
    /// just wrote and the page it came from, and a synthesis seeded here is the answer for
    /// that one citation — recorded as both the input and the answer, so the next sweep queues
    /// a rewrite when its source paths or authored revisions change.
    fn llm_inputs(&self) -> BTreeMap<String, String> {
        let mut inputs = self.preserved_llm_inputs.clone();
        if let Some(evidence) = &self.synthesis_evidence
            && !inputs.contains_key(field::SYNTHESIS)
        {
            inputs.insert(field::SYNTHESIS.to_string(), evidence.clone());
            inputs.insert(field::completion(field::SYNTHESIS), evidence.clone());
        }
        inputs
    }

    fn render(
        &self,
        engine: &TemplateEngine,
        dirs: &VaultDirs,
        locale: Locale,
    ) -> Result<RenderResult, PipelineError> {
        let path = VaultPath::concept(dirs, &self.slug);
        let strings = locale.strings();

        // The title is always the first alias (Obsidian convention); preserved synonyms
        // follow, deduped. Single list, so the template never hardcodes `[name]` and a
        // re-render can't drop a registered alias.
        let mut aliases = vec![self.name.clone()];
        for a in &self.aliases {
            if !aliases.contains(a) {
                aliases.push(a.clone());
            }
        }

        let llm_inputs = self.llm_inputs();
        // Which bodies Lore wrote is Rust's record (below), never template data: a template
        // emitting its inputs would otherwise carry an entry for a body edited since.
        let mut template_inputs = llm_inputs.clone();
        template_inputs.remove(field::GENERATED_SECTIONS);

        let context = serde_json::json!({
            "slug": self.slug,
            "name": self.name,
            "aliases": aliases,
            "category": self.category.as_deref().unwrap_or(""),
            "first_seen": self.first_seen.to_string(),
            "last_seen": self.last_seen.to_string(),
            // Preserved verbatim — backlinks-sync owns the real count; ingest never
            // recomputes or resets it (new pages start at 0).
            "source_count": self.source_count,
            "llm_inputs": template_inputs,
            "i18n": strings,
        });

        // concept.md.jinja is embedded, so it always resolves.
        let mut content = engine
            .render("concept.md.jinja", &context)
            .map_err(|e| PipelineError::Render(e.to_string()))?;

        let declared_category = match &self.category {
            ConceptCategory::Unassigned => None,
            ConceptCategory::Uncategorized => Some(serde_json::Value::Null),
            ConceptCategory::Assigned(value) => Some(serde_json::json!(value)),
        };
        if let Some(value) = declared_category {
            content = lk_vault::set_frontmatter_field(&content, "category", &value.to_string())
                .ok_or_else(|| {
                    PipelineError::Render("concept template requires frontmatter".into())
                })?;
        }

        // Stamped here rather than by the template so an override template cannot drop the
        // record while the synthesis it describes is spliced back.
        if let Some(record) = llm_inputs.get(field::SYNTHESIS_REVIEWS) {
            content = lk_vault::set_llm_input(
                &content,
                field::SYNTHESIS_REVIEWS,
                &lk_core::concept::yaml_scalar(record),
            )
            .ok_or_else(|| PipelineError::Render("concept template requires llm_inputs".into()))?;
        }

        for (key, value) in &self.preserved_metadata {
            let value = serde_json::to_string(value)
                .map_err(|error| PipelineError::Render(error.to_string()))?;
            content = lk_vault::set_frontmatter_field(&content, key, &value).ok_or_else(|| {
                PipelineError::Render("concept template requires frontmatter".into())
            })?;
        }

        // Splice the previously-captured bodies back into the freshly rendered
        // page. These sections are owned by other writers (`/lore-process` for
        // synthesis, `lore graph backlinks-sync` for `## Sources`, `lore-wiki audit`
        // for `## Related`) and re-rendering must NEVER wipe them.
        for (heading, body) in [
            (strings.concept_synthesis, &self.preserved_synthesis),
            (strings.concept_sources, &self.preserved_sources),
            (strings.related, &self.preserved_related),
        ] {
            if let Some(body) = body {
                content = replace_section_checked(&content, heading, body)?;
            }
        }
        // Stamped here, like the review record, so the record that Lore wrote a spliced body
        // survives any template, and only this record: whatever the template emitted under
        // the field is cleared first. Exactly the entries the spliced page still matches are
        // written: a body edited since Lore wrote it is its author's.
        if let Some(cleared) = lk_vault::clear_llm_input(&content, field::GENERATED_SECTIONS) {
            content = cleared;
        }
        if let Some(record) = llm_inputs.get(field::GENERATED_SECTIONS) {
            let recorded: BTreeMap<String, String> =
                serde_json::from_str(record).unwrap_or_default();
            let matching = recorded
                .into_iter()
                .filter(|(heading, digest)| {
                    lk_vault::section_body(&content, heading)
                        .is_some_and(|body| lk_vault::generated_body_digest(body) == *digest)
                })
                .collect::<BTreeMap<_, _>>();
            if !matching.is_empty() {
                let record = serde_json::to_string(&matching)
                    .map_err(|error| PipelineError::Render(error.to_string()))?;
                content = lk_vault::set_llm_input(
                    &content,
                    field::GENERATED_SECTIONS,
                    &lk_core::concept::yaml_scalar(&record),
                )
                .ok_or_else(|| {
                    PipelineError::Render("concept template requires llm_inputs".into())
                })?;
            }
        }

        let mut page = RenderResult::fresh(path, content);
        page.expected_original = Some(self.original.clone());
        Ok(page)
    }
}

/// Capture an existing concept page's `llm_inputs` markers so a re-render re-emits them
/// unchanged. Only string values are carried: the map is a protocol between the writer of a
/// section and the reader deciding whether it is answered, and a value of another shape
/// belongs to neither side of it.
fn capture_llm_inputs(page: &lk_core::frontmatter::VaultPage) -> BTreeMap<String, String> {
    page.frontmatter
        .get(lk_core::frontmatter::field::LLM_INPUTS)
        .and_then(|v| v.as_object())
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .collect()
}

/// Capture the body of a logical concept section from an existing page so a re-render can
/// splice it back in. Returns the body trimmed of section framing, or `None` when the page
/// carries nothing under that section — an empty one has nothing to preserve, and the fresh
/// render already writes an empty section.
fn capture_section(body: &str, section: impl lk_vault::SectionKey) -> Option<String> {
    let found = lk_vault::resolve_section_in_body(body, section)?;
    let trimmed = found.body.trim_matches('\n');
    (!trimmed.trim().is_empty()).then(|| trimmed.to_string())
}

/// Surface a genuine category conflict — an established category that a fresh
/// extraction disagrees with. Identity is first-writer (the established one is kept),
/// but a silent divergence would calcify a possibly-wrong assignment, so make it
/// observable. Fires only when both sides are present and differ. Used for BOTH the
/// in-memory-draft and on-disk merge paths so a same-run conflict isn't missed.
fn warn_category_conflict(slug: &str, established: Option<&str>, incoming: Option<&str>) {
    if let (Some(established), Some(incoming)) = (established, incoming)
        && established != incoming
    {
        tracing::warn!(
            concept = %slug,
            established = %established,
            extracted = %incoming,
            "concept category conflict; keeping established category"
        );
    }
}

/// Filter that callers use to drop concepts whose slug would be empty before threading
/// them into rendered output. Keeps daily-page wiki links honest.
pub fn has_valid_slug(concept: &ExtractedConcept) -> bool {
    slugify(&concept.name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_grounding_resolves_no_label_through_the_established_page_it_seeds() {
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/topic.md";
        let reader = lk_vault::InMemoryVault::new().with_page(
            path,
            "---\ntype: concept\ntitle: Topic\n---\n## Synthesis\n\n## Sources\n\n## Related\n\n[topic]: https://example.org\n",
        );
        let concept = ExtractedConcept {
            name: "Topic".into(),
            aliases: vec![],
            category: None,
        };
        let staged = ConceptDrafts::new()
            .stage(&concept, &reader, &dirs, ConceptPolicy::SupportedNew)
            .await
            .unwrap();
        assert!(matches!(
            staged.check_grounding("See [topic]."),
            Err(PipelineError::RejectedResult(_))
        ));
        staged
            .check_grounding("See [topic](https://example.org) and [plain] text.")
            .unwrap();
    }

    #[tokio::test]
    async fn nested_alias_extraction_preserves_the_existing_retired_owner() {
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/group/stored.md";
        let original = "---\ntype: concept\ntitle: Established\naliases: [Synonym]\nknowledge_status: retired\nsource_count: 7\n---\n# Established\n\n## Synthesis\nPreserved historical judgment.\n\n## Sources\n\n## Related\n";
        let reader = lk_vault::InMemoryVault::new().with_page(path, original);
        let mut drafts = ConceptDrafts::new();
        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Synonym".into(),
                    aliases: vec!["Additional Alias".into()],
                    category: None,
                },
                &reader,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .unwrap();
        assert_eq!(staged.identity().slug, "group/stored");
        assert_eq!(
            staged.existing.as_ref().unwrap().original.as_deref(),
            Some(original)
        );
        drafts.commit(staged, jiff::civil::date(2026, 10, 19));
        let pages = drafts
            .render_pages(&TemplateEngine::build(None).unwrap(), &dirs, Locale::En)
            .unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].path.to_string(), path);
        let rendered = lk_vault::parse_page(&pages[0].content).unwrap();
        assert_eq!(
            rendered
                .frontmatter
                .get("knowledge_status")
                .and_then(|value| value.as_str()),
            Some("retired")
        );
        assert_eq!(rendered.frontmatter.source_count(), Some(7));
        assert!(rendered.body.contains("Preserved historical judgment."));
        assert_eq!(
            drafts
                .resolve_identity(
                    "Additional Alias",
                    &reader,
                    &dirs,
                    ConceptPolicy::SupportedNew
                )
                .await
                .unwrap()
                .slug,
            "group/stored"
        );
    }

    /// A vault whose every page is missing, except one path whose read fails outright.
    struct FailsOn(&'static str);

    #[async_trait::async_trait]
    impl VaultStore for FailsOn {
        async fn list_markdown_recursive(
            &self,
            rel_dir: &std::path::Path,
        ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
            self.list_markdown(rel_dir).await
        }
        async fn read_page(
            &self,
            rel_path: &std::path::Path,
        ) -> Result<Option<lk_core::frontmatter::VaultPage>, lk_vault::VaultError> {
            if rel_path.to_string_lossy().contains(self.0) {
                return Err(lk_vault::VaultError::Io(std::io::Error::other(
                    "read failed",
                )));
            }
            Ok(None)
        }

        async fn list_markdown(
            &self,
            _rel_dir: &std::path::Path,
        ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
            Ok(Vec::new())
        }
    }

    /// A vault holding one concept page whose read fails with the given error.
    struct OneBadPage(lk_vault::VaultError);

    #[async_trait::async_trait]
    impl VaultStore for OneBadPage {
        async fn list_markdown_recursive(
            &self,
            rel_dir: &std::path::Path,
        ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
            self.list_markdown(rel_dir).await
        }
        async fn read_page(
            &self,
            _rel_path: &std::path::Path,
        ) -> Result<Option<lk_core::frontmatter::VaultPage>, lk_vault::VaultError> {
            Err(match &self.0 {
                lk_vault::VaultError::Frontmatter(m) => {
                    lk_vault::VaultError::Frontmatter(m.clone())
                }
                _ => lk_vault::VaultError::Io(std::io::Error::other("read failed")),
            })
        }

        async fn list_markdown(
            &self,
            rel_dir: &std::path::Path,
        ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
            Ok(vec![rel_dir.join("vector-db.md")])
        }
    }

    /// Unknown names on an unreadable page must not be treated as absent.
    #[tokio::test]
    async fn an_unreadable_registry_refuses_resolution_and_staging() {
        let dirs = VaultDirs::default();

        let unparseable = OneBadPage(lk_vault::VaultError::Frontmatter("bad".into()));
        assert!(
            ConceptDrafts::new()
                .resolve_identity("VectorDB", &unparseable, &dirs, ConceptPolicy::SupportedNew)
                .await
                .is_err()
        );
        assert!(
            ConceptDrafts::new()
                .stage(
                    &ExtractedConcept {
                        name: "VectorDB".into(),
                        category: None,
                        aliases: Vec::new(),
                    },
                    &unparseable,
                    &dirs,
                    ConceptPolicy::SupportedNew,
                )
                .await
                .is_err(),
            "a page this cannot read is not a page to re-render from the template"
        );

        let unreadable = OneBadPage(lk_vault::VaultError::Io(std::io::Error::other("x")));
        assert!(
            ConceptDrafts::new()
                .resolve_identity("VectorDB", &unreadable, &dirs, ConceptPolicy::SupportedNew)
                .await
                .is_err(),
            "a page nothing could read is not a page with no names"
        );
    }

    /// What the alias field on an extraction buys: a concept named differently by a second
    /// source lands on the page the first one created, instead of a rival page carrying half
    /// the citations and a synthesis of its own.
    ///
    /// The rejection half is the same property from the other side. An alias is a claim to
    /// answer to a name, and a name an established page already answers to is not a claim an
    /// extraction gets to make — granting it would be the duplicate-concept defect written
    /// deliberately, with citations of that name routed by read order afterwards.
    #[tokio::test]
    async fn an_alias_routes_a_later_name_and_never_takes_one_already_answered() {
        let dirs = VaultDirs::default();
        let empty = FailsOn("nothing reads this");
        let date = jiff::civil::date(2026, 1, 1);
        let mut drafts = ConceptDrafts::new();

        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Agent Capability".into(),
                    category: None,
                    aliases: vec!["에이전트 호출 가능 애플리케이션 단위".into()],
                },
                &empty,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("an empty vault stages cleanly");
        drafts.commit(staged, date);

        let by_alias = drafts
            .resolve_identity(
                "에이전트 호출 가능 애플리케이션 단위",
                &empty,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("resolving a registered alias reads nothing new");
        assert_eq!(
            by_alias.slug, "agent-capability",
            "the alias addresses the page the name created"
        );

        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Tool Exposure".into(),
                    category: None,
                    aliases: vec!["Agent Capability".into()],
                },
                &empty,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("an empty vault stages cleanly");
        assert!(
            staged.aliases.is_empty(),
            "a name an established page answers to is not an alias this may take"
        );
        drafts.commit(staged, date);
        assert_eq!(
            drafts
                .resolve_identity(
                    "Agent Capability",
                    &empty,
                    &dirs,
                    ConceptPolicy::SupportedNew
                )
                .await
                .expect("resolving reads nothing new")
                .slug,
            "agent-capability",
            "the established page keeps the name"
        );
        // The refusal is correct and it is also a page minted beside one that already held
        // the subject. Nothing downstream can see that afterwards — the two share no name —
        // so it is recorded here for whoever runs the drafts to report.
        let refusal = RefusedAlias {
            alias: "Agent Capability".into(),
            owner: "agent-capability".into(),
            minted: "tool-exposure".into(),
        };
        assert_eq!(drafts.refused_aliases(), std::slice::from_ref(&refusal));

        // And it rides on the page it names. That is what lets a caller report it in the
        // same step that writes the rival, so a batch that fails part-way reports exactly
        // the refusals whose pages are on disk.
        let pages = drafts
            .render_pages(
                &TemplateEngine::build(None).unwrap(),
                &dirs,
                lk_core::i18n::Locale::Ko,
            )
            .expect("the drafts render");
        let minted = pages
            .iter()
            .find(|page| page.path.as_ref().ends_with("tool-exposure.md"))
            .expect("the minted page is rendered");
        assert_eq!(minted.refused, [refusal]);
        assert!(
            pages
                .iter()
                .filter(|page| !std::ptr::eq(*page, minted))
                .all(|page| page.refused.is_empty()),
            "a refusal belongs to the page it minted and to no other"
        );
    }

    /// The merge a refusal suggests names two pages, and both have to exist when the line is
    /// printed. Where the owner was itself minted this run, the record rides on whichever of
    /// the two is written last rather than on the page it minted.
    #[tokio::test]
    async fn a_refusal_rides_on_the_later_of_the_two_pages_it_names() {
        let dirs = VaultDirs::default();
        let empty = FailsOn("nothing reads this");
        let date = jiff::civil::date(2026, 1, 1);
        let mut drafts = ConceptDrafts::new();

        for (name, aliases) in [
            ("Zeta Capability", vec!["Agent Capability".to_string()]),
            ("Tool Exposure", vec!["Agent Capability".to_string()]),
        ] {
            let staged = drafts
                .stage(
                    &ExtractedConcept {
                        name: name.into(),
                        category: None,
                        aliases,
                    },
                    &empty,
                    &dirs,
                    ConceptPolicy::SupportedNew,
                )
                .await
                .expect("an empty vault stages cleanly");
            drafts.commit(staged, date);
        }

        let pages = drafts
            .render_pages(
                &TemplateEngine::build(None).unwrap(),
                &dirs,
                lk_core::i18n::Locale::Ko,
            )
            .expect("the drafts render");
        let carrying: Vec<String> = pages
            .iter()
            .filter(|page| !page.refused.is_empty())
            .map(|page| page.path.to_string())
            .collect();
        assert_eq!(
            carrying,
            ["wiki/concepts/zeta-capability.md"],
            "the record belongs to the page written last, so the merge it suggests names \
             two pages that are both on disk by then"
        );
    }

    /// A batch that never commits wrote nothing, so it names nothing. `apply_concept_result`
    /// stages every concept before folding any, and a later read that fails abandons the
    /// whole batch — recording the refusal where it happens would print a merge for a page
    /// the run did not create.
    #[tokio::test]
    async fn a_batch_that_never_commits_names_no_rival() {
        let dirs = VaultDirs::default();
        let date = jiff::civil::date(2026, 1, 1);
        let mut drafts = ConceptDrafts::new();

        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Agent Capability".into(),
                    category: None,
                    aliases: vec![],
                },
                &FailsOn("nothing"),
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("stages cleanly");
        drafts.commit(staged, date);

        let refused_but_abandoned = drafts
            .stage(
                &ExtractedConcept {
                    name: "Tool Exposure".into(),
                    category: None,
                    aliases: vec!["Agent Capability".into()],
                },
                &FailsOn("nothing"),
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("stages cleanly");
        assert!(
            drafts.refused_aliases().is_empty(),
            "staging is not creating; nothing is reportable until the fold"
        );
        drop(refused_but_abandoned);
        assert!(drafts.refused_aliases().is_empty());
    }

    /// A page already on disk is written by nobody, so the record rides on the rival the
    /// moment it lands. Waiting for the owner's own write is what `drafts` alone could not
    /// tell apart: a concept cited again this run is a draft too, and anchoring on it put the
    /// rival on disk first — the retry then finds it established and records nothing, which
    /// is the loss this record exists to prevent.
    #[tokio::test]
    async fn a_refusal_against_a_page_already_on_disk_rides_on_the_rival() {
        struct OnDisk;
        #[async_trait::async_trait]
        impl VaultStore for OnDisk {
            async fn list_markdown_recursive(
                &self,
                rel_dir: &std::path::Path,
            ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
                self.list_markdown(rel_dir).await
            }
            async fn read_page(
                &self,
                rel_path: &std::path::Path,
            ) -> Result<Option<lk_core::frontmatter::VaultPage>, lk_vault::VaultError> {
                if !rel_path.to_string_lossy().contains("zeta-capability") {
                    return Ok(None);
                }
                Ok(Some(
                    lk_core::frontmatter::parse_page(
                        "---\ntype: concept\ntitle: \"Zeta Capability\"\naliases: [\"Agent Capability\"]\n---\n\n# Zeta Capability\n",
                    )
                    .expect("a page this test wrote"),
                ))
            }
            async fn list_markdown(
                &self,
                rel_dir: &std::path::Path,
            ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
                Ok(vec![rel_dir.join("zeta-capability.md")])
            }
        }

        let dirs = VaultDirs::default();
        let date = jiff::civil::date(2026, 1, 1);
        let mut drafts = ConceptDrafts::new();

        // The established concept, cited again today — a draft as well as a page on disk.
        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Zeta Capability".into(),
                    category: None,
                    aliases: Vec::new(),
                },
                &OnDisk,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("the established page reads cleanly");
        drafts.commit(staged, date);

        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Tool Exposure".into(),
                    category: None,
                    aliases: vec!["Agent Capability".into()],
                },
                &OnDisk,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("the rival stages cleanly");
        drafts.commit(staged, date);

        let carrying: Vec<String> = drafts
            .render_pages(
                &TemplateEngine::build(None).unwrap(),
                &dirs,
                lk_core::i18n::Locale::Ko,
            )
            .expect("the drafts render")
            .iter()
            .filter(|page| !page.refused.is_empty())
            .map(|page| page.path.to_string())
            .collect();
        assert_eq!(
            carrying,
            ["wiki/concepts/tool-exposure.md"],
            "the owner is on disk already, so the record belongs to the page whose write \
             establishes the rival — the one that sorts FIRST here"
        );
    }

    /// A name an abandoned batch resolved is a claim, not a page. The claim stays so every
    /// later spelling routes the same way, and an alias refused against it names an owner
    /// nothing ever wrote — a merge the operator could not run.
    #[tokio::test]
    async fn a_refusal_naming_an_owner_no_page_was_written_for_is_not_carried() {
        let dirs = VaultDirs::default();
        let date = jiff::civil::date(2026, 1, 1);
        let mut drafts = ConceptDrafts::new();

        let abandoned = drafts
            .stage(
                &ExtractedConcept {
                    name: "Agent Capability".into(),
                    category: None,
                    aliases: Vec::new(),
                },
                &FailsOn("agent-capability"),
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await;
        assert!(
            abandoned.is_err(),
            "the read fails after the name is claimed"
        );

        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Tool Exposure".into(),
                    category: None,
                    aliases: vec!["Agent Capability".into()],
                },
                &FailsOn("agent-capability"),
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("the later batch stages cleanly");
        assert!(
            staged.aliases.is_empty(),
            "the claim owns the name, so the alias is refused"
        );
        drafts.commit(staged, date);

        let pages = drafts
            .render_pages(
                &TemplateEngine::build(None).unwrap(),
                &dirs,
                lk_core::i18n::Locale::Ko,
            )
            .expect("the drafts render");
        assert!(
            pages.iter().all(|page| page.refused.is_empty()),
            "no page was written for the owner, so no line may offer to merge into it"
        );
    }

    /// A page on disk is not a rival this run created, and the record is what a person is
    /// told to delete. A source that conflates two ESTABLISHED concepts refuses an alias for
    /// the same reason a new page does — and offering to merge them there would fold one
    /// away on the strength of one source's confusion.
    #[tokio::test]
    async fn an_extraction_that_conflates_two_established_pages_names_no_rival() {
        struct Holds(&'static str);
        #[async_trait::async_trait]
        impl VaultStore for Holds {
            async fn list_markdown_recursive(
                &self,
                rel_dir: &std::path::Path,
            ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
                self.list_markdown(rel_dir).await
            }
            async fn read_page(
                &self,
                rel_path: &std::path::Path,
            ) -> Result<Option<lk_core::frontmatter::VaultPage>, lk_vault::VaultError> {
                if !rel_path.to_string_lossy().contains(self.0) {
                    return Ok(None);
                }
                Ok(Some(
                    lk_core::frontmatter::parse_page(
                        "---\ntype: concept\ntitle: \"RAG\"\naliases: [\"RAG\"]\n---\n\n# RAG\n",
                    )
                    .expect("a page this test wrote"),
                ))
            }
            async fn list_markdown(
                &self,
                _rel_dir: &std::path::Path,
            ) -> Result<Vec<std::path::PathBuf>, lk_vault::VaultError> {
                Ok(Vec::new())
            }
        }

        let dirs = VaultDirs::default();
        let date = jiff::civil::date(2026, 1, 1);
        let mut drafts = ConceptDrafts::new();

        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Vector DB".into(),
                    category: None,
                    aliases: vec![],
                },
                &FailsOn("nothing"),
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("stages cleanly");
        drafts.commit(staged, date);

        // `rag` is on disk, so the extraction's own name routes to it and nothing is minted;
        // the alias it also claimed belongs to the page created above.
        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "RAG".into(),
                    category: None,
                    aliases: vec!["Vector DB".into()],
                },
                &Holds("rag"),
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .expect("stages cleanly");
        drafts.commit(staged, date);

        assert!(
            drafts.refused_aliases().is_empty(),
            "an established page is not a rival this run minted: {:?}",
            drafts.refused_aliases()
        );
    }

    #[tokio::test]
    async fn reingest_preserves_declared_category_and_only_fills_absence() {
        for (stored, first, second, expected) in [
            ("category: null\n", None, None, serde_json::json!(null)),
            (
                "category: null\n",
                Some("ai-ml"),
                Some("tools"),
                serde_json::json!(null),
            ),
            (
                "category: \"\"\n",
                Some("ai-ml"),
                None,
                serde_json::json!(""),
            ),
            (
                "category: security\n",
                Some("ai-ml"),
                Some("tools"),
                serde_json::json!("security"),
            ),
            ("", Some("ai-ml"), Some("tools"), serde_json::json!("ai-ml")),
            ("", None, Some("tools"), serde_json::json!("tools")),
        ] {
            let original = format!(
                "---\ntype: concept\ntitle: Stored\n{stored}---\n# Stored\n\n## Synthesis\n\n## Sources\n\n## Related\n"
            );
            let reader =
                lk_vault::InMemoryVault::new().with_page("wiki/concepts/stored.md", &original);
            let dirs = VaultDirs::default();
            let mut drafts = ConceptDrafts::new();
            for category in [first, second] {
                let staged = drafts
                    .stage(
                        &ExtractedConcept {
                            name: "Stored".into(),
                            aliases: vec![],
                            category: category.map(String::from),
                        },
                        &reader,
                        &dirs,
                        ConceptPolicy::SupportedNew,
                    )
                    .await
                    .unwrap();
                drafts.commit(staged, jiff::civil::date(2026, 10, 19));
            }
            let rendered = drafts
                .render_pages(&TemplateEngine::build(None).unwrap(), &dirs, Locale::En)
                .unwrap();
            let page = lk_core::frontmatter::parse_page(&rendered[0].content).unwrap();
            assert_eq!(
                page.frontmatter.get("category"),
                Some(&expected),
                "stored={stored:?}, first={first:?}, second={second:?}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_declared_category_refuses_staging() {
        let reader = lk_vault::InMemoryVault::new().with_page(
            "wiki/concepts/stored.md",
            "---\ntype: concept\ntitle: Stored\ncategory: [security]\n---\n# Stored\n",
        );
        let mut drafts = ConceptDrafts::new();
        let result = drafts
            .stage(
                &ExtractedConcept {
                    name: "Stored".into(),
                    aliases: vec!["Unclaimed".into()],
                    category: None,
                },
                &reader,
                &VaultDirs::default(),
                ConceptPolicy::SupportedNew,
            )
            .await;
        assert!(
            matches!(result, Err(PipelineError::Render(message)) if message.contains("category must be a string or null"))
        );
        assert!(
            drafts
                .render_pages(
                    &TemplateEngine::build(None).unwrap(),
                    &VaultDirs::default(),
                    Locale::En
                )
                .unwrap()
                .is_empty()
        );
        let valid = drafts
            .stage(
                &ExtractedConcept {
                    name: "Unclaimed".into(),
                    aliases: vec![],
                    category: None,
                },
                &reader,
                &VaultDirs::default(),
                ConceptPolicy::SupportedNew,
            )
            .await
            .unwrap();
        assert_eq!(valid.identity().slug, "unclaimed");
    }

    #[tokio::test]
    async fn reingest_preserves_retirement_review_tags_and_authored_metadata() {
        let path = "wiki/concepts/stored.md";
        let original = "---\ntype: concept\ntitle: Stored\naliases: [Stored]\nknowledge_status: retired\nknowledge_review: wiki/explorations/gap.md\ntags: [security, 인증정보]\nscope: {environment: production}\nsource_count: 1\n---\n# Stored\n\n## Synthesis\nOriginal judgment.\n\n## Sources\n\n## Related\n";
        let reader = lk_vault::InMemoryVault::new().with_page(path, original);
        let dirs = VaultDirs::default();
        let mut drafts = ConceptDrafts::new();
        let staged = drafts
            .stage(
                &ExtractedConcept {
                    name: "Stored".into(),
                    aliases: vec!["New form".into()],
                    category: None,
                },
                &reader,
                &dirs,
                ConceptPolicy::SupportedNew,
            )
            .await
            .unwrap();
        drafts.commit(staged, jiff::civil::date(2026, 10, 19));
        let rendered = drafts
            .render_pages(&TemplateEngine::build(None).unwrap(), &dirs, Locale::En)
            .unwrap();
        let page = lk_core::frontmatter::parse_page(&rendered[0].content).unwrap();
        let before = lk_core::frontmatter::parse_page(original).unwrap();
        for key in [
            "knowledge_status",
            "knowledge_review",
            "tags",
            "scope",
            "source_count",
        ] {
            assert_eq!(
                page.frontmatter.get(key),
                before.frontmatter.get(key),
                "{key}"
            );
        }
        assert_eq!(rendered[0].expected_original, Some(Some(original.into())));
        assert!(page.body.contains("Original judgment."));
        assert!(
            page.frontmatter
                .get("aliases")
                .unwrap()
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("New form"))
        );
    }

    /// The property every caller that stages a batch before folding it relies on — and the
    /// reason `Pipeline::plan`, `plan_documents` and `apply_concept_result` all read every
    /// concept before committing any. `render_pages` emits the accumulator unconditionally,
    /// so a fold that survived a failed batch would write concept pages for an origin page
    /// the failed run never wrote.
    #[tokio::test]
    async fn a_failed_stage_leaves_the_drafts_untouched() {
        let dirs = VaultDirs::default();
        let reader = FailsOn("second");
        let mut drafts = ConceptDrafts::new();

        let first = ExtractedConcept {
            name: "First".into(),
            category: None,
            aliases: Vec::new(),
        };
        let second = ExtractedConcept {
            name: "Second".into(),
            category: None,
            aliases: Vec::new(),
        };
        let staged = drafts
            .stage(&first, &reader, &dirs, ConceptPolicy::SupportedNew)
            .await
            .unwrap();
        assert!(
            drafts
                .stage(&second, &reader, &dirs, ConceptPolicy::SupportedNew)
                .await
                .is_err()
        );
        assert!(
            drafts.drafts.is_empty(),
            "staging alone must fold nothing, so the batch can be abandoned whole"
        );
        assert!(
            drafts
                .stage(&first, &reader, &dirs, ConceptPolicy::ExistingOnly)
                .await
                .is_err(),
            "a reserved name from an abandoned batch is not a published owner"
        );

        let date = jiff::civil::date(2026, 5, 23);
        drafts.commit(staged, date);
        assert_eq!(drafts.drafts.len(), 1, "only what the caller commits lands");
    }

    #[test]
    fn capture_section_finds_body_under_any_locale_heading() {
        // A page authored under Ko has `## 핵심`. After a locale switch to En the
        // capture must still find it (searched across all locale headings), so the
        // LLM-authored body is preserved rather than silently wiped.
        let ko_page = "# RAG\n\n## 핵심\n\nKorean-authored synthesis body.\n\n## 출처\n";
        let captured = capture_section(ko_page, |s| s.concept_synthesis);
        assert_eq!(
            captured.as_deref(),
            Some("Korean-authored synthesis body."),
            "synthesis body authored under Ko must be found regardless of current locale"
        );

        // And the En heading on an En-authored page is found too.
        let en_page = "# RAG\n\n## Synthesis\n\nEnglish body.\n\n## Sources\n";
        assert_eq!(
            capture_section(en_page, |s| s.concept_synthesis).as_deref(),
            Some("English body.")
        );

        // Empty section → None (so a re-render doesn't splice a blank body).
        let empty = "# RAG\n\n## 핵심\n\n\n## 출처\n";
        assert!(capture_section(empty, |s| s.concept_synthesis).is_none());
    }

    /// The review references a synthesis publication recorded describe that synthesis, so a
    /// re-render that keeps the synthesis keeps them, or the callout would outlive its record.
    #[test]
    fn a_rerender_keeps_the_review_record_of_the_synthesis_it_preserves() {
        let record =
            "{\"wiki/explorations/gap\u{7f}.md\":{\"kind\":\"evidence-gap\",\"revision\":\"r\"}}";
        let draft = ConceptDraft {
            original: None,
            slug: "rag".into(),
            name: "RAG".into(),
            category: ConceptCategory::Unassigned,
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 2,
            preserved_llm_inputs: BTreeMap::from([
                ("synthesis".into(), "digest".into()),
                ("synthesis_done".into(), "digest".into()),
                (field::SYNTHESIS_REVIEWS.into(), record.into()),
            ]),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: Some("An answered synthesis.".into()),
            synthesis_evidence: None,
            preserved_sources: None,
            preserved_related: None,
            aliases: Vec::new(),
        };
        let engine = TemplateEngine::build(None).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::En)
            .unwrap();
        let parsed = lk_core::frontmatter::parse_page(&page.content).unwrap();
        assert_eq!(
            parsed.frontmatter.fields["llm_inputs"]["synthesis_reviews"], record,
            "{}",
            page.content
        );
    }

    /// The bodies a rerender splices back keep the record that Lore wrote them while they
    /// still match it, whatever the template; a record the page's body no longer matches is
    /// not carried.
    #[test]
    fn a_rerender_carries_the_provenance_of_the_bodies_it_preserves() {
        let synthesis = "An answered synthesis.";
        let record = serde_json::to_string(&BTreeMap::from([
            ("Synthesis", lk_vault::generated_body_digest(synthesis)),
            (
                "Related",
                lk_vault::generated_body_digest("An authored list."),
            ),
        ]))
        .unwrap();
        let draft = ConceptDraft {
            original: None,
            slug: "rag".into(),
            name: "RAG".into(),
            category: ConceptCategory::Unassigned,
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 2,
            preserved_llm_inputs: BTreeMap::from([
                ("synthesis".into(), "digest".into()),
                (field::GENERATED_SECTIONS.into(), record),
            ]),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: Some(synthesis.into()),
            synthesis_evidence: None,
            preserved_sources: None,
            preserved_related: Some("An edited list.".into()),
            aliases: Vec::new(),
        };
        // A template that emits every input it receives cannot carry the stale entry either.
        let directory = tempfile::tempdir().unwrap();
        let template = include_str!("../../../templates/concept.md.jinja");
        let emitting = template.replace(
            "{%- if llm_inputs.synthesis %}",
            "{%- for key, value in llm_inputs|items %}{%- if key != 'synthesis' and key != 'synthesis_done' %}\n  {{ key }}: {{ value | tojson }}{%- endif %}{%- endfor %}\n{%- if llm_inputs.synthesis %}",
        );
        assert_ne!(emitting, template);
        std::fs::write(directory.path().join("concept.md.jinja"), emitting).unwrap();
        for engine in [
            TemplateEngine::build(None).unwrap(),
            TemplateEngine::build(Some(directory.path())).unwrap(),
        ] {
            let page = draft
                .render(&engine, &VaultDirs::default(), Locale::En)
                .unwrap();
            let parsed = lk_core::frontmatter::parse_page(&page.content).unwrap();
            assert_eq!(
                lk_vault::generated_sections(&parsed),
                BTreeMap::from([(
                    "Synthesis".to_owned(),
                    lk_vault::generated_body_digest(synthesis)
                )]),
                "{}",
                page.content
            );
        }
    }

    /// Which bodies Lore wrote is Rust's record alone: a template that emits the field itself,
    /// even with a digest the spliced body matches, vouches for nothing.
    #[test]
    fn a_template_emitted_provenance_record_never_survives_a_rerender() {
        let synthesis = "An answered synthesis.";
        let draft = ConceptDraft {
            original: None,
            slug: "rag".into(),
            name: "RAG".into(),
            category: ConceptCategory::Unassigned,
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 2,
            preserved_llm_inputs: BTreeMap::from([("synthesis".into(), "digest".into())]),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: Some(synthesis.into()),
            synthesis_evidence: None,
            preserved_sources: None,
            preserved_related: None,
            aliases: Vec::new(),
        };
        let directory = tempfile::tempdir().unwrap();
        let template = include_str!("../../../templates/concept.md.jinja");
        let record = serde_json::to_string(&BTreeMap::from([(
            "Synthesis",
            lk_vault::generated_body_digest(synthesis),
        )]))
        .unwrap();
        let emitting = template.replace(
            "{%- if llm_inputs.synthesis %}",
            &format!(
                "\n  generated_sections: {}\n{{%- if llm_inputs.synthesis %}}",
                lk_core::concept::yaml_scalar(&record)
            ),
        );
        assert_ne!(emitting, template);
        std::fs::write(directory.path().join("concept.md.jinja"), emitting).unwrap();
        let engine = TemplateEngine::build(Some(directory.path())).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::En)
            .unwrap();
        let parsed = lk_core::frontmatter::parse_page(&page.content).unwrap();
        assert!(
            lk_vault::generated_sections(&parsed).is_empty(),
            "{}",
            page.content
        );
    }

    /// A synthesis input `backlinks-sync` already recorded is that sweep's promise of a
    /// rewrite, and the queued task reads it as its cache key. A grounding seeded into the
    /// empty section is not an answer to it, so the record stands as written.
    #[test]
    fn a_recorded_synthesis_input_outranks_a_grounding_seeded_this_run() {
        let draft = ConceptDraft {
            original: None,
            slug: "rag".into(),
            name: "RAG".into(),
            category: ConceptCategory::Unassigned,
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 2,
            preserved_llm_inputs: BTreeMap::from([("synthesis".into(), "recorded".into())]),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: Some("A sentence one source grounded.".into()),
            synthesis_evidence: Some("grounded".into()),
            preserved_sources: None,
            preserved_related: None,
            aliases: Vec::new(),
        };
        let engine = TemplateEngine::build(None).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::Ko)
            .unwrap();
        assert!(
            page.content.contains(r#"synthesis: "recorded""#),
            "the recorded input must survive:\n{}",
            page.content
        );
        assert!(
            !page.content.contains("synthesis_done:"),
            "a grounding answers nothing the sweep recorded:\n{}",
            page.content
        );
    }

    #[test]
    fn rendered_frontmatter_escapes_quotes_in_name() {
        let draft = ConceptDraft {
            original: None,
            slug: "rag".into(),
            name: r#"RAG: "Retrieval" Augmented"#.into(),
            category: ConceptCategory::Assigned("ai-ml".into()),
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 0,
            preserved_llm_inputs: BTreeMap::new(),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: None,
            synthesis_evidence: None,
            preserved_sources: None,
            preserved_related: None,
            aliases: Vec::new(),
        };
        let engine = TemplateEngine::build(None).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::Ko)
            .unwrap();
        // `| tojson` escapes inner quotes so the YAML title stays valid, rather than raw
        // `title: "RAG: "Retrieval"..."` which would break parsing.
        assert!(
            page.content
                .contains(r#"title: "RAG: \"Retrieval\" Augmented""#),
            "title not properly escaped:\n{}",
            page.content
        );
        assert!(
            page.content.contains(r#"category: "ai-ml""#),
            "category should appear in frontmatter as a JSON-quoted string:\n{}",
            page.content
        );
    }

    #[test]
    fn preserved_sections_are_spliced_back_into_rendered_page() {
        let draft = ConceptDraft {
            original: None,
            slug: "rag".into(),
            name: "RAG".into(),
            category: ConceptCategory::Assigned("ai-ml".into()),
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 3,
            preserved_llm_inputs: BTreeMap::new(),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: Some(
                "Retrieval-Augmented Generation enriches an LLM prompt with retrieved context."
                    .into(),
            ),
            synthesis_evidence: None,
            preserved_sources: Some(
                "- [d1](../../daily/x/2026-05-01.md)\n- [d2](../../daily/x/2026-05-02.md)".into(),
            ),
            preserved_related: Some("- [Vector Search](vector-search.md)".into()),
            aliases: Vec::new(),
        };
        let engine = TemplateEngine::build(None).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::Ko)
            .unwrap();
        assert!(
            page.content
                .contains("Retrieval-Augmented Generation enriches an LLM prompt"),
            "synthesis body must survive re-render:\n{}",
            page.content
        );
        assert!(
            page.content.contains("- [d2](../../daily/x/2026-05-02.md)"),
            "sources body must survive re-render:\n{}",
            page.content
        );
        assert!(
            page.content.contains("- [Vector Search](vector-search.md)"),
            "related body must survive re-render:\n{}",
            page.content
        );
        assert!(
            page.content.contains("source_count: 3"),
            "an established source_count must survive ingest re-render, not reset to 0 \
             (backlinks-sync owns the value):\n{}",
            page.content
        );
    }

    #[test]
    fn category_omitted_when_none() {
        let draft = ConceptDraft {
            original: None,
            slug: "test".into(),
            name: "Test".into(),
            category: ConceptCategory::Unassigned,
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 0,
            preserved_llm_inputs: BTreeMap::new(),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: None,
            synthesis_evidence: None,
            preserved_sources: None,
            preserved_related: None,
            aliases: Vec::new(),
        };
        let engine = TemplateEngine::build(None).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::Ko)
            .unwrap();
        assert!(
            !page.content.contains("category"),
            "category field must be absent when None:\n{}",
            page.content
        );
        assert!(
            page.content.contains("source_count: 0"),
            "source_count must still render correctly:\n{}",
            page.content
        );
    }

    #[test]
    fn aliases_survive_render() {
        // A synonym registered by a human or `/lore-wiki audit` (so the concept registry
        // resolves to the canonical page) must NOT be wiped when a later ingest re-renders
        // the concept. The title is always the first alias; preserved synonyms follow.
        let draft = ConceptDraft {
            original: None,
            slug: "retrieval-augmented-generation".into(),
            name: "Retrieval Augmented Generation".into(),
            category: ConceptCategory::Unassigned,
            first_seen: jiff::civil::date(2026, 5, 1),
            last_seen: jiff::civil::date(2026, 5, 1),
            source_count: 0,
            preserved_llm_inputs: BTreeMap::new(),
            preserved_metadata: BTreeMap::new(),
            preserved_synthesis: None,
            synthesis_evidence: None,
            preserved_sources: None,
            preserved_related: None,
            aliases: vec!["RAG".into()],
        };
        let engine = TemplateEngine::build(None).unwrap();
        let page = draft
            .render(&engine, &VaultDirs::default(), Locale::Ko)
            .unwrap();
        let rendered = lk_core::frontmatter::parse_page(&page.content).unwrap();
        assert_eq!(
            rendered.frontmatter.get("aliases"),
            Some(&serde_json::json!([
                "Retrieval Augmented Generation",
                "RAG"
            ])),
            "registered aliases must survive in order, independently of YAML spacing"
        );
    }
}
