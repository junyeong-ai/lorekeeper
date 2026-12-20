//! Re-derive every concept page's evidence-dependent state from the actual link graph —
//! this module is the single source-of-truth for all of it. A concept's evidence is the set
//! of pages that cite it. The bounded `## <Sources>` discovery instruction, frontmatter
//! `source_count`, and `llm_inputs.synthesis` input share this authority. Complete citations
//! are exposed through prepared discovery, never a second exhaustive list on every concept.
//! The input determines what its `## <Synthesis>` is owed against. Ingest writes none of
//! them — it renders the sources heading empty, preserves the on-disk count verbatim
//! (0 for a new page), and carries the
//! recorded input through unchanged — so this sync is what makes them correct. Manual edits
//! (a daily page gains or loses a concept link) and source-page deletions are reflected on
//! the next run.
//!
//! Pure set comparison: no heuristics, no LLM, no per-source rules. An eligible source
//! contributes evidence iff its body links resolve to the concept.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use lk_core::concept::{Citation, citation_digest};
use lk_core::config::VaultDirs;
use lk_core::frontmatter;
use lk_vault::{
    MutationPlan, MutationSession, clear_llm_input, record_llm_input, replace_section,
    resolve_section, set_frontmatter_field,
};
use serde::Serialize;

use crate::GraphError;
use lk_vault::EvidenceHold;

mod capture_change;
use crate::scan::{ScannedPage, VaultExistence};
use lk_core::vault_path::is_concept_page;

/// Outcome of one concept page's reconciliation.
#[derive(Debug, Clone, Serialize)]
pub struct ConceptUpdate {
    /// Vault-relative path of the concept page that was (or would be) updated.
    pub path: PathBuf,
    /// Exact additions when the prior complete legacy list is available; otherwise null.
    pub added: Option<Vec<String>>,
    /// Exact removals when the prior complete legacy list is available; otherwise null.
    pub removed: Option<Vec<String>>,
}

/// A concept page whose written synthesis was taken as the answer for the evidence it
/// carries.
#[derive(Debug, Clone, Serialize)]
pub struct AdoptedSynthesis {
    pub path: PathBuf,
    /// How many pages cite the concept.
    ///
    /// Carried because adoption is only obviously right at ONE: the prose was written from
    /// the single source that exists. Above one it is a deferral — a January sentence
    /// standing as the answer for a set spanning six months — and `lore doctor` reads the
    /// page as fully answered, so nothing else would ever say so. Naming the count turns a
    /// silent deferral into a list an operator can act on.
    pub citations: usize,
}

/// A concept page whose synthesis was written against a citation set the page no longer
/// carries — or against none at all. The work this sweep hands to the LLM queue.
#[derive(Debug, Clone, Serialize)]
pub struct ConceptResynthesis {
    /// Vault-relative path of the concept page.
    pub path: PathBuf,
    /// The synthesis heading as the page spells it, so a result lands where the page can
    /// receive it even when `vault.locale` has moved since the page was written.
    pub anchor: String,
    /// The related-concepts heading, spelled the same way, or `None` where the page carries
    /// none.
    ///
    /// A concept's relations answer to the same evidence its synthesis does — which other
    /// concepts the citing material relates this one to — so they are owed by the same move
    /// and written by the same act. Carrying the heading here is what lets one task fill both
    /// sections under one marker; without it the writer would have to resolve a heading from
    /// the locale table, which is the coupling `anchor` exists to remove. `None` where the
    /// page has no such section: `replace_section` leaves a page unchanged when the heading is
    /// absent, so a writer handed one would report a write that never happened.
    pub related_anchor: Option<String>,
    /// The pages citing this concept, sorted — the evidence the rewritten synthesis
    /// answers to.
    pub citations: Vec<Citation>,
    /// The bodies the rewrite will REPLACE — one entry per section it writes that holds
    /// one, in the order it writes them.
    ///
    /// Every other LLM-owned section names what a re-render is about to discard
    /// (`llm_cache::SectionDecision::discarding`), because a body somebody wrote without
    /// recording it is not recoverable once the page is rewritten — and these two are the
    /// sections most likely to hold exactly that, since a human or `/lore-wiki add` authors
    /// them at creation. One act writes both, so both are reported: naming only the
    /// synthesis left an authored relations body to be replaced in silence, which is the
    /// loss the report exists to prevent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub discarding: Vec<DiscardedBody>,
}

/// A section body a rewrite will replace, under the heading the page spells it with.
#[derive(Debug, Clone, Serialize)]
pub struct DiscardedBody {
    /// The heading as the page spells it, without the `## ` marker.
    pub heading: String,
    /// The body text, trimmed. The page is the only copy.
    pub body: String,
}

/// Outcome of a backlinks-sync run (a mutating operation), mirroring `MergeResult`:
/// domain-module operation outcomes are `*Result`; the CLI presentation wrapper is
/// `output::BacklinksSyncReport`.
#[derive(Debug, Default, Serialize)]
pub struct BacklinksSyncResult {
    /// Concept pages whose derived state differed and was rewritten (or would be,
    /// under `--dry-run`).
    pub updated: Vec<ConceptUpdate>,
    /// Count of concept pages whose derived state was already correct.
    pub unchanged: usize,
    /// Concept pages whose written synthesis was adopted as the answer for the evidence they
    /// carry, because they had recorded no input before this run. Reported so an upgrade says
    /// what it decided rather than leaving it to be discovered.
    pub adopted: Vec<AdoptedSynthesis>,
    /// Concept pages whose recorded synthesis input was withdrawn: nothing cites them any
    /// more, and the input was never answered, so the rewrite it promised can never be
    /// written. Reported because a queued task for one is about to stop being work.
    pub withdrawn: Vec<PathBuf>,
    /// Concept pages whose `## <Synthesis>` has not been written against the citation set
    /// the page now carries. Reported rather than acted on here: this crate computes what
    /// is true of the vault and never calls an LLM, so the caller is what turns the list
    /// into queued work.
    ///
    /// Independent of `updated` — a page whose sources were already correct can still be
    /// owed a synthesis, because writing the section is a separate act from deriving the
    /// evidence it answers to.
    pub resynthesize: Vec<ConceptResynthesis>,
    /// Concept pages that could not record their derived state: they carry no frontmatter
    /// block, one that will not parse, an `llm_inputs` mapping no key can be added to, or no
    /// declared concept type where a new typed synthesis is required. Reported rather than
    /// silently skipped; these pages remain unchanged and the command exits non-zero while any
    /// remain.
    /// Skipped rather than fatal, because aborting mid-sweep leaves every page already written
    /// synced and every page after it not, and one corrupt page blocks it forever.
    ///
    /// Always serialized. This list IS the command's verdict, so omitting it when empty hides
    /// the field on exactly the clean runs a consumer sees most, where `undefined` reads as
    /// neither empty nor absent.
    pub skipped: Vec<PathBuf>,
    /// Cited concept pages carrying no synthesis heading. Their discovery body and count ARE
    /// written — the two facts are independent — but nothing can be owed against evidence the
    /// page has nowhere to answer.
    pub headless: Vec<PathBuf>,
    /// Custom Sources bodies retained verbatim while derived count/input reconcile.
    pub preserved_sources: Vec<PathBuf>,
    /// Concept pages whose evidence is held (`lk_vault::EvidenceHold`), with what holds each. They stay
    /// as recorded — sources, count and synthesis input — until the originals are restored,
    /// and the command exits non-zero while any remain. Always serialized, like `skipped`.
    pub held: BTreeMap<PathBuf, BTreeSet<EvidenceHold>>,
    /// Whether this was a dry run (no writes were performed).
    pub dry_run: bool,
}

/// The evidence one derivation answers for the concepts in its scope, keyed by scanned path.
#[derive(Debug, Default)]
pub struct DerivedEvidence {
    /// Each derivable concept's current citations, including empty sets.
    pub citations: BTreeMap<PathBuf, Vec<Citation>>,
    /// The concepts whose evidence is held, with what holds each. They have no entry in
    /// `citations`: a held concept is not one with no evidence.
    pub held: BTreeMap<PathBuf, BTreeSet<EvidenceHold>>,
}

/// Recompute the `## <Sources>` section on every `{wiki}/concepts/{slug}.md` page from
/// the incoming links observed in `pages`, and rewrite any page whose section
/// differs. Returns the diff per page plus a count of pages that needed no change.
///
/// `dry_run = true` skips all writes but still reports what would change. Re-running
/// the command after a real run is a no-op: the sources block is generated by the
/// same routine that compares against it.
///
/// Takes no locale: the existing Sources heading selects the discovery instruction's
/// language. A page carrying no supported heading is not given one; its count and synthesis
/// input are still recorded.
/// Whether this sweep records the input a concept's synthesis is owed against.
///
/// The input is a promise that something will answer it: `lore doctor` reports a recorded
/// input with no matching answer, and nothing re-renders a concept page's markers from
/// scratch, so an input written where no drain can ever run is a finding that never clears.
/// A run with no LLM plane behind it therefore keeps the citation bookkeeping and writes no
/// promise — the same reason a concept nothing cites records nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SynthesisPolicy {
    Record,
    Skip,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum CitationTarget {
    Existing(PathBuf),
    Missing(String),
    Outside(String),
}

fn citation_context(
    root: &Path,
    canonical_root: &Path,
    page: &ScannedPage,
) -> Result<BTreeSet<CitationTarget>, GraphError> {
    page.outgoing
        .iter()
        .map(|link| {
            if link.id.is_none() {
                return Ok(CitationTarget::Outside(link.dest.clone()));
            }
            match lk_core::fs::canonicalize(root.join(&link.dest)) {
                Ok(target) => {
                    if !target.starts_with(canonical_root) {
                        return Err(GraphError::Io(format!(
                            "citation target escapes vault: {}",
                            link.dest
                        )));
                    }
                    Ok(CitationTarget::Existing(target))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(CitationTarget::Missing(link.dest.clone()))
                }
                Err(error) => Err(GraphError::Io(error.to_string())),
            }
        })
        .collect()
}

/// Keep every scanned address for navigation, but count each verified source owner once.
/// Canonical paths collapse symlink spellings without collapsing distinct hard-link entries.
struct CitationSource<'a> {
    page: &'a ScannedPage,
    owner: PathBuf,
    aliases: Vec<&'a ScannedPage>,
}

fn citation_sources<'a>(
    pages: &'a [ScannedPage],
    root: &Path,
    dirs: &VaultDirs,
    existence: &VaultExistence,
) -> Result<Vec<CitationSource<'a>>, GraphError> {
    let canonical_root =
        lk_core::fs::canonicalize(root).map_err(|e| GraphError::Io(e.to_string()))?;
    let owner = |page: &ScannedPage| {
        existence
            .owner(&page.id)
            .expect("existence names every page")
    };
    // Source role belongs to the verified owner, not whichever eligible alias exposes it.
    // Owners collapse symlinks while keeping distinct hard-link entries distinct.
    let concept_owners = pages
        .iter()
        .filter(|page| {
            is_concept_page(&page.path, dirs) || page.format.as_deref() == Some("concept")
        })
        .map(owner)
        .collect::<BTreeSet<_>>();
    let mut groups: BTreeMap<PathBuf, Vec<&ScannedPage>> = BTreeMap::new();
    for page in pages
        .iter()
        .filter(|page| crate::scan::is_citation_origin(page, dirs, existence))
    {
        let owner = owner(page);
        let canonical = canonical_root.join(owner);
        if is_concept_page(owner, dirs) || concept_owners.contains(owner) {
            continue;
        }
        if page.revision.is_none() {
            return Err(GraphError::UnreadableSource(page.path.clone()));
        }
        groups.entry(canonical).or_default().push(page);
    }

    let mut sources = Vec::with_capacity(groups.len());
    for (canonical, mut aliases) in groups {
        aliases.sort_by(|a, b| a.path.cmp(&b.path));
        let first = aliases[0];
        if aliases.len() > 1 {
            let raw =
                std::fs::read_to_string(&canonical).map_err(|e| GraphError::Io(e.to_string()))?;
            let parsed = frontmatter::parse_page(&raw)
                .map_err(|_| GraphError::UnreadableSource(first.path.clone()))?;
            let revision = lk_core::concept::source_revision(&parsed);
            let first_destinations = citation_context(root, &canonical_root, first)?;
            for alias in &aliases {
                // Relative links can mean different things at two readable spellings. Choosing
                // one or unioning both would silently change the evidence attributed to this file.
                let alias_raw = std::fs::read_to_string(
                    lk_vault::page_path(root, &alias.path)
                        .map_err(|e| GraphError::Io(e.to_string()))?,
                )
                .map_err(|e| GraphError::Io(e.to_string()))?;
                if alias_raw != raw
                    || alias.revision.as_deref() != Some(revision.as_str())
                    || alias.rss_evidence != first.rss_evidence
                    || citation_context(root, &canonical_root, alias)? != first_destinations
                {
                    return Err(GraphError::Io(format!(
                        "source aliases have conflicting citation contexts: {} and {}",
                        first.path.display(),
                        alias.path.display()
                    )));
                }
            }
        }
        let direct = canonical
            .strip_prefix(&canonical_root)
            .map_err(|e| GraphError::Io(e.to_string()))?;
        sources.push(CitationSource {
            page: aliases
                .iter()
                .copied()
                .find(|page| page.path == direct)
                .unwrap_or(first),
            owner: canonical,
            aliases,
        });
    }
    sources.sort_by(|a, b| a.page.id.cmp(&b.page.id));
    Ok(sources)
}

fn incoming_citations(
    sources: &[CitationSource<'_>],
    existence: &VaultExistence,
    target_owners: &BTreeMap<&str, PathBuf>,
) -> BTreeMap<PathBuf, BTreeSet<String>> {
    // Reverse index: verified target owner → sorted set of source page ids that cite it.
    // Each link already carries its resolved page id (scan resolves every destination
    // against its page's location), so crediting is a set-membership check — source_count,
    // complete citation discovery and synthesis use this same set. Only non-concept content
    // pages count as sources (`is_valid_source`); a concept→concept link belongs in
    // `## Related`, and navigation pages aren't sources. BTreeMap/BTreeSet keep the
    // complete evidence projection deterministic.
    // `sources` contains one validated owner per eligible physical origin.
    let mut incoming: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for source in sources {
        let page = source.page;
        for target in page
            .outgoing
            .iter()
            .filter_map(|link| existence.reached(link))
        {
            // Self-references are excluded for the same reason the graph excludes
            // self-edges.
            if target != page.id && existence.is_knowledge(target) {
                incoming
                    .entry(target_owners[target].clone())
                    .or_default()
                    .insert(page.id.clone());
            }
        }
    }

    incoming
}

/// The RSS evidence of one citation graph: each RSS page's citations by concept owner, and what
/// lost originals withhold of each RSS page.
#[derive(Default)]
struct RssEvidence {
    citations: BTreeMap<String, BTreeMap<PathBuf, Vec<Citation>>>,
    lost: BTreeMap<String, LostEvidence>,
}

/// What lost originals withhold of one RSS page.
struct LostEvidence {
    origin: PathBuf,
    /// Each bound concept owner whose binding names a lost capture, with what holds it.
    held: BTreeMap<PathBuf, BTreeSet<EvidenceHold>>,
    unguarded: LostBindings,
}

/// The bindings of an RSS page that no plan can guard.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
enum LostBindings {
    /// Every binding: the page's own declared manifest is lost.
    Page,
    /// The bindings of these declared concepts: those naming lost captures, and the other
    /// spellings of the concepts they hold.
    Concepts(BTreeSet<String>),
}

fn rss_evidence<'s>(
    pages: &[ScannedPage],
    sources: impl Iterator<Item = &'s ScannedPage>,
    root: &Path,
    dirs: &VaultDirs,
    target_owners: &BTreeMap<&str, PathBuf>,
    read: &lk_vault::ReadControl,
) -> Result<RssEvidence, GraphError> {
    let concept_owners: BTreeSet<&PathBuf> = pages
        .iter()
        .filter(|page| {
            is_concept_page(&page.path, dirs) && page.format.as_deref() == Some("concept")
        })
        .map(|page| &target_owners[page.id.as_str()])
        .collect();
    let concept_owner = |concept: &str| {
        let owner = lk_vault::resolve_page_owner(root, Path::new(concept))
            .map_err(|error| GraphError::Io(error.to_string()))?;
        if !concept_owners.contains(&owner) {
            return Err(GraphError::Io(
                "RSS evidence concept is not a concept page".into(),
            ));
        }
        Ok(owner)
    };
    let mut result = RssEvidence::default();
    for source in sources.filter(|page| page.rss_evidence) {
        read.check().map_err(GraphError::from)?;
        let raw = read
            .read_to_string(
                &lk_vault::page_path(root, &source.path)
                    .map_err(|e| GraphError::Io(e.to_string()))?,
            )
            .map_err(GraphError::from)?;
        let page = frontmatter::parse_page(&raw).map_err(|e| GraphError::Io(e.to_string()))?;
        if source.revision.as_deref() != Some(lk_core::concept::source_revision(&page).as_str()) {
            return Err(GraphError::Io("RSS source changed during scan".into()));
        }
        let hold = |capture: &PathBuf| EvidenceHold {
            origin: source.path.clone(),
            capture: capture.clone(),
        };
        let evidence =
            match lk_vault::rss_concept_evidence_controlled(root, &source.path, &raw, read) {
                Ok(evidence) => evidence,
                Err(lk_vault::VaultError::RetainedCaptureChanged(capture)) => {
                    let mut held = BTreeMap::<PathBuf, BTreeSet<EvidenceHold>>::new();
                    for binding in lk_core::rss_evidence::bindings(&page).map_err(GraphError::Io)? {
                        held.entry(concept_owner(&binding.concept)?)
                            .or_default()
                            .insert(hold(&capture));
                    }
                    result.lost.insert(
                        source.id.clone(),
                        LostEvidence {
                            origin: source.path.clone(),
                            held,
                            unguarded: LostBindings::Page,
                        },
                    );
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
        if !evidence.lost.is_empty() {
            let mut held = BTreeMap::<PathBuf, BTreeSet<EvidenceHold>>::new();
            for (concept, captures) in &evidence.lost {
                held.entry(concept_owner(concept)?)
                    .or_default()
                    .extend(captures.iter().map(hold));
            }
            // Every spelling of a held owner is left unguarded: none of its citations publish.
            let mut unguarded = evidence.lost.keys().cloned().collect::<BTreeSet<_>>();
            for concept in evidence.citations.keys() {
                if held.contains_key(&concept_owner(concept)?) {
                    unguarded.insert(concept.clone());
                }
            }
            result.lost.insert(
                source.id.clone(),
                LostEvidence {
                    origin: source.path.clone(),
                    held,
                    unguarded: LostBindings::Concepts(unguarded),
                },
            );
        }
        let mut resolved: BTreeMap<PathBuf, Vec<Citation>> = BTreeMap::new();
        for (concept, citations) in evidence.citations {
            resolved
                .entry(concept_owner(&concept)?)
                .or_default()
                .extend(citations);
        }
        for citations in resolved.values_mut() {
            citations.sort();
            citations.dedup();
        }
        result.citations.insert(source.id.clone(), resolved);
    }
    Ok(result)
}

fn citations_for(
    sources: &[String],
    concept: &Path,
    by_id: &HashMap<&str, &ScannedPage>,
    rss: &BTreeMap<String, BTreeMap<PathBuf, Vec<Citation>>>,
) -> Vec<Citation> {
    sources
        .iter()
        .flat_map(|id| {
            let source = by_id[id.as_str()];
            rss.get(id)
                .and_then(|m| m.get(concept))
                .cloned()
                .unwrap_or_else(|| {
                    vec![Citation::at_revision(
                        &source.path,
                        source.revision.clone().expect("validated source revision"),
                    )]
                })
        })
        .collect()
}

/// The concepts a backlink derivation answers.
#[derive(Clone, Copy)]
pub enum ConceptScope<'s> {
    All,
    /// The concept pages at these scanned paths. Only the RSS originals of the pages citing
    /// them are read, so no other concept's citations are derived.
    Only(&'s BTreeSet<&'s Path>),
}

impl ConceptScope<'_> {
    fn contains(self, path: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Only(concepts) => concepts.contains(path),
        }
    }
}

