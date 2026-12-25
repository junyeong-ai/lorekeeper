use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use lk_core::concept::{Citation, file_revision, identity_key, source_revision};
use lk_core::config::VaultDirs;
pub use lk_core::discovery::DiscoveryQuery;

use crate::search::QueryPlan;
use crate::{SearchOptions, VaultError, search};

/// Names how candidate cards are captured. `query_revision` binds it, so a changed capture needs a
/// new name, as a changed text projection does (`KNOWLEDGE_TEXT_POLICY`).
pub const DISCOVERY_CAPTURE_POLICY: &str = "discovery-candidates-v1";
/// The bound covers the serialized card, excluding exact candidate identities.
pub const DISCOVERY_CARD_MAX_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct DiscoveryReadMetrics {
    pub files: usize,
    /// Files among `files` whose text an earlier traversal in this run read while the file
    /// carried the same device, inode, size and modification and status-change times.
    pub reused_files: usize,
    /// Logical bytes consumed: the header/probe for vocabulary, complete UTF-8
    /// text for knowledge and matched rereads. Excludes buffered read-ahead.
    pub bytes: usize,
    pub enumeration_duration_us: u64,
    pub read_duration_us: u64,
    pub max_read_duration_us: u64,
    pub parse_duration_us: u64,
}

impl DiscoveryReadMetrics {
    pub(crate) fn record_read(&mut self, bytes: usize, elapsed: std::time::Duration) {
        self.files += 1;
        self.bytes += bytes;
        let duration = elapsed.as_micros() as u64;
        self.read_duration_us += duration;
        self.max_read_duration_us = self.max_read_duration_us.max(duration);
    }

    fn accumulate(&mut self, other: Self) {
        self.files += other.files;
        self.reused_files += other.reused_files;
        self.bytes += other.bytes;
        self.enumeration_duration_us += other.enumeration_duration_us;
        self.read_duration_us += other.read_duration_us;
        self.max_read_duration_us = self.max_read_duration_us.max(other.max_read_duration_us);
        self.parse_duration_us += other.parse_duration_us;
    }
}

/// Existing reads from successful fresh captures. Durations are summed microseconds,
/// not filesystem latency attribution or a frozen-corpus guarantee.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct DiscoveryCaptureMetrics {
    pub captures: usize,
    pub vocabulary: DiscoveryReadMetrics,
    pub knowledge: DiscoveryReadMetrics,
    pub matched_rereads: DiscoveryReadMetrics,
    pub projection_match_duration_us: u64,
}