/// The shared derivation used by reconciliation, resynthesis, audit and prepared discovery.
struct CitationGraph<'a> {
    incoming: BTreeMap<PathBuf, BTreeSet<String>>,
    rss: BTreeMap<String, BTreeMap<PathBuf, Vec<Citation>>>,
    /// Concept owners whose evidence is held: a page citing one binds it to a lost original. A
    /// page whose own manifest is lost has no `rss` entry, so its unbound links keep page
    /// evidence as they otherwise would; one that lost some bindings keeps the others' citations.
    held: BTreeMap<PathBuf, BTreeSet<EvidenceHold>>,
    /// The bindings of each RSS page that lost originals leave no plan able to guard.
    lost: BTreeMap<PathBuf, LostBindings>,
    target_owners: BTreeMap<&'a str, PathBuf>,
    by_id: HashMap<&'a str, &'a ScannedPage>,
    sources: BTreeMap<&'a str, CitationSource<'a>>,
}

impl<'a> CitationGraph<'a> {
    fn build(pages: &'a [ScannedPage], root: &Path, dirs: &VaultDirs) -> Result<Self, GraphError> {
        Self::build_controlled(pages, root, dirs, &lk_vault::ReadControl::default())
    }

    fn build_controlled(
        pages: &'a [ScannedPage],
        root: &Path,
        dirs: &VaultDirs,
        read: &lk_vault::ReadControl,
    ) -> Result<Self, GraphError> {
        read.check().map_err(GraphError::from)?;
        let existence = VaultExistence::build_at(root, pages, dirs)?;
        Self::build_at(pages, root, dirs, &existence, ConceptScope::All, read)
    }

    /// The graph whose links `existence` resolves, answering the concepts `scope` holds.
    fn build_at(
        pages: &'a [ScannedPage],
        root: &Path,
        dirs: &VaultDirs,
        existence: &VaultExistence,
        scope: ConceptScope<'_>,
        read: &lk_vault::ReadControl,
    ) -> Result<Self, GraphError> {
        let sources = citation_sources(pages, root, dirs, existence)?;
        read.check().map_err(GraphError::from)?;
        // Link occurrences keep their exact addresses. Evidence belongs to the verified
        // target entry, shared by symlink spellings but not distinct hard-link entries.
        let target_owners = pages
            .iter()
            .map(|page| {
                let owner = existence
                    .owner(&page.id)
                    .expect("existence names every page");
                (page.id.as_str(), owner.to_path_buf())
            })
            .collect::<BTreeMap<_, _>>();
        let incoming = incoming_citations(&sources, existence, &target_owners);
        let RssEvidence {
            citations: rss,
            lost,
        } = match scope {
            ConceptScope::All => rss_evidence(
                pages,
                sources.iter().map(|source| source.page),
                root,
                dirs,
                &target_owners,
                read,
            )?,
            ConceptScope::Only(concepts) => {
                let citing = pages
                    .iter()
                    .filter(|page| concepts.contains(page.path.as_path()))
                    .filter_map(|page| incoming.get(&target_owners[page.id.as_str()]))
                    .flatten()
                    .collect::<BTreeSet<_>>();
                rss_evidence(
                    pages,
                    sources
                        .iter()
                        .map(|source| source.page)
                        .filter(|page| citing.contains(&page.id)),
                    root,
                    dirs,
                    &target_owners,
                    read,
                )?
            }
        };
        // A page holds each concept whose binding names a lost capture and that it is a source
        // of; a page whose link reaches no scanned concept contributes no evidence, so it holds
        // nothing.
        let mut held = BTreeMap::<PathBuf, BTreeSet<EvidenceHold>>::new();
        for (source, lost) in &lost {
            for (owner, holds) in &lost.held {
                if incoming
                    .get(owner)
                    .is_some_and(|sources| sources.contains(source))
                {
                    held.entry(owner.clone())
                        .or_default()
                        .extend(holds.iter().cloned());
                }
            }
        }
        Ok(Self {
            incoming,
            rss,
            held,
            lost: lost
                .into_values()
                .map(|lost| (lost.origin, lost.unguarded))
                .collect(),
            target_owners,
            by_id: pages.iter().map(|page| (page.id.as_str(), page)).collect(),
            sources: sources
                .into_iter()
                .map(|source| (source.page.id.as_str(), source))
                .collect(),
        })
    }

    fn sources_for(&self, page: &ScannedPage) -> Vec<String> {
        self.incoming
            .get(&self.target_owners[page.id.as_str()])
            .map(|sources| sources.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn citations_for(&self, page: &ScannedPage, sources: &[String]) -> Vec<Citation> {
        let mut citations = citations_for(
            sources,
            &self.target_owners[page.id.as_str()],
            &self.by_id,
            &self.rss,
        );
        citations.sort();
        citations.dedup();
        citations
    }

    fn holds_for(&self, page: &ScannedPage) -> Option<&BTreeSet<EvidenceHold>> {
        self.held.get(&self.target_owners[page.id.as_str()])
    }

    fn scoped_concepts<'p>(
        pages: &'p [ScannedPage],
        dirs: &VaultDirs,
        scope: ConceptScope<'_>,
    ) -> impl Iterator<Item = &'p ScannedPage> {
        pages.iter().filter(move |page| {
            is_concept_page(&page.path, dirs)
                && page.format.as_deref() == Some("concept")
                && scope.contains(&page.path)
        })
    }

    /// The derivable concepts `scope` holds; a held concept is in [`Self::held_concepts`].
    fn concepts(
        &self,
        pages: &[ScannedPage],
        dirs: &VaultDirs,
        scope: ConceptScope<'_>,
    ) -> Vec<lk_vault::ConceptCitationSet> {
        Self::scoped_concepts(pages, dirs, scope)
            .filter(|page| self.holds_for(page).is_none())
            .map(|page| {
                let sources = self.sources_for(page);
                lk_vault::ConceptCitationSet {
                    path: page.path.clone(),
                    source_count: sources.len(),
                    citations: self.citations_for(page, &sources),
                }
            })
            .collect()
    }

    fn held_concepts(
        &self,
        pages: &[ScannedPage],
        dirs: &VaultDirs,
        scope: ConceptScope<'_>,
    ) -> BTreeMap<PathBuf, BTreeSet<EvidenceHold>> {
        Self::scoped_concepts(pages, dirs, scope)
            .filter_map(|page| {
                self.holds_for(page)
                    .map(|holds| (page.path.clone(), holds.clone()))
            })
            .collect()
    }
}

/// Derive the current evidence for all concepts in one graph pass, including empty sets.
pub fn concept_evidence(
    pages: &[ScannedPage],
    root: &Path,
    dirs: &VaultDirs,
) -> Result<DerivedEvidence, GraphError> {
    let existence = VaultExistence::build_at(root, pages, dirs)?;
    concept_evidence_at(
        pages,
        root,
        dirs,
        &existence,
        ConceptScope::All,
        &lk_vault::ReadControl::default(),
    )
}

/// The current evidence of each concept `scope` holds, including empty sets, and the concepts
/// whose evidence is held, from one graph pass whose links `existence` resolves.
pub fn concept_evidence_at(
    pages: &[ScannedPage],
    root: &Path,
    dirs: &VaultDirs,
    existence: &VaultExistence,
    scope: ConceptScope<'_>,
    read: &lk_vault::ReadControl,
) -> Result<DerivedEvidence, GraphError> {
    read.check().map_err(GraphError::from)?;
    let graph = CitationGraph::build_at(pages, root, dirs, existence, scope, read)?;
    let result = DerivedEvidence {
        citations: graph
            .concepts(pages, dirs, scope)
            .into_iter()
            .map(|concept| (concept.path, concept.citations))
            .collect(),
        held: graph.held_concepts(pages, dirs, scope),
    };
    read.check().map_err(GraphError::from)?;
    Ok(result)
}

/// Graph captures its whole existence universe independently of selected search scope.
/// Exact file revisions bind the bytes parsed by scan; canonical destinations bind the
/// filesystem resolution used by citation authority, including currently missing targets.
pub struct CapturedConceptCitations {
    root: PathBuf,
    dirs: VaultDirs,
    follow_links: bool,
    read: lk_vault::ReadControl,
    file_revisions: BTreeMap<PathBuf, Option<String>>,
    resolutions: BTreeMap<PathBuf, Option<PathBuf>>,
    existence: VaultExistence,
    scan: crate::scan::GraphScan,
    projection: lk_vault::ConceptCitationProjection,
    held: BTreeMap<PathBuf, BTreeSet<EvidenceHold>>,
}

impl CapturedConceptCitations {
    pub fn projection(&self) -> &lk_vault::ConceptCitationProjection {
        &self.projection
    }

    /// The concepts whose evidence is held: the projection does not capture them.
    pub fn held(&self) -> &BTreeMap<PathBuf, BTreeSet<EvidenceHold>> {
        &self.held
    }

    /// Revalidate graph inputs and their overlapping selected search bytes before SQLite
    /// publication. Search separately guards its own inventory, which can include addresses
    /// excluded by graph scan policy (for example hidden descendants).
    /// Enumerate and verify the graph inputs through the original read control. Exact
    /// revisions and unchanged resolution can prove the projection without deriving it again.
    /// Graphs using retained RSS bindings also revalidate the original evidence.
    /// This detects drift; it does not freeze external editors after the final check.
    pub fn verify(&self, selected: &[(PathBuf, String)]) -> Result<(), GraphError> {
        self.verify_capture(selected).map(|_| ())
    }

    /// Return the graph verification's file revisions for overlapping search inputs. The
    /// search owner must still validate its complete independent inventory.
    pub fn verify_file_revisions(
        &self,
        selected: &[(PathBuf, String)],
    ) -> Result<BTreeMap<PathBuf, lk_vault::VerifiedFileRevision>, GraphError> {
        self.verify_capture(selected)?;
        self.file_revisions
            .iter()
            .filter_map(|(path, revision)| revision.as_ref().map(|revision| (path, revision)))
            .map(|(path, file_revision)| {
                let owner = self
                    .resolutions
                    .get(path)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| {
                        GraphError::Io(format!(
                            "verified file has no current owner: {}",
                            path.display()
                        ))
                    })?
                    .strip_prefix(&self.root)
                    .map_err(|error| GraphError::Io(error.to_string()))?
                    .to_path_buf();
                Ok((
                    path.clone(),
                    lk_vault::VerifiedFileRevision {
                        owner,
                        file_revision: file_revision.clone(),
                    },
                ))
            })
            .collect()
    }

    fn verify_capture(&self, selected: &[(PathBuf, String)]) -> Result<(), GraphError> {
        for (path, revision) in selected {
            if let Some(captured) = self.file_revisions.get(path)
                && captured.as_ref() != Some(revision)
            {
                return Err(GraphError::CaptureChanged(Box::new(
                    lk_vault::CitationCaptureError::SelectedPage {
                        path: lk_vault::CapturePath::build(path),
                        expected_revision: captured.clone(),
                        current_revision: lk_vault::CaptureRevision::build(revision),
                    },
                )));
            }
        }
        let mut scan = self.scan.clone();
        let current = CitationInputs::capture(
            &self.root,
            &self.dirs,
            self.follow_links,
            &self.read,
            &mut scan,
        )?;
        if self.matches_inputs(&current)
            && !current.scanned.pages.iter().any(|page| page.rss_evidence)
        {
            return Ok(());
        }
        let current = capture_from_scan(
            &self.root,
            &self.dirs,
            self.follow_links,
            &self.read,
            current,
            scan,
        )?;
        if current.projection != self.projection {
            return Err(GraphError::CaptureChanged(Box::new(
                self.capture_change(&current),
            )));
        }
        Ok(())
    }
    fn matches_inputs(&self, current: &CitationInputs) -> bool {
        current.scanned.file_revisions == self.file_revisions
            && current.scanned.file_revisions.values().all(Option::is_some)
            && current.resolutions == self.resolutions
            && current.existence == self.existence
    }
}

/// Capture the complete graph-derived projection without publishing or recovering anything.
pub fn capture_concept_citations(
    root: &Path,
    dirs: &VaultDirs,
    follow_links: bool,
) -> Result<CapturedConceptCitations, GraphError> {
    capture_concept_citations_controlled(
        root,
        dirs,
        follow_links,
        &lk_vault::ReadControl::default(),
    )
}

/// [`capture_concept_citations`] read through `read`: under a control that keeps page texts, a
/// later phase of the same capture (navigation's search inventory, the final verification)
/// does not open again a page that keeps its stamp.
pub fn capture_concept_citations_controlled(
    root: &Path,
    dirs: &VaultDirs,
    follow_links: bool,
    read: &lk_vault::ReadControl,
) -> Result<CapturedConceptCitations, GraphError> {
    let root =
        lk_core::fs::canonicalize(root).map_err(|error| GraphError::Io(error.to_string()))?;
    let mut scan = crate::scan::GraphScan::default();
    let inputs = CitationInputs::capture(&root, dirs, follow_links, read, &mut scan)?;
    capture_from_scan(&root, dirs, follow_links, read, inputs, scan)
}

struct CitationInputs {
    scanned: crate::scan::ScannedVault,
    resolutions: BTreeMap<PathBuf, Option<PathBuf>>,
    existence: VaultExistence,
}

impl CitationInputs {
    fn capture(
        root: &Path,
        dirs: &VaultDirs,
        follow_links: bool,
        read: &lk_vault::ReadControl,
        scan: &mut crate::scan::GraphScan,
    ) -> Result<Self, GraphError> {
        let scanned = scan.capture(root, follow_links, read)?;
        let resolutions = capture_resolutions(root, dirs, &scanned.pages)?;
        let existence = VaultExistence::build_at(root, &scanned.pages, dirs)?;
        Ok(Self {
            scanned,
            resolutions,
            existence,
        })
    }
}

fn capture_resolutions(
    root: &Path,
    dirs: &VaultDirs,
    pages: &[ScannedPage],
) -> Result<BTreeMap<PathBuf, Option<PathBuf>>, GraphError> {
    let mut addresses = BTreeSet::new();
    for page in pages {
        addresses.insert(page.path.clone());
        addresses.extend(
            page.outgoing
                .iter()
                .filter(|link| link.id.is_some())
                .map(|link| PathBuf::from(&link.dest)),
        );
    }
    addresses.extend(
        lk_core::vault_path::RESERVED_WIKI_FILES
            .iter()
            .map(|name| Path::new(&dirs.wiki).join(name)),
    );
    addresses
        .into_iter()
        .map(|path| {
            let full = lk_vault::page_path(root, &path)
                .map_err(|error| GraphError::Io(error.to_string()))?;
            let canonical = match lk_core::fs::canonicalize(&full) {
                Ok(canonical) => Some(canonical),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(GraphError::Io(error.to_string())),
            };
            Ok((path, canonical))
        })
        .collect()
}

fn capture_from_scan(
    root: &Path,
    dirs: &VaultDirs,
    follow_links: bool,
    read: &lk_vault::ReadControl,
    inputs: CitationInputs,
    scan: crate::scan::GraphScan,
) -> Result<CapturedConceptCitations, GraphError> {
    let CitationInputs {
        scanned,
        resolutions,
        existence,
    } = inputs;
    let graph = CitationGraph::build_at(
        &scanned.pages,
        root,
        dirs,
        &existence,
        ConceptScope::All,
        read,
    )?;
    let concepts = graph.concepts(&scanned.pages, dirs, ConceptScope::All);
    let held = graph.held_concepts(&scanned.pages, dirs, ConceptScope::All);
    let identity = serde_json::to_string(&(
        &root,
        dirs,
        follow_links,
        &scanned.file_revisions,
        &resolutions,
        &concepts,
        &held,
        &graph.lost,
    ))
    .map_err(|error| GraphError::Io(error.to_string()))?;
    Ok(CapturedConceptCitations {
        root: root.to_path_buf(),
        dirs: dirs.clone(),
        follow_links,
        read: read.clone(),
        file_revisions: scanned.file_revisions,
        resolutions,
        existence,
        scan,
        projection: lk_vault::ConceptCitationProjection {
            input_revision: lk_core::concept::file_revision(&identity),
            concepts,
        },
        held,
    })
}

/// Derive one exact concept's current evidence and replacement sections without writes.
/// This does not depend on retained queue history or an unanswered completion marker.
/// Why a concept page cannot take a resynthesis request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unresynthesizable {
    #[error("concept has no current citations")]
    NoCurrentCitations,
    #[error("concept lacks synthesis heading")]
    MissingSynthesisHeading,
}

pub fn concept_resynthesis(
    pages: &[ScannedPage],
    vault_root: &Path,
    dirs: &VaultDirs,
    path: &Path,
) -> Result<ConceptResynthesis, GraphError> {
    let evidence = CitationGraph::build(pages, vault_root, dirs)?;
    resynthesis_from(&evidence, pages, vault_root, dirs, path)
}

/// [`concept_resynthesis`] for several concepts from one citation graph: each concept's own
/// refusal (`Unresynthesizable`, `EvidenceHeld`, a missing page) stays its own, while
/// building the graph fails all of them.
pub fn concept_resyntheses(
    pages: &[ScannedPage],
    vault_root: &Path,
    dirs: &VaultDirs,
    paths: &[PathBuf],
) -> Result<Vec<Result<ConceptResynthesis, GraphError>>, GraphError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let evidence = CitationGraph::build(pages, vault_root, dirs)?;
    Ok(paths
        .iter()
        .map(|path| resynthesis_from(&evidence, pages, vault_root, dirs, path))
        .collect())
}

fn resynthesis_from(
    evidence: &CitationGraph<'_>,
    pages: &[ScannedPage],
    vault_root: &Path,
    dirs: &VaultDirs,
    path: &Path,
) -> Result<ConceptResynthesis, GraphError> {
    let named = |message: &str| format!("{}: {message}", path.display());
    let fail = |message: &str| GraphError::Io(named(message));
    let full = lk_vault::page_path(vault_root, path).map_err(|e| fail(&e.to_string()))?;
    let page = pages
        .iter()
        .find(|p| p.path == path)
        .filter(|p| is_concept_page(&p.path, dirs) && p.format.as_deref() == Some("concept"))
        .ok_or_else(|| fail("expected an exact existing concept Markdown path"))?;
    if let Some(holds) = evidence.holds_for(page) {
        return Err(GraphError::EvidenceHeld {
            subject: page.path.clone(),
            holds: holds.clone(),
        });
    }
    let sources = evidence.sources_for(page);
    if sources.is_empty() {
        return Err(Unresynthesizable::NoCurrentCitations.into());
    }
    let raw = std::fs::read_to_string(full).map_err(|e| {
        let failure = std::io::Error::new(e.kind(), named(&e.to_string()));
        lk_vault::page_read_failure(vault_root, path, failure)
    })?;
    frontmatter::parse_page(&raw).map_err(|e| fail(&e.to_string()))?;
    let section = resolve_section(&raw, |s| s.concept_synthesis)
        .ok_or(Unresynthesizable::MissingSynthesisHeading)?;
    let related = resolve_section(&raw, |s| s.related);
    Ok(ConceptResynthesis {
        path: path.to_path_buf(),
        anchor: format!("## {}", section.heading),
        related_anchor: related.as_ref().map(|s| format!("## {}", s.heading)),
        citations: evidence.citations_for(page, &sources),
        discarding: [Some(&section), related.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let body = s.body.trim();
                (!body.is_empty()).then(|| DiscardedBody {
                    heading: s.heading.to_owned(),
                    body: body.to_owned(),
                })
            })
            .collect(),
    })
}

pub fn sync_concept_backlinks(
    pages: &[ScannedPage],
    vault_root: &Path,
    dry_run: bool,
    dirs: &VaultDirs,
    synthesis: SynthesisPolicy,
) -> Result<BacklinksSyncResult, GraphError> {
    if dry_run {
        let (_, mut report) = plan_concept_backlinks(
            pages,
            vault_root,
            dirs,
            synthesis,
            &lk_vault::ReadControl::default(),
        )?;
        report.dry_run = true;
        return Ok(report);
    }
    let session =
        MutationSession::acquire(vault_root).map_err(|error| GraphError::Io(error.to_string()))?;
    sync_concept_backlinks_in_session(pages, &session, dirs, synthesis)
}

/// Publish one complete guarded reconciliation under an already acquired writer session.
pub fn sync_concept_backlinks_in_session(
    pages: &[ScannedPage],
    session: &MutationSession,
    dirs: &VaultDirs,
    synthesis: SynthesisPolicy,
) -> Result<BacklinksSyncResult, GraphError> {
    let (plan, report) = plan_concept_backlinks(
        pages,
        session.root(),
        dirs,
        synthesis,
        &lk_vault::ReadControl::default(),
    )?;
    session
        .apply(plan)
        .map_err(|error| GraphError::Io(error.to_string()))?;
    Ok(report)
}

/// Derive a complete before/after plan without writing, locking or recovering journals.
/// All eligible sources retain their scanned authored revisions and canonical direct owners.
/// Concept and source pages are read with [`lk_vault::ReadControl::page_text`], so a control
/// that kept the scan's texts spares a second open; the plan guards every one of them.
pub fn plan_concept_backlinks(
    pages: &[ScannedPage],
    vault_root: &Path,
    dirs: &VaultDirs,
    synthesis: SynthesisPolicy,
    read: &lk_vault::ReadControl,
) -> Result<(MutationPlan, BacklinksSyncResult), GraphError> {
    plan_concept_backlinks_inner(pages, vault_root, dirs, synthesis, false, read)
}

/// Retain unchanged owed targets and evidence when a caller also publishes derived work.
pub fn plan_concept_backlinks_for_work(
    pages: &[ScannedPage],
    vault_root: &Path,
    dirs: &VaultDirs,
    synthesis: SynthesisPolicy,
    read: &lk_vault::ReadControl,
) -> Result<(MutationPlan, BacklinksSyncResult), GraphError> {
    plan_concept_backlinks_inner(pages, vault_root, dirs, synthesis, true, read)
}

fn plan_concept_backlinks_inner(
    pages: &[ScannedPage],
    vault_root: &Path,
    dirs: &VaultDirs,
    synthesis: SynthesisPolicy,
    guard_work: bool,
    read: &lk_vault::ReadControl,
) -> Result<(MutationPlan, BacklinksSyncResult), GraphError> {
    let evidence = CitationGraph::build_controlled(pages, vault_root, dirs, read)?;
    let canonical_root =
        lk_core::fs::canonicalize(vault_root).map_err(|error| GraphError::Io(error.to_string()))?;
    let mut targets = BTreeMap::<PathBuf, (String, String)>::new();
    let mut report = BacklinksSyncResult::default();

    for page in pages {
        if !is_concept_page(&page.path, dirs) {
            continue;
        }

        if page.id.is_empty() {
            continue;
        }

        // A held concept keeps what it recorded: deriving it from the evidence still readable
        // would publish a count and a synthesis input it does not have.
        if let Some(holds) = evidence.holds_for(page) {
            report.held.insert(page.path.clone(), holds.clone());
            continue;
        }

        // Sources for this concept = eligible source owners whose links reach it.
        let sources = evidence.sources_for(page);

        let citations = evidence.citations_for(page, &sources);

        let full_path = vault_root.join(&page.path);
        let (text, _) = read.page_text(&full_path).map_err(|error| {
            match lk_vault::page_read_failure(vault_root, &page.path, error) {
                lk_vault::VaultError::Io(error) => {
                    GraphError::Io(format!("failed to read {}: {error}", full_path.display()))
                }
                error => GraphError::from(error),
            }
        })?;
        let raw: &str = &text;

        // The page was read successfully; a frontmatter that will not parse here is real
        // corruption, and every write below would have to guess what it is replacing.
        // Record and skip the malformed page rather than inventing its metadata or
        // blocking every independently readable concept in the reconciliation plan.
        let Ok(parsed) = frontmatter::parse_page(raw) else {
            report.skipped.push(page.path.clone());
            continue;
        };
        if !parsed.frontmatter.is_concept_or_legacy() {
            continue;
        }

        // Headings are found under ANY locale (a page authored before a `vault.locale` switch
        // keeps its old-language spelling) and rewritten under the one the page actually
        // carries — mirrors the pipeline's all-locale `capture_section`.
        //
        // The Sources body is a discovery instruction, not the evidence: the count and the
        // synthesis input below derive from the citation graph and live in frontmatter. A page
        // missing the heading still records both, so whatever answers its synthesis answers its
        // current citations. The section is not invented; `graph lint` reports the heading.
        let sources_section = resolve_section(raw, |s| s.concept_sources).map(|section| {
            let body = lk_core::concept_sources::classify(section.body, &page.path);
            (section, body)
        });
        let existing_set = match sources_section.as_ref().map(|(_, body)| body) {
            Some(lk_core::concept_sources::SourcesBody::Legacy(sources)) => {
                Some(sources.iter().map(String::as_str).collect::<BTreeSet<_>>())
            }
            Some(
                lk_core::concept_sources::SourcesBody::Compact
                | lk_core::concept_sources::SourcesBody::Authored,
            )
            | None => None,
        };
        let desired_set: BTreeSet<&str> = sources.iter().map(String::as_str).collect();

        // `source_count` is re-derived here too (ingest preserves the on-disk value but never
        // computes it): the authoritative count is the number of incoming citations, the same
        // set exposed by exact citation discovery.
        let desired_count = sources.len() as u64;

        // The digest of that same set is what the page's synthesis is owed against, and
        // recording it is this sweep's job for the same reason the count is: it is the one
        // place that knows which pages cite this concept.
        //
        // A concept NOTHING cites has no evidence for a synthesis to answer to, so it records
        // no input and is owed nothing — there would be nothing for a drain to read. A concept
        // whose last citation was deleted keeps the input it ANSWERED: its synthesis still
        // states what the vault learned, and no rewrite could improve on it from a set that is
        // now empty.
        //
        // An input it never answered is the opposite case and must be WITHDRAWN. It is a
        // promise that something will write that section from those citations, and the
        // citations are gone — so the queued task keeps classifying `current` against the
        // input still on the page, and a drain reaching it writes a synthesis of pages the
        // vault no longer holds, stamped as answered. Nothing later can clear it: the sweep
        // that recorded the promise is the only thing that knows it was made.
        //
        // The synthesis heading is required only where a synthesis is OWED. Requiring it
        // unconditionally would let a page missing that one section keep a citation count the
        // graph contradicts, forever, and hold the sweep's exit code non-zero with it — a
        // page nothing cites owes no synthesis and is still owed a correct count of zero.
        let synthesis_section = resolve_section(raw, |s| s.concept_synthesis);
        let owed_input = (synthesis == SynthesisPolicy::Record
            && !sources.is_empty()
            && synthesis_section.is_some())
        .then(|| citation_digest(&citations));
        let completion_key = frontmatter::field::completion(frontmatter::field::SYNTHESIS);
        let recorded_answer = llm_input(&parsed, &completion_key);
        let recorded_input = llm_input(&parsed, frontmatter::field::SYNTHESIS);
        // Keyed on the citation set going EMPTY, never on nothing being owed. Nothing is owed
        // for three different reasons — no citations, no LLM plane behind this run, no
        // synthesis heading to answer in — and only the first says the promise can never be
        // kept. Under `Skip` a fully cited page would have its input stripped and the queued
        // task killed by a run whose whole point is to touch no LLM plane; a page with no
        // heading is already handled by the queue's own anchor check, and withdrawing it here
        // would have one run print that nothing cites a page while the next line reports it as
        // cited.
        let withdrawing =
            sources.is_empty() && recorded_input.is_some() && recorded_answer != recorded_input;

        // A page that carries a written synthesis and has never recorded an input is one
        // somebody WROTE — by hand, by `/lore-wiki add`, or as the grounding sentence of the
        // extraction that created it — before anything tracked what it answers to. Its prose
        // is adopted as the answer for the evidence the page has today, not queued for
        // replacement.
        //
        // The alternative is what an upgrade would otherwise do: every cited concept is owed
        // at once, the drain REWRITES rather than appends, and the whole authored corpus is
        // replaced in the first unattended run — irreversibly, for a vault not in git. No
        // amount of warning printed to a scheduler's log undoes that, because the rewrite
        // follows seconds later in the same run.
        //
        // Adoption costs nothing that is not recovered: the next time the citation set MOVES
        // the page is owed a rewrite like any other. An explicit rewrite from current
        // citations is requested through `lore graph resynthesize <path>`.
        // What is adopted has to BE an answer. A section holding only a heading, or only a
        // `> [!conflict]` callout, is a marker somebody left rather than a statement about the
        // concept — and adopting a lone callout is the worst of the two, because `graph lint`
        // then reports an open disagreement that nothing is scheduled to restate or resolve.
        let adopting = owed_input.is_some()
            && recorded_answer.is_none()
            && llm_input(&parsed, frontmatter::field::SYNTHESIS).is_none()
            && synthesis_section.is_some_and(|section| carries_an_answer(section.body));

        // Deriving the evidence and writing the section that answers to it are separate acts,
        // so the two questions are asked separately: a page whose sources list is already
        // correct can still be owed a synthesis, and asking them together would leave it owed
        // forever.
        let mut requires_synthesis = false;
        if let (Some(digest), Some(section)) = (&owed_input, &synthesis_section)
            && !adopting
            && recorded_answer != Some(digest.as_str())
        {
            // Legacy pages support discovery/bookkeeping and adoption of authored prose,
            // but typed synthesis publication requires an explicit concept declaration.
            // Do not record a promise whose queued result cannot apply to this target.
            if !parsed.frontmatter.is_declared_concept() {
                report.skipped.push(page.path.clone());
                continue;
            }
            requires_synthesis = true;
            let related = resolve_section(raw, |s| s.related);
            report.resynthesize.push(ConceptResynthesis {
                path: page.path.clone(),
                anchor: format!("## {}", section.heading),
                related_anchor: related
                    .as_ref()
                    .map(|section| format!("## {}", section.heading)),
                citations,
                discarding: [Some(section), related.as_ref()]
                    .into_iter()
                    .flatten()
                    .filter_map(|section| {
                        let body = section.body.trim();
                        (!body.is_empty()).then(|| DiscardedBody {
                            heading: section.heading.to_string(),
                            body: body.to_string(),
                        })
                    })
                    .collect(),
            });
        }

        // A cited page with nowhere to put a synthesis is a defect of its own: it can record
        // its citations and cannot record what they are owed. Reported so the count still
        // lands and the missing section is named, rather than one blocking the other.
        if !sources.is_empty() && synthesis_section.is_none() {
            report.headless.push(page.path.clone());
        }
        if adopting {
            report.adopted.push(AdoptedSynthesis {
                path: page.path.clone(),
                citations: sources.len(),
            });
        }
        if withdrawing {
            report.withdrawn.push(page.path.clone());
        }

        // A page with no frontmatter block, or none carrying the `llm_inputs:` mapping, has
        // nowhere to record what this sweep derives. Skipped like the corrupt case above, and
        // the command still exits non-zero — including for the synthesis it can no longer be
        // owed, since a task naming a page that cannot receive the result would fail every
        // drain forever.
        let sources_content = match &sources_section {
            None => raw.to_owned(),
            Some((_, lk_core::concept_sources::SourcesBody::Authored)) => {
                report.preserved_sources.push(page.path.clone());
                raw.to_owned()
            }
            Some((section, _)) => {
                let locale = lk_core::i18n::Locale::ALL
                    .iter()
                    .find(|locale| locale.strings().concept_sources == section.heading)
                    .expect("resolved source heading belongs to a known locale");
                let replaced = replace_section(
                    raw,
                    section.heading,
                    lk_core::concept_sources::render(*locale),
                );
                // A rewrite records the body it wrote, so a request that read the concept
                // before can tell it from an authored correction. A page whose frontmatter
                // cannot hold that record keeps the rewrite unrecorded, which such a request
                // reads as authored.
                if replaced == raw {
                    replaced
                } else {
                    lk_vault::record_generated_sections(&replaced, &[section.heading])
                        .unwrap_or(replaced)
                }
            }
        };
        let Some(updated_content) = set_source_count(&sources_content, desired_count).and_then(
            |content| match &owed_input {
                None if withdrawing => clear_llm_input(&content, frontmatter::field::SYNTHESIS),
                None => Some(content),
                Some(digest) => {
                    let stamp =
                        serde_json::to_string(digest).expect("a hex digest always serializes");
                    let recorded =
                        record_llm_input(&content, frontmatter::field::SYNTHESIS, &stamp)?;
                    match adopting {
                        // Adoption stamps BOTH: the input the prose is taken to answer, and the
                        // answer itself. One without the other is the unanswered state `lore
                        // doctor` reports.
                        true => record_llm_input(&recorded, &completion_key, &stamp),
                        false => Some(recorded),
                    }
                }
            },
        ) else {
            // Every decision this page was going to appear under comes back out: the write
            // did not happen, so the report must not announce one. Leaving `adopted` behind
            // had the run claim a page's prose was accepted as its answer while the page was
            // untouched — and say so beside the line reporting it skipped, on every run.
            report.skipped.push(page.path.clone());
            report.resynthesize.retain(|owed| owed.path != page.path);
            report.headless.retain(|path| path != &page.path);
            report.adopted.retain(|adopted| adopted.path != page.path);
            report.withdrawn.retain(|path| path != &page.path);
            continue;
        };

        // The complete derived page includes projection ownership and evidence revisions.
        let changed = updated_content != raw;
        if !changed {
            report.unchanged += 1;
            if !guard_work || !requires_synthesis {
                continue;
            }
        }

        // Preserve the publication rule that leaf symlinks cannot be edited. Directory
        // aliases share one direct owner; distinct hard-link entries remain distinct.
        let full = lk_vault::writable_page_path(vault_root, &page.path)
            .and_then(lk_core::fs::canonicalize)
            .map_err(|error| GraphError::Io(error.to_string()))?;
        let owner = full
            .strip_prefix(&canonical_root)
            .map_err(|error| GraphError::Io(error.to_string()))?
            .to_path_buf();
        if let Some((before, after)) = targets.get(&owner) {
            if before != raw || after != &updated_content {
                return Err(GraphError::Io(format!(
                    "concept aliases have conflicting backlink plans: {}",
                    page.path.display()
                )));
            }
        } else {
            targets.insert(owner, (raw.to_owned(), updated_content));
        }

        if changed {
            report.updated.push(ConceptUpdate {
                path: page.path.clone(),
                added: existing_set.as_ref().map(|existing| {
                    desired_set
                        .difference(existing)
                        .map(|s| (*s).to_owned())
                        .collect()
                }),
                removed: existing_set.as_ref().map(|existing| {
                    existing
                        .difference(&desired_set)
                        .map(|s| (*s).to_owned())
                        .collect()
                }),
            });
        }
    }

    let mut plan = MutationPlan::default();
    guard_backlink_sources(&mut plan, vault_root, &canonical_root, &evidence, read)?;
    if targets.is_empty() {
        // Validation still detects stale scans, but an unchanged projection has nothing
        // to publish and needs no dependency-only journal or per-source fsyncs.
        return Ok((MutationPlan::default(), report));
    }
    for (path, (before, after)) in targets {
        if before == after {
            plan.require(path, before, lk_vault::Pin::Editable);
        } else {
            plan.edit(path, before, after);
        }
    }
    Ok((plan, report))
}

/// A page a writer changed after the scan a plan was derived from.
fn changed_since_scan(page: &Path) -> GraphError {
    GraphError::Vault(lk_vault::VaultError::MutationConflict(page.to_path_buf()))
}