impl DiscoveryCaptureMetrics {
    pub fn accumulate(&mut self, other: Self) {
        self.captures += other.captures;
        self.vocabulary.accumulate(other.vocabulary);
        self.knowledge.accumulate(other.knowledge);
        self.matched_rereads.accumulate(other.matched_rereads);
        self.projection_match_duration_us += other.projection_match_duration_us;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryText {
    pub text: String,
    pub truncated: bool,
}

impl DiscoveryText {
    fn build(value: &str, budget: usize) -> Self {
        let mut bytes = 0;
        let mut end = 0;
        for (at, character) in value.char_indices() {
            let width = serde_json::to_string(&character)
                .expect("a Unicode scalar serializes")
                .len()
                - 2;
            if bytes + width > budget {
                break;
            }
            bytes += width;
            end = at + character.len_utf8();
        }
        Self {
            text: value[..end].into(),
            truncated: end < value.len(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryPreview {
    pub text: DiscoveryText,
    pub kind: crate::ExcerptKind,
    /// Accepted by a read pinned to the candidate's file_revision; HTML has no locator.
    pub section: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryMatch {
    pub query_index: usize,
    pub preview: DiscoveryPreview,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryHeading {
    pub section: usize,
    pub level: u8,
    pub title: DiscoveryText,
}

/// A bounded discovery projection, never a full-body read or a semantic definition.
/// Each match previews one visible block for its recipe, not all occurrences.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryCandidateCard {
    pub title: DiscoveryText,
    pub aliases: Vec<DiscoveryText>,
    pub aliases_total: usize,
    pub aliases_truncated: bool,
    pub format: Option<DiscoveryText>,
    pub knowledge_status: lk_core::frontmatter::KnowledgeStatus,
    pub opening: DiscoveryPreview,
    pub matches: Vec<DiscoveryMatch>,
    pub matches_total: usize,
    pub matches_truncated: bool,
    pub outline: Vec<DiscoveryHeading>,
    pub outline_total: usize,
    pub outline_truncated: bool,
    pub reviews: crate::ReviewCounts,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryCandidate {
    pub path: String,
    /// Exact canonical vault-relative owner, not a name or content-equivalence key.
    pub owner: String,
    pub file_revision: String,
    pub source_revision: String,
    pub query_indexes: Vec<usize>,
    pub card: DiscoveryCandidateCard,
}

impl DiscoveryCandidate {
    pub fn preferred_path<'a>(owner: &str, left: &'a str, right: &'a str) -> &'a str {
        if left == owner || right != owner && left < right {
            left
        } else {
            right
        }
    }
}

/// Which of a query's lexical matches join the capture's roster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiscoveryRoster {
    /// Every match.
    Complete,
    /// The best matches in search order, plus every page the query names by identity.
    Ranked(NonZeroUsize),
}

/// One task-local recipe: explicit queries, their roster, and the page they are gathered for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiscoveryRecipe {
    pub queries: Vec<DiscoveryQuery>,
    pub roster: DiscoveryRoster,
    /// Vault-relative address of the page under examination. Its verified owner is never
    /// its own candidate and takes no roster place.
    pub subject: Option<PathBuf>,
}

impl DiscoveryRecipe {
    pub fn complete(queries: Vec<DiscoveryQuery>) -> Self {
        Self {
            queries,
            roster: DiscoveryRoster::Complete,
            subject: None,
        }
    }
}

/// What one query reached and how much of it the roster carries. Disclosure only:
/// these counts enter no revision, card or key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DiscoveryQueryCoverage {
    pub matched: usize,
    pub rostered: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiscoveryCapture {
    pub policy: String,
    pub revision: String,
    pub queries: Vec<DiscoveryQuery>,
    pub candidates: Vec<DiscoveryCandidate>,
    /// Aligned with `queries`.
    #[serde(skip)]
    pub coverage: Vec<DiscoveryQueryCoverage>,
    #[serde(skip)]
    pub query_revisions: BTreeMap<DiscoveryQuery, String>,
    #[serde(skip)]
    guarded_pages: BTreeMap<PathBuf, Arc<String>>,
}

impl DiscoveryCapture {
    /// Full roster bytes stay local for guards; cards do not replace those guards.
    /// Graph-owned review/evidence dependencies must be captured by the caller.
    pub fn guarded_pages(&self) -> &BTreeMap<PathBuf, Arc<String>> {
        &self.guarded_pages
    }
}

fn serialized<T: Serialize>(value: &T) -> Result<String, VaultError> {
    serde_json::to_string(value).map_err(|error| VaultError::Serialization(error.to_string()))
}

fn invalid(message: &str) -> VaultError {
    std::io::Error::other(message).into()
}

struct CapturePlan<'a> {
    queries: Vec<DiscoveryQuery>,
    plans: Vec<&'a QueryPlan>,
    batch_indexes: Vec<usize>,
    roster: DiscoveryRoster,
    subject: Option<PathBuf>,
    matched: BTreeMap<String, MatchedOwner>,
}

/// One verified owner's lexical matches before the roster is decided.
struct MatchedOwner {
    owner: PathBuf,
    path: String,
    file_revision: String,
    concept: bool,
    queries: BTreeMap<usize, QueryMatch>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct QueryMatch {
    rank: search::MatchRank,
    tie: Arc<search::SearchTie>,
}

impl<'a> CapturePlan<'a> {
    /// The plan of `recipe`, whose queries all belong to the sorted `batch_queries` that
    /// `batch_plans` evaluate together.
    fn build(
        recipe: &DiscoveryRecipe,
        root: &Path,
        batch_queries: &[&DiscoveryQuery],
        batch_plans: &'a [QueryPlan],
    ) -> Result<Self, VaultError> {
        let queries = recipe
            .queries
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let batch_indexes = queries
            .iter()
            .map(|query| {
                batch_queries
                    .binary_search(&query)
                    .expect("capture query in batch")
            })
            .collect::<Vec<_>>();
        let plans = batch_indexes
            .iter()
            .map(|&index| &batch_plans[index])
            .collect();
        let subject = match &recipe.subject {
            Some(subject) if !queries.is_empty() => Some(crate::resolve_page_owner(root, subject)?),
            _ => None,
        };
        Ok(Self {
            queries,
            plans,
            batch_indexes,
            roster: recipe.roster,
            subject,
            matched: BTreeMap::new(),
        })
    }

    /// Decide roster membership per query and report each query's coverage.
    fn select(&mut self) -> Vec<DiscoveryQueryCoverage> {
        let mut rostered = BTreeSet::new();
        let mut coverage = Vec::with_capacity(self.queries.len());
        for index in 0..self.queries.len() {
            let mut ranked = self
                .matched
                .iter()
                .filter_map(|(owner, matched)| Some((matched.queries.get(&index)?, owner)))
                .collect::<Vec<_>>();
            ranked.sort_by(|left, right| left.0.cmp(right.0));
            coverage.push(DiscoveryQueryCoverage {
                matched: ranked.len(),
                rostered: 0,
            });
            let mut places = match self.roster {
                DiscoveryRoster::Complete => ranked.len(),
                DiscoveryRoster::Ranked(limit) => limit.get(),
            };
            for (matched, owner) in ranked {
                if !matched.rank.is_identity() {
                    if places == 0 {
                        continue;
                    }
                    places -= 1;
                }
                rostered.insert(owner.clone());
            }
        }
        self.matched.retain(|owner, _| rostered.contains(owner));
        for matched in self.matched.values() {
            for index in matched.queries.keys() {
                coverage[*index].rostered += 1;
            }
        }
        coverage
    }
}

enum ReviewCapture<'a> {
    Reports(&'a [crate::ReviewReport]),
    Inventory(&'a mut crate::ReviewInventory),
}

enum ReviewPreviews<'a> {
    Empty,
    Reports(BTreeMap<String, Vec<crate::review::ReviewPreview>>),
    Inventory(&'a mut crate::ReviewInventory),
}

impl ReviewPreviews<'_> {
    fn for_owner(
        &mut self,
        owner: &str,
        read: &crate::ReadControl,
    ) -> Result<Vec<crate::review::ReviewPreview>, VaultError> {
        read.check()?;
        match self {
            Self::Empty => Ok(Vec::new()),
            Self::Reports(reports) => Ok(reports.get(owner).cloned().unwrap_or_default()),
            Self::Inventory(inventory) => inventory.previews_for_owner(owner, read),
        }
    }
}

/// Capture every lexical candidate, including retired knowledge, as one complete roster.
/// Each physical symlink owner occurs once; hard-link addresses stay distinct.
/// This observes current files rather than freezing external editors. Recompute the capture
/// before recording decisions/publication; callers own cooperating workflow/mutation leases.
pub fn capture_discovery(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
) -> Result<DiscoveryCapture, VaultError> {
    capture_discovery_inner(root, dirs, queries, None)
}

/// Share freshly read review reports within one discovery/dependency checkpoint.
/// Callers must still reread the complete scope after external execution.
pub fn capture_discovery_with_reviews(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    reviews: &[crate::ReviewReport],
) -> Result<DiscoveryCapture, VaultError> {
    capture_discovery_inner(root, dirs, queries, Some(reviews))
}

fn capture_discovery_inner(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    reports: Option<&[crate::ReviewReport]>,
) -> Result<DiscoveryCapture, VaultError> {
    Ok(capture_discovery_batch_inner(
        root,
        dirs,
        &[DiscoveryRecipe::complete(queries.to_vec())],
        reports.map(ReviewCapture::Reports),
        None,
        &crate::ReadControl::default(),
    )?
    .remove(0))
}

/// Capture task-local recipes in one fresh traversal. Output order matches the input
/// recipes; queries, rosters, cards, revisions and guards remain independent per recipe.
/// A ranked roster keeps each query's best matches in search order and every identity
/// match; the rank decides membership only and enters no card or revision. Roster page
/// bytes are shared immutably across captures. Callers own the fresh pre-execution
/// checkpoint, including supplied review reports, and recapture before recording
/// decisions or publication.
pub fn capture_discovery_batch(
    root: &Path,
    dirs: &VaultDirs,
    recipes: &[DiscoveryRecipe],
    reviews: Option<&[crate::ReviewReport]>,
) -> Result<Vec<DiscoveryCapture>, VaultError> {
    capture_discovery_batch_inner(
        root,
        dirs,
        recipes,
        reviews.map(ReviewCapture::Reports),
        None,
        &crate::ReadControl::default(),
    )
}

pub fn capture_discovery_batch_measured(
    root: &Path,
    dirs: &VaultDirs,
    recipes: &[DiscoveryRecipe],
    reviews: Option<&[crate::ReviewReport]>,
) -> Result<(Vec<DiscoveryCapture>, DiscoveryCaptureMetrics), VaultError> {
    capture_discovery_batch_controlled(root, dirs, recipes, reviews, &crate::ReadControl::default())
}

/// A complete fresh capture or cancellation, never a partial candidate roster.
pub fn capture_discovery_batch_controlled(
    root: &Path,
    dirs: &VaultDirs,
    recipes: &[DiscoveryRecipe],
    reviews: Option<&[crate::ReviewReport]>,
    read: &crate::ReadControl,
) -> Result<(Vec<DiscoveryCapture>, DiscoveryCaptureMetrics), VaultError> {
    let mut metrics = DiscoveryCaptureMetrics::default();
    let captures = capture_discovery_batch_inner(
        root,
        dirs,
        recipes,
        reviews.map(ReviewCapture::Reports),
        Some(&mut metrics),
        read,
    )?;
    metrics.captures = usize::from(recipes.iter().any(|recipe| !recipe.queries.is_empty()));
    Ok((captures, metrics))
}

/// Share one fresh review inventory with dependency selection in this checkpoint.
pub fn capture_discovery_batch_with_inventory(
    root: &Path,
    dirs: &VaultDirs,
    recipes: &[DiscoveryRecipe],
    reviews: &mut crate::ReviewInventory,
    read: &crate::ReadControl,
) -> Result<(Vec<DiscoveryCapture>, DiscoveryCaptureMetrics), VaultError> {
    let mut metrics = DiscoveryCaptureMetrics::default();
    let captures = capture_discovery_batch_inner(
        root,
        dirs,
        recipes,
        Some(ReviewCapture::Inventory(reviews)),
        Some(&mut metrics),
        read,
    )?;
    metrics.captures = usize::from(recipes.iter().any(|recipe| !recipe.queries.is_empty()));
    Ok((captures, metrics))
}

type CaptureMatches = Vec<(usize, BTreeMap<usize, QueryMatch>)>;

/// The queries one page matches in each capture, by capture and query index.
fn capture_page_matches(
    mut page: search::Page,
    captures: &[CapturePlan<'_>],
    matcher: &search::BatchMatcher<'_>,
    indexes: &[usize],
    scratch: &mut search::MatchScratch,
    read: &crate::ReadControl,
) -> Result<(search::Page, CaptureMatches), VaultError> {
    read.check()?;
    page.projection.get_or_insert_with(Default::default);
    let matches = {
        let projection = page.match_projection();
        let ranks = matcher.match_page(&page, &projection, indexes, scratch, read)?;
        let mut tie = None;
        captures
            .iter()
            .enumerate()
            .filter_map(|(capture_index, capture)| {
                let queries = capture
                    .batch_indexes
                    .iter()
                    .enumerate()
                    .filter_map(|(index, &batch_index)| {
                        let rank = ranks[batch_index]?;
                        Some((
                            index,
                            QueryMatch {
                                rank,
                                tie: Arc::clone(tie.get_or_insert_with(|| {
                                    Arc::new(search::SearchTie::from_page(&page))
                                })),
                            },
                        ))
                    })
                    .collect::<BTreeMap<_, _>>();
                (!queries.is_empty()).then_some((capture_index, queries))
            })
            .collect::<Vec<_>>()
    };
    Ok((page, matches))
}

/// Record one page's matches under its verified owner in each capture.
fn merge_capture_matches(
    root: &Path,
    captures: &mut [CapturePlan<'_>],
    page: &search::Page,
    matches: CaptureMatches,
) -> Result<(), VaultError> {
    let owner_path = lk_core::fs::canonicalize(crate::page_path(root, &page.rel_path)?)?
        .strip_prefix(root)
        .map_err(std::io::Error::other)?
        .to_path_buf();
    let owner = lk_core::vault_path::address(Path::new(
        owner_path
            .to_str()
            .ok_or_else(|| invalid("discovery owner address is not UTF-8"))?,
    ));
    let path = lk_core::vault_path::address(Path::new(
        page.rel_path
            .to_str()
            .ok_or_else(|| invalid("discovery candidate address is not UTF-8"))?,
    ));
    for (capture_index, queries) in matches {
        let capture = &mut captures[capture_index];
        if capture.subject.as_deref() == Some(owner_path.as_path()) {
            continue;
        }
        match capture.matched.entry(owner.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(MatchedOwner {
                    owner: owner_path.clone(),
                    path: path.clone(),
                    file_revision: page.file_revision.clone(),
                    concept: page.concept,
                    queries,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                if previous.file_revision != page.file_revision {
                    return Err(invalid("discovery owner changed during capture"));
                }
                if DiscoveryCandidate::preferred_path(&owner, &previous.path, &path) == path {
                    previous.path.clone_from(&path);
                    previous.concept = page.concept;
                }
                for (index, matched) in queries {
                    match previous.queries.entry(index) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(matched);
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            if &matched < entry.get() {
                                entry.insert(matched);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn capture_discovery_batch_inner(
    root: &Path,
    dirs: &VaultDirs,
    recipes: &[DiscoveryRecipe],
    reviews: Option<ReviewCapture<'_>>,
    mut metrics: Option<&mut DiscoveryCaptureMetrics>,
    read: &crate::ReadControl,
) -> Result<Vec<DiscoveryCapture>, VaultError> {
    read.check()?;
    let root = lk_core::fs::canonicalize(root)?;
    for query in recipes.iter().flat_map(|recipe| recipe.queries.iter()) {
        query.validate().map_err(std::io::Error::other)?;
    }
    let has_queries = recipes.iter().any(|recipe| !recipe.queries.is_empty());
    // One listing serves the vocabulary and the page traversal, which read the same files.
    let files = if has_queries {
        Some(search::CollectionFiles::knowledge_controlled(
            &root,
            dirs,
            metrics.as_mut().map(|metrics| &mut metrics.knowledge),
            read,
        )?)
    } else {
        None
    };
    let vocabulary = match &files {
        Some(files) => search::ConceptVocabulary::from_files(
            files,
            metrics.as_mut().map(|metrics| &mut metrics.vocabulary),
            read,
        )?,
        None => search::ConceptVocabulary::default(),
    };
    let batch_queries = recipes
        .iter()
        .flat_map(|recipe| &recipe.queries)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let batch_plans = live_query_plans(&batch_queries, &vocabulary);
    drop(vocabulary);
    let matcher =
        search::BatchMatcher::build(&discovery_options(&batch_queries), &batch_plans, read)?;
    let mut captures = recipes
        .iter()
        .map(|recipe| CapturePlan::build(recipe, &root, &batch_queries, &batch_plans))
        .collect::<Result<Vec<_>, VaultError>>()?;
    let mut owned_reviews;
    let mut reviews = match reviews {
        Some(ReviewCapture::Inventory(inventory)) => {
            inventory.validate_root(&root)?;
            if has_queries {
                inventory.prepare_previews(read)?;
                ReviewPreviews::Inventory(inventory)
            } else {
                ReviewPreviews::Empty
            }
        }
        Some(ReviewCapture::Reports(reports)) if has_queries => ReviewPreviews::Reports(
            crate::review::review_previews_from_reports_controlled(&root, reports, read)?,
        ),
        None if has_queries => {
            owned_reviews = crate::ReviewInventory::load_controlled(&root, dirs, read)?;
            owned_reviews.prepare_previews(read)?;
            ReviewPreviews::Inventory(&mut owned_reviews)
        }
        _ => ReviewPreviews::Empty,
    };
    let measured = metrics.is_some();
    let mut projection_match_duration_us = 0;
    if let Some(files) = &files {
        // Every page is matched against every recipe's queries, so pages are matched in
        // parallel. A batch bounds the pages and source bytes held at once; matches merge in
        // walk order, so the preferred path and best rank of each owner are chosen exactly
        // as one pass would.
        let mut batch = Vec::with_capacity(DISCOVERY_BATCH_PAGES);
        let mut batch_bytes = 0;
        let indexes = (0..matcher.len()).collect::<Vec<_>>();
        let mut record = |batch: &mut Vec<search::Page>,
                          captures: &mut Vec<CapturePlan<'_>>|
         -> Result<(), VaultError> {
            let matched = std::mem::take(batch)
                .into_par_iter()
                .map_init(Default::default, |scratch, page| {
                    let started_at = measured.then(std::time::Instant::now);
                    let matched =
                        capture_page_matches(page, captures, &matcher, &indexes, scratch, read)?;
                    let elapsed =
                        started_at.map_or(0, |started_at| started_at.elapsed().as_micros() as u64);
                    Ok((matched, elapsed))
                })
                .collect::<Result<Vec<_>, VaultError>>()?;
            for ((page, matches), elapsed) in matched {
                projection_match_duration_us += elapsed;
                read.check()?;
                if !matches.is_empty() {
                    merge_capture_matches(&root, captures, &page, matches)?;
                }
            }
            Ok(())
        };
        search::visit_listed_pages(
            files,
            metrics.as_mut().map(|metrics| &mut metrics.knowledge),
            read,
            |page, _| {
                batch_bytes += page
                    .page
                    .original
                    .as_ref()
                    .map_or(page.page.body.len(), String::len);
                batch.push(page);
                if batch.len() == DISCOVERY_BATCH_PAGES || batch_bytes >= DISCOVERY_BATCH_BYTES {
                    record(&mut batch, &mut captures)?;
                    batch_bytes = 0;
                }
                Ok(())
            },
        )?;
        record(&mut batch, &mut captures)?;
    }
    let coverage = captures
        .iter_mut()
        .map(CapturePlan::select)
        .collect::<Vec<_>>();
    let mut rostered = BTreeMap::<&str, (&Path, Vec<usize>)>::new();
    for (index, capture) in captures.iter().enumerate() {
        for (owner, matched) in &capture.matched {
            rostered
                .entry(owner)
                .or_insert_with(|| (&matched.owner, Vec::new()))
                .1
                .push(index);
        }
    }
    let mut matched_rereads = DiscoveryReadMetrics::default();
    let mut rosters = captures
        .iter()
        .map(|_| RosterCapture::default())
        .collect::<Vec<_>>();
    for (owner, (owner_path, members)) in rostered {
        read.check()?;
        let started_at = measured.then(std::time::Instant::now);
        let raw = Arc::new(read.read_to_string(&crate::page_path(&root, owner_path)?)?);
        if let Some(started_at) = started_at {
            matched_rereads.record_read(raw.len(), started_at.elapsed());
        }
        let started_at = measured.then(std::time::Instant::now);
        let page = crate::parse_page(&raw).map_err(VaultError::Frontmatter)?;
        if let Some(started_at) = started_at {
            matched_rereads.parse_duration_us += started_at.elapsed().as_micros() as u64;
        }
        let revision = file_revision(&raw);
        let authored = source_revision(&page);
        let mut counts = crate::ReviewCounts::default();
        let previews = reviews.for_owner(owner, read)?;
        for review in &previews {
            counts.record(review.effective_state, 1);
        }
        let outline = crate::document::outline(&page.body);
        let mut documents = BTreeMap::new();
        for member in members {
            read.check()?;
            let capture = &captures[member];
            let matched = &capture.matched[owner];
            if matched.file_revision != revision {
                return Err(invalid("discovery candidate changed during capture"));
            }
            let started_at = measured.then(std::time::Instant::now);
            let document = documents
                .entry(matched.concept)
                .or_insert_with(|| search::VisibleDocument::build(&page.body, matched.concept));
            if let Some(started_at) = started_at {
                projection_match_duration_us += started_at.elapsed().as_micros() as u64;
            }
            let query_indexes = matched.queries.keys().copied().collect::<Vec<_>>();
            let card = build_card(
                &page,
                document,
                &outline,
                &matched.path,
                &query_indexes,
                capture,
                counts.clone(),
            )?;
            let roster = &mut rosters[member];
            roster.reviews.insert(owner.to_owned(), previews.clone());
            roster
                .guarded_pages
                .insert(owner_path.to_path_buf(), Arc::clone(&raw));
            roster.candidates.push(DiscoveryCandidate {
                path: matched.path.clone(),
                owner: owner.to_owned(),
                file_revision: revision.clone(),
                source_revision: authored.clone(),
                query_indexes,
                card,
            });
        }
    }
    if let Some(metrics) = metrics {
        metrics.matched_rereads = matched_rereads;
        metrics.projection_match_duration_us = projection_match_duration_us;
    }
    captures
        .into_iter()
        .zip(rosters)
        .zip(coverage)
        .map(|((capture, roster), coverage)| {
            read.check()?;
            let revision = file_revision(&serialized(&(
                DISCOVERY_CAPTURE_POLICY,
                &root,
                dirs,
                &capture.queries,
                &roster.candidates,
                &roster.reviews,
            ))?);
            let query_revisions = capture
                .queries
                .iter()
                .zip(&capture.plans)
                .map(|(query, plan)| {
                    Ok((
                        query.clone(),
                        query_revision(query, plan.identity.as_deref(), &plan.spellings)?,
                    ))
                })
                .collect::<Result<_, VaultError>>()?;
            Ok(DiscoveryCapture {
                policy: DISCOVERY_CAPTURE_POLICY.into(),
                revision,
                queries: capture.queries,
                candidates: roster.candidates,
                coverage,
                query_revisions,
                guarded_pages: roster.guarded_pages,
            })
        })
        .collect()
}

/// Cards, review identity and exact bytes of one capture's roster, in owner order.
#[derive(Default)]
struct RosterCapture {
    candidates: Vec<DiscoveryCandidate>,
    reviews: BTreeMap<String, Vec<crate::review::ReviewPreview>>,
    guarded_pages: BTreeMap<PathBuf, Arc<String>>,
}

fn build_card(
    page: &crate::VaultPage,
    document: &search::VisibleDocument,
    outline: &[crate::DocumentSection],
    path: &str,
    query_indexes: &[usize],
    capture: &CapturePlan<'_>,
    reviews: crate::ReviewCounts,
) -> Result<DiscoveryCandidateCard, VaultError> {
    let queries = &capture.queries;
    let plans = &capture.plans;
    let opening = document.opening.as_deref();
    let aliases = page
        .frontmatter
        .get("aliases")
        .and_then(serde_json::Value::as_array);
    let aliases = aliases
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>();
    let matches = query_indexes
        .iter()
        .take(2)
        .map(|&query_index| {
            let plan = &plans[query_index];
            let selected =
                document.matching_block(&plan.terms, &plan.spellings, queries[query_index].spacing);
            let (text, kind, section) = match selected {
                Some((block, kind)) => {
                    let section = block.source.as_ref().and_then(|source| {
                        outline
                            .iter()
                            .rev()
                            .find(|section| {
                                section.start <= source.start && source.end <= section.end
                            })
                            .map(|section| section.id)
                    });
                    (block.text.as_str(), kind, section)
                }
                None => ("", crate::ExcerptKind::Unavailable, None),
            };
            DiscoveryMatch {
                query_index,
                preview: DiscoveryPreview {
                    text: DiscoveryText::build(text, 256),
                    kind,
                    section,
                },
            }
        })
        .collect::<Vec<_>>();
    let outline_total = outline.len().saturating_sub(1);
    let mut card = DiscoveryCandidateCard {
        title: DiscoveryText::build(
            page.frontmatter
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_else(|| {
                    Path::new(path)
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or("")
                }),
            128,
        ),
        aliases: aliases
            .iter()
            .take(2)
            .map(|value| DiscoveryText::build(value, 64))
            .collect(),
        aliases_total: aliases.len(),
        aliases_truncated: aliases.len() > 2,
        format: page
            .frontmatter
            .get("type")
            .and_then(serde_json::Value::as_str)
            .map(|value| DiscoveryText::build(value, 32)),
        knowledge_status: page
            .frontmatter
            .knowledge_status()
            .map_err(VaultError::Frontmatter)?,
        opening: DiscoveryPreview {
            text: DiscoveryText::build(opening.unwrap_or_default(), 192),
            kind: if opening.is_some() {
                crate::ExcerptKind::Opening
            } else {
                crate::ExcerptKind::Unavailable
            },
            section: None,
        },
        matches_total: query_indexes.len(),
        matches_truncated: query_indexes.len() > matches.len(),
        matches,
        outline: outline
            .iter()
            .skip(1)
            .take(3)
            .map(|section| DiscoveryHeading {
                section: section.id,
                level: section.level,
                title: DiscoveryText::build(&section.title, 48),
            })
            .collect(),
        outline_total,
        outline_truncated: outline_total > 3,
        reviews,
    };
    while serialized(&card)?.len() > DISCOVERY_CARD_MAX_BYTES {
        if card.outline.pop().is_some() {
            card.outline_truncated = true;
        } else if card.aliases.pop().is_some() {
            card.aliases_truncated = true;
        } else if card.matches.len() > 1 {
            card.matches.pop();
            card.matches_truncated = true;
        } else {
            let mut texts = vec![&mut card.title, &mut card.opening.text];
            texts.extend(card.format.iter_mut());
            texts.extend(
                card.matches
                    .iter_mut()
                    .map(|preview| &mut preview.preview.text),
            );
            let longest = texts
                .into_iter()
                .max_by_key(|text| text.text.len())
                .expect("title and opening are present");
            if longest.text.is_empty() {
                return Err(invalid(
                    "discovery card metadata exceeds its serialized bound",
                ));
            }
            let budget = serialized(&longest.text)?.len().saturating_sub(2) / 2;
            *longest = DiscoveryText::build(&longest.text, budget);
            longest.truncated = true;
        }
    }
    Ok(card)
}

/// Complete lexical candidates, including retired knowledge. Matches are context,
/// never inferred citations, equivalence or contradiction judgments.
pub fn discover_queries(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
) -> Result<BTreeMap<DiscoveryQuery, Vec<Citation>>, VaultError> {
    discover_queries_controlled(root, dirs, queries, &crate::ReadControl::default())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryQueryMatches {
    pub matches: BTreeMap<DiscoveryQuery, Vec<Citation>>,
    /// The same matches per query in the shared search order, when the caller asked for it
    /// (`discover_ranked_query_matches_controlled`).
    pub ranked: Option<BTreeMap<DiscoveryQuery, Vec<RankedMatch>>>,
    pub query_revisions: BTreeMap<DiscoveryQuery, String>,
}

/// One query match in search order. `identity` means the query names the page itself, which a
/// ranked roster keeps whatever its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankedMatch {
    pub citation: Citation,
    pub identity: bool,
}

fn query_revision(
    query: &DiscoveryQuery,
    identity: Option<&str>,
    spellings: &[String],
) -> Result<String, VaultError> {
    Ok(file_revision(&serialized(&(
        DISCOVERY_CAPTURE_POLICY,
        search::KNOWLEDGE_TEXT_POLICY,
        query,
        identity,
        spellings.iter().collect::<BTreeSet<_>>(),
    ))?))
}

pub fn discover_queries_controlled(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    read: &crate::ReadControl,
) -> Result<BTreeMap<DiscoveryQuery, Vec<Citation>>, VaultError> {
    Ok(discover_query_matches_controlled(root, dirs, queries, read)?.matches)
}

pub fn discover_query_matches_controlled(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    read: &crate::ReadControl,
) -> Result<DiscoveryQueryMatches, VaultError> {
    discover_matches(root, dirs, queries, false, read)
}

/// Complete matches as `discover_query_matches_controlled`, also in search order per query.
pub fn discover_ranked_query_matches_controlled(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    read: &crate::ReadControl,
) -> Result<DiscoveryQueryMatches, VaultError> {
    discover_matches(root, dirs, queries, true, read)
}

fn discover_matches(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    rank: bool,
    read: &crate::ReadControl,
) -> Result<DiscoveryQueryMatches, VaultError> {
    read.check()?;
    for query in queries {
        query.validate().map_err(std::io::Error::other)?;
    }
    if queries.is_empty() {
        return Ok(DiscoveryQueryMatches {
            matches: BTreeMap::new(),
            ranked: rank.then(BTreeMap::new),
            query_revisions: BTreeMap::new(),
        });
    }
    if let Some(matches) = indexed_queries(root, dirs, queries, rank, read)? {
        read.check()?;
        return Ok(matches);
    }
    let files = search::CollectionFiles::knowledge_controlled(root, dirs, None, read)?;
    let vocabulary = search::ConceptVocabulary::from_files(&files, None, read)?;
    let queries = queries
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let options = discovery_options(&queries);
    let plans = live_query_plans(&queries, &vocabulary);
    drop(vocabulary);
    let matcher = search::BatchMatcher::build(&options, &plans, read)?;
    let indexes = (0..matcher.len()).collect::<Vec<_>>();
    match_query_pages(Some(&matcher), rank, read, |record| {
        search::visit_listed_pages(&files, None, read, |page, _| {
            record(page, indexes.as_slice())
        })
    })?
    .finish(&queries, &plans, read)
}

fn live_query_plans(
    queries: &[&DiscoveryQuery],
    vocabulary: &search::ConceptVocabulary,
) -> Vec<QueryPlan> {
    queries
        .iter()
        .map(|query| {
            let identity = identity_key(&query.query);
            QueryPlan {
                spellings: vocabulary.spellings(identity.as_deref()),
                terms: search::query_terms(&query.query, query.phrase),
                identity,
            }
        })
        .collect()
}

fn discovery_options<'a>(queries: &[&'a DiscoveryQuery]) -> Vec<SearchOptions<'a>> {
    queries
        .iter()
        .map(|query| SearchOptions {
            query: Some(&query.query),
            phrase: query.phrase,
            spacing: query.spacing,
            knowledge_status: None,
            ..Default::default()
        })
        .collect()
}

const DISCOVERY_BATCH_PAGES: usize = 256;
const DISCOVERY_BATCH_BYTES: usize = 16 << 20;

fn match_query_pages<I: AsRef<[usize]> + Send>(
    matcher: Option<&search::BatchMatcher<'_>>,
    rank: bool,
    read: &crate::ReadControl,
    visit: impl FnOnce(
        &mut dyn FnMut(search::Page, I) -> Result<(), VaultError>,
    ) -> Result<(), VaultError>,
) -> Result<QueryMatches, VaultError> {
    let mut matches = QueryMatches::new(matcher.map_or(0, search::BatchMatcher::len), rank);
    let mut batch = Vec::with_capacity(DISCOVERY_BATCH_PAGES);
    let mut bytes = 0usize;
    let record = |batch: &mut Vec<(search::Page, I)>,
                  matches: &mut QueryMatches|
     -> Result<(), VaultError> {
        let matched = std::mem::take(batch)
            .into_par_iter()
            .map_init(search::MatchScratch::default, |scratch, (page, indexes)| {
                match_page_queries(
                    page,
                    matcher.expect("recorded pages have a matcher"),
                    indexes.as_ref(),
                    rank,
                    scratch,
                    read,
                )
            })
            .collect::<Result<Vec<_>, VaultError>>()?;
        matches.record(matched);
        Ok(())
    };
    visit(&mut |page, indexes| {
        let size = page.page.body.len();
        if !batch.is_empty() && bytes.saturating_add(size) > DISCOVERY_BATCH_BYTES {
            record(&mut batch, &mut matches)?;
            bytes = 0;
        }
        batch.push((page, indexes));
        bytes += size;
        if batch.len() == DISCOVERY_BATCH_PAGES {
            record(&mut batch, &mut matches)?;
            bytes = 0;
        }
        Ok(())
    })?;
    record(&mut batch, &mut matches)?;
    Ok(matches)
}

struct PageMatches {
    citation: Citation,
    tie: Option<search::SearchTie>,
    matches: Vec<(usize, search::MatchRank)>,
}

fn match_page_queries(
    mut page: search::Page,
    matcher: &search::BatchMatcher<'_>,
    indexes: &[usize],
    rank: bool,
    scratch: &mut search::MatchScratch,
    read: &crate::ReadControl,
) -> Result<Option<PageMatches>, VaultError> {
    page.projection.get_or_insert_with(Default::default);
    let projection = page.match_projection();
    let ranks = matcher.match_page(&page, &projection, indexes, scratch, read)?;
    let matches = indexes
        .iter()
        .zip(ranks)
        .filter_map(|(&index, &rank)| Some((index, rank?)))
        .collect::<Vec<_>>();
    Ok((!matches.is_empty()).then(|| PageMatches {
        citation: Citation::at_revision(&page.rel_path, source_revision(&page.page)),
        tie: rank.then(|| search::SearchTie::from_page(&page)),
        matches,
    }))
}

struct QueryMatches {
    pages: Vec<PageMatches>,
    queries: usize,
    rank: bool,
}

impl QueryMatches {
    fn new(queries: usize, rank: bool) -> Self {
        Self {
            pages: Vec::new(),
            queries,
            rank,
        }
    }

    fn record(&mut self, batch: Vec<Option<PageMatches>>) {
        self.pages.extend(batch.into_iter().flatten());
    }

    fn finish(
        mut self,
        queries: &[&DiscoveryQuery],
        plans: &[QueryPlan],
        read: &crate::ReadControl,
    ) -> Result<DiscoveryQueryMatches, VaultError> {
        // Citation order is shared by all queries. Sort the pages once, then append
        // their hits to each query in that order.
        self.pages
            .sort_by(|left, right| left.citation.cmp(&right.citation));
        let mut by_query = vec![Vec::new(); self.queries];
        for (index, page) in self.pages.iter().enumerate() {
            read.check()?;
            for &(query, rank) in &page.matches {
                by_query[query].push((rank, index));
            }
        }

        let mut matches = BTreeMap::new();
        let mut ranked = self.rank.then(BTreeMap::new);
        let mut query_revisions = BTreeMap::new();
        for ((query, plan), mut hits) in queries.iter().zip(plans).zip(by_query) {
            read.check()?;
            let mut citations = hits
                .iter()
                .map(|&(_, page)| &self.pages[page].citation)
                .collect::<Vec<_>>();
            citations.dedup();
            matches.insert((*query).clone(), citations.into_iter().cloned().collect());
            if let Some(ranked) = &mut ranked {
                hits.sort_by(|&(left, a), &(right, b)| {
                    left.cmp(&right)
                        .then_with(|| self.pages[a].tie.cmp(&self.pages[b].tie))
                });
                ranked.insert(
                    (*query).clone(),
                    hits.into_iter()
                        .map(|(rank, page)| RankedMatch {
                            citation: self.pages[page].citation.clone(),
                            identity: rank.is_identity(),
                        })
                        .collect(),
                );
            }
            query_revisions.insert(
                (*query).clone(),
                query_revision(query, plan.identity.as_deref(), &plan.spellings)?,
            );
        }
        Ok(DiscoveryQueryMatches {
            matches,
            ranked,
            query_revisions,
        })
    }
}

fn indexed_queries(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    rank: bool,
    read: &crate::ReadControl,
) -> Result<Option<DiscoveryQueryMatches>, VaultError> {
    indexed_queries_with(root, dirs, queries, rank, read, |visit| {
        search::visit_pages_controlled(root, dirs, false, None, read, visit)
    })
}

type VisitDiscoveryPage<'a> = dyn FnMut(search::Page, usize) -> Result<(), VaultError> + 'a;

fn indexed_queries_with(
    root: &Path,
    dirs: &VaultDirs,
    queries: &[DiscoveryQuery],
    rank: bool,
    read: &crate::ReadControl,
    visit: impl FnOnce(&mut VisitDiscoveryPage<'_>) -> Result<(), VaultError>,
) -> Result<Option<DiscoveryQueryMatches>, VaultError> {
    read.check()?;
    let snapshot = crate::search_index::inspect_search_snapshot(root, dirs);
    read.check()?;
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(VaultError::Cancelled) => return Err(VaultError::Cancelled),
        Err(_) => return Ok(None),
    };
    let path = crate::page_path(root, Path::new(crate::search_index::INDEX_PATH))?;
    let mut connection = crate::search_index::open_read_only(&path)?;
    let transaction = connection.transaction()?;
    crate::search_index::verify_snapshot(&transaction, root, dirs, &snapshot.snapshot)?;
    let queries = queries
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let options = discovery_options(&queries);
    let mut captured = BTreeMap::new();
    let plans = (|| -> Result<_, VaultError> {
        let (plans, filters) =
            crate::search_index::DiscoveryFilters::build(&transaction, &options, read)?;
        filters.visit(&transaction, read, |path, revision, candidates| {
            captured.insert(path, (revision, candidates));
        })?;
        Ok(plans)
    })();
    read.check()?;
    if matches!(plans, Err(VaultError::Cancelled)) {
        return Err(VaultError::Cancelled);
    }
    if plans.is_err() {
        // Only a current snapshot makes failure of its candidate lookup authoritative.
        captured.clear();
        crate::search_index::DiscoveryFilters::default().visit(
            &transaction,
            read,
            |path, revision, candidates| {
                captured.insert(path, (revision, candidates));
            },
        )?;
    }
    let matcher = plans
        .as_ref()
        .ok()
        .map(|plans| search::BatchMatcher::build(&options, plans, read))
        .transpose()?;
    let mut unchanged = true;
    let matches = match_query_pages(matcher.as_ref(), rank, read, |record| {
        visit(&mut |page, _| {
            if let Some((revision, indexes)) = captured.remove(&page.rel_path) {
                unchanged &= revision == page.file_revision;
                if unchanged && !indexes.is_empty() {
                    record(page, indexes)?;
                }
            } else {
                unchanged = false;
            }
            Ok(())
        })
    })?;
    if !unchanged || !captured.is_empty() {
        return Ok(None);
    }
    Ok(Some(matches.finish(&queries, &plans?, read)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, body: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// Names of concepts that each own their spellings alone, so a query equal to one is
    /// read under every spelling its concept declares.
    const OWNED_NAMES: [&str; 6] = [
        "Message Queue",
        "queueing",
        "메시지 큐",
        "Cache Tier",
        "cached",
        "캐시 계층",
    ];

    /// A deterministic corpus: generated pages draw their names and prose from a fixed
    /// vocabulary in several spellings, so many concepts share each key, and a few pages
    /// pin the cases a generator cannot: concepts that own their names alone, prose that
    /// reaches them by stem or by spacing, and prose that must not match.
    fn write_discovery_corpus(root: &Path) {
        use unicode_normalization::UnicodeNormalization;

        let vocabulary = [
            "정책",
            "정 책",
            "정책을",
            "분산 시스템",
            "분산시스템",
            "지식 그래프의",
            "KnowLEDGE GRAPH",
            "ＲＥＴＲＹ",
            "retries",
            "retry2",
            "daily",
            "ai",
            "xAI.y",
            "A B",
            "a b",
            "Xa-bA",
            "foo-한글",
            "xfoo-한글",
            "J\u{30c}",
            "a-a",
            "xa-a-a",
            "xa a a",
            "a very long English phrase with several distinct words",
        ];
        let spelled = |text: &str, variant: usize| match variant % 5 {
            0 => text.nfd().collect::<String>(),
            1 => text.to_uppercase(),
            2 => text.replace(' ', "\t "),
            _ => text.to_owned(),
        };
        for index in 0..193 {
            let pick = |salt: usize| {
                let word = vocabulary[(index * (salt * 2 + 1) + salt * salt) % vocabulary.len()];
                spelled(word, index + salt)
            };
            let collection = if index % 5 == 0 {
                "concepts"
            } else {
                "documents"
            };
            let role = if collection == "concepts" {
                "concept"
            } else {
                "document"
            };
            write(
                root,
                &format!("wiki/{collection}/page-{index:03}.md"),
                &format!(
                    "---\ntype: {role}\ntitle: {}\naliases: [{}, {}]\nsource_count: {}\n---\n\
                     ## 요약\n{} **{}**\n{}\n\n## 상세\n- {}\n- {}\n\n[link](hidden-target.md)\n",
                    serde_json::to_string(&pick(0)).unwrap(),
                    serde_json::to_string(&pick(1)).unwrap(),
                    serde_json::to_string(&pick(2)).unwrap(),
                    index % 4,
                    pick(3),
                    pick(4),
                    pick(5),
                    pick(6),
                    pick(7),
                ),
            );
        }
        for (path, body) in [
            (
                "wiki/concepts/message-queue.md",
                "---\ntype: concept\ntitle: Message Queue\naliases: [queueing, 메시지 큐]\n---\n\
                 ## Summary\nDurable ordered delivery.\n",
            ),
            (
                "wiki/concepts/cache-tier.md",
                "---\ntype: concept\ntitle: Cache Tier\naliases: [cached, 캐시 계층]\n---\n\
                 ## Summary\nA faster copy of hot data.\n",
            ),
            // An alias reached through its English stem.
            (
                "wiki/documents/mq-stem.md",
                "---\ntype: document\n---\n## Summary\nWorkers drain queues overnight.\n",
            ),
            // The name spelled with extra spacing, solid, and split across blocks.
            (
                "wiki/documents/mq-spaced.md",
                "---\ntype: document\n---\n## Summary\nOverview.\n\n## Notes\nThe message  queue backs off.\n",
            ),
            (
                "wiki/documents/mq-solid.md",
                "---\ntype: document\n---\n## Summary\nThe messagequeue is solid.\n",
            ),
            (
                "wiki/documents/mq-split.md",
                "---\ntype: document\n---\n## Summary\nOverview.\n\n메시지\n\n큐\n",
            ),
            (
                "wiki/documents/mq-korean.md",
                "---\ntype: document\n---\n## Summary\n메시지 큐는 비동기 전달을 맡는다.\n\n\
                 ## Notes\n메시지  큐와 캐시계층.\n",
            ),
            // Names: contained, solid, and equal to the concept's title.
            (
                "wiki/documents/mq-name.md",
                "---\ntype: document\ntitle: Message Queue Patterns\n---\n## Summary\nPatterns.\n",
            ),
            (
                "wiki/documents/mq-variant.md",
                "---\ntype: document\ntitle: MessageQueue\n---\n## Summary\nA solid name.\n",
            ),
            (
                "wiki/documents/mq-identity.md",
                "---\ntype: document\ntitle: Message Queue\naliases: [Cache Tier]\n---\n\
                 ## Summary\nA page that is named alike.\n",
            ),
            // One spelling in the opening and another further down: the opening ranks.
            (
                "wiki/documents/ct-fields.md",
                "---\ntype: document\n---\n## Summary\nCached reads stay close.\n\n\
                 ## Notes\nThe cache tier warms first.\n",
            ),
            (
                "wiki/documents/ct-text.md",
                "---\ntype: document\n---\n## Summary\nOverview.\n\n## Notes\nThe CACHE TIER warms.\n",
            ),
        ] {
            write(root, path, body);
        }
        write(
            root,
            "wiki/documents/overlap.md",
            "---\ntype: document\n---\n## Summary\nxa-a-a\n\nxa a a\n",
        );
        write(
            root,
            "wiki/documents/spacing-boundary.md",
            "---\ntype: document\n---\n## Summary\nx a\u{2003}b y\n",
        );
    }

    /// Every spelling of a vocabulary term and of each owned name, under every option pair.
    fn discovery_corpus_queries() -> Vec<DiscoveryQuery> {
        use unicode_normalization::UnicodeNormalization;

        let terms = [
            "정책",
            "정 책",
            "정책을",
            "분산 시스템",
            "분산시스템",
            "지식 그래프의",
            "KnowLEDGE GRAPH",
            "ＲＥＴＲＹ",
            "retries",
            "retry2",
            "daily",
            "ai",
            "xAI.y",
            "A B",
            "a b",
            "Xa-bA",
            "foo-한글",
            "xfoo-한글",
            "J\u{30c}",
            "a-a",
            "xa-a-a",
            "xa a a",
            "a very long English phrase with several distinct words",
            "지식그래프",
            "ai 정책",
            "a a",
            "hidden-target",
            "MessageQueue",
            "message  queue",
            "메시지큐",
            "cache tier",
            "Queues",
        ];
        terms
            .into_iter()
            .chain(OWNED_NAMES)
            .enumerate()
            .flat_map(|(index, term)| {
                let respelled = match index % 5 {
                    0 => term.nfd().collect::<String>(),
                    1 => term.to_uppercase(),
                    2 => term.replace(' ', "\t "),
                    _ => term.to_owned(),
                };
                [term.to_owned(), respelled]
            })
            .flat_map(|query| {
                (0..4).map(move |flags| DiscoveryQuery {
                    query: query.clone(),
                    phrase: flags & 1 != 0,
                    spacing: flags & 2 != 0,
                })
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// What single-query search decides for each of the plans' queries on one page.
    fn single_query_ranks(
        page: &search::Page,
        options: &[SearchOptions<'_>],
        plans: &[&QueryPlan],
    ) -> Vec<(usize, search::MatchRank)> {
        options
            .iter()
            .zip(plans)
            .enumerate()
            .filter_map(|(index, (options, plan))| {
                let (field, phrase, spacing) = search::match_query(
                    page,
                    options,
                    &plan.spellings,
                    &plan.terms,
                    plan.identity.as_deref(),
                )?;
                Some((index, search::MatchRank::new(field, phrase, spacing)))
            })
            .collect()
    }

    #[test]
    fn batch_matching_equals_single_query_search_on_every_discovery_path() {
        use search::MatchField::{Identity, Name, NameVariant, Summary, Text};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dirs = VaultDirs::default();
        let read = crate::ReadControl::default().with_page_reuse();
        write_discovery_corpus(root);
        let queries = discovery_corpus_queries();
        let ordered = queries.iter().collect::<Vec<_>>();
        let options = discovery_options(&ordered);
        let files =
            search::CollectionFiles::knowledge_controlled(root, &dirs, None, &read).unwrap();
        let plans = live_query_plans(
            &ordered,
            &search::ConceptVocabulary::from_files(&files, None, &read).unwrap(),
        );
        assert!(
            plans
                .iter()
                .zip(&ordered)
                .filter(|(_, query)| OWNED_NAMES.contains(&query.query.as_str()))
                .all(|(plan, _)| !plan.spellings.is_empty()),
            "an owned name reads under its concept's spellings"
        );
        assert!(plans.iter().any(|plan| plan.spellings.is_empty()));

        let plan_refs = plans.iter().collect::<Vec<_>>();
        let mut reference = QueryMatches::new(queries.len(), true);
        let mut ranks = BTreeSet::new();
        search::visit_listed_pages(&files, None, &read, |page, _| {
            let matches = single_query_ranks(&page, &options, &plan_refs);
            ranks.extend(matches.iter().map(|&(_, rank)| rank));
            if !matches.is_empty() {
                reference.pages.push(PageMatches {
                    citation: Citation::at_revision(&page.rel_path, source_revision(&page.page)),
                    tie: Some(search::SearchTie::from_page(&page)),
                    matches,
                });
            }
            Ok(())
        })
        .unwrap();
        let reference = reference.finish(&ordered, &plans, &read).unwrap();

        let mut expected = BTreeSet::from([
            search::MatchRank::new(Identity, false, false),
            search::MatchRank::new(NameVariant, false, true),
        ]);
        for field in [Name, Summary, Text] {
            for (phrase, spacing) in [(true, false), (false, false), (false, true)] {
                expected.insert(search::MatchRank::new(field, phrase, spacing));
            }
        }
        let unreached = expected.difference(&ranks).collect::<Vec<_>>();
        assert!(unreached.is_empty(), "no query reaches {unreached:?}");

        let live = discover_ranked_query_matches_controlled(root, &dirs, &queries, &read).unwrap();
        for query in &queries {
            assert_eq!(live.matches[query], reference.matches[query], "{query:?}");
            assert_eq!(
                live.ranked.as_ref().unwrap()[query],
                reference.ranked.as_ref().unwrap()[query],
                "{query:?}",
            );
        }
        assert_eq!(live.query_revisions, reference.query_revisions);

        let reached = |query: &str, phrase, spacing| -> Vec<&str> {
            live.matches[&DiscoveryQuery {
                query: query.into(),
                phrase,
                spacing,
            }]
                .iter()
                .map(|hit| hit.path.as_str())
                .collect()
        };
        let overlap = "wiki/documents/overlap.md";
        assert!(
            reached("a b", true, true).contains(&"wiki/documents/spacing-boundary.md"),
            "a spacing query reaches the words split by a space"
        );
        for query in ["a-a", "a a"] {
            assert!(!reached(query, true, false).contains(&overlap), "{query}");
        }
        let queue = reached("Message Queue", true, true);
        for path in [
            "wiki/documents/mq-stem.md",
            "wiki/documents/mq-spaced.md",
            "wiki/documents/mq-solid.md",
            "wiki/documents/mq-korean.md",
            "wiki/documents/mq-variant.md",
        ] {
            assert!(queue.contains(&path), "{path}");
        }
        assert!(
            !reached("Message Queue", true, false).contains(&"wiki/documents/mq-solid.md"),
            "spacing is opt-in"
        );
        for (query, spacing) in [
            ("Message Queue", true),
            ("메시지 큐", true),
            ("메시지큐", true),
        ] {
            assert!(
                !reached(query, true, spacing).contains(&"wiki/documents/mq-split.md"),
                "a name does not bridge two blocks: {query}"
            );
        }

        let session = crate::MutationSession::acquire(root).unwrap();
        crate::prepare_search(&session, &dirs).unwrap();
        let indexed = indexed_queries(root, &dirs, &queries, true, &read)
            .unwrap()
            .unwrap();
        assert_eq!(indexed, reference);
    }

    #[test]
    fn card_captures_match_each_query_as_single_query_search_does() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dirs = VaultDirs::default();
        let read = crate::ReadControl::default().with_page_reuse();
        write_discovery_corpus(root);
        let queries = discovery_corpus_queries();
        // Recipes overlap and list queries in an order unlike the batch's, so a capture's
        // query index differs from its batch index.
        let recipes = [
            DiscoveryRecipe::complete(queries.iter().step_by(2).rev().cloned().collect()),
            DiscoveryRecipe::complete(
                queries
                    .iter()
                    .skip(1)
                    .step_by(3)
                    .chain(queries.iter().take(40))
                    .cloned()
                    .collect(),
            ),
        ];
        let batch_queries = recipes
            .iter()
            .flat_map(|recipe| &recipe.queries)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let files =
            search::CollectionFiles::knowledge_controlled(root, &dirs, None, &read).unwrap();
        let batch_plans = live_query_plans(
            &batch_queries,
            &search::ConceptVocabulary::from_files(&files, None, &read).unwrap(),
        );
        let matcher =
            search::BatchMatcher::build(&discovery_options(&batch_queries), &batch_plans, &read)
                .unwrap();
        let captures = recipes
            .iter()
            .map(|recipe| CapturePlan::build(recipe, root, &batch_queries, &batch_plans))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            captures[0]
                .batch_indexes
                .iter()
                .enumerate()
                .any(|(index, &batch)| index != batch)
        );
        let indexes = (0..matcher.len()).collect::<Vec<_>>();
        let mut scratch = search::MatchScratch::default();
        let mut compared = [0; 2];
        search::visit_listed_pages(&files, None, &read, |page, _| {
            let (page, matches) =
                capture_page_matches(page, &captures, &matcher, &indexes, &mut scratch, &read)?;
            let tie = search::SearchTie::from_page(&page);
            let actual = matches
                .into_iter()
                .map(|(capture, matched)| {
                    assert!(matched.values().all(|matched| *matched.tie == tie));
                    (
                        capture,
                        matched
                            .into_iter()
                            .map(|(index, matched)| (index, matched.rank))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>();
            let expected = captures
                .iter()
                .enumerate()
                .filter_map(|(index, capture)| {
                    let queries = capture.queries.iter().collect::<Vec<_>>();
                    let ranks =
                        single_query_ranks(&page, &discovery_options(&queries), &capture.plans);
                    compared[index] += ranks.len();
                    (!ranks.is_empty()).then_some((index, ranks))
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{}", page.rel_path.display());
            Ok(())
        })
        .unwrap();
        assert!(compared.iter().all(|&count| count > 0), "{compared:?}");
    }

    fn complete(query_sets: &[Vec<DiscoveryQuery>]) -> Vec<DiscoveryRecipe> {
        query_sets
            .iter()
            .cloned()
            .map(DiscoveryRecipe::complete)
            .collect()
    }

    fn assert_batch_matches_individual(
        root: &Path,
        dirs: &VaultDirs,
        query_sets: &[Vec<DiscoveryQuery>],
    ) -> Vec<DiscoveryCapture> {
        let reports = crate::list_reviews(root, dirs).unwrap();
        let recipes = complete(query_sets);
        let batch = capture_discovery_batch(root, dirs, &recipes, None).unwrap();
        let shared = capture_discovery_batch(root, dirs, &recipes, Some(&reports)).unwrap();
        let mut inventory = crate::ReviewInventory::load(root, dirs).unwrap();
        let (borrowed, _) = capture_discovery_batch_with_inventory(
            root,
            dirs,
            &recipes,
            &mut inventory,
            &crate::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(serialized(&batch).unwrap(), serialized(&borrowed).unwrap());
        for (actual, expected) in borrowed.iter().zip(&batch) {
            assert_eq!(actual.guarded_pages(), expected.guarded_pages());
        }
        assert_eq!(batch.len(), query_sets.len());
        assert_eq!(shared.len(), query_sets.len());
        for ((queries, capture), shared) in query_sets.iter().zip(&batch).zip(&shared) {
            let individual = capture_discovery(root, dirs, queries).unwrap();
            assert_eq!(
                serialized(capture).unwrap(),
                serialized(&individual).unwrap()
            );
            assert_eq!(serialized(capture).unwrap(), serialized(shared).unwrap());
            assert_eq!(capture.guarded_pages(), individual.guarded_pages());
            assert_eq!(capture.guarded_pages(), shared.guarded_pages());
        }
        batch
    }

    #[cfg(unix)]
    #[test]
    fn captures_reuse_unchanged_pages_and_observe_rewritten_ones() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let page = |index: usize, term: &str| {
            format!(
                "---\ntype: concept\ntitle: Topic {index}\n---\n## Synthesis\nA {term} note {index}.\n"
            )
        };
        for index in 0..300 {
            let term = if index % 3 == 0 { "beacon" } else { "harbor" };
            write(
                root.path(),
                &format!("wiki/concepts/topic-{index}.md"),
                &page(index, term),
            );
        }
        let recipes = complete(&[vec![DiscoveryQuery {
            query: "beacon".into(),
            phrase: false,
            spacing: false,
        }]]);
        let capture = |read: &crate::ReadControl| {
            let mut inventory = crate::ReviewInventory::load(root.path(), &dirs).unwrap();
            let (captures, metrics) = capture_discovery_batch_with_inventory(
                root.path(),
                &dirs,
                &recipes,
                &mut inventory,
                read,
            )
            .unwrap();
            (
                serialized(&captures).unwrap(),
                metrics.vocabulary.reused_files,
                metrics.knowledge.reused_files,
            )
        };
        let reuse = crate::ReadControl::default().with_immediate_page_reuse();
        let (first, vocabulary, knowledge) = capture(&reuse);
        assert_eq!(
            (vocabulary, knowledge),
            (0, 300),
            "the vocabulary reads each page whole once and the traversal reuses it"
        );
        assert_eq!(capture(&reuse), (first.clone(), 300, 300));
        assert_eq!(
            capture(&crate::ReadControl::default()),
            (first.clone(), 0, 0)
        );

        write(
            root.path(),
            "wiki/concepts/topic-0.md",
            &page(0, "quiet harbor"),
        );
        let (changed, vocabulary, knowledge) = capture(&reuse);
        assert_eq!((vocabulary, knowledge), (299, 300));
        assert_ne!(changed, first);
        assert_eq!(capture(&crate::ReadControl::default()), (changed, 0, 0));
    }

    #[test]
    fn ranked_roster_keeps_best_and_identity_matches_and_discloses_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/helios.md",
            "---\ntype: concept\ntitle: Helios\n---\n## Synthesis\nA solar observatory.\n",
        );
        for (name, sources) in [("a", 1), ("b", 9), ("c", 5), ("subject", 99)] {
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                &format!(
                    "---\ntype: document\nsource_count: {sources}\n---\n## Content\nHelios notes {name}.\n"
                ),
            );
        }
        let query = |query: &str| DiscoveryQuery {
            query: query.into(),
            phrase: false,
            spacing: false,
        };
        let recipe = |roster| DiscoveryRecipe {
            queries: vec![query("Helios"), query("notes")],
            roster,
            subject: Some("wiki/documents/subject.md".into()),
        };
        let owners = |capture: &DiscoveryCapture| {
            capture
                .candidates
                .iter()
                .map(|candidate| candidate.owner.clone())
                .collect::<Vec<_>>()
        };
        let captures = capture_discovery_batch(
            root.path(),
            &dirs,
            &[
                recipe(DiscoveryRoster::Ranked(NonZeroUsize::MIN)),
                recipe(DiscoveryRoster::Complete),
            ],
            None,
        )
        .unwrap();
        let (ranked, complete) = (&captures[0], &captures[1]);
        assert_eq!(
            owners(ranked),
            ["wiki/concepts/helios.md", "wiki/documents/b.md"]
        );
        assert_eq!(
            ranked.coverage,
            [
                DiscoveryQueryCoverage {
                    matched: 4,
                    rostered: 2
                },
                DiscoveryQueryCoverage {
                    matched: 3,
                    rostered: 1
                },
            ]
        );
        assert_eq!(
            ranked.guarded_pages().keys().collect::<Vec<_>>(),
            [
                Path::new("wiki/concepts/helios.md"),
                Path::new("wiki/documents/b.md")
            ]
        );
        assert_eq!(complete.candidates.len(), 4);
        assert!(
            complete
                .coverage
                .iter()
                .all(|coverage| coverage.matched == coverage.rostered)
        );
        let card = |capture: &DiscoveryCapture| {
            let candidate = capture
                .candidates
                .iter()
                .find(|candidate| candidate.owner == "wiki/documents/b.md")
                .unwrap();
            assert_eq!(candidate.query_indexes, [0, 1]);
            serialized(candidate).unwrap()
        };
        assert_eq!(card(ranked), card(complete));

        write(
            root.path(),
            "wiki/documents/a.md",
            "---\ntype: document\nsource_count: 1\n---\n## Content\nHelios notes a, revised.\n",
        );
        let unchanged = capture_discovery_batch(
            root.path(),
            &dirs,
            &[recipe(DiscoveryRoster::Ranked(NonZeroUsize::MIN))],
            None,
        )
        .unwrap();
        assert_eq!(unchanged[0].revision, ranked.revision);
    }

    #[test]
    fn shared_review_inventory_refuses_a_different_physical_vault() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let mut inventory = crate::ReviewInventory::load(first.path(), &dirs).unwrap();
        assert!(
            capture_discovery_batch_with_inventory(
                second.path(),
                &dirs,
                &[],
                &mut inventory,
                &crate::ReadControl::default()
            )
            .is_err()
        );
    }

    #[test]
    fn measured_batch_preserves_capture_bytes_and_counts_shared_reads_once() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "---\ntype: concept\ntitle: Helios\naliases: [Sun]\n---\n## Summary\nHelios observation.\n";
        let document = "---\ntype: document\n---\n## Content\nHelios observation.🙂\n";
        write(root.path(), "wiki/concepts/helios.md", concept);
        write(root.path(), "wiki/documents/observation.md", document);
        let queries = complete(&vec![
            vec![DiscoveryQuery {
                query: "Helios".into(),
                phrase: true,
                spacing: false
            }];
            2
        ]);
        let expected = capture_discovery_batch(root.path(), &dirs, &queries, None).unwrap();
        let (measured, metrics) =
            capture_discovery_batch_measured(root.path(), &dirs, &queries, None).unwrap();
        assert_eq!(
            serialized(&expected).unwrap(),
            serialized(&measured).unwrap()
        );
        assert_eq!(metrics.captures, 1);
        assert_eq!(metrics.vocabulary.files, 1);
        assert_eq!(
            metrics.vocabulary.bytes,
            lk_core::frontmatter::body_offset(concept).unwrap()
        );
        assert_eq!(metrics.knowledge.files, 2);
        assert_eq!(metrics.knowledge.bytes, concept.len() + document.len());
        assert_eq!(metrics.matched_rereads.files, 2);
        assert_eq!(
            metrics.matched_rereads.bytes,
            concept.len() + document.len()
        );
        let (_, empty) = capture_discovery_batch_measured(
            root.path(),
            &dirs,
            &complete(&[vec![], vec![]]),
            None,
        )
        .unwrap();
        assert_eq!(empty.captures, 0);
        assert_eq!(empty.knowledge.files, 0);
        assert_eq!(empty.vocabulary.files, 0);
    }

    #[test]
    fn batch_captures_preserve_local_queries_reviews_and_shared_exact_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let subject = "wiki/documents/retired.md";
        let raw = "---\ntype: document\nknowledge_status: retired\n---\n## Summary\n보존 정책은 기존 관찰이다.🙂\n\n## Observation\n[Helios][reference] remains attributed.\n\n## Definitions\n[reference]: https://destination.invalid\n";
        write(root.path(), subject, raw);
        write(
            root.path(),
            "wiki/concepts/policy.md",
            "---\ntype: concept\ntitle: Retention policy\naliases: [보존 정책]\n---\n## Synthesis\nA scoped definition.\n",
        );
        write(
            root.path(),
            "wiki/documents/html.md",
            "---\ntype: document\n---\n## Summary\nUnrelated.\n\n## Observation\n<div>Orbit <strong>관찰🙂</strong>.</div>\n<script>ScriptOnly</script>\n",
        );
        let revision = source_revision(&crate::parse_page(raw).unwrap());
        write(
            root.path(),
            "wiki/explorations/assessment.md",
            &format!(
                "---\ntype: exploration\nreview: {{status: open, subjects: [{subject}], evidence: [{{path: {subject}, revision: {revision}}}]}}\n---\nThe original scope requires assessment.\n"
            ),
        );
        let query = |query: &str, phrase, spacing| DiscoveryQuery {
            query: query.into(),
            phrase,
            spacing,
        };
        let helios = query("Helios", true, false);
        let orbit = query("Orbit", true, false);
        let query_sets = vec![
            vec![],
            vec![orbit.clone(), helios.clone(), helios.clone()],
            vec![query("보존정책", false, true)],
            vec![helios.clone()],
            vec![helios],
            vec![query("ScriptOnly", true, false)],
            vec![orbit],
        ];
        let batch = assert_batch_matches_individual(root.path(), &dirs, &query_sets);
        assert!(batch[0].queries.is_empty());
        assert!(batch[0].candidates.is_empty());
        assert!(batch[0].guarded_pages().is_empty());
        assert_eq!(batch[1].queries.len(), 2);
        assert_eq!(batch[1].candidates.len(), 2);
        let retired = batch[1]
            .candidates
            .iter()
            .find(|candidate| candidate.path == subject)
            .unwrap();
        assert_eq!(retired.query_indexes, [0]);
        assert_eq!(retired.card.reviews.open, 1);
        assert_eq!(retired.card.matches[0].preview.section, Some(2));
        assert_eq!(batch[2].candidates.len(), 2);
        assert_eq!(batch[3].candidates.len(), 1);
        assert!(batch[5].candidates.is_empty());
        assert_eq!(batch[6].candidates.len(), 1);
        assert_eq!(batch[6].candidates[0].card.reviews.open, 0);
        assert!(
            batch[6].candidates[0].card.matches[0]
                .preview
                .section
                .is_none()
        );
        let shared = &batch[1].guarded_pages()[Path::new(subject)];
        assert_eq!(shared.as_str(), raw);
        for index in [2, 3, 4] {
            assert!(Arc::ptr_eq(
                shared,
                &batch[index].guarded_pages()[Path::new(subject)]
            ));
        }

        write(
            root.path(),
            "wiki/documents/later.md",
            "---\ntype: document\n---\nHelios is a later observation.\n",
        );
        let refreshed = assert_batch_matches_individual(root.path(), &dirs, &query_sets);
        assert_ne!(refreshed[3].revision, batch[3].revision);
        assert_eq!(refreshed[3].candidates.len(), 2);
        assert_eq!(refreshed[6].revision, batch[6].revision);
    }

    #[test]
    fn empty_batch_recipes_skip_unneeded_corpus_reads_and_validate_other_recipes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/documents/invalid.md",
            "---\ntype: [\n---\n",
        );
        assert!(
            capture_discovery_batch(root.path(), &dirs, &[], None)
                .unwrap()
                .is_empty()
        );
        let captures =
            capture_discovery_batch(root.path(), &dirs, &complete(&[vec![], vec![]]), None)
                .unwrap();
        assert_eq!(captures.len(), 2);
        let individual = capture_discovery(root.path(), &dirs, &[]).unwrap();
        for capture in captures {
            assert_eq!(
                serialized(&capture).unwrap(),
                serialized(&individual).unwrap()
            );
            assert!(capture.guarded_pages().is_empty());
        }
        for query in ["Helios", " "] {
            assert!(
                capture_discovery_batch(
                    root.path(),
                    &dirs,
                    &complete(&[
                        vec![],
                        vec![DiscoveryQuery {
                            query: query.into(),
                            phrase: true,
                            spacing: false,
                        }],
                    ]),
                    None,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn candidate_capture_is_complete_guarded_and_invalidates_changed_membership() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let queries = [DiscoveryQuery {
            query: "Helios".into(),
            phrase: true,
            spacing: false,
        }];
        for index in 0..127 {
            write(
                root.path(),
                &format!("wiki/documents/{index:03}.md"),
                "---\ntype: document\nknowledge_status: retired\n---\n## Summary\nHelios observation.\n",
            );
        }
        let capture = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_eq!(capture.candidates.len(), 127);
        assert_eq!(capture.guarded_pages().len(), 127);
        let legacy = discover_queries(root.path(), &dirs, &queries).unwrap();
        assert_eq!(
            capture
                .candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>(),
            legacy[&queries[0]]
                .iter()
                .map(|citation| citation.path.clone())
                .collect::<Vec<_>>()
        );
        for candidate in &capture.candidates {
            assert_eq!(candidate.query_indexes, [0]);
            let raw = &capture.guarded_pages()[Path::new(&candidate.owner)];
            assert_eq!(candidate.file_revision, file_revision(raw));
            assert_eq!(
                candidate.source_revision,
                source_revision(&crate::parse_page(raw).unwrap())
            );
            assert!(serialized(&candidate.card).unwrap().len() <= DISCOVERY_CARD_MAX_BYTES);
        }
        assert_eq!(
            capture_discovery(root.path(), &dirs, &queries)
                .unwrap()
                .revision,
            capture.revision
        );
        write(
            root.path(),
            "wiki/documents/126.md",
            "---\ntype: document\nknowledge_status: retired\n---\n## Summary\nHelios observation.\n\n## Later\nChanged beyond the opening preview.\n",
        );
        let edited = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_ne!(edited.revision, capture.revision);
        write(
            root.path(),
            "wiki/documents/new.md",
            "---\ntype: document\n---\nHelios arrives.\n",
        );
        let added = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_eq!(added.candidates.len(), 128);
        assert_ne!(added.revision, edited.revision);
        std::fs::remove_file(root.path().join("wiki/documents/new.md")).unwrap();
        assert_eq!(
            capture_discovery(root.path(), &dirs, &queries)
                .unwrap()
                .revision,
            edited.revision
        );
        assert!(!serialized(&capture).unwrap().contains("guarded_pages"));
    }

    #[test]
    fn candidate_cards_use_full_document_projection_and_truthful_original_locations() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let query = DiscoveryQuery {
            query: "Helios".into(),
            phrase: true,
            spacing: false,
        };
        let fragment = crate::render_markdown_fragment(
            "Note[^private-marker].\n\n[^private-marker]: [Helios](https://destination.invalid)\n",
        )
        .unwrap();
        let cases = [
            ("## Summary\nUnrelated.\n\n## Match\n[Helios][ref]\n\n## Definitions\n[ref]: https://destination.invalid\n".to_owned(), Some(2)),
            (format!("## Summary\nUnrelated.\n\n## Match\n{fragment}"), Some(2)),
            ((1..=7).map(|index| format!("## Section {index}\n{}\n\n", if index == 7 { "Helios" } else { "Unrelated." })).collect::<String>(), Some(7)),
            ("## Summary\nUnrelated.\n\n## Match\n<div>Helios <strong>scope</strong>.</div>\n".into(), None),
        ];
        for (body, section) in cases {
            for ending in ["\n", "\r\n", "\r"] {
                let body = body.replace('\n', ending);
                let raw = format!("---\ntype: document\ntitle: Source scope\n---\n{body}");
                let path = "wiki/documents/source.md";
                write(root.path(), path, &raw);
                let capture =
                    capture_discovery(root.path(), &dirs, std::slice::from_ref(&query)).unwrap();
                assert_eq!(capture.candidates.len(), 1);
                let candidate = &capture.candidates[0];
                let preview = &candidate.card.matches[0].preview;
                assert!(preview.text.text.contains("Helios"));
                assert_eq!(preview.kind, crate::ExcerptKind::MatchedBlock);
                assert_eq!(preview.section, section, "{body}");
                if let Some(section) = section {
                    let view = crate::inspect_document(
                        root.path(),
                        Path::new(path),
                        &crate::DocumentOptions {
                            section: Some(section),
                            offset: 0,
                            limit: 1000,
                            revision: Some(&candidate.file_revision),
                        },
                    )
                    .unwrap();
                    assert!(view.content.unwrap().text.contains("Helios"));
                }
                if section == Some(7) {
                    assert_eq!(candidate.card.outline_total, 7);
                    assert!(candidate.card.outline_truncated);
                }
                assert_eq!(
                    std::fs::read_to_string(root.path().join(path)).unwrap(),
                    raw
                );
            }
        }
    }

    #[test]
    fn candidate_capture_matches_alias_expansion_without_conflating_identity() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/topic.md",
            "---\ntype: concept\ntitle: Retention policy\naliases: [보존 정책]\n---\n## Synthesis\nA scoped definition.\n",
        );
        write(
            root.path(),
            "wiki/documents/source.md",
            "---\ntype: document\ntitle: Source\n---\nThe Retention policy is scoped.\n",
        );
        let queries = [DiscoveryQuery {
            query: "보존정책".into(),
            phrase: false,
            spacing: true,
        }];
        let capture = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_eq!(capture.candidates.len(), 2);
        let legacy = discover_queries(root.path(), &dirs, &queries).unwrap();
        assert_eq!(
            capture
                .candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>(),
            legacy[&queries[0]]
                .iter()
                .map(|citation| citation.path.clone())
                .collect::<Vec<_>>()
        );
        write(
            root.path(),
            "wiki/concepts/other.md",
            "---\ntype: concept\ntitle: 보존 정책\n---\nAnother declared owner.\n",
        );
        let ambiguous = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_ne!(ambiguous.revision, capture.revision);
        assert!(
            !ambiguous
                .candidates
                .iter()
                .any(|candidate| candidate.path.ends_with("source.md"))
        );
    }

    #[test]
    fn candidate_cards_bound_unicode_and_json_escaping_with_explicit_truncation() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let title = "가🙂\\\"\u{0001}".repeat(200);
        let aliases = vec![title.clone(); 20];
        let mut body = format!("## Summary\n{}\n\n", "가🙂 ".repeat(300));
        for index in 0..12 {
            body.push_str(&format!(
                "## Section {index}\n{} Helios\n\n",
                "긴 문장🙂 ".repeat(100)
            ));
        }
        write(
            root.path(),
            "wiki/documents/source.md",
            &format!(
                "---\ntype: document\ntitle: {}\naliases: {}\n---\n{body}",
                serialized(&title).unwrap(),
                serialized(&aliases).unwrap()
            ),
        );
        let capture = capture_discovery(
            root.path(),
            &dirs,
            &[DiscoveryQuery {
                query: "Helios".into(),
                phrase: true,
                spacing: false,
            }],
        )
        .unwrap();
        let card = &capture.candidates[0].card;
        assert!(serialized(card).unwrap().len() <= DISCOVERY_CARD_MAX_BYTES);
        assert!(card.title.truncated);
        assert!(card.aliases_truncated);
        assert!(card.opening.text.truncated);
        assert!(card.matches[0].preview.text.truncated);
        assert!(card.outline_truncated);
        assert_eq!(card.aliases_total, 20);
        assert_eq!(card.outline_total, 13);
    }

    #[cfg(unix)]
    #[test]
    fn candidate_capture_deduplicates_verified_owners_and_detects_alias_retargeting() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: concept\ntitle: Helios\n---\nA source-backed definition.\n";
        write(root.path(), "backing/one.md", raw);
        write(root.path(), "backing/two.md", raw);
        for directory in ["wiki/concepts", "wiki/documents"] {
            std::fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        std::os::unix::fs::symlink(
            "../../backing/one.md",
            root.path().join("wiki/concepts/topic.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../backing/one.md",
            root.path().join("wiki/documents/topic.md"),
        )
        .unwrap();
        std::fs::hard_link(
            root.path().join("backing/one.md"),
            root.path().join("wiki/documents/hard.md"),
        )
        .unwrap();
        let queries = [DiscoveryQuery {
            query: "Helios".into(),
            phrase: true,
            spacing: false,
        }];
        let capture = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_eq!(capture.candidates.len(), 2);
        assert_eq!(
            capture
                .candidates
                .iter()
                .filter(|candidate| candidate.owner == "backing/one.md")
                .count(),
            1
        );
        std::fs::remove_file(root.path().join("wiki/documents/topic.md")).unwrap();
        std::os::unix::fs::symlink(
            "../../backing/two.md",
            root.path().join("wiki/documents/topic.md"),
        )
        .unwrap();
        let changed = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_eq!(changed.candidates.len(), 3);
        assert_ne!(changed.revision, capture.revision);
    }

    #[cfg(unix)]
    #[test]
    fn candidate_cards_merge_alias_queries_with_the_preferred_address() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: document\n---\n## Summary\rUnrelated opening.\r\r## Match\r[Orbit][reference] is bright.\r\r## Definitions\r[reference]: https://destination.invalid\r";
        write(root.path(), "backing/owner.md", raw);
        for (path, target) in [
            ("wiki/concepts/zeta.md", "../../backing/owner.md"),
            ("wiki/documents/alpha.md", "../../backing/owner.md"),
        ] {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, path).unwrap();
        }
        let queries = ["zeta", "Orbit", "alpha"].map(|query| DiscoveryQuery {
            query: query.into(),
            phrase: true,
            spacing: false,
        });
        let capture = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_eq!(capture.candidates.len(), 1);
        let query_sets = vec![
            queries.to_vec(),
            vec![queries[1].clone()],
            vec![queries[2].clone(), queries[0].clone()],
            vec![],
        ];
        assert_batch_matches_individual(root.path(), &dirs, &query_sets);
        assert_eq!(
            capture
                .queries
                .iter()
                .map(|query| query.query.as_str())
                .collect::<Vec<_>>(),
            ["Orbit", "alpha", "zeta"]
        );
        let candidate = &capture.candidates[0];
        assert_eq!(candidate.path, "wiki/concepts/zeta.md");
        assert_eq!(candidate.owner, "backing/owner.md");
        assert_eq!(candidate.query_indexes, [0, 1, 2]);
        assert_eq!(candidate.card.title.text, "zeta");
        assert_eq!(candidate.card.opening.text.text, "Unrelated opening.");
        assert_eq!(candidate.card.matches_total, 3);
        assert!(candidate.card.matches_truncated);
        let matched = &candidate.card.matches[0];
        assert_eq!(capture.queries[matched.query_index].query, "Orbit");
        assert_eq!(matched.preview.text.text, "Orbit is bright.");
        assert_eq!(matched.preview.section, Some(2));
        assert_eq!(matched.preview.kind, crate::ExcerptKind::MatchedBlock);
        assert_eq!(
            capture.guarded_pages()[Path::new(&candidate.owner)].as_str(),
            raw
        );
        assert_eq!(candidate.file_revision, file_revision(raw));
        assert_eq!(
            serialized(&capture).unwrap(),
            serialized(&capture_discovery(root.path(), &dirs, &queries).unwrap()).unwrap()
        );

        std::fs::rename(
            root.path().join("backing/owner.md"),
            root.path().join("wiki/documents/owner.md"),
        )
        .unwrap();
        for path in ["wiki/concepts/zeta.md", "wiki/documents/alpha.md"] {
            let path = root.path().join(path);
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("../documents/owner.md", path).unwrap();
        }
        let direct = capture_discovery(root.path(), &dirs, &queries).unwrap();
        assert_batch_matches_individual(root.path(), &dirs, &query_sets);
        assert_eq!(direct.candidates.len(), 1);
        assert_eq!(direct.candidates[0].path, "wiki/documents/owner.md");
        assert_eq!(direct.candidates[0].owner, "wiki/documents/owner.md");
        assert_eq!(direct.candidates[0].card.title.text, "owner");
        assert_eq!(direct.candidates[0].query_indexes, [0, 2]);
        assert_eq!(
            direct.guarded_pages()[Path::new("wiki/documents/owner.md")].as_str(),
            raw
        );
    }

    #[test]
    fn indexed_short_terms_preserve_search_order_and_discard_matches_on_traversal_drift() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let dirs = VaultDirs::default();
        let read = crate::ReadControl::default();
        let identity = "wiki/concepts/규정.md";
        let first = "wiki/documents/a/문서.md";
        let second = "wiki/documents/b/문서.md";
        let query = DiscoveryQuery {
            query: "정책".into(),
            phrase: false,
            spacing: false,
        };
        let spacing_only = DiscoveryQuery {
            query: "규격".into(),
            phrase: true,
            spacing: true,
        };
        let without_spacing = DiscoveryQuery {
            spacing: false,
            ..spacing_only.clone()
        };
        let queries = [
            query.clone(),
            DiscoveryQuery {
                query: "정 책".into(),
                phrase: true,
                spacing: true,
            },
            spacing_only.clone(),
            without_spacing.clone(),
        ];
        let spaced = "wiki/documents/spacing.md";
        write(
            root,
            spaced,
            "---\ntype: document\n---\n## 요약\n규 격을 검토한다.\n",
        );
        write(
            root,
            identity,
            "---\ntype: concept\ntitle: 정책\n---\n## 요약\n규정의 이름이다.\n",
        );
        for path in [first, second] {
            write(
                root,
                path,
                "---\ntype: document\n---\n## 요약\n정책을 검토한다.\n",
            );
        }
        let live = discover_ranked_query_matches_controlled(root, &dirs, &queries, &read).unwrap();
        assert_eq!(live.matches[&spacing_only].len(), 1);
        assert_eq!(live.matches[&spacing_only][0].path, spaced);
        assert!(live.matches[&without_spacing].is_empty());
        let in_order = |matches: &DiscoveryQueryMatches| {
            matches.ranked.as_ref().unwrap()[&query]
                .iter()
                .map(|m| (m.citation.path.clone(), m.identity))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            in_order(&live),
            [
                (identity.to_owned(), true),
                (first.to_owned(), false),
                (second.to_owned(), false)
            ]
        );
        let session = crate::MutationSession::acquire(root).unwrap();
        crate::prepare_search(&session, &dirs).unwrap();
        assert_eq!(
            indexed_queries(root, &dirs, &queries, true, &read)
                .unwrap()
                .as_ref(),
            Some(&live)
        );
        let capture = || {
            capture_discovery_batch(
                root,
                &dirs,
                &[DiscoveryRecipe {
                    queries: vec![query.clone()],
                    roster: DiscoveryRoster::Ranked(NonZeroUsize::MIN),
                    subject: None,
                }],
                None,
            )
            .unwrap()
            .remove(0)
        };
        let before = capture();
        assert_eq!(
            before.coverage,
            [DiscoveryQueryCoverage {
                matched: 3,
                rostered: 2
            }]
        );
        assert!(before.guarded_pages().contains_key(Path::new(first)));
        assert_eq!(
            before.guarded_pages()[Path::new(first)].as_str(),
            "---\ntype: document\n---\n## 요약\n정책을 검토한다.\n"
        );

        // The index transaction is already captured, and the traversal has observed
        // the concept. Change the tied winner before the traversal reads its page.
        let stale = indexed_queries_with(root, &dirs, &queries, true, &read, |visit| {
            search::visit_pages_controlled(root, &dirs, false, None, &read, |page, offset| {
                let passed_identity = page.rel_path == Path::new(identity);
                visit(page, offset)?;
                if passed_identity {
                    write(
                        root,
                        first,
                        "---\ntype: document\n---\n## 요약\n별개 업무를 검토한다.\n",
                    );
                }
                Ok(())
            })
        })
        .unwrap();
        assert!(stale.is_none());
        let current =
            discover_ranked_query_matches_controlled(root, &dirs, &queries, &read).unwrap();
        assert_eq!(
            in_order(&current),
            [(identity.to_owned(), true), (second.to_owned(), false)]
        );
        assert_eq!(current.query_revisions, live.query_revisions);
        let after = capture();
        assert!(after.guarded_pages().contains_key(Path::new(second)));
        assert!(!after.guarded_pages().contains_key(Path::new(first)));
        assert_ne!(after.revision, before.revision);
    }

    #[test]
    fn overlapping_indexed_queries_preserve_live_citation_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/budget.md",
            "---\ntype: concept\ntitle: Retry budget\naliases: [재시도 정책]\n---\nRetries follow policies and use tokens.\n",
        );
        write(
            root.path(),
            "wiki/documents/current.md",
            &format!(
                "---\ntype: document\n---\n{}\n재시도 정책으로 처리한다.\n",
                "Retries policies tokens. ".repeat(40)
            ),
        );
        write(
            root.path(),
            "wiki/documents/retired.md",
            "---\ntype: document\nknowledge_status: retired\n---\nTokens covered policies for retries.\n",
        );
        let numeric = "wiki/documents/numeric.md";
        write(
            root.path(),
            numeric,
            "---\ntype: document\n---\nretry2 policy2 token2\n",
        );
        let queries = [
            ("retry", false, false),
            ("policy", false, false),
            ("token", false, false),
            ("retry policy", false, false),
            ("retry policy", true, false),
            ("재시도정책", false, true),
            ("retry", false, false),
        ]
        .map(|(query, phrase, spacing)| DiscoveryQuery {
            query: query.into(),
            phrase,
            spacing,
        });
        let live = discover_queries(root.path(), &dirs, &queries).unwrap();
        let live_capture = discover_ranked_query_matches_controlled(
            root.path(),
            &dirs,
            &queries,
            &crate::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(live_capture.matches, live);
        assert_eq!(
            capture_discovery(root.path(), &dirs, &queries)
                .unwrap()
                .query_revisions,
            live_capture.query_revisions
        );

        assert_eq!(live[&queries[0]].len(), 3);
        let cancelled = crate::ReadControl::new(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(true),
        ));
        assert!(matches!(
            indexed_queries(root.path(), &dirs, &queries, false, &cancelled),
            Err(VaultError::Cancelled)
        ));
        assert!(
            live.values()
                .flatten()
                .all(|citation| citation.path != numeric)
        );
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        crate::prepare_search(&session, &dirs).unwrap();
        let database = root.path().join(crate::search_index::INDEX_PATH);
        let before = std::fs::read(&database).unwrap();
        let indexed_capture = indexed_queries(
            root.path(),
            &dirs,
            &queries,
            true,
            &crate::ReadControl::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(indexed_capture, live_capture);

        assert!(matches!(
            indexed_queries(root.path(), &dirs, &queries, false, &cancelled),
            Err(VaultError::Cancelled)
        ));
        assert_eq!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .map(|capture| capture.matches),
            Some(live.clone())
        );
        assert_eq!(
            discover_queries(root.path(), &dirs, &queries).unwrap(),
            live
        );
        assert_eq!(std::fs::read(database).unwrap(), before);
    }

    #[test]
    fn stale_capture_precedes_candidate_query_failure() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let subject = "wiki/documents/retry.md";
        write(
            root.path(),
            subject,
            "---\ntype: document\n---\nRetries follow policy.\n",
        );
        let query = DiscoveryQuery {
            query: "retry".into(),
            phrase: false,
            spacing: false,
        };
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        crate::prepare_search(&session, &dirs).unwrap();
        let database =
            rusqlite::Connection::open(root.path().join(crate::search_index::INDEX_PATH)).unwrap();
        database.execute_batch("DROP TABLE stems").unwrap();
        drop(database);
        assert!(
            indexed_queries(
                root.path(),
                &dirs,
                std::slice::from_ref(&query),
                false,
                &crate::ReadControl::default()
            )
            .is_err()
        );
        write(
            root.path(),
            subject,
            "---\ntype: document\n---\nRetries follow the new policy.\n",
        );
        assert!(
            indexed_queries(
                root.path(),
                &dirs,
                std::slice::from_ref(&query),
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .is_none()
        );
        let live = discover_queries(root.path(), &dirs, std::slice::from_ref(&query)).unwrap();
        assert_eq!(live[&query].len(), 1);
    }

    #[test]
    fn indexed_discovery_is_complete_and_requires_exact_current_knowledge_inputs() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/policy.md";
        let subject = "wiki/documents/a.md";
        let body =
            "---\ntype: document\n---\nProduction order retention is 30 days. AI is in scope.\n";
        write(
            root.path(),
            concept,
            "---\ntype: concept\ntitle: Retention policy\naliases: [보존 정책]\n---\nA production order retention policy.\n",
        );
        write(root.path(), subject, body);
        for index in 0..120 {
            write(
                root.path(),
                &format!("wiki/documents/retired-{index:02}.md"),
                "---\ntype: document\nknowledge_status: retired\n---\n보존 정책: production order retention was 7 days.\n",
            );
        }
        let queries = [
            DiscoveryQuery {
                query: "Retention policy".into(),
                phrase: false,
                spacing: false,
            },
            DiscoveryQuery {
                query: "production order retention".into(),
                phrase: true,
                spacing: false,
            },
            DiscoveryQuery {
                query: "보존정책".into(),
                phrase: false,
                spacing: true,
            },
            DiscoveryQuery {
                query: "AI".into(),
                phrase: false,
                spacing: false,
            },
        ];
        let live = discover_queries(root.path(), &dirs, &queries).unwrap();
        assert!(
            live[&queries[0]].len() > 100,
            "discovery is not ranked top-K retrieval"
        );
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        crate::prepare_search(&session, &dirs).unwrap();
        let database = root.path().join(crate::search_index::INDEX_PATH);
        let before = std::fs::read(&database).unwrap();
        assert_eq!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .map(|capture| capture.matches),
            Some(live.clone())
        );
        assert_eq!(
            discover_queries(root.path(), &dirs, &queries).unwrap(),
            live
        );
        assert_eq!(
            std::fs::read(&database).unwrap(),
            before,
            "read-only discovery must not prepare or update a capture"
        );

        let modified = std::fs::metadata(root.path().join(subject))
            .unwrap()
            .modified()
            .unwrap();
        write(root.path(), subject, &body.replace("30 days", "70 days"));
        std::fs::File::options()
            .write(true)
            .open(root.path().join(subject))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .is_none(),
            "same-size, same-mtime changes invalidate capture reuse"
        );
        let changed = discover_queries(root.path(), &dirs, &queries).unwrap();
        assert_ne!(changed[&queries[1]], live[&queries[1]]);
        crate::prepare_search(&session, &dirs).unwrap();
        assert_eq!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .map(|capture| capture.matches),
            Some(changed)
        );

        let added = "wiki/documents/new.md";
        write(root.path(), added, body);
        assert!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .is_none()
        );
        let expanded = discover_queries(root.path(), &dirs, &queries).unwrap();
        assert!(
            expanded[&queries[1]]
                .iter()
                .any(|citation| citation.path == added)
        );
        crate::prepare_search(&session, &dirs).unwrap();
        std::fs::remove_file(root.path().join(added)).unwrap();
        assert!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .is_none()
        );
        assert!(
            !discover_queries(root.path(), &dirs, &queries).unwrap()[&queries[1]]
                .iter()
                .any(|citation| citation.path == added)
        );
        crate::prepare_search(&session, &dirs).unwrap();
        write(
            root.path(),
            concept,
            "---\ntype: concept\ntitle: Retention policy\naliases: [A different name]\n---\nA production order retention policy.\n",
        );
        assert!(
            indexed_queries(
                root.path(),
                &dirs,
                &queries,
                false,
                &crate::ReadControl::default()
            )
            .unwrap()
            .is_none()
        );
        let renamed = discover_queries(root.path(), &dirs, &queries).unwrap();
        assert!(
            renamed[&queries[0]].len() < live[&queries[0]].len(),
            "alias changes must alter lexical discovery immediately"
        );
    }

    #[test]
    fn discovery_uses_declared_aliases_and_preserves_unlinked_retired_candidates() {
        let root = tempfile::tempdir().unwrap();
        let files = [
            (
                "concepts/policy.md",
                "---\ntype: concept\ntitle: Retention policy\naliases: [보존 정책]\n---\n## Core\nA scoped policy.\n",
            ),
            (
                "documents/a.md",
                "---\ntype: document\n---\n보존 정책은 운영에서 30일이다.\n",
            ),
            (
                "documents/b.md",
                "---\ntype: document\nknowledge_status: retired\n---\n보존 정책은 운영에서 7일이다.\n",
            ),
            (
                "documents/unrelated.md",
                "---\ntype: document\n---\nDifferent material.\n",
            ),
        ];
        for (path, text) in files {
            let path = root.path().join("wiki").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let query = DiscoveryQuery {
            query: "Retention policy".into(),
            phrase: false,
            spacing: false,
        };
        let matches = discover_queries(
            root.path(),
            &VaultDirs::default(),
            std::slice::from_ref(&query),
        )
        .unwrap();
        assert_eq!(
            matches[&query]
                .iter()
                .map(|c| c.path.as_str())
                .collect::<Vec<_>>(),
            [
                "wiki/concepts/policy.md",
                "wiki/documents/a.md",
                "wiki/documents/b.md"
            ]
        );
        let invalid = DiscoveryQuery {
            query: " ".into(),
            ..query
        };
        assert!(discover_queries(root.path(), &VaultDirs::default(), &[invalid]).is_err());
    }
}