fn guard_backlink_sources(
    plan: &mut MutationPlan,
    root: &Path,
    canonical_root: &Path,
    evidence: &CitationGraph<'_>,
    read: &lk_vault::ReadControl,
) -> Result<(), GraphError> {
    let text =
        |path: &Path| -> Result<String, GraphError> { Ok(read.page_text(path)?.0.to_string()) };
    // A page holds the concepts whose bindings name lost originals, which the plan leaves as
    // they are: its own bytes stay guarded below, and so do the originals its other bindings
    // rest on, while the lost ones cannot be.
    // Sources with no old incoming links are negative dependencies too: adding a
    // citation after scanning must not publish a stale empty set or source count.
    for source in evidence.sources.values() {
        let (raw, _) = read
            .page_text(&source.owner)
            .map_err(|error| lk_vault::page_read_failure(root, &source.page.path, error))?;
        let raw = raw.to_string();
        let page = frontmatter::parse_page(&raw)
            .map_err(|_| GraphError::UnreadableSource(source.page.path.clone()))?;
        if source.page.revision.as_deref()
            != Some(lk_core::concept::source_revision(&page).as_str())
        {
            return Err(changed_since_scan(&source.page.path));
        }
        guard_source_aliases(root, canonical_root, source, &raw, text)?;
        let owner = source
            .owner
            .strip_prefix(canonical_root)
            .map_err(|error| GraphError::Io(error.to_string()))?;
        if source.page.rss_evidence {
            let guarded = match evidence.lost.get(&source.page.path) {
                Some(LostBindings::Page) => Ok(()),
                Some(LostBindings::Concepts(held)) => {
                    lk_vault::guard_rss_evidence_holding(plan, root, &source.page.path, &raw, held)
                }
                None => lk_vault::guard_rss_evidence(plan, root, &source.page.path, &raw),
            };
            guarded.map_err(|error| GraphError::Io(error.to_string()))?;
        }
        plan.require(owner, raw, lk_vault::Pin::Editable);
    }
    Ok(())
}

fn guard_source_aliases(
    root: &Path,
    canonical_root: &Path,
    source: &CitationSource<'_>,
    raw: &str,
    mut read: impl FnMut(&Path) -> Result<String, GraphError>,
) -> Result<(), GraphError> {
    let direct = source
        .owner
        .strip_prefix(canonical_root)
        .map_err(|error| GraphError::Io(error.to_string()))?;
    for alias in &source.aliases {
        if lk_vault::canonical_page(root, &alias.path)? != source.owner
            || (alias.path != direct && read(&root.join(&alias.path))? != raw)
        {
            return Err(changed_since_scan(&alias.path));
        }
    }
    Ok(())
}

/// Whether a section body says something about the concept, rather than only marking it.
///
/// Actual headings and explicit callout blocks annotate the section. Ordinary quotes,
/// literal code and other authored content remain answers; this makes no support judgment.
fn carries_an_answer(body: &str) -> bool {
    use pulldown_cmark::{Event, Tag};

    // The generated Sources instruction is machine-owned. Left under Synthesis by a deleted
    // Sources heading, it states nothing about the concept.
    if lk_core::concept_sources::is_compact(body) {
        return false;
    }
    let markdown = lk_core::markdown::MarkdownInput::from_text(body);
    let mut ignored_until = 0;
    for (event, range) in markdown.offset_events(lk_core::markdown::OPTIONS) {
        if range.start < ignored_until {
            continue;
        }
        match event {
            Event::Start(Tag::Heading { .. }) => ignored_until = range.end,
            Event::Start(Tag::BlockQuote(_)) => {
                let first = lk_core::markdown::lines_with_endings(&body[range.clone()])
                    .next()
                    .unwrap_or_default();
                // A nested callout is not the enclosing ordinary quote's annotation.
                if crate::concept_lint::parse_callout(first).is_some_and(|(depth, _, _)| depth == 1)
                {
                    ignored_until = range.end;
                }
            }
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text)
                if !text.trim().is_empty() =>
            {
                return true;
            }
            Event::Start(Tag::Image { .. }) => return true,
            _ => {}
        }
    }
    false
}

/// The value recorded under `llm_inputs.<key>`, if the page carries one.
fn llm_input<'a>(page: &'a frontmatter::VaultPage, key: &str) -> Option<&'a str> {
    page.frontmatter
        .get(frontmatter::field::LLM_INPUTS)
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_str())
}

/// Set the frontmatter `source_count` — a thin wrapper over the single-sourced
/// `set_frontmatter_field` so backlinks and the audit marker share one writer.
fn set_source_count(content: &str, count: u64) -> Option<String> {
    set_frontmatter_field(
        content,
        frontmatter::field::SOURCE_COUNT,
        &count.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::Link;
    use lk_vault::section_body;
    use tempfile::TempDir;

    fn fixture_source_revision(id: &str) -> String {
        lk_core::concept::source_revision(&frontmatter::parse_page(&format!("# {id}\n")).unwrap())
    }

    fn fixture_digest(ids: &[String]) -> String {
        citation_digest(
            &ids.iter()
                .map(|id| Citation {
                    rss_event: None,
                    path: format!("{id}.md"),
                    revision: fixture_source_revision(id),
                })
                .collect::<Vec<_>>(),
        )
    }

    // A ScannedPage asserts that its address was enumerated on disk. Older
    // fixtures wrote only the concept being edited; make the source addresses
    // real as well now that production validates filesystem alias ownership.
    fn sync_fixture(
        pages: &[ScannedPage],
        root: &Path,
        dry_run: bool,
        dirs: &VaultDirs,
        synthesis: SynthesisPolicy,
    ) -> Result<BacklinksSyncResult, GraphError> {
        for page in pages {
            let path = root.join(&page.path);
            if !path.exists() {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, format!("# {}\n", page.id)).unwrap();
            }
        }
        super::sync_concept_backlinks(pages, root, dry_run, dirs, synthesis)
    }

    fn build_page(id: &str, rel: &str, outgoing: &[&str]) -> ScannedPage {
        ScannedPage {
            read_error: None,
            rss_evidence: false,
            revision: Some(fixture_source_revision(id)),
            id: id.to_owned(),
            path: PathBuf::from(rel),
            title: id.to_owned(),
            format: None,
            outgoing: outgoing
                .iter()
                .map(|s| Link::to(&format!("{s}.md")))
                .collect(),
        }
    }

    fn write_owner_test_concept(root: &Path) -> PathBuf {
        let path = PathBuf::from("wiki/concepts/topic.md");
        std::fs::create_dir_all(root.join(path.parent().unwrap())).unwrap();
        std::fs::write(root.join(&path), "---\ntype: concept\ntitle: Topic\nsource_count: 0\n---\n## Synthesis\n\n## Sources\n\n## Related\n").unwrap();
        path
    }

    fn build_guarded_fixture() -> (TempDir, VaultDirs, Vec<ScannedPage>) {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let topic = write_owner_test_concept(root.path());
        std::fs::copy(
            root.path().join(topic),
            root.path().join("wiki/concepts/other.md"),
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(root.path().join("daily/report.md"), "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n[Other](../wiki/concepts/other.md)\n").unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        (root, dirs, pages)
    }

    #[cfg(unix)]
    #[test]
    fn source_alias_guards_reuse_direct_bytes_and_reject_same_content_retargeting() {
        let (root, dirs, pages) = build_guarded_fixture();
        let evidence = CitationGraph::build(&pages, root.path(), &dirs).unwrap();
        let source = evidence.sources.values().next().unwrap();
        let raw = std::fs::read_to_string(&source.owner).unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        let mut reads = Vec::new();
        guard_source_aliases(root.path(), &canonical_root, source, &raw, |path| {
            reads.push(path.to_path_buf());
            Ok(std::fs::read_to_string(path).unwrap())
        })
        .unwrap();
        assert!(reads.is_empty());

        let mut alias = source.page.clone();
        alias.path = PathBuf::from("daily/alias.md");
        alias.id = crate::scan::page_id(&alias.path);
        std::os::unix::fs::symlink("report.md", root.path().join(&alias.path)).unwrap();
        let aliased = CitationSource {
            page: source.page,
            owner: source.owner.clone(),
            aliases: vec![source.page, &alias],
        };
        guard_source_aliases(root.path(), &canonical_root, &aliased, &raw, |path| {
            reads.push(path.to_path_buf());
            Ok(std::fs::read_to_string(path).unwrap())
        })
        .unwrap();
        assert_eq!(reads, [root.path().join(&alias.path)]);
        std::fs::write(root.path().join("daily/other.md"), &raw).unwrap();
        std::fs::remove_file(root.path().join(&alias.path)).unwrap();
        std::os::unix::fs::symlink("other.md", root.path().join(&alias.path)).unwrap();
        assert!(
            guard_source_aliases(root.path(), &canonical_root, &aliased, &raw, |_| {
                panic!("changed alias owner must refuse before reading it")
            })
            .is_err()
        );
    }

    #[test]
    fn guarded_backlink_plan_rejects_target_or_used_source_edits_before_any_write() {
        for changed in ["wiki/concepts/topic.md", "daily/report.md"] {
            let (root, dirs, pages) = build_guarded_fixture();
            let session = MutationSession::acquire(root.path()).unwrap();
            let first =
                std::fs::read_to_string(root.path().join("wiki/concepts/other.md")).unwrap();
            let second =
                std::fs::read_to_string(root.path().join("wiki/concepts/topic.md")).unwrap();
            let (plan, report) = plan_concept_backlinks(
                &pages,
                root.path(),
                &dirs,
                SynthesisPolicy::Record,
                &lk_vault::ReadControl::default(),
            )
            .unwrap();
            assert_eq!(report.updated.len(), 2);
            let external = format!(
                "{}\nExternal edit.\n",
                std::fs::read_to_string(root.path().join(changed)).unwrap()
            );
            std::fs::write(root.path().join(changed), &external).unwrap();
            let error = session.apply(plan).unwrap_err();
            assert!(error.to_string().contains("mutation conflict"), "{error}");
            assert_eq!(
                std::fs::read_to_string(root.path().join("wiki/concepts/other.md")).unwrap(),
                first,
                "a later target conflict must not publish the earlier target"
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join("wiki/concepts/topic.md")).unwrap(),
                if changed.ends_with("topic.md") {
                    external.clone()
                } else {
                    second
                }
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(changed)).unwrap(),
                external
            );
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    fn assert_conflict(error: &GraphError, page: &str) {
        assert!(
            matches!(error, GraphError::Vault(lk_vault::VaultError::MutationConflict(path))
                if path == Path::new(page)),
            "{error}"
        );
    }

    #[test]
    fn zero_link_source_changes_are_guarded_before_planning_and_publication() {
        for (after_plan, reuse) in [(false, false), (true, false), (false, true), (true, true)] {
            let read = if reuse {
                lk_vault::ReadControl::default().with_immediate_page_reuse()
            } else {
                lk_vault::ReadControl::default()
            };
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let target = write_owner_test_concept(root.path());
            let before = std::fs::read_to_string(root.path().join(&target)).unwrap();
            std::fs::create_dir_all(root.path().join("daily")).unwrap();
            let source = root.path().join("daily/quiet.md");
            std::fs::write(&source, "---\ntype: daily\n---\nNo citations yet.\n").unwrap();
            let pages = crate::scan::VaultViews::resolve(
                root.path(),
                &lk_core::config::GraphConfig::default(),
                &dirs,
                &read,
            )
            .unwrap()
            .scanned;
            let external = "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n";
            if after_plan {
                let session = MutationSession::acquire(root.path()).unwrap();
                let (plan, report) = plan_concept_backlinks(
                    &pages,
                    root.path(),
                    &dirs,
                    SynthesisPolicy::Record,
                    &read,
                )
                .unwrap();
                assert_eq!(report.updated.len(), 1);
                std::fs::write(&source, external).unwrap();
                let error = session.apply(plan).unwrap_err();
                assert!(error.to_string().contains("mutation conflict"), "{error}");
                assert!(
                    !root
                        .path()
                        .join(".lorekeeper/mutation/pending.json")
                        .exists()
                );
            } else {
                std::fs::write(&source, external).unwrap();
                let error = plan_concept_backlinks(
                    &pages,
                    root.path(),
                    &dirs,
                    SynthesisPolicy::Record,
                    &read,
                )
                .err()
                .unwrap();
                assert_conflict(&error, "daily/quiet.md");
                assert!(!root.path().join(".lorekeeper").exists());
            }
            assert_eq!(
                std::fs::read_to_string(root.path().join(&target)).unwrap(),
                before
            );
            assert_eq!(std::fs::read_to_string(&source).unwrap(), external);
        }
    }

    #[test]
    fn unchanged_backlink_plans_validate_all_sources_without_publication_steps() {
        let (root, dirs, pages) = build_guarded_fixture();
        sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record).unwrap();
        let source = root.path().join("daily/quiet.md");
        std::fs::write(&source, "---\ntype: daily\n---\nNo citations yet.\n").unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let (plan, report) = plan_concept_backlinks(
            &pages,
            root.path(),
            &dirs,
            SynthesisPolicy::Record,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(report.unchanged, 2);
        assert!(
            serde_json::to_value(plan).unwrap()["steps"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        std::fs::write(
            &source,
            "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        let error = plan_concept_backlinks(
            &pages,
            root.path(),
            &dirs,
            SynthesisPolicy::Record,
            &lk_vault::ReadControl::default(),
        )
        .err()
        .unwrap();
        assert_conflict(&error, "daily/quiet.md");
    }

    #[test]
    fn unchanged_backlink_work_plan_guards_targets_and_sources() {
        for changed in ["wiki/concepts/topic.md", "daily/report.md"] {
            let (root, dirs, pages) = build_guarded_fixture();
            sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap();
            let pages = crate::scan::scan_vault(root.path(), false).unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let (mut plan, report) = plan_concept_backlinks_for_work(
                &pages,
                root.path(),
                &dirs,
                SynthesisPolicy::Record,
                &lk_vault::ReadControl::default(),
            )
            .unwrap();
            assert!(report.updated.is_empty());
            assert_eq!(report.resynthesize.len(), 2);
            plan.create("work.json", "pending work".into());
            let prior = std::fs::read_to_string(root.path().join(changed)).unwrap();
            std::fs::write(
                root.path().join(changed),
                format!("{prior}\nExternal change.\n"),
            )
            .unwrap();
            assert!(session.apply(plan).is_err());
            assert!(!root.path().join("work.json").exists());
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    #[test]
    fn backlink_planning_refuses_a_newer_source_baseline_and_preview_never_recovers() {
        let (root, dirs, pages) = build_guarded_fixture();
        let target = root.path().join("wiki/concepts/topic.md");
        let before = std::fs::read_to_string(&target).unwrap();
        let source = root.path().join("daily/report.md");
        let original = std::fs::read_to_string(&source).unwrap();
        std::fs::write(&source, format!("{original}\nChanged after scan.\n")).unwrap();
        let error = plan_concept_backlinks(
            &pages,
            root.path(),
            &dirs,
            SynthesisPolicy::Record,
            &lk_vault::ReadControl::default(),
        )
        .err()
        .unwrap();
        assert_conflict(&error, "daily/report.md");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
        assert!(!root.path().join(".lorekeeper").exists());
        std::fs::write(&source, original).unwrap();
        let _session = MutationSession::acquire(root.path()).unwrap();
        let pending = root.path().join(".lorekeeper/mutation/pending.json");
        std::fs::write(&pending, "invalid pending journal").unwrap();
        let preview =
            sync_concept_backlinks(&pages, root.path(), true, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert!(preview.dry_run);
        assert_eq!(preview.updated.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&pending).unwrap(),
            "invalid pending journal"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }

    #[test]
    fn backlink_publication_recovers_the_complete_guarded_plan_and_is_idempotent() {
        let (root, dirs, pages) = build_guarded_fixture();
        let session = MutationSession::acquire(root.path()).unwrap();
        let (plan, _) = plan_concept_backlinks(
            &pages,
            root.path(),
            &dirs,
            SynthesisPolicy::Record,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        let serialized = serde_json::to_value(&plan).unwrap();
        let first = serialized["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["path"] == "wiki/concepts/other.md")
            .unwrap();
        // A crash after one write retains the complete plan, not just the completed page.
        std::fs::write(
            root.path().join("wiki/concepts/other.md"),
            first["after"].as_str().unwrap(),
        )
        .unwrap();
        let pending = root.path().join(".lorekeeper/mutation/pending.json");
        std::fs::write(
            &pending,
            serde_json::to_vec(&serde_json::json!({"version":1,"plan":serialized})).unwrap(),
        )
        .unwrap();
        drop(session);
        let session = MutationSession::acquire(root.path()).unwrap();
        assert!(!pending.exists());
        for path in ["wiki/concepts/other.md", "wiki/concepts/topic.md"] {
            let raw = std::fs::read_to_string(root.path().join(path)).unwrap();
            assert!(raw.contains("source_count: 1"));
            assert_compact_sources(&raw, "Sources");
        }
        let same =
            sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(same.unchanged, 2);
        assert!(same.updated.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn source_aliases_cannot_turn_concept_relations_into_evidence() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        let source = Path::new("wiki/concepts/source.md");
        // The configured concept address establishes its role even for legacy pages
        // that lack a declared type. An eligible symlink cannot change that role.
        std::fs::write(root.path().join(source), "---\ntitle: Source\nsource_count: 0\n---\n## Synthesis\n\n## Sources\n\n## Related\n[Topic](/wiki/concepts/topic.md)\n").unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::os::unix::fs::symlink(
            "../wiki/concepts/source.md",
            root.path().join("daily/source.md"),
        )
        .unwrap();
        // A declared concept outside that collection is also never source evidence.
        std::fs::write(
            root.path().join("daily/concept.md"),
            "---\ntype: concept\n---\n[Topic](/wiki/concepts/topic.md)\n",
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        assert!(
            concept_evidence(&pages, root.path(), &dirs)
                .unwrap()
                .citations[&concept]
                .is_empty()
        );
        let applied =
            sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(applied.updated.len(), 2);
        assert!(applied.resynthesize.is_empty());
        for path in [&concept, &source.to_path_buf()] {
            let raw = std::fs::read_to_string(root.path().join(path)).unwrap();
            assert!(raw.contains("source_count: 0"));
            assert_compact_sources(&raw, "Sources");
        }
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        assert!(
            concept_evidence(&pages, root.path(), &dirs)
                .unwrap()
                .citations[&concept]
                .is_empty()
        );
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        assert!(
            captured
                .projection()
                .concepts
                .iter()
                .all(|entry| entry.source_count == 0 && entry.citations.is_empty())
        );
        let same =
            sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(same.unchanged, 2);
        assert!(same.updated.is_empty());
        assert!(
            std::fs::symlink_metadata(root.path().join("daily/source.md"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn hidden_legacy_concept_owner_cannot_become_source_through_visible_alias() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("wiki/concepts/.hidden")).unwrap();
        std::fs::write(
            root.path().join("wiki/concepts/.hidden/legacy.md"),
            "---\ntitle: Legacy\n---\n[Topic](/wiki/concepts/topic.md)\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::os::unix::fs::symlink(
            "../wiki/concepts/.hidden/legacy.md",
            root.path().join("daily/legacy.md"),
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        assert!(
            pages
                .iter()
                .any(|page| page.path == Path::new("daily/legacy.md"))
        );
        assert!(
            !pages
                .iter()
                .any(|page| page.path == Path::new("wiki/concepts/.hidden/legacy.md"))
        );
        assert!(
            concept_evidence(&pages, root.path(), &dirs)
                .unwrap()
                .citations[&concept]
                .is_empty()
        );
    }

    #[test]
    fn prepared_discovery_preserves_page_roles_and_uncaptured_concept_evidence() {
        use lk_vault::SynthesisInputStatus as Status;

        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let fixtures = [
            (
                "wiki/concepts/topic.md",
                "type: concept\n",
                "Topic",
                Status::EmptyEvidence,
            ),
            (
                "wiki/concepts/.drafts/hidden.md",
                "type: concept\n",
                "Hidden",
                Status::NotCaptured,
            ),
            ("wiki/concepts/legacy.md", "", "Legacy", Status::NotCaptured),
            (
                "wiki/concepts/document.md",
                "type: document\n",
                "Document",
                Status::NotApplicable,
            ),
        ];
        for (path, format, title, _) in fixtures {
            let full = root.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(
                full,
                format!(
                    "---\n{format}title: {title}\naliases: [{title}Alias]\n---\nScoped knowledge.\n"
                ),
            )
            .unwrap();
        }
        let documents = root.path().join("wiki/documents");
        std::fs::create_dir_all(&documents).unwrap();
        std::fs::write(
            documents.join("mentions.md"),
            "---\ntype: document\ntitle: Mentions\n---\nDocumentAlias LegacyAlias\n",
        )
        .unwrap();
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        assert_eq!(captured.projection().concepts.len(), 1);
        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        let snapshot = lk_vault::prepare_search_with_citations(
            &session,
            &dirs,
            captured.projection(),
            |selected| {
                captured
                    .verify(selected)
                    .map_err(GraphError::into_vault_error)
            },
        )
        .unwrap();
        let browse = lk_vault::search(
            root.path(),
            &dirs,
            &lk_vault::SearchOptions {
                snapshot: Some(&snapshot.snapshot),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(browse.total, 5);
        for (path, _, title, status) in fixtures {
            assert_eq!(
                browse
                    .hits
                    .iter()
                    .find(|hit| hit.path == path)
                    .unwrap()
                    .synthesis
                    .status,
                status
            );
            for selected_snapshot in [None, Some(snapshot.snapshot.as_str())] {
                let search = lk_vault::search(
                    root.path(),
                    &dirs,
                    &lk_vault::SearchOptions {
                        query: Some(title),
                        snapshot: selected_snapshot,
                        ..Default::default()
                    },
                )
                .unwrap();
                let hit = search.hits.iter().find(|hit| hit.path == path).unwrap();
                assert_eq!(
                    hit.synthesis.status,
                    if selected_snapshot.is_none() && status == Status::EmptyEvidence {
                        Status::NotCaptured
                    } else {
                        status
                    }
                );
                assert_eq!(search.total, if title == "Legacy" { 2 } else { 1 });
            }
            let context = lk_vault::inspect_page_context(
                root.path(),
                &dirs,
                Path::new(path),
                &lk_vault::ContextOptions {
                    snapshot: &snapshot.snapshot,
                    limit: 1,
                    offset: 0,
                },
            )
            .unwrap();
            assert_eq!(context.synthesis.status, status);
            match context.evidence {
                lk_vault::ContextEvidence::Available(evidence) => {
                    assert_eq!(status, Status::EmptyEvidence);
                    assert_eq!(evidence.total, 0);
                }
                lk_vault::ContextEvidence::NotCaptured => assert_eq!(status, Status::NotCaptured),
                lk_vault::ContextEvidence::NotApplicable => {
                    assert_eq!(status, Status::NotApplicable)
                }
            }
        }
    }

    #[test]
    fn captured_citations_share_authority_and_reject_input_or_inventory_drift() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        let source = root.path().join("daily/report.md");
        let raw = "---\ntype: daily\ntitle: Report\nupdated: 2026-10-18\n---\n[Topic](../wiki/concepts/topic.md)\n[Again](../wiki/concepts/topic.md)\n";
        std::fs::write(&source, raw).unwrap();
        std::fs::write(
            root.path().join("daily/board.md"),
            "---\ntype: task-board\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("wiki/concepts/other.md"),
            "---\ntype: concept\n---\n[Topic](topic.md)\n",
        )
        .unwrap();
        // Search includes hidden descendants, while graph policy intentionally does not.
        std::fs::create_dir_all(root.path().join("wiki/documents/.drafts")).unwrap();
        std::fs::write(
            root.path().join("wiki/documents/.drafts/hidden.md"),
            "---\ntype: document\ntitle: Hidden draft\n---\n[Topic](../../concepts/topic.md)\n",
        )
        .unwrap();
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        let projected = captured
            .projection()
            .concepts
            .iter()
            .find(|entry| entry.path == concept)
            .unwrap();
        assert_eq!(projected.source_count, 1);
        assert_eq!(projected.citations.len(), 1);
        assert!(
            captured
                .projection()
                .concepts
                .iter()
                .any(|entry| entry.path.ends_with("other.md") && entry.citations.is_empty())
        );
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        assert_eq!(
            projected.citations,
            concept_evidence(&pages, root.path(), &dirs)
                .unwrap()
                .citations[&concept]
        );
        assert_eq!(
            projected.citations,
            concept_resynthesis(&pages, root.path(), &dirs, &concept)
                .unwrap()
                .citations
        );
        assert_eq!(
            projected.citations,
            sync_concept_backlinks(&pages, root.path(), true, &dirs, SynthesisPolicy::Record)
                .unwrap()
                .resynthesize[0]
                .citations
        );

        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        let legacy_snapshot = lk_vault::prepare_search_with_citations(
            &session,
            &dirs,
            captured.projection(),
            |selected| {
                captured
                    .verify(selected)
                    .map_err(GraphError::into_vault_error)
            },
        )
        .unwrap();
        let prepare = |captured: &CapturedConceptCitations| {
            lk_vault::prepare_search_with_verified_citations(
                &session,
                &dirs,
                captured.projection(),
                &lk_vault::ReadControl::default(),
                |selected| {
                    captured
                        .verify_file_revisions(selected)
                        .map_err(GraphError::into_vault_error)
                },
            )
        };
        let snapshot = prepare(&captured).unwrap();
        assert_eq!(snapshot.snapshot, legacy_snapshot.snapshot);
        assert_eq!(snapshot.captured_at, legacy_snapshot.captured_at);
        let before = std::fs::read(root.path().join(".lorekeeper/search.sqlite")).unwrap();
        let options = lk_vault::CitationOptions {
            snapshot: &snapshot.snapshot,
            limit: 1,
            offset: 0,
        };
        assert_eq!(
            lk_vault::inspect_concept_citations(root.path(), &dirs, &concept, &options)
                .unwrap()
                .citations,
            projected.citations
        );
        let empty = lk_vault::inspect_concept_citations(
            root.path(),
            &dirs,
            Path::new("wiki/concepts/other.md"),
            &options,
        )
        .unwrap();
        assert_eq!(empty.source_count, 0);
        assert_eq!(empty.total, 0);
        assert!(empty.citations.is_empty());

        // Bookkeeping does not change source_revision, but snapshot bytes must still agree.
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
        std::fs::write(&source, raw.replace("2026-10-18", "2026-10-19")).unwrap();
        std::fs::File::open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(matches!(
            captured.verify(&[]),
            Err(GraphError::CaptureChanged(_))
        ));
        assert!(matches!(
            prepare(&captured),
            Err(lk_vault::VaultError::CitationCapture(_))
        ));
        assert_eq!(
            std::fs::read(root.path().join(".lorekeeper/search.sqlite")).unwrap(),
            before
        );
        std::fs::write(&source, raw).unwrap();
        captured.verify(&[]).unwrap();
        // This page is outside search scope, but remains part of graph existence capture.
        std::fs::create_dir_all(root.path().join("authored")).unwrap();
        std::fs::write(root.path().join("authored/note.md"), "# Unmanaged\n").unwrap();
        assert!(matches!(
            prepare(&captured),
            Err(lk_vault::VaultError::CitationCapture(_))
        ));
        assert_eq!(
            std::fs::read(root.path().join(".lorekeeper/search.sqlite")).unwrap(),
            before
        );
        assert_eq!(
            lk_vault::inspect_concept_citations(root.path(), &dirs, &concept, &options)
                .unwrap()
                .citations,
            projected.citations
        );
        std::fs::remove_file(root.path().join("authored/note.md")).unwrap();
        captured.verify(&[]).unwrap();
        std::fs::write(
            root.path().join("daily/broken.md"),
            "---\ninvalid: [\n---\n",
        )
        .unwrap();
        assert!(capture_concept_citations(root.path(), &dirs, false).is_err());
    }

    #[test]
    fn captured_graph_drift_identifies_changed_page_without_source_text() {
        // A capture verified through the page-keeping control it was read with still rereads
        // the page whose stamp changed.
        for reuse in [false, true] {
            let read = if reuse {
                lk_vault::ReadControl::default().with_immediate_page_reuse()
            } else {
                lk_vault::ReadControl::default()
            };
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            write_owner_test_concept(root.path());
            let path = root.path().join("wiki/concepts/topic.md");
            let before = std::fs::read_to_string(&path).unwrap();
            let captured =
                capture_concept_citations_controlled(root.path(), &dirs, false, &read).unwrap();
            assert_eq!(read.kept_page_count() > 0, reuse);
            captured.verify(&[]).unwrap();
            std::fs::write(&path, format!("{before}\nPrivate authored text.\n")).unwrap();
            let error = captured.verify(&[]).unwrap_err();
            let GraphError::CaptureChanged(change) = &error else {
                panic!("{error}");
            };
            let value = serde_json::to_value(change).unwrap();
            assert_eq!(value["phase"], "graph");
            assert_eq!(value["pages"]["changed"], 1);
            assert_eq!(
                value["examples"][0]["path"]["path"],
                "wiki/concepts/topic.md"
            );
            assert!(!error.to_string().contains("Private authored text."));
            assert!(!error.to_string().contains(root.path().to_str().unwrap()));
            let vault = error.into_vault_error();
            assert!(matches!(&vault, lk_vault::VaultError::CitationCapture(_)));
            assert!(!vault.to_string().contains("I/O error"));
        }
    }

    #[test]
    fn selected_search_revision_drift_reports_its_exact_comparison() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write_owner_test_concept(root.path());
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        let selected = [(PathBuf::from("wiki/concepts/topic.md"), "a".repeat(64))];
        let error = captured.verify(&selected).unwrap_err().to_string();
        assert!(error.contains("\"phase\":\"selected-page\""), "{error}");
        assert!(error.contains(&"a".repeat(64)), "{error}");
    }

    #[test]
    fn capture_drift_counts_metadata_and_membership_without_inventing_evidence_changes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("authored")).unwrap();
        let removed = root.path().join("authored/removed.md");
        std::fs::write(&removed, "Unmanaged content.").unwrap();
        let path = root.path().join("wiki/concepts/topic.md");
        let raw = std::fs::read_to_string(&path).unwrap();
        let original = lk_core::concept::source_revision(&frontmatter::parse_page(&raw).unwrap());
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        let updated = raw.replacen("type: concept", "type: concept\nupdated: 2026-11-03", 1);
        std::fs::write(&path, &updated).unwrap();
        assert_eq!(
            lk_core::concept::source_revision(&frontmatter::parse_page(&updated).unwrap()),
            original
        );
        std::fs::remove_file(removed).unwrap();
        std::fs::write(
            root.path().join("authored/added.md"),
            "Other unmanaged content.",
        )
        .unwrap();
        let GraphError::CaptureChanged(change) = captured.verify(&[]).unwrap_err() else {
            panic!("capture drift must remain typed");
        };
        let value = serde_json::to_value(change).unwrap();
        assert_eq!(
            value["pages"],
            serde_json::json!({"added":1,"removed":1,"changed":1})
        );
        assert_eq!(
            value["resolutions"],
            serde_json::json!({"added":1,"removed":1,"changed":0})
        );
        assert_eq!(
            value["evidence"],
            serde_json::json!({"added":0,"removed":0,"changed":0})
        );
        assert_eq!(value["readability_changed"], 0);
        assert_eq!(value["omitted"], 0);
    }

    #[test]
    fn capture_drift_bounds_examples_counts_all_inputs_and_uses_no_further_reads() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("authored")).unwrap();
        for index in 0..25 {
            std::fs::write(
                root.path().join(format!("authored/{index:02}.md")),
                "Before.",
            )
            .unwrap();
        }
        let before = capture_concept_citations(root.path(), &dirs, false).unwrap();
        for index in 0..25 {
            std::fs::write(
                root.path().join(format!("authored/{index:02}.md")),
                "After.",
            )
            .unwrap();
        }
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(
            root.path().join("daily/report.md"),
            "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        let after = capture_concept_citations(root.path(), &dirs, false).unwrap();
        std::fs::remove_dir_all(root.path()).unwrap();
        let value = serde_json::to_value(before.capture_change(&after)).unwrap();
        assert_eq!(value["pages"]["changed"], 25);
        assert_eq!(value["pages"]["added"], 1);
        assert_eq!(value["resolutions"]["added"], 1);
        assert_eq!(value["evidence"]["changed"], 1);
        let examples = value["examples"].as_array().unwrap();
        assert_eq!(examples.len(), 5);
        for component in ["page", "resolution", "evidence"] {
            assert!(examples.iter().any(|row| row["component"] == component));
        }
        assert_eq!(value["omitted"], 23);
    }

    #[test]
    fn capture_drift_distinguishes_absent_unreadable_missing_and_resolved() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write_owner_test_concept(root.path());
        let before = capture_concept_citations(root.path(), &dirs, false).unwrap();
        let mut after = capture_concept_citations(root.path(), &dirs, false).unwrap();
        after
            .file_revisions
            .insert(PathBuf::from("wiki/concepts/topic.md"), None);
        after
            .file_revisions
            .insert(PathBuf::from("unavailable.md"), None);
        after.resolutions.insert(PathBuf::from("missing.md"), None);
        after
            .resolutions
            .insert(PathBuf::from("wiki/concepts/topic.md"), None);
        let value = serde_json::to_value(before.capture_change(&after)).unwrap();
        assert_eq!(value["pages"]["added"], 1);
        assert_eq!(value["pages"]["changed"], 1);
        assert_eq!(value["readability_changed"], 1);
        let examples = value["examples"].as_array().unwrap();
        assert!(
            examples
                .iter()
                .any(|row| row["expected"]["state"] == "absent"
                    && row["current"]["state"] == "unreadable")
        );
        assert!(examples.iter().any(
            |row| row["expected"]["state"] == "absent" && row["current"]["state"] == "missing"
        ));
        assert!(
            examples
                .iter()
                .any(|row| row["expected"]["state"] == "owner"
                    && row["current"]["state"] == "missing")
        );
        let mut reordered = capture_concept_citations(root.path(), &dirs, false).unwrap();
        reordered
            .projection
            .concepts
            .push(lk_vault::ConceptCitationSet {
                path: PathBuf::from("wiki/concepts/second.md"),
                source_count: 0,
                citations: Vec::new(),
            });
        let mut original_order = capture_concept_citations(root.path(), &dirs, false).unwrap();
        original_order.projection.concepts = reordered.projection.concepts.clone();
        reordered.projection.concepts.reverse();
        let ordered = serde_json::to_value(original_order.capture_change(&reordered)).unwrap();
        assert_eq!(ordered["evidence_order_changed"], true);
        assert_eq!(
            ordered["evidence"],
            serde_json::json!({"added":0,"removed":0,"changed":0})
        );
        let original = serde_json::to_value(before.capture_change(&before)).unwrap();
        assert_eq!(original["examples"], serde_json::json!([]));
        assert_eq!(original["omitted"], 0);
        let failure = GraphError::Io("actual read failure".into()).into_vault_error();
        let lk_vault::VaultError::Io(error) = failure else {
            panic!("real IO remains IO")
        };
        assert!(matches!(
            error.get_ref().unwrap().downcast_ref::<GraphError>(),
            Some(GraphError::Io(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn captured_citations_pin_resolution_of_untraversed_directory_aliases() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("alternatives/concepts")).unwrap();
        std::fs::copy(
            root.path().join("wiki/concepts/topic.md"),
            root.path().join("alternatives/concepts/topic.md"),
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(
            root.path().join("daily/report.md"),
            "---\ntype: daily\n---\n[Topic](../route/concepts/topic.md)\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("wiki", root.path().join("route")).unwrap();
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        assert_eq!(captured.projection().concepts[0].source_count, 1);
        captured.verify(&[]).unwrap();
        std::fs::remove_file(root.path().join("route")).unwrap();
        std::os::unix::fs::symlink("alternatives", root.path().join("route")).unwrap();
        let GraphError::CaptureChanged(change) = captured.verify(&[]).unwrap_err() else {
            panic!("resolution drift must remain typed");
        };
        let value = serde_json::to_value(change).unwrap();
        assert!(value["resolutions"]["changed"].as_u64().unwrap() > 0);
        assert_eq!(value["evidence"]["changed"], 1);
        assert!(
            value["examples"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["component"] == "resolution")
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_leaf_source_aliases_share_evidence_but_hard_links_remain_distinct() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        let backing = root.path().join("daily/shared");
        std::fs::create_dir_all(&backing).unwrap();
        std::fs::write(
            backing.join("report.md"),
            "---\ntype: document\ntitle: Report\n---\n[Topic](../../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        let baseline = crate::scan::scan_vault(root.path(), false).unwrap();
        let expected = concept_resynthesis(&baseline, root.path(), &dirs, &concept)
            .unwrap()
            .citations;
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].path, "daily/shared/report.md");
        let first = sync_concept_backlinks(
            &baseline,
            root.path(),
            false,
            &dirs,
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(first.resynthesize[0].citations, expected);
        let unchanged = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        assert!(unchanged.contains("source_count: 1"));
        assert!(unchanged.contains(&citation_digest(&expected)));
        assert_compact_sources(&unchanged, "Sources");

        std::os::unix::fs::symlink("../daily/shared", root.path().join("wiki/documents")).unwrap();
        std::os::unix::fs::symlink("report.md", backing.join("alias.md")).unwrap();
        let aliased = crate::scan::scan_vault(root.path(), true).unwrap();
        assert_eq!(aliased.len(), 5, "all readable addresses remain scanned");
        assert_eq!(
            concept_evidence(&aliased, root.path(), &dirs)
                .unwrap()
                .citations[&concept],
            expected
        );
        let captured = capture_concept_citations(root.path(), &dirs, true).unwrap();
        assert_eq!(captured.projection().concepts[0].source_count, 1);
        assert_eq!(captured.projection().concepts[0].citations, expected);
        assert_eq!(
            concept_resynthesis(&aliased, root.path(), &dirs, &concept)
                .unwrap()
                .citations,
            expected
        );
        let same =
            sync_concept_backlinks(&aliased, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert!(same.updated.is_empty());
        assert_eq!(same.resynthesize[0].citations, expected);
        assert_eq!(
            std::fs::read_to_string(root.path().join(&concept)).unwrap(),
            unchanged
        );

        std::fs::hard_link(backing.join("report.md"), backing.join("second.md")).unwrap();
        let distinct = crate::scan::scan_vault(root.path(), true).unwrap();
        let evidence = concept_evidence(&distinct, root.path(), &dirs)
            .unwrap()
            .citations;
        assert_eq!(evidence[&concept].len(), 2);
        assert_eq!(evidence[&concept][1].path, "daily/shared/second.md");
        let captured = capture_concept_citations(root.path(), &dirs, true).unwrap();
        assert_eq!(captured.projection().concepts[0].source_count, 2);
        assert_eq!(
            captured.projection().concepts[0].citations,
            evidence[&concept]
        );
        let updated = sync_concept_backlinks(
            &distinct,
            root.path(),
            false,
            &dirs,
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(updated.resynthesize[0].citations, evidence[&concept]);
        let written = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        assert!(written.contains("source_count: 2"));
        assert!(written.contains(&citation_digest(&evidence[&concept])));
        assert_compact_sources(&written, "Sources");
        assert!(
            !section_body(&written, "Sources")
                .unwrap()
                .contains("documents/")
        );
    }

    #[cfg(unix)]
    #[test]
    fn concept_target_aliases_share_evidence_across_live_and_captured_consumers() {
        for aliases_only in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let concept = write_owner_test_concept(root.path());
            if aliases_only {
                std::fs::create_dir(root.path().join(".private")).unwrap();
                std::fs::rename(
                    root.path().join(&concept),
                    root.path().join(".private/topic.md"),
                )
                .unwrap();
                std::os::unix::fs::symlink("../../.private/topic.md", root.path().join(&concept))
                    .unwrap();
            }
            let alias = Path::new("wiki/concepts/z-alias.md");
            std::os::unix::fs::symlink("topic.md", root.path().join(alias)).unwrap();
            let hardlink = Path::new("wiki/concepts/hard.md");
            std::fs::hard_link(
                root.path().join(&concept).canonicalize().unwrap(),
                root.path().join(hardlink),
            )
            .unwrap();
            std::fs::create_dir_all(root.path().join("wiki/documents")).unwrap();
            let origin = Path::new("wiki/documents/source.md");
            for links in [
                "[Topic](../concepts/topic.md)",
                "[Topic](../concepts/z-alias.md)",
                "[Topic](../concepts/topic.md) [Again](../concepts/z-alias.md)",
            ] {
                let raw = format!("---\ntype: document\ntitle: Source\n---\n{links}\n");
                std::fs::write(root.path().join(origin), &raw).unwrap();
                let expected = vec![Citation::new(
                    origin,
                    &frontmatter::parse_page(&raw).unwrap(),
                )];
                let pages = crate::scan::scan_vault(root.path(), false).unwrap();
                let evidence = concept_evidence(&pages, root.path(), &dirs)
                    .unwrap()
                    .citations;
                assert_eq!(evidence[&concept], expected);
                assert_eq!(evidence[alias], expected);
                assert!(evidence[hardlink].is_empty());
                for path in [concept.as_path(), alias] {
                    assert_eq!(
                        concept_resynthesis(&pages, root.path(), &dirs, path)
                            .unwrap()
                            .citations,
                        expected
                    );
                }
                let audit = crate::audit::plan_selected(
                    root.path(),
                    &dirs,
                    crate::audit::AuditCorpus::from(&lk_core::config::GraphAuditConfig::default()),
                    &pages,
                    1,
                    &[concept.to_string_lossy().into_owned()],
                    u64::MAX,
                )
                .unwrap();
                assert_eq!(audit.candidates[0].evidence, expected);
                let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
                for path in [concept.as_path(), alias] {
                    let set = captured
                        .projection()
                        .concepts
                        .iter()
                        .find(|set| set.path == path)
                        .unwrap();
                    assert_eq!(set.source_count, 1);
                    assert_eq!(set.citations, expected);
                }
                let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
                let snapshot = lk_vault::prepare_search_with_citations(
                    &session,
                    &dirs,
                    captured.projection(),
                    |selected| {
                        captured
                            .verify(selected)
                            .map_err(|error| std::io::Error::other(error.to_string()).into())
                    },
                )
                .unwrap();
                let context = lk_vault::inspect_page_context(
                    root.path(),
                    &dirs,
                    &concept,
                    &lk_vault::ContextOptions {
                        snapshot: &snapshot.snapshot,
                        limit: 1,
                        offset: 0,
                    },
                )
                .unwrap();
                let lk_vault::ContextEvidence::Available(context_evidence) = context.evidence
                else {
                    panic!("verified concept evidence must be captured");
                };
                assert_eq!(context_evidence.citations, expected);
                assert_eq!(
                    context.synthesis.status,
                    lk_vault::SynthesisInputStatus::Untracked
                );
                for selected_snapshot in [None, Some(snapshot.snapshot.as_str())] {
                    let search = lk_vault::search(
                        root.path(),
                        &dirs,
                        &lk_vault::SearchOptions {
                            snapshot: selected_snapshot,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    let hit = search
                        .hits
                        .iter()
                        .find(|hit| Path::new(&hit.path) == concept)
                        .unwrap();
                    assert_eq!(
                        hit.synthesis.status,
                        if selected_snapshot.is_some() {
                            context.synthesis.status
                        } else {
                            lk_vault::SynthesisInputStatus::NotCaptured
                        }
                    );
                }
                let occurrences = lk_vault::inspect_indexed_links(
                    root.path(),
                    &dirs,
                    origin,
                    &lk_vault::IndexedLinkOptions {
                        snapshot: &snapshot.snapshot,
                        direction: lk_vault::LinkDirection::Outgoing,
                        limit: 10,
                        offset: 0,
                    },
                )
                .unwrap();
                assert_eq!(occurrences.total, links.matches("](").count());
                assert_eq!(
                    occurrences.links[0].destination,
                    if links.starts_with("[Topic](../concepts/z-alias.md)") {
                        "../concepts/z-alias.md"
                    } else {
                        "../concepts/topic.md"
                    }
                );
                let refusal = plan_concept_backlinks(
                    &pages,
                    root.path(),
                    &dirs,
                    SynthesisPolicy::Record,
                    &lk_vault::ReadControl::default(),
                )
                .err()
                .expect("leaf symlink publication must remain refused");
                assert!(refusal.to_string().contains("direct file address"));
                assert_eq!(
                    std::fs::read_to_string(root.path().join(origin)).unwrap(),
                    raw
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn source_alias_contexts_compare_verified_target_owners_and_keep_missing_targets_distinct() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("daily/nested")).unwrap();
        let source = root.path().join("daily/report.md");
        std::fs::write(
            &source,
            "---\ntype: daily\ntitle: Report\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../report.md", root.path().join("daily/nested/report.md"))
            .unwrap();
        std::os::unix::fs::symlink("../wiki", root.path().join("daily/wiki")).unwrap();
        let pages = crate::scan::scan_vault(root.path(), true).unwrap();
        let existence = VaultExistence::build_at(root.path(), &pages, &dirs).unwrap();
        assert_ne!(
            existence.reached(&Link::to("wiki/concepts/topic.md")),
            existence.reached(&Link::to("daily/wiki/concepts/topic.md")),
            "exact readable target aliases retain their distinct address IDs"
        );
        let evidence = concept_evidence(&pages, root.path(), &dirs)
            .unwrap()
            .citations;
        assert_eq!(evidence[&concept].len(), 1);
        assert_eq!(evidence[&concept][0].path, "daily/report.md");

        // Both spellings are now missing, at different addresses. Omitting unresolved links
        // would falsely make these different contexts look equivalent.
        std::fs::remove_file(root.path().join("daily/wiki")).unwrap();
        std::fs::write(
            &source,
            "---\ntype: daily\ntitle: Report\n---\n[Missing](../missing.md)\n",
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), true).unwrap();
        let before = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        assert!(concept_evidence(&pages, root.path(), &dirs).is_err());
        assert!(concept_resynthesis(&pages, root.path(), &dirs, &concept).is_err());
        let error =
            sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap_err();
        assert!(error.to_string().contains("conflicting citation contexts"));
        assert_eq!(
            std::fs::read_to_string(root.path().join(&concept)).unwrap(),
            before
        );
    }

    #[cfg(unix)]
    #[test]
    fn source_owner_without_an_eligible_direct_address_uses_a_stable_verified_alias() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("archive")).unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(
            root.path().join("archive/report.md"),
            "---\ntype: document\ntitle: Report\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        for name in ["b", "a"] {
            std::os::unix::fs::symlink(
                "../archive/report.md",
                root.path().join(format!("daily/{name}.md")),
            )
            .unwrap();
        }
        let mut pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let evidence = concept_evidence(&pages, root.path(), &dirs)
            .unwrap()
            .citations;
        assert_eq!(evidence[&concept].len(), 1);
        assert_eq!(evidence[&concept][0].path, "daily/a.md");
        pages.reverse();
        assert_eq!(
            concept_evidence(&pages, root.path(), &dirs)
                .unwrap()
                .citations,
            evidence
        );
    }

    #[cfg(unix)]
    #[test]
    fn rss_source_aliases_keep_one_selected_citation_and_immutable_publication_guards() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        let event: lk_core::event::Event = serde_json::from_value(serde_json::json!({
            "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Report", "body":"Original report.",
            "url":"https://example.test/report", "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        })).unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        let selected = &capture.manifest.events[0];
        let binding = serde_json::json!([{
            "schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept":concept.to_string_lossy(), "manifest":reference,
            "events":[{"event_id":selected.event_id, "revision":selected.revision}]
        }]);
        let backing = root.path().join("daily/shared");
        std::fs::create_dir_all(&backing).unwrap();
        let record = serde_json::json!({"rss_original":reference});
        std::fs::write(backing.join("report.md"), format!("---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {record}\nconcept_evidence: {binding}\n---\n## Related Concepts\n- [Topic](../../wiki/concepts/topic.md)\n")).unwrap();
        std::os::unix::fs::symlink("../daily/shared", root.path().join("wiki/documents")).unwrap();
        std::os::unix::fs::symlink("report.md", backing.join("alias.md")).unwrap();
        let pages = crate::scan::scan_vault(root.path(), true).unwrap();
        let evidence = concept_evidence(&pages, root.path(), &dirs)
            .unwrap()
            .citations;
        assert_eq!(evidence[&concept].len(), 1);
        let citation = &evidence[&concept][0];
        assert_eq!(citation.path, "daily/shared/report.md");
        assert_eq!(citation.revision, selected.revision);
        assert_eq!(
            citation.rss_event.as_ref().unwrap().event_id,
            selected.event_id
        );
        let captured = capture_concept_citations(root.path(), &dirs, true).unwrap();
        assert_eq!(captured.projection().concepts[0].source_count, 1);
        assert_eq!(
            captured.projection().concepts[0].citations,
            evidence[&concept]
        );
        assert_eq!(
            concept_resynthesis(&pages, root.path(), &dirs, &concept)
                .unwrap()
                .citations,
            evidence[&concept]
        );
        let sync =
            sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(sync.resynthesize[0].citations, evidence[&concept]);
        let written = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        assert!(written.contains("source_count: 1"));
        assert!(written.contains(&citation_digest(&evidence[&concept])));
        assert_compact_sources(&written, "Sources");

        let target_alias = Path::new("wiki/concepts/selected-alias.md");
        std::os::unix::fs::symlink("topic.md", root.path().join(target_alias)).unwrap();
        let origin = backing.join("report.md");
        let aliased = std::fs::read_to_string(&origin)
            .unwrap()
            .replace("wiki/concepts/topic.md", "wiki/concepts/selected-alias.md");
        std::fs::write(&origin, &aliased).unwrap();
        let pages = crate::scan::scan_vault(root.path(), true).unwrap();
        let aliased_evidence = concept_evidence(&pages, root.path(), &dirs)
            .unwrap()
            .citations;
        assert_eq!(aliased_evidence[&concept], evidence[&concept]);
        assert_eq!(aliased_evidence[target_alias], evidence[&concept]);
        assert_eq!(
            concept_resynthesis(&pages, root.path(), &dirs, &concept)
                .unwrap()
                .citations,
            evidence[&concept]
        );
        let captured = capture_concept_citations(root.path(), &dirs, true).unwrap();
        assert!(
            captured
                .projection()
                .concepts
                .iter()
                .all(|set| set.source_count == 1 && set.citations == evidence[&concept])
        );
        assert_eq!(std::fs::read_to_string(&origin).unwrap(), aliased);

        let mut plan = lk_vault::MutationPlan::default();
        lk_vault::guard_rss_citation(&mut plan, root.path(), &concept, citation).unwrap();
        plan.create(
            "published.md",
            "Must remain absent after evidence changes.".into(),
        );
        std::fs::write(
            root.path().join(format!(
                ".lorekeeper/evidence/rss/events/{}.json",
                selected.revision
            )),
            "corrupt",
        )
        .unwrap();
        assert!(session.apply(plan).is_err());
        assert!(!root.path().join("published.md").exists());
        let held = concept_evidence(&pages, root.path(), &dirs).unwrap().held;
        assert_eq!(
            held.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([concept.clone(), target_alias.to_path_buf()]),
            "both spellings of the concept are held"
        );
        assert!(captured.verify(&[]).is_err());
    }

    /// One RSS page whose bound original is lost holds exactly the concepts it binds: their
    /// recorded state stays, they take no resynthesis and the index leaves them uncaptured, while
    /// a concept the same page only links and another original's concept derive as before.
    #[test]
    fn a_lost_rss_original_holds_only_the_concepts_its_page_binds() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = |stem: &str| PathBuf::from(format!("wiki/concepts/{stem}.md"));
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        for stem in ["a", "b", "c"] {
            std::fs::write(
                root.path().join(concept(stem)),
                format!("---\ntype: concept\ntitle: {stem}\nsource_count: 0\n---\n## Synthesis\n\n## Sources\n\n## Related\n"),
            )
            .unwrap();
        }
        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        let publish = |page: &str, date: &str, bound: &str, linked: &str| {
            let event: lk_core::event::Event = serde_json::from_value(serde_json::json!({
                "id": format!("rss:{date}:0000000000000001"), "source_id":"rss", "source_type":"rss",
                "timestamp": format!("{date}T00:00:00Z"), "date": date, "title":"Report",
                "body":"Original report.", "url":"https://example.test/report", "author":null,
                "labels":[], "category":null, "performance_category":null, "is_self":false,
                "is_personal":false, "metadata":{}
            }))
            .unwrap();
            let capture =
                lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
            let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
            let selected = capture.manifest.events[0].clone();
            let binding = serde_json::json!([{
                "schema": lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
                "concept": format!("wiki/concepts/{bound}.md"), "manifest": reference,
                "events": [{"event_id": selected.event_id, "revision": selected.revision}]
            }]);
            let record = serde_json::json!({"rss_original": reference});
            std::fs::write(
                root.path().join(page),
                format!("---\ntype: daily\ntitle: Report\nsource: rss\ncreated: {date}\nsource_record: {record}\nconcept_evidence: {binding}\n---\nSee [{linked}](../wiki/concepts/{linked}.md).\n\n## Related Concepts\n- [{bound}](../wiki/concepts/{bound}.md)\n"),
            )
            .unwrap();
            selected.revision
        };
        let lost = publish("daily/held.md", "2026-10-18", "b", "a");
        publish("daily/intact.md", "2026-10-19", "c", "a");
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let before = concept_evidence(&pages, root.path(), &dirs).unwrap();
        assert!(before.held.is_empty());
        sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
            .unwrap();

        let capture = PathBuf::from(lk_core::rss_original::event_payload_path(&lost));
        std::fs::write(root.path().join(&capture), "corrupt").unwrap();
        let hold = EvidenceHold {
            origin: "daily/held.md".into(),
            capture,
        };
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let evidence = concept_evidence(&pages, root.path(), &dirs).unwrap();
        assert_eq!(
            evidence.held,
            BTreeMap::from([(concept("b"), BTreeSet::from([hold.clone()]))])
        );
        assert!(!evidence.citations.contains_key(&concept("b")));
        for stem in ["a", "c"] {
            assert_eq!(
                evidence.citations[&concept(stem)],
                before.citations[&concept(stem)]
            );
        }

        assert!(matches!(
            concept_resynthesis(&pages, root.path(), &dirs, &concept("b")),
            Err(GraphError::EvidenceHeld { holds, .. }) if holds == BTreeSet::from([hold.clone()])
        ));
        concept_resynthesis(&pages, root.path(), &dirs, &concept("c")).unwrap();

        let recorded = std::fs::read_to_string(root.path().join(concept("b"))).unwrap();
        let sync =
            sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(sync.held.keys().collect::<Vec<_>>(), [&concept("b")]);
        assert!(sync.skipped.is_empty());
        assert_eq!(
            std::fs::read_to_string(root.path().join(concept("b"))).unwrap(),
            recorded
        );

        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        assert_eq!(
            captured
                .projection()
                .concepts
                .iter()
                .map(|set| set.path.clone())
                .collect::<Vec<_>>(),
            [concept("a"), concept("c")]
        );
        assert_eq!(captured.held().keys().collect::<Vec<_>>(), [&concept("b")]);
    }

    /// One RSS page binding two concepts to different events of its original: losing one event's
    /// payload holds only the concept selecting it, while the other derives and reconciles with
    /// its originals guarded.
    #[test]
    fn a_lost_event_holds_only_the_concept_that_selects_it() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = |stem: &str| PathBuf::from(format!("wiki/concepts/{stem}.md"));
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        for stem in ["a", "b"] {
            std::fs::write(
                root.path().join(concept(stem)),
                format!("---\ntype: concept\ntitle: {stem}\nsource_count: 0\n---\n## Synthesis\n\n## Sources\n\n## Related\n"),
            )
            .unwrap();
        }
        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        let events = (1..=2)
            .map(|n| {
                serde_json::from_value::<lk_core::event::Event>(serde_json::json!({
                    "id": format!("rss:2026-10-18:{n:016x}"), "source_id":"rss", "source_type":"rss",
                    "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title": format!("Report {n}"),
                    "body": format!("Original report {n}."), "url":"https://example.test/report",
                    "author":null, "labels":[], "category":null, "performance_category":null,
                    "is_self":false, "is_personal":false, "metadata":{}
                }))
                .unwrap()
            })
            .collect::<Vec<_>>();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(
            &events.iter().collect::<Vec<_>>(),
        )
        .unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        let selected = &capture.manifest.events;
        let binding = serde_json::json!([
            {"schema": lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA, "concept": "wiki/concepts/a.md",
             "manifest": reference, "events": [{"event_id": selected[0].event_id, "revision": selected[0].revision}]},
            {"schema": lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA, "concept": "wiki/concepts/b.md",
             "manifest": reference, "events": [{"event_id": selected[1].event_id, "revision": selected[1].revision}]}
        ]);
        let record = serde_json::json!({"rss_original": reference});
        std::fs::write(
            root.path().join("daily/report.md"),
            format!("---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {record}\nconcept_evidence: {binding}\n---\n## Related Concepts\n- [a](../wiki/concepts/a.md)\n- [b](../wiki/concepts/b.md)\n"),
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let before = concept_evidence(&pages, root.path(), &dirs).unwrap();
        assert!(before.held.is_empty());

        let capture = PathBuf::from(lk_core::rss_original::event_payload_path(
            &selected[1].revision,
        ));
        std::fs::write(root.path().join(&capture), "corrupt").unwrap();
        let hold = EvidenceHold {
            origin: "daily/report.md".into(),
            capture,
        };
        let evidence = concept_evidence(&pages, root.path(), &dirs).unwrap();
        assert_eq!(
            evidence.held,
            BTreeMap::from([(concept("b"), BTreeSet::from([hold]))])
        );
        assert_eq!(
            evidence.citations[&concept("a")],
            before.citations[&concept("a")]
        );
        let recorded = std::fs::read_to_string(root.path().join(concept("b"))).unwrap();
        let sync =
            sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(sync.held.keys().collect::<Vec<_>>(), [&concept("b")]);
        let a = std::fs::read_to_string(root.path().join(concept("a"))).unwrap();
        assert!(a.contains("source_count: 1"), "{a}");
        assert_eq!(
            std::fs::read_to_string(root.path().join(concept("b"))).unwrap(),
            recorded
        );
    }

    /// A concept page as the template renders one: every section the sweep reads, and the
    /// `llm_inputs:` mapping it records the synthesis input in.
    fn write_concept(dir: &TempDir, stem: &str, source_lines: &[&str]) {
        write_legacy_concept_page(dir, stem, source_lines, "");
    }

    fn write_concept_page(dir: &TempDir, stem: &str, source_lines: &[&str], llm_inputs: &str) {
        write_concept_body(
            dir,
            stem,
            source_lines.len(),
            llm_inputs,
            lk_core::concept_sources::render(lk_core::i18n::Locale::Ko),
        );
    }

    fn write_legacy_concept_page(
        dir: &TempDir,
        stem: &str,
        source_lines: &[&str],
        llm_inputs: &str,
    ) {
        write_concept_body(
            dir,
            stem,
            source_lines.len(),
            llm_inputs,
            &source_lines.join("\n"),
        );
    }

    fn write_concept_body(
        dir: &TempDir,
        stem: &str,
        count: usize,
        llm_inputs: &str,
        sources: &str,
    ) {
        let path = dir.path().join("wiki/concepts").join(format!("{stem}.md"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let sources = if sources.is_empty() {
            String::new()
        } else {
            format!("{sources}\n\n")
        };
        std::fs::write(
            &path,
            format!(
                "---\nid: {stem}\nsource_count: {count}\nllm_inputs:\n{llm_inputs}---\n\n\
                 # {stem}\n\n## 핵심\n\nWhat {stem} is.\n\n## 출처\n\n{sources}\
                 ## 메타\n\n- key: value\n"
            ),
        )
        .unwrap();
    }

    fn assert_compact_sources(content: &str, heading: &str) {
        assert_eq!(
            lk_core::concept_sources::classify(
                section_body(content, heading).unwrap(),
                Path::new("wiki/concepts/topic.md")
            ),
            lk_core::concept_sources::SourcesBody::Compact
        );
    }

    #[test]
    fn compact_sources_bound_prose_without_truncating_evidence_or_inventing_deltas() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        for index in 0..240 {
            std::fs::write(
                root.path().join(format!("daily/source-{index:03}.md")),
                "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n",
            )
            .unwrap();
        }
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let before = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        let first =
            sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(first.updated[0].added.as_ref().unwrap().len(), 240);
        let after = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        let body = section_body(&after, "Sources").unwrap();
        assert_compact_sources(&after, "Sources");
        assert!(body.chars().count() < 300);
        let authored_revision =
            |raw: &str| lk_core::concept::source_revision(&frontmatter::parse_page(raw).unwrap());
        assert_ne!(
            authored_revision(&before),
            authored_revision(&after),
            "the exact body migration truthfully changes authored revision"
        );
        let captured = capture_concept_citations(root.path(), &dirs, false).unwrap();
        let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
        let snapshot = lk_vault::prepare_search_with_citations(
            &session,
            &dirs,
            captured.projection(),
            |selected| {
                captured
                    .verify(selected)
                    .map_err(GraphError::into_vault_error)
            },
        )
        .unwrap();
        let mut options = lk_vault::CitationOptions {
            snapshot: &snapshot.snapshot,
            limit: 100,
            offset: 0,
        };
        let mut read = Vec::new();
        loop {
            let page = lk_vault::inspect_concept_citations(root.path(), &dirs, &concept, &options)
                .unwrap();
            assert_eq!(page.source_count, 240);
            assert_eq!(page.total, 240);
            assert_eq!(
                page.digest,
                citation_digest(&first.resynthesize[0].citations)
            );
            read.extend(page.citations);
            let Some(offset) = page.next_offset else {
                break;
            };
            options.offset = offset;
        }
        assert_eq!(read, first.resynthesize[0].citations);
        std::fs::write(
            root.path().join("daily/source-240.md"),
            "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let changed =
            sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(changed.updated[0].added, None);
        assert_eq!(changed.updated[0].removed, None);
        assert_eq!(changed.resynthesize[0].citations.len(), 241);
        let grown = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        assert_eq!(section_body(&grown, "Sources").unwrap(), body);
        assert_eq!(
            authored_revision(&grown),
            authored_revision(&after),
            "future citation growth changes evidence input/count, not the stable projection"
        );
        let same =
            sync_concept_backlinks_in_session(&pages, &session, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(same.unchanged, 1);
        assert!(same.updated.is_empty());
    }

    #[test]
    fn custom_sources_stay_verbatim_while_count_and_input_are_reconciled() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = write_owner_test_concept(root.path());
        let custom = "\n- [Old](../../daily/old.md)\n\nAuthored explanation.\n\n```markdown\n## Quoted\n```\n\n";
        let original = std::fs::read_to_string(root.path().join(&concept))
            .unwrap()
            .replace("## Sources\n\n", &format!("## Sources\n{custom}"));
        std::fs::write(root.path().join(&concept), &original).unwrap();
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(
            root.path().join("daily/report.md"),
            "---\ntype: daily\n---\n[Topic](../wiki/concepts/topic.md)\n",
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let report =
            sync_concept_backlinks(&pages, root.path(), false, &dirs, SynthesisPolicy::Record)
                .unwrap();
        assert_eq!(report.preserved_sources, vec![concept.clone()]);
        assert_eq!(report.updated[0].added, None);
        assert_eq!(report.updated[0].removed, None);
        assert_eq!(report.resynthesize[0].citations.len(), 1);
        let updated = std::fs::read_to_string(root.path().join(&concept)).unwrap();
        assert_eq!(
            section_body(&updated, "Sources"),
            section_body(&original, "Sources")
        );
        assert!(updated.contains("source_count: 1"));
        assert!(updated.contains(&citation_digest(&report.resynthesize[0].citations)));
    }

    /// The `llm_inputs` block of a page whose synthesis was written from `citations`.
    fn synthesized_from(citations: &[&str]) -> String {
        let digest = fixture_digest(
            &citations
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
        );
        format!("  synthesis: \"{digest}\"\n  synthesis_done: \"{digest}\"\n")
    }

    #[test]
    fn a_case_alias_is_evidence_only_when_the_filesystem_reaches_it() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        std::fs::create_dir_all(root.path().join("daily/news")).unwrap();
        std::fs::write(
            root.path().join("wiki/concepts/topic.md"),
            "---\ntype: concept\ntitle: Topic\n---\n## Synthesis\n\n## Sources\n\n## Related\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("daily/news/day.md"),
            "---\ntype: daily\ntitle: Day\n---\n[Topic](../../wiki/concepts/TOPIC.md)\n",
        )
        .unwrap();
        let aliases = root.path().join("wiki/concepts/TOPIC.md").is_file();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let report = super::sync_concept_backlinks(
            &pages,
            root.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        let output = std::fs::read_to_string(root.path().join("wiki/concepts/topic.md")).unwrap();
        assert!(output.contains(&format!("source_count: {}", usize::from(aliases))));
        assert_compact_sources(&output, "Sources");
        assert_eq!(report.resynthesize.is_empty(), !aliases);
    }

    #[test]
    fn punctuation_distinct_source_addresses_keep_their_own_revision() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        std::fs::create_dir_all(root.path().join("wiki/documents")).unwrap();
        std::fs::write(root.path().join("wiki/concepts/topic.md"), "---\ntype: concept\ntitle: Topic\n---\n# Topic\n\n## Synthesis\n\n## Sources\n\n## Related\n").unwrap();
        std::fs::write(
            root.path().join("wiki/documents/a-b.md"),
            "---\ntype: document\ntitle: Citing\n---\n[Topic](../concepts/topic.md)\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("wiki/documents/a_b.md"),
            "---\ntype: document\ntitle: Unrelated\n---\nDifferent evidence.\n",
        )
        .unwrap();
        let pages = crate::scan::scan_vault(root.path(), false).unwrap();
        let report = sync_fixture(
            &pages,
            root.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        let output = std::fs::read_to_string(root.path().join("wiki/concepts/topic.md")).unwrap();
        assert_compact_sources(&output, "Sources");
        assert!(!output.contains("a_b.md"));
        assert_eq!(
            report.resynthesize[0].citations[0].path,
            "wiki/documents/a-b.md"
        );
    }

    #[test]
    fn inserts_missing_backlink() {
        let dir = TempDir::new().unwrap();
        write_concept(&dir, "oy365", &[]);

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            // A daily page that links the concept.
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.updated.len(), 1);
        assert_eq!(report.unchanged, 0);
        assert_eq!(
            report.updated[0].added,
            Some(vec!["daily/slack/2026-05-20".into()])
        );
        assert_eq!(report.updated[0].removed, Some(Vec::new()));

        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        assert_compact_sources(&content, "출처");
        assert!(content.contains("source_count: 1"));
    }

    /// `source_count` is re-derived, not merely kept consistent with the section beside it.
    /// A page whose entries are already right but whose count is wrong — a hand edit, a run
    /// that died between the two writes — is exactly the drift this command exists to
    /// repair, and it is the one shape that looks unchanged if the two facts are checked as
    /// alternatives rather than together.
    #[test]
    fn a_correct_source_list_with_a_wrong_count_is_still_repaired() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/oy365.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nid: oy365\nsource_count: 7\nllm_inputs:\n---\n\n# oy365\n\n## 핵심\n\nWhat oy365 is.\n\n## 출처\n\n- [daily/slack/2026-05-20](../../daily/slack/2026-05-20.md)\n\n## 메타\n\n- key: value\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.unchanged, 0, "a wrong count is not 'unchanged'");
        assert_eq!(report.updated.len(), 1);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("source_count: 1"), "{content}");
    }

    #[test]
    fn removes_stale_backlink() {
        let dir = TempDir::new().unwrap();
        // Disk says the concept is referenced by an old daily page that no longer
        // links to it.
        write_concept(&dir, "oy365", &["- [old](../../daily/slack/2026-01-01.md)"]);

        let pages = vec![build_page(
            "wiki/concepts/oy365",
            "wiki/concepts/oy365.md",
            &[],
        )];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.updated.len(), 1);
        assert_eq!(report.updated[0].added, Some(Vec::new()));
        assert_eq!(
            report.updated[0].removed,
            Some(vec!["daily/slack/2026-01-01".into()])
        );

        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        assert_compact_sources(&content, "출처");
        assert!(!content.contains("2026-01-01"));
    }

    #[test]
    fn preserves_other_sections() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/oy365.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nid: oy365\nllm_inputs:\n---\n\n# oy365\n\n## 핵심\n\nThis is the synthesis paragraph.\n\n## 출처\n\n- [old](../../daily/x/old.md)\n\n## 메타\n\n- references: 1\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/x/2026-05-20",
                "daily/x/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("## 핵심\n\nThis is the synthesis paragraph."));
        assert!(content.contains("## 메타\n\n- references: 1"));
        assert_compact_sources(&content, "출처");
        assert!(!content.contains("(../../daily/x/old.md)"));
    }

    #[test]
    fn dry_run_does_not_write() {
        let dir = TempDir::new().unwrap();
        write_concept(&dir, "oy365", &[]);
        let before = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/x/2026-05-20",
                "daily/x/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            true,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.dry_run);
        assert_eq!(report.updated.len(), 1);

        let after = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        assert_eq!(before, after, "dry-run must not write");
    }

    #[test]
    fn idempotent_on_second_run() {
        let dir = TempDir::new().unwrap();
        write_concept(&dir, "oy365", &[]);

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/x/2026-05-20",
                "daily/x/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        // First run rewrites the page.
        let first = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(first.updated.len(), 1);

        // Second run: every concept page is already in sync.
        let second = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(second.updated.is_empty());
        assert_eq!(second.unchanged, 1);
    }

    #[test]
    fn english_locale_uses_sources_heading() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/oy365.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nid: oy365\nllm_inputs:\n---\n\n# oy365\n\n## Synthesis\n\nWhat oy365 is.\n\n## Sources\n\n\n## Metadata\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/x/2026-05-20",
                "daily/x/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            section_body(&content, "Sources").unwrap().trim(),
            lk_core::concept_sources::render(lk_core::i18n::Locale::En)
        );
    }

    #[test]
    fn self_link_to_concept_is_ignored() {
        // A concept page that links itself should not list itself as a source.
        let dir = TempDir::new().unwrap();
        write_concept_page(&dir, "oy365", &[], &synthesized_from(&[]));

        let pages = vec![build_page(
            "wiki/concepts/oy365",
            "wiki/concepts/oy365.md",
            &["wiki/concepts/oy365"],
        )];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.updated.len(), 0);
        assert_eq!(report.unchanged, 1);
    }

    #[test]
    fn concept_to_concept_link_is_not_a_source() {
        // Only content pages qualify as sources; a citation from another concept
        // belongs in `## Related` and must not be credited here.
        let dir = TempDir::new().unwrap();
        write_concept_page(&dir, "target", &[], &synthesized_from(&[]));
        write_concept_page(&dir, "citer", &[], &synthesized_from(&[]));

        let pages = vec![
            build_page("wiki/concepts/target", "wiki/concepts/target.md", &[]),
            build_page(
                "wiki/concepts/citer",
                "wiki/concepts/citer.md",
                &["wiki/concepts/target"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.updated.is_empty());
    }

    /// A concept whose evidence has moved is owed a rewritten synthesis, and the sweep that
    /// derives the evidence is what says so. The anchor travels with it: a page keeps the
    /// heading it was written under, so a result must land there rather than under whatever
    /// `vault.locale` says today.
    #[test]
    fn a_concept_whose_citations_moved_is_owed_a_synthesis() {
        let dir = TempDir::new().unwrap();
        write_concept_page(&dir, "oy365", &[], &synthesized_from(&[]));
        let path = dir.path().join("wiki/concepts/oy365.md");
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.replacen("---\n", "---\ntype: concept\n", 1)).unwrap();

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.resynthesize.len(), 1, "{report:?}");
        let owed = &report.resynthesize[0];
        assert_eq!(owed.anchor, "## 핵심");
        assert_eq!(owed.citations[0].path, "daily/slack/2026-05-20.md");

        // The page now records the input its synthesis is owed against, so the drain that
        // writes the section has something to stamp against.
        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        let digest = fixture_digest(&["daily/slack/2026-05-20".to_owned()]);
        assert!(
            content.contains(&format!("synthesis: \"{digest}\"")),
            "{content}"
        );
    }

    /// A synthesis already written from the set the page carries is owed nothing, so a
    /// re-run of the janitor never spends an LLM session on a concept nothing has changed
    /// about — the same self-perpetuating cache every other section has.
    #[test]
    fn a_synthesis_matching_its_evidence_is_owed_nothing() {
        let dir = TempDir::new().unwrap();
        write_concept_page(
            &dir,
            "oy365",
            &["- [daily/slack/2026-05-20](../../daily/slack/2026-05-20.md)"],
            &synthesized_from(&["daily/slack/2026-05-20"]),
        );

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.resynthesize.is_empty(), "{report:?}");
        assert_eq!(report.unchanged, 1);
    }

    /// Repairing a citation label does not change the source revision it already answers.
    #[test]
    fn a_stale_citation_label_does_not_owe_a_new_synthesis() {
        let dir = TempDir::new().unwrap();
        write_legacy_concept_page(
            &dir,
            "oy365",
            &["- [Stale Label](../documents/spec.md)"],
            &synthesized_from(&["wiki/documents/spec"]),
        );

        let mut source = build_page(
            "wiki/documents/spec",
            "wiki/documents/spec.md",
            &["wiki/concepts/oy365"],
        );
        source.title = "Current Title".into();
        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            source,
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(
            report.resynthesize.is_empty(),
            "the source revision is unchanged: {report:?}"
        );
        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        assert_compact_sources(&content, "출처");
        assert!(!content.contains("Stale Label"));
    }

    /// The two questions are independent. A page whose sources list is already correct can
    /// still be owed a synthesis, and asking them together would leave it owed forever.
    #[test]
    fn a_page_in_sync_can_still_be_owed_a_synthesis() {
        let dir = TempDir::new().unwrap();
        write_concept_page(
            &dir,
            "oy365",
            &["- [daily/slack/2026-05-20](../../daily/slack/2026-05-20.md)"],
            &format!(
                "  synthesis: \"{}\"\n",
                fixture_digest(&["daily/slack/2026-05-20".to_owned()])
            ),
        );
        let path = dir.path().join("wiki/concepts/oy365.md");
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.replacen("---\n", "---\ntype: concept\n", 1)).unwrap();

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.unchanged, 1, "nothing to rewrite: {report:?}");
        assert_eq!(
            report.resynthesize.len(),
            1,
            "the input is recorded and unanswered: {report:?}"
        );
    }

    /// A page that already holds written prose and has recorded no input is ADOPTED: the
    /// prose becomes the answer for the evidence the page carries. Queueing it instead is an
    /// upgrade that replaces every authored synthesis in the vault in one unattended run.
    #[test]
    fn authored_definition_adoption_uses_commonmark_physical_lines() {
        for (body, ending) in ["\n", "\r\n", "\r"].into_iter().flat_map(|ending| {
            [
                "> [!note] Annotation\n\nAn authored definition.\n",
                "> An authored definition.\n",
                "> \\[!note] An authored definition.\n",
                "> ```text\n> # Literal definition\n> ```\n",
                "> > [!note] Nested annotation\n>\n> An authored definition.\n",
                "- > > [!note] Nested annotation\n  >\n  > An authored definition.\n",
            ]
            .into_iter()
            .map(move |body| (body, ending))
        }) {
            let dir = TempDir::new().unwrap();
            write_concept_page(&dir, "legacy", &[], "");
            let concept = dir.path().join("wiki/concepts/legacy.md");
            let body = body.replace('\n', ending);
            let raw = std::fs::read_to_string(&concept)
                .unwrap()
                .replace("What legacy is.", &body);
            std::fs::write(&concept, raw).unwrap();
            let pages = vec![
                build_page("wiki/concepts/legacy", "wiki/concepts/legacy.md", &[]),
                build_page(
                    "daily/slack/2026-05-20",
                    "daily/slack/2026-05-20.md",
                    &["wiki/concepts/legacy"],
                ),
            ];
            let report = sync_fixture(
                &pages,
                dir.path(),
                false,
                &VaultDirs::default(),
                SynthesisPolicy::Record,
            )
            .unwrap();
            assert_eq!(report.adopted.len(), 1, "{ending:?}: {report:?}");
            assert!(report.resynthesize.is_empty(), "{report:?}");
            let updated = std::fs::read_to_string(concept).unwrap();
            assert!(updated.contains(&body));
            assert!(updated.contains("synthesis_done:"));
        }
    }

    #[test]
    fn a_written_synthesis_with_no_recorded_input_is_adopted_not_replaced() {
        let dir = TempDir::new().unwrap();
        write_concept_page(&dir, "legacy", &[], "");

        let pages = vec![
            build_page("wiki/concepts/legacy", "wiki/concepts/legacy.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/legacy"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(
            report
                .adopted
                .iter()
                .map(|a| a.path.clone())
                .collect::<Vec<_>>(),
            vec![PathBuf::from("wiki/concepts/legacy.md")]
        );
        assert_eq!(report.adopted[0].citations, 1);
        assert!(report.resynthesize.is_empty(), "{report:?}");

        // Both markers, so the page reads as answered rather than as work nothing did.
        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/legacy.md")).unwrap();
        let digest = fixture_digest(&["daily/slack/2026-05-20".to_owned()]);
        assert!(
            content.contains(&format!("synthesis: \"{digest}\"")),
            "{content}"
        );
        assert!(
            content.contains(&format!("synthesis_done: \"{digest}\"")),
            "{content}"
        );
    }

    /// A page the sweep could not WRITE was decided nothing about. Reporting it adopted
    /// beside the line reporting it skipped announces a decision that did not happen, and
    /// repeats it on every run.
    #[test]
    fn a_page_that_could_not_be_written_is_not_reported_adopted() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/bare.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "# Bare\n\n## 핵심\n\nHand written prose.\n\n## 출처\n\n## 메타\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/bare", "wiki/concepts/bare.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/bare"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.skipped, vec![PathBuf::from("wiki/concepts/bare.md")]);
        assert!(report.adopted.is_empty(), "{report:?}");
    }

    /// A concept's relations answer to the same evidence its synthesis does, so one task
    /// writes both and the sweep hands it both headings — each spelled as the page spells it,
    /// since a `vault.locale` switch renames them and the digest deliberately ignores locale.
    /// A page without the section gets `None`: `replace_section` leaves a page unchanged when
    /// the heading is absent, so a writer handed an anchor the page lacks would report a write
    /// that never happened.
    #[test]
    fn what_is_owed_carries_both_headings_as_the_page_spells_them() {
        for (body, expected) in [
            ("## 핵심\n\n## 출처\n\n## 관련\n", Some("## 관련")),
            (
                "## Synthesis\n\n## Sources\n\n## Related\n",
                Some("## Related"),
            ),
            ("## 핵심\n\n## 출처\n", None),
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("wiki/concepts/rag.md");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                format!("---\nid: rag\ntype: concept\nsource_count: 0\nllm_inputs:\n---\n\n# RAG\n\n{body}"),
            )
            .unwrap();

            let pages = vec![
                build_page("wiki/concepts/rag", "wiki/concepts/rag.md", &[]),
                build_page(
                    "daily/slack/2026-05-20",
                    "daily/slack/2026-05-20.md",
                    &["wiki/concepts/rag"],
                ),
            ];

            let report = sync_fixture(
                &pages,
                dir.path(),
                false,
                &VaultDirs::default(),
                SynthesisPolicy::Record,
            )
            .unwrap();

            let owed = report.resynthesize.first().unwrap_or_else(|| {
                panic!("a cited page with a synthesis heading is owed one: {report:?}")
            });
            assert_eq!(
                owed.related_anchor.as_deref(),
                expected,
                "body was:\n{body}"
            );
        }
    }

    /// What is adopted has to BE an answer. A body of nothing but a callout is a marker
    /// somebody left, and freezing one has `graph lint` report an open disagreement that
    /// nothing is scheduled to restate or resolve.
    #[test]
    fn a_body_that_only_annotates_is_not_an_answer_to_adopt() {
        for body in [
            "> [!conflict] two sources disagree on the retention window",
            "> [!note] Annotation only\n> No authored definition outside this annotation.",
            "> > [!conflict] nested annotation only",
            "- > [!conflict] list annotation only",
            "### Notes",
            "## Later\n\n> a quoted line",
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("wiki/concepts/marker.md");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                format!(
                    "---\nid: marker\ntype: concept\nsource_count: 0\nllm_inputs:\n---\n\n# M\n\n\
                     ## 핵심\n\n{body}\n\n## 출처\n\n## 메타\n"
                ),
            )
            .unwrap();

            let pages = vec![
                build_page("wiki/concepts/marker", "wiki/concepts/marker.md", &[]),
                build_page(
                    "daily/slack/2026-05-20",
                    "daily/slack/2026-05-20.md",
                    &["wiki/concepts/marker"],
                ),
            ];

            let report = sync_fixture(
                &pages,
                dir.path(),
                false,
                &VaultDirs::default(),
                SynthesisPolicy::Record,
            )
            .unwrap();
            assert!(report.adopted.is_empty(), "{body}: {report:?}");
            assert_eq!(report.resynthesize.len(), 1, "{body}: {report:?}");
        }
    }

    /// Adoption is about PROSE, not about the marker being absent. A page whose synthesis is
    /// empty has nothing to adopt, so it is owed one — otherwise a concept created without a
    /// grounding sentence would be marked answered while its section stayed blank.
    #[test]
    fn an_empty_synthesis_with_no_recorded_input_is_owed_one() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/blank.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nid: blank\ntype: concept\nsource_count: 0\nllm_inputs:\n---\n\n# Blank\n\n\
             ## 핵심\n\n## 출처\n\n## 메타\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/blank", "wiki/concepts/blank.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/blank"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.adopted.is_empty(), "{report:?}");
        assert_eq!(report.resynthesize.len(), 1, "{report:?}");
    }

    #[test]
    fn new_synthesis_requires_a_declared_concept_but_skip_keeps_legacy_bookkeeping() {
        for declared in [false, true] {
            for changed_input in [false, true] {
                for policy in [SynthesisPolicy::Record, SynthesisPolicy::Skip] {
                    let dir = TempDir::new().unwrap();
                    let path = PathBuf::from("wiki/concepts/topic.md");
                    std::fs::create_dir_all(dir.path().join(path.parent().unwrap())).unwrap();
                    let format = if declared { "type: concept\n" } else { "" };
                    let input = if changed_input {
                        synthesized_from(&[])
                    } else {
                        String::new()
                    };
                    let body = if changed_input {
                        "An established answer."
                    } else {
                        ""
                    };
                    let raw = format!(
                        "---\n{format}title: Topic\nsource_count: 77\nllm_inputs:\n{input}\
                         ---\n## Synthesis\n{body}\n\n## Sources\n\n## Related\n"
                    );
                    std::fs::write(dir.path().join(&path), &raw).unwrap();
                    let pages = vec![
                        build_page("wiki/concepts/topic", "wiki/concepts/topic.md", &[]),
                        build_page("daily/source", "daily/source.md", &["wiki/concepts/topic"]),
                    ];
                    let report =
                        sync_fixture(&pages, dir.path(), false, &VaultDirs::default(), policy)
                            .unwrap();
                    let updated = std::fs::read_to_string(dir.path().join(&path)).unwrap();
                    if !declared && policy == SynthesisPolicy::Record {
                        assert_eq!(report.skipped, vec![path], "{report:?}");
                        assert!(report.updated.is_empty(), "{report:?}");
                        assert!(report.resynthesize.is_empty(), "{report:?}");
                        assert_eq!(updated, raw);
                        continue;
                    }
                    assert!(report.skipped.is_empty(), "{report:?}");
                    assert!(updated.contains("source_count: 1"), "{updated}");
                    assert_compact_sources(&updated, "Sources");
                    assert_eq!(
                        report.resynthesize.len(),
                        usize::from(policy == SynthesisPolicy::Record),
                        "{report:?}"
                    );
                    if policy == SynthesisPolicy::Skip {
                        if changed_input {
                            assert!(updated.contains(&input), "{updated}");
                        } else {
                            assert!(!updated.contains("synthesis:"), "{updated}");
                        }
                    }
                }
            }
        }
    }

    /// A concept page written before the input existed carries no `llm_inputs:` mapping. The
    /// sweep DERIVES that input, so it establishes the mapping rather than skipping every
    /// page in an existing vault.
    #[test]
    fn a_page_with_no_llm_inputs_mapping_gains_one() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/legacy.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nid: legacy\nsource_count: 0\n---\n\n# Legacy\n\n\
             ## 핵심\n\nWritten before the input existed.\n\n## 출처\n\n\n## 메타\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/legacy", "wiki/concepts/legacy.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/legacy"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.skipped.is_empty(), "{report:?}");
        assert_eq!(report.adopted.len(), 1, "{report:?}");

        let content = std::fs::read_to_string(&path).unwrap();
        let digest = fixture_digest(&["daily/slack/2026-05-20".to_owned()]);
        let page = lk_vault::parse_page(&content).unwrap();
        let inputs = &page.frontmatter.fields["llm_inputs"];
        assert_eq!(inputs["synthesis"], digest.as_str(), "{content}");
        assert_eq!(
            lk_vault::generated_sections(&page)
                .get("출처")
                .map(String::as_str),
            lk_vault::section_body(&content, "출처")
                .map(lk_vault::generated_body_digest)
                .as_deref(),
            "the rewritten sources section records the body it wrote: {content}"
        );
    }

    /// A concept NOTHING cites is owed nothing: there is no evidence for a synthesis to
    /// answer to, so a queued task would send a drain to read an empty set. It records no
    /// input either, which is what keeps `lore doctor` from reporting an unanswered one
    /// forever.
    #[test]
    fn an_uncited_concept_is_owed_no_synthesis() {
        let dir = TempDir::new().unwrap();
        write_concept_page(&dir, "orphan", &[], "");

        let pages = vec![build_page(
            "wiki/concepts/orphan",
            "wiki/concepts/orphan.md",
            &[],
        )];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.resynthesize.is_empty(), "{report:?}");
        assert_eq!(report.unchanged, 1, "{report:?}");

        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/orphan.md")).unwrap();
        assert!(!content.contains("synthesis:"), "{content}");
    }

    /// A concept whose last citation was deleted keeps the input it already answered. Its
    /// synthesis still states what the vault learned, and no rewrite could improve on it from
    /// a set that is now empty — so it is neither owed work nor left looking unanswered.
    #[test]
    fn losing_every_citation_leaves_the_answered_input_alone() {
        let dir = TempDir::new().unwrap();
        write_concept_page(
            &dir,
            "oy365",
            &["- [daily/slack/2026-05-20](../../daily/slack/2026-05-20.md)"],
            &synthesized_from(&["daily/slack/2026-05-20"]),
        );

        // The citing page is gone from the vault entirely.
        let pages = vec![build_page(
            "wiki/concepts/oy365",
            "wiki/concepts/oy365.md",
            &[],
        )];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.resynthesize.is_empty(), "{report:?}");
        assert_eq!(report.updated.len(), 1, "the sources list is now empty");

        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        let digest = fixture_digest(&["daily/slack/2026-05-20".to_owned()]);
        assert!(
            content.contains(&format!("synthesis_done: \"{digest}\"")),
            "the answered input survives losing its evidence:\n{content}"
        );
    }

    /// An input the page never ANSWERED is the opposite case and is withdrawn. It promised
    /// that something would write the section from those citations; the citations are gone,
    /// so the queued task keeps classifying `current` against the input still on the page and
    /// a drain reaching it writes a synthesis of pages the vault no longer holds — stamped as
    /// answered, on a page whose sources list is empty. Nothing later could clear it: this
    /// sweep is the only thing that knows the promise was made.
    #[test]
    fn losing_every_citation_withdraws_an_input_nothing_answered() {
        let dir = TempDir::new().unwrap();
        let digest = fixture_digest(&["daily/slack/2026-05-20".to_owned()]);
        write_concept_page(
            &dir,
            "oy365",
            &["- [daily/slack/2026-05-20](../../daily/slack/2026-05-20.md)"],
            &format!("  synthesis: \"{digest}\"\n"),
        );

        let pages = vec![build_page(
            "wiki/concepts/oy365",
            "wiki/concepts/oy365.md",
            &[],
        )];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(
            report.withdrawn,
            vec![PathBuf::from("wiki/concepts/oy365.md")]
        );
        assert!(report.resynthesize.is_empty(), "{report:?}");

        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        assert!(
            !content.contains("synthesis:"),
            "an input nothing can answer is removed, not left for a drain:\n{content}"
        );
        assert!(
            content.contains("llm_inputs:"),
            "the mapping itself stays — other keys may live under it:\n{content}"
        );
    }

    /// Withdrawal answers to the citation set, not to whether anything is owed. Nothing is
    /// owed for three reasons and only one of them says the promise is unkeepable: under
    /// `Skip` — the provider a CI or dev run uses precisely to touch no LLM plane — a fully
    /// cited page would lose the input its queued task is keyed to, and `queue prune` would
    /// then delete the task and its file.
    #[test]
    fn a_run_with_no_llm_plane_withdraws_nothing_from_a_cited_page() {
        let dir = TempDir::new().unwrap();
        let digest = fixture_digest(&["daily/slack/2026-05-20".to_owned()]);
        write_concept_page(
            &dir,
            "oy365",
            &["- [daily/slack/2026-05-20](../../daily/slack/2026-05-20.md)"],
            &format!("  synthesis: \"{digest}\"\n"),
        );

        let pages = vec![
            build_page("wiki/concepts/oy365", "wiki/concepts/oy365.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/oy365"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Skip,
        )
        .unwrap();
        assert!(report.withdrawn.is_empty(), "{report:?}");

        let content = std::fs::read_to_string(dir.path().join("wiki/concepts/oy365.md")).unwrap();
        assert!(
            content.contains(&format!("synthesis: \"{digest}\"")),
            "the input its queued task is keyed to survives a run with no LLM plane:\n{content}"
        );
    }

    /// A page with no frontmatter block at all has nowhere to record any of this, and is not
    /// reported as owing a synthesis: the task would name a page that cannot receive the
    /// result, and every drain would fail on it forever.
    #[test]
    fn a_page_with_no_frontmatter_is_skipped_not_queued() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wiki/concepts/bare.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "# Bare\n\n## 핵심\n\nNo frontmatter at all.\n\n## 출처\n\n\n## 메타\n",
        )
        .unwrap();

        let pages = vec![
            build_page("wiki/concepts/bare", "wiki/concepts/bare.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/bare"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert_eq!(report.skipped, vec![PathBuf::from("wiki/concepts/bare.md")]);
        assert!(report.resynthesize.is_empty(), "{report:?}");
        assert!(report.updated.is_empty(), "{report:?}");
    }

    /// The Sources body is a discovery instruction, not the evidence. A page missing its heading
    /// still records the count and the input its synthesis is owed against, so a drain answers
    /// the citations the page has now; no heading is invented for it.
    #[test]
    fn a_page_without_its_sources_heading_still_records_its_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wiki/concepts/bare.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "---\nid: bare\ntype: concept\ntitle: \"Bare\"\nsource_count: 0\n---\n\n\
             # Bare\n\n## Synthesis\n";
        std::fs::write(&path, original).unwrap();
        let pages = vec![
            build_page("wiki/concepts/bare", "wiki/concepts/bare.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/bare"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.skipped.is_empty(), "{report:?}");
        assert_eq!(report.updated.len(), 1, "{report:?}");
        assert_eq!(report.resynthesize.len(), 1, "{report:?}");
        let owed = citation_digest(&report.resynthesize[0].citations);

        let after = std::fs::read_to_string(&path).unwrap();
        let parsed = frontmatter::parse_page(&after).unwrap();
        assert_eq!(
            llm_input(&parsed, frontmatter::field::SYNTHESIS),
            Some(owed.as_str())
        );
        assert!(after.contains("source_count: 1"), "{after}");
        assert!(
            resolve_section(&after, |s| s.concept_sources).is_none(),
            "{after}"
        );
        assert!(after.ends_with("## Synthesis\n"), "{after}");
    }

    /// Deleting only the Sources heading leaves its generated instruction under Synthesis. That
    /// instruction is not an answer to adopt: the page stays owed a synthesis.
    #[test]
    fn a_generated_instruction_left_under_synthesis_is_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wiki/concepts/bare.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                "---\nid: bare\ntype: concept\ntitle: \"Bare\"\nsource_count: 0\n---\n\n\
                 # Bare\n\n## Synthesis\n\n{}\n",
                lk_core::concept_sources::render(lk_core::i18n::Locale::En)
            ),
        )
        .unwrap();
        let pages = vec![
            build_page("wiki/concepts/bare", "wiki/concepts/bare.md", &[]),
            build_page(
                "daily/slack/2026-05-20",
                "daily/slack/2026-05-20.md",
                &["wiki/concepts/bare"],
            ),
        ];

        let report = sync_fixture(
            &pages,
            dir.path(),
            false,
            &VaultDirs::default(),
            SynthesisPolicy::Record,
        )
        .unwrap();
        assert!(report.adopted.is_empty(), "{report:?}");
        assert_eq!(report.resynthesize.len(), 1, "{report:?}");
        let after = std::fs::read_to_string(&path).unwrap();
        let parsed = frontmatter::parse_page(&after).unwrap();
        let completion = frontmatter::field::completion(frontmatter::field::SYNTHESIS);
        assert!(
            llm_input(&parsed, frontmatter::field::SYNTHESIS).is_some(),
            "{after}"
        );
        assert_eq!(llm_input(&parsed, &completion), None, "{after}");
    }
}
