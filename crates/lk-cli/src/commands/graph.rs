mod repair_link;
mod resynthesize;
mod retract_citation;

use std::path::{Path, PathBuf};

use lk_core::config::{ConceptCategory, GraphConfig, VaultDirs};
use lk_core::i18n::Locale;
use lk_graph::{backlinks, cluster, concept_lint, export, graph, merge, normalize, output, scan};

use super::GlobalOptions;

struct ResolvedConfig {
    root: PathBuf,
    graph: GraphConfig,
    locale: Locale,
    vault_dirs: VaultDirs,
    concept_categories: Vec<ConceptCategory>,
    llm: lk_core::config::LlmConfig,
}

impl ResolvedConfig {
    /// Single override semantics (shared with `wiki`/`schema`): a present config drives
    /// dirs/locale/graph/categories even under `--root` (only the root is overridden) — falling
    /// back to defaults wholesale would scan the WRONG dirs, skip category lint, and resolve
    /// headings in the wrong locale. Defaults apply ONLY when no config file exists.
    fn from_config(root: PathBuf, config: Option<&lk_core::config::Config>) -> Self {
        match config {
            Some(config) => Self {
                root,
                locale: config.vault.locale(),
                vault_dirs: config.vault.dirs.clone(),
                graph: config.graph.clone(),
                concept_categories: config.concepts.categories.clone(),
                llm: config.llm.clone(),
            },
            None => {
                let vault_dirs = VaultDirs::default();
                let mut graph = GraphConfig::default();
                graph.apply_vault_defaults(&vault_dirs);
                Self {
                    root,
                    graph,
                    locale: Locale::default(),
                    vault_dirs,
                    concept_categories: Vec::new(),
                    llm: lk_core::config::LlmConfig::default(),
                }
            }
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NeighborDirection {
    Incoming,
    Outgoing,
    Mutual,
}

impl NeighborDirection {
    fn matches(self, page: &graph::NeighborPage) -> bool {
        match self {
            Self::Incoming => page.incoming,
            Self::Outgoing => page.outgoing,
            Self::Mutual => page.incoming && page.outgoing,
        }
    }
}

#[derive(clap::Subcommand)]
pub enum GraphCommand {
    /// Run all graph checks in one pass
    Lint,
    /// Show top hub pages by link degree
    Hubs {
        /// Number of top hubs to display
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
    /// Find orphan pages with zero links
    Orphans,
    /// Find broken links pointing to non-existent pages
    Broken,
    /// Repair an explicitly mapped broken concept link without regenerating prose
    RepairLink {
        /// Exact existing vault-relative concept page containing the broken link
        origin: PathBuf,
        /// Exact missing vault-relative concept address currently resolved by the link
        #[arg(long)]
        from: PathBuf,
        /// Exact existing vault-relative concept address to use instead
        #[arg(long)]
        to: PathBuf,
        /// Full origin file revision from the operator's read
        #[arg(long)]
        revision: String,
        /// Full destination file revision from the operator's read
        #[arg(long)]
        to_revision: String,
        /// Validate and preview without recovering or publishing
        #[arg(long)]
        dry_run: bool,
    },
    /// Follow direct incoming/outgoing links across managed pages, including daily evidence
    Neighbors {
        /// Exact vault-relative Markdown path returned by search or browse
        path: PathBuf,
        /// Exact declared page type; an empty value selects pages without a type
        #[arg(long = "type")]
        format: Option<String>,
        /// Link direction; incoming/outgoing also include mutually linked pages
        #[arg(long, value_enum)]
        direction: Option<NeighborDirection>,
        /// Maximum neighboring pages to return
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Skip this many neighboring pages in path order
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Detect topic communities via Louvain modularity optimization
    Cluster {
        /// Include the top-degree page id as label per community
        #[arg(long)]
        label: bool,
        /// Drop communities smaller than this size (overrides config)
        #[arg(long)]
        min_size: Option<usize>,
    },
    /// Export the full node-link graph as JSON
    Export {
        /// Include community assignments per node
        #[arg(long)]
        with_clusters: bool,
    },
    /// Check slug normalization and optionally rename
    Normalize {
        /// Apply renames and repoint links
        #[arg(long)]
        fix: bool,
    },
    /// Suggest links between co-clustered pages that are not yet linked
    SuggestLinks {
        /// Minimum community size for suggestions (overrides config)
        #[arg(long)]
        min_community_size: Option<usize>,
        /// Maximum candidates to return (1..=100)
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Skip this many candidates in ranked order
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Require the same candidate revision across pages
        #[arg(long)]
        revision: Option<String>,
    },
    /// Rewrite each concept page's `## <Sources>` section from the graph
    BacklinksSync {
        /// Report what would change without writing
        #[arg(long)]
        dry_run: bool,
        /// Wait cancellably for vault writer access (ignored for dry-run)
        #[arg(long)]
        wait_for_vault: bool,
    },
    /// Request a fresh synthesis for one exact concept from its current citations.
    Resynthesize {
        /// Exact existing vault-relative concept Markdown path
        path: PathBuf,
        /// Preview current evidence and replaced sections without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Retract one mistaken evidence citation from an origin's related-concepts list.
    RetractCitation {
        /// Exact existing vault-relative source Markdown path
        origin: PathBuf,
        /// Exact existing vault-relative concept Markdown path
        concept: PathBuf,
        /// Exact origin file revision from `lore wiki read`
        #[arg(long)]
        revision: String,
        /// Exact concept file revision read when judging the citation
        #[arg(long)]
        concept_revision: String,
        /// Retract only this explicitly selected RSS event/version pair
        #[arg(long, requires = "event_revision")]
        event: Option<String>,
        /// Exact immutable payload revision of the selected RSS event
        #[arg(long, requires = "event")]
        event_revision: Option<String>,
        /// Validate and preview without archiving or writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Merge a duplicate concept into a canonical one: repoint every link from
    /// `<from>` to `<into>`, then delete the `<from>` page. Run `backlinks-sync`
    /// afterward to re-derive the merged `## Sources` + `source_count`.
    Merge {
        /// Exact collection-relative address without .md of the concept to delete
        from: String,
        /// Exact collection-relative address without .md of the concept to keep
        into: String,
        /// Full file revision read before comparing the concept to delete
        #[arg(long, requires = "into_revision", required_unless_present = "dry_run")]
        from_revision: Option<String>,
        /// Full file revision read before comparing the survivor
        #[arg(long, requires = "from_revision", required_unless_present = "dry_run")]
        into_revision: Option<String>,
        /// Report what would change without writing or deleting
        #[arg(long)]
        dry_run: bool,
        /// Proceed even when `<from>` has authored body content that the merge would
        /// discard (default: abort so you can salvage the prose into `<into>` first)
        #[arg(long)]
        force: bool,
    },
}

/// Returns exit code: 0 = every claim the vault makes holds, 1 = it contradicts itself,
/// 2 = runtime error.
///
/// A non-zero exit is reserved for a claim that is FALSE and has a named repair: a link whose
/// destination does not exist, a category outside the
/// configured vocabulary, one name answering to two pages, a filename that disagrees with its
/// own normalized slug, a derived count no sweep could write. What a vault in good standing
/// legitimately carries is reported and exits 0 — the concepts nothing cites yet, the hubs, a
/// disagreement between sources a curator recorded. Those are never empty in a living vault,
/// so counting them would make the exit code permanently non-zero, and a verdict that is never
/// clean carries no information.
pub async fn run(
    opts: &GlobalOptions,
    cmd: GraphCommand,
    json: bool,
    root_override: Option<PathBuf>,
) -> i32 {
    match run_inner(opts, cmd, json, root_override).await {
        Ok(violated) => {
            if violated {
                1
            } else {
                0
            }
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            2
        }
    }
}

/// Every structural claim the vault makes about itself, and every observation that guides a
/// human's next decision.
///
/// Split from the `lint` arm so the front-door summary reports the same verdict this command
/// exits on. Re-deriving it there would be a second answer to one question, and the two would
/// agree only until either was edited.
fn lint_report(
    rc: &ResolvedConfig,
    g: &graph::WikiGraph,
    views: &scan::VaultViews,
    read: &lk_vault::ReadControl,
) -> miette::Result<output::LintReport> {
    // Read the concepts collection once; the concept lints are pure functions over the result
    // rather than each re-walking `{wiki}/concepts/`.
    let collection = concept_lint::scan_concept_collection(&rc.root, &rc.vault_dirs.wiki, read)
        .map_err(super::typed_error)?;
    let concept_pages = &collection.concepts;

    Ok(output::LintReport {
        errors: content_errors(&views.scanned, &views.existence),
        pages: g.node_count(),
        links: g.edge_count(),
        components: g.component_count(),
        violations: output::Violations {
            broken: graph::broken_links(&views.link_sources, &views.existence, &rc.vault_dirs),
            invalid_categories: concept_lint::find_invalid_categories(
                concept_pages,
                &rc.concept_categories,
            ),
            duplicate_concepts: concept_lint::find_duplicate_concepts(concept_pages),
            address_collisions: scan::address_collisions(&views.link_sources),
            unnormalized: rename_suggestions(&normalize::scan(&views.pages)),
            respelled_links: graph::respelled_links(
                &views.link_sources,
                &views.existence,
                &rc.vault_dirs,
            ),
            missing_sections: concept_lint::find_missing_sections(concept_pages, rc.locale),
        },
        observations: output::Observations {
            hubs: g.hubs(10, rc.graph.metrics.min_hub_degree),
            orphans: g.orphans(&rc.graph.metrics.orphan_exclude),
            unresolved_conflicts: concept_lint::find_unresolved_conflicts(concept_pages),
            uncited_concepts: concept_lint::find_uncited_concepts(concept_pages),
            non_concept_pages: collection.non_concept,
        },
    })
}

fn content_errors(pages: &[scan::ScannedPage], existence: &scan::VaultExistence) -> Vec<String> {
    pages
        .iter()
        .filter(|page| !existence.is_reserved(&page.id))
        .filter_map(|page| page.require_readable().err())
        .map(|error| error.to_string())
        .collect()
}

/// The lint verdict for a vault, resolved and scanned from nothing but the caller's options.
pub(crate) fn lint(
    opts: &GlobalOptions,
    root_override: Option<PathBuf>,
) -> miette::Result<output::LintReport> {
    let (rc, _) = resolve_config_full(opts, root_override).map_err(miette::Report::msg)?;
    lint_resolved(&rc, &lk_vault::ReadControl::default().with_page_reuse())
}

/// The lint verdict for a native run's vault, read through the run's control.
pub(crate) fn lint_controlled(
    config: &lk_core::config::Config,
    root: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<output::LintReport> {
    lint_resolved(
        &ResolvedConfig::from_config(root.to_path_buf(), Some(config)),
        read,
    )
}

fn lint_resolved(
    rc: &ResolvedConfig,
    read: &lk_vault::ReadControl,
) -> miette::Result<output::LintReport> {
    let views = scan::VaultViews::resolve(&rc.root, &rc.graph, &rc.vault_dirs, read)
        .map_err(super::typed_error)?;
    let g = graph::WikiGraph::build_with_existence(&views.pages, &views.existence, &rc.vault_dirs);
    lint_report(rc, &g, &views, read)
}

/// Reconcile backlinks followed by review-driven requests under one writer session.
pub(super) fn reconcile_backlinks_in_session(
    config: &lk_core::config::Config,
    session: &lk_vault::MutationSession,
    read: &lk_vault::ReadControl,
) -> miette::Result<(output::BacklinksSyncReport, ReviewCallouts)> {
    let rc = ResolvedConfig::from_config(session.root().to_path_buf(), Some(config));
    let mut scan = scan::GraphScan::default();
    let views =
        scan::VaultViews::resolve_reusing(&rc.root, &rc.graph, &rc.vault_dirs, read, &mut scan)
            .map_err(super::typed_error)?;
    let report = synchronize_backlinks(&rc, &views.scanned, false, Some(session), read)?;
    let reviews = review_callouts(&rc, session, read, &mut scan)?;
    Ok((report, reviews))
}

/// The concepts the review sweep found owing their synthesis an update, and those it cannot act on.
#[derive(Debug, Default)]
pub(crate) struct ReviewCallouts {
    /// Concepts newly requested for resynthesis.
    pub requested: Vec<PathBuf>,
    /// Concepts owing an update that cannot take a resynthesis request, so the synthesis stays.
    pub unresynthesizable: Vec<PathBuf>,
    /// Concepts carrying a gap callout with no publication record and no finding their audit
    /// recorded against them as they are. Nothing establishes that the callout is Lore's, so it
    /// is reported, never a reason to rewrite the synthesis.
    pub unrecorded: Vec<PathBuf>,
    /// Concepts whose publication record cannot be read: reported for repair, synthesis kept.
    pub invalid: Vec<PathBuf>,
    /// Concepts whose own audit records cannot be read: their reviews are not judged and their
    /// synthesis is held until the records are repaired.
    pub held: Vec<PathBuf>,
}

/// Requests a resynthesis of every concept whose published synthesis owes the open reviews
/// naming it an update (`work::published_state`): a review opened, revised or retyped since, or
/// a referenced one closed. So does one that left a review unreferenced as settled when the
/// follow-up recorded against the page exactly as it is names that review as still open. A
/// concept without a publication record owes one while an open review
/// naming it is in the scope of a follow-up recorded against the page exactly as it is. Open
/// reviews are read as a synthesis capture reads them: review dependencies, then `work::open_reviews`,
/// so a synthesis published from a capture is current against it. One review inventory serves
/// every concept and one citation graph every concept owing a request. A request already
/// pending for the same citations is reused. Alias addresses are skipped: their owner is
/// scanned under its own address.
fn review_callouts(
    rc: &ResolvedConfig,
    session: &lk_vault::MutationSession,
    read: &lk_vault::ReadControl,
    scan: &mut scan::GraphScan,
) -> miette::Result<ReviewCallouts> {
    let mut callouts = ReviewCallouts::default();
    if rc.llm.provider != lk_core::config::LlmProvider::Queue {
        return Ok(callouts);
    }
    let pages = scan
        .scan(&rc.root, rc.graph.scope.follow_links, read)
        .map_err(super::typed_error)?;
    let read_failure = |path: &Path, error: lk_vault::VaultError| match lk_vault::page_read_failure(
        &rc.root, path, error,
    ) {
        lk_vault::VaultError::Io(error) => miette::miette!("{}: {error}", path.display()),
        error => super::typed_error(error),
    };
    let mut concepts = Vec::new();
    for page in &pages {
        if page.format.as_deref() != Some("concept")
            || !lk_core::vault_path::is_concept_page(&page.path, &rc.vault_dirs)
        {
            continue;
        }
        let (raw, _) = read
            .page_text(&rc.root.join(&page.path))
            .map_err(|error| read_failure(&page.path, error))?;
        let owner = lk_vault::resolve_page_owner(&rc.root, &page.path)
            .map_err(|error| read_failure(&page.path, error))?;
        if owner != page.path {
            continue;
        }
        let address = lk_core::vault_path::address(&page.path);
        concepts.push((page.path.clone(), address, raw));
    }
    let subjects = concepts
        .iter()
        .map(|(_, address, raw)| {
            (
                address.clone(),
                lk_graph::audit::SynthesisReviewSubject {
                    raw,
                    has_publication_record: raw
                        .contains(lk_core::frontmatter::field::SYNTHESIS_REVIEWS),
                },
            )
        })
        .collect();
    let scope = lk_graph::audit::synthesis_review_dependencies_controlled(
        &rc.root,
        &rc.vault_dirs,
        &pages,
        &subjects,
        read,
    )
    .map_err(super::typed_error)?;
    let mut reviews = std::collections::BTreeMap::new();
    let mut owed = Vec::new();
    for (path, address, raw) in concepts {
        if scope.held.contains_key(&address) {
            continue;
        }
        let Some(scoped) = scope.dependencies.get(&address) else {
            if raw.contains(super::work::GAP_CALLOUT) && lk_vault::parse_page(&raw).is_ok() {
                callouts.unrecorded.push(path);
            }
            continue;
        };
        for owner in scoped.iter().filter_map(|review| review.owner.as_deref()) {
            read.check().map_err(super::typed_error)?;
            let owner = Path::new(owner);
            if reviews.contains_key(owner) {
                continue;
            }
            match read.page_text(&rc.root.join(owner)) {
                Ok((text, _)) => {
                    reviews.insert(owner.to_path_buf(), text.to_string());
                }
                Err(lk_vault::VaultError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(read_failure(owner, error)),
            }
        }
        let scoped = scoped
            .iter()
            .map(|review| review.path.clone())
            .collect::<Vec<_>>();
        let open = super::work::open_reviews(&rc.root, &address, "", &scoped, |path| {
            reviews.get(path).map(String::as_str)
        })?;
        let followed_up = scope
            .follow_up_reviews
            .get(&address)
            .is_some_and(|owners| open.iter().any(|review| owners.contains(&review.path)));
        let uncorrected = scope
            .left_open_reviews
            .get(&address)
            .is_some_and(|owners| !owners.is_disjoint(&super::work::left_unreferenced(&raw)));
        match super::work::published_state(&raw, &open) {
            super::work::PublishedState::Current if uncorrected => owed.push(path),
            super::work::PublishedState::Current => {}
            super::work::PublishedState::Unrecorded if followed_up => owed.push(path),
            super::work::PublishedState::Unrecorded if raw.contains(super::work::GAP_CALLOUT) => {
                callouts.unrecorded.push(path)
            }
            super::work::PublishedState::Unrecorded => {}
            super::work::PublishedState::Invalid => callouts.invalid.push(path),
            super::work::PublishedState::Owed => owed.push(path),
        }
    }
    callouts.held = scope.held.into_keys().map(PathBuf::from).collect();
    let evidence =
        lk_graph::backlinks::concept_resyntheses(&pages, &rc.root, &rc.vault_dirs, &owed)
            .map_err(super::typed_error)?;
    for (path, evidence) in owed.into_iter().zip(evidence) {
        read.check().map_err(super::typed_error)?;
        let evidence = match evidence {
            Ok(evidence) => evidence,
            Err(lk_graph::GraphError::Unresynthesizable(_)) => {
                callouts.unresynthesizable.push(path);
                continue;
            }
            // Reconciliation reports the hold; the review waits for the originals' restoration.
            Err(lk_graph::GraphError::EvidenceHeld { .. }) => continue,
            Err(error) => return Err(super::typed_error(error)),
        };
        let response = resynthesize::request_for(rc, evidence, false, Some(session))
            .map_err(miette::Report::msg)?;
        if response["data"]["already_pending"] == false {
            callouts.requested.push(path);
        }
    }
    Ok(callouts)
}

async fn run_inner(
    opts: &GlobalOptions,
    cmd: GraphCommand,
    json: bool,
    root_override: Option<PathBuf>,
) -> Result<bool, String> {
    if let GraphCommand::SuggestLinks { limit, .. } = &cmd
        && !(1..=100).contains(limit)
    {
        return Err("suggest-links requires a limit between 1 and 100".into());
    }
    let wait_for_vault = matches!(
        &cmd,
        GraphCommand::BacklinksSync {
            wait_for_vault: true,
            ..
        }
    );
    let (rc, pin) = resolve_config_full(opts, root_override)?;
    let mutation = if matches!(
        &cmd,
        GraphCommand::Normalize { fix: true }
            | GraphCommand::Merge { dry_run: false, .. }
            | GraphCommand::BacklinksSync { dry_run: false, .. }
            | GraphCommand::Resynthesize { dry_run: false, .. }
            | GraphCommand::RetractCitation { dry_run: false, .. }
            | GraphCommand::RepairLink { dry_run: false, .. }
    ) {
        Some(
            super::publication::acquire_mutation(&rc.root, wait_for_vault, &pin)
                .await
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };

    run_resolved(rc, cmd, json, mutation)
}

fn run_resolved(
    mut rc: ResolvedConfig,
    cmd: GraphCommand,
    json: bool,
    mutation: Option<lk_vault::MutationSession>,
) -> Result<bool, String> {
    if let Some(session) = &mutation {
        rc.root = session.root().to_path_buf();
    }

    if let GraphCommand::RepairLink {
        origin,
        from,
        to,
        revision,
        to_revision,
        dry_run,
    } = &cmd
    {
        let report = repair_link::request(
            &rc,
            repair_link::Request {
                origin,
                from,
                to,
                revision,
                to_revision,
            },
            *dry_run,
            mutation.as_ref(),
        )?;
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
        );
        return Ok(false);
    }

    // Reconciliation reads every concept and source page again to plan its guarded
    // publication, and lint reads the concepts collection again for its concept checks;
    // keeping the scan's texts spares those second opens.
    let read = if matches!(cmd, GraphCommand::BacklinksSync { .. } | GraphCommand::Lint) {
        lk_vault::ReadControl::default().with_page_reuse()
    } else {
        lk_vault::ReadControl::default()
    };
    let views = scan::VaultViews::resolve(&rc.root, &rc.graph, &rc.vault_dirs, &read)
        .map_err(|e| format!("{e}"))?;
    let required: &[scan::ScannedPage] = match &cmd {
        GraphCommand::Hubs { .. }
        | GraphCommand::Cluster { .. }
        | GraphCommand::Export { .. }
        | GraphCommand::SuggestLinks { .. } => &views.pages,
        GraphCommand::Neighbors { .. } | GraphCommand::Broken => &views.link_sources,
        GraphCommand::Orphans => &views.scanned,
        _ => &[],
    };
    let errors = content_errors(required, &views.existence);
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    if let GraphCommand::BacklinksSync { dry_run, .. } = &cmd {
        let report = synchronize_backlinks(&rc, &views.scanned, *dry_run, mutation.as_ref(), &read)
            .map_err(|error| error.to_string())?;
        let violated = !report.sync.skipped.is_empty() || !report.sync.held.is_empty();
        if json {
            output::print_json(&report, violated)?;
        } else {
            output::print_backlinks(&report);
        }
        return Ok(violated);
    }
    let g = graph::WikiGraph::build_with_existence(&views.pages, &views.existence, &rc.vault_dirs);

    let violated = match cmd {
        GraphCommand::RepairLink { .. } => {
            unreachable!("scoped link repair precedes graph capture")
        }
        GraphCommand::RetractCitation {
            origin,
            concept,
            revision,
            concept_revision,
            event,
            event_revision,
            dry_run,
        } => {
            let selection = event.zip(event_revision).map(|(event_id, revision)| {
                lk_core::rss_evidence::RssEventSelection { event_id, revision }
            });
            let report = retract_citation::request_selected(
                &rc,
                &views.scanned,
                &origin,
                &concept,
                &revision,
                &concept_revision,
                dry_run,
                mutation.as_ref(),
                selection.as_ref(),
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
            );
            false
        }
        GraphCommand::Resynthesize { path, dry_run } => {
            let report =
                resynthesize::request(&rc, &views.scanned, &path, dry_run, mutation.as_ref())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
            );
            false
        }
        GraphCommand::Neighbors {
            path,
            format,
            direction,
            limit,
            offset,
        } => {
            if limit == 0 {
                return Err("--limit must be > 0".into());
            }
            if path.extension().is_none_or(|extension| extension != "md") {
                return Err("expected an exact vault-relative .md path".into());
            }
            lk_vault::page_path(&rc.root, &path).map_err(|error| error.to_string())?;
            let graph = graph::WikiGraph::build_with_existence(
                &views.link_sources,
                &views.existence,
                &rc.vault_dirs,
            );
            let id = scan::page_id(&path);
            let neighbors = graph
                .page_neighbors(&id)
                .ok_or_else(|| format!("not a managed knowledge page: {}", path.display()))?;
            let mut formats = std::collections::BTreeMap::<String, usize>::new();
            for neighbor in &neighbors {
                *formats
                    .entry(neighbor.format.clone().unwrap_or_default())
                    .or_default() += 1;
            }
            let neighbors: Vec<_> = neighbors
                .into_iter()
                .filter(|neighbor| {
                    format.as_ref().is_none_or(|format| {
                        neighbor.format.as_deref().unwrap_or_default() == format
                    }) && direction.is_none_or(|direction| direction.matches(neighbor))
                })
                .collect();
            let total = neighbors.len();
            let neighbors: Vec<_> = neighbors.into_iter().skip(offset).take(limit).collect();
            let end = offset.saturating_add(neighbors.len());
            let next_offset = (end < total).then_some(end);
            if json {
                output::print_json(
                    &serde_json::json!({
                        "path": path, "neighbors": neighbors, "total": total,
                        "offset": offset, "next_offset": next_offset,
                        "type": format, "direction": direction, "formats": formats,
                    }),
                    false,
                )?;
            } else {
                eprintln!("{} of {total} neighbors (offset {offset})", neighbors.len());
                for neighbor in neighbors {
                    let direction = match (neighbor.incoming, neighbor.outgoing) {
                        (true, true) => "both",
                        (true, false) => "incoming",
                        _ => "outgoing",
                    };
                    println!("{direction}  {}  {}", neighbor.path, neighbor.title);
                }
                if let Some(offset) = next_offset {
                    eprintln!("next page: repeat with --offset {offset}");
                }
            }
            false
        }
        GraphCommand::Lint => {
            let report = lint_report(&rc, &g, &views, &read).map_err(|error| error.to_string())?;
            let violated = report.violations.count() > 0;
            if json {
                output::print_json(&report, violated || !report.errors.is_empty())?;
            } else {
                output::print_lint(&report);
            }
            if !report.errors.is_empty() {
                return Err(report.errors.join("; "));
            }
            violated
        }
        GraphCommand::Hubs { top } => {
            let report = output::HubsReport {
                hubs: g.hubs(top, 1),
            };
            // An observation: a hub is true of a vault in good standing.
            let violated = false;
            if json {
                output::print_json(&report, violated)?;
            } else {
                output::print_hubs(&report);
            }
            violated
        }
        GraphCommand::Orphans => {
            let orphans = g.orphans(&rc.graph.metrics.orphan_exclude);
            let count = orphans.len();
            let report = output::OrphansReport { orphans, count };
            // An observation: a concept nothing cites yet is not a false claim.
            let violated = false;
            if json {
                output::print_json(&report, violated)?;
            } else {
                output::print_orphans(&report);
            }
            violated
        }
        GraphCommand::Broken => {
            let broken = graph::broken_links(&views.link_sources, &views.existence, &rc.vault_dirs);
            let count = broken.len();
            let report = output::BrokenReport { broken, count };
            let violated = report.count > 0;
            if json {
                output::print_json(&report, violated)?;
            } else {
                output::print_broken(&report);
            }
            violated
        }
        GraphCommand::Cluster { label, min_size } => {
            if let Some(size) = min_size {
                rc.graph.cluster.min_community_size = size;
            }
            let mut result = cluster::detect_communities(&g, &rc.graph);
            if label {
                cluster::label_communities(&g, &mut result.communities);
            }
            // An observation: communities describe a vault, they do not indict it.
            let violated = false;
            if json {
                output::print_json(&result, violated)?;
            } else {
                output::print_cluster(&result);
            }
            violated
        }
        GraphCommand::Export { with_clusters } => {
            let cluster_result = if with_clusters {
                Some(cluster::detect_communities(&g, &rc.graph))
            } else {
                None
            };
            let graph_export = export::export(&g, cluster_result.as_ref());
            // A dump of the graph, not a verdict on it.
            let violated = false;
            if json {
                output::print_json(&graph_export, violated)?;
            } else {
                output::print_export(&graph_export);
            }
            violated
        }
        GraphCommand::Normalize { fix } => {
            // Rename candidates come from the analysis scope: only the wiki's own pages
            // are addressed by slug. A daily or synthesis page's filename is a DATE
            // (`2026-W30`), which slugifying would lowercase into a path the pipeline
            // does not write.
            let renames = normalize::scan(&views.pages);
            let has = !renames.is_empty();
            let applied = if fix && has {
                Some(
                    normalize::apply_in_session(
                        &renames,
                        &views.scanned,
                        mutation
                            .as_ref()
                            .expect("mutation command holds the vault lock"),
                    )
                    .map_err(|e| format!("{e}"))?,
                )
            } else {
                None
            };
            let report = output::NormalizeReport {
                renames: rename_suggestions(&renames),
                applied,
            };
            let violated = has && applied.is_none();
            if json {
                output::print_json(&report, violated)?;
            } else {
                output::print_normalize(&report);
            }
            violated
        }
        GraphCommand::SuggestLinks {
            min_community_size,
            limit,
            offset,
            revision,
        } => {
            if let Some(size) = min_community_size {
                rc.graph.cluster.min_community_size = size;
            }
            let clusters = cluster::detect_communities(&g, &rc.graph);
            let result = cluster::suggest_links(
                &g,
                &clusters,
                rc.graph.cluster.suggest_min_shared_neighbors,
            );
            let serialized = serde_json::to_string(&result).map_err(|error| error.to_string())?;
            let current = lk_core::concept::file_revision(&serialized);
            if revision.is_some_and(|expected| expected != current) {
                return Err("link candidates changed; restart candidate navigation".into());
            }
            let total = result.pairs.len();
            let pairs: Vec<_> = result.pairs.into_iter().skip(offset).take(limit).collect();
            let end = offset.saturating_add(pairs.len());
            let report = output::SuggestLinksReport {
                pairs,
                revision: current,
                total,
                offset,
                next_offset: (end < total).then_some(end),
            };
            // An observation: a missing link is a suggestion, never a false claim.
            let violated = false;
            if json {
                output::print_json(&report, violated)?;
            } else {
                output::print_suggest_links(&report);
            }
            violated
        }
        GraphCommand::BacklinksSync { .. } => {
            unreachable!("backlink reconciliation precedes topology construction")
        }
        GraphCommand::Merge {
            ref from,
            ref into,
            ref from_revision,
            ref into_revision,
            dry_run,
            force,
        } => {
            let request = merge::MergeRequest {
                from,
                into,
                revisions: from_revision
                    .as_deref()
                    .zip(into_revision.as_deref())
                    .map(|(from, into)| merge::MergeRevisions { from, into }),
                force,
            };
            let result = if let Some(session) = mutation.as_ref() {
                let workflow_id = match std::env::var("LORE_WORKFLOW_ID") {
                    Ok(value) => Some(lk_core::execution::WorkflowId::try_from(value)?),
                    Err(std::env::VarError::NotPresent) => None,
                    Err(std::env::VarError::NotUnicode(_)) => {
                        return Err("LORE_WORKFLOW_ID must be UTF-8".into());
                    }
                };
                merge::merge_in_session(
                    &views.scanned,
                    session,
                    &rc.vault_dirs.wiki,
                    &request,
                    workflow_id.as_ref(),
                )
            } else {
                merge::merge_concepts(
                    &views.scanned,
                    &rc.root,
                    &rc.vault_dirs.wiki,
                    &request,
                    dry_run,
                )
            }
            .map_err(|e| e.to_string())?;
            // A successful merge leaves nothing contradicted.
            let violated = false;
            if json {
                output::print_json(&result, violated)?;
            } else {
                output::print_merge(&result);
            }
            violated
        }
    };

    Ok(violated)
}

/// A rename candidate as the report carries it: the slug a file has and the one its own name
/// normalizes to. `lint` and `normalize` present the same finding, so both read it from here.
fn rename_suggestions(renames: &[normalize::Rename]) -> Vec<output::RenameSuggestion> {
    renames
        .iter()
        .map(|r| output::RenameSuggestion {
            from: r.old_slug.clone(),
            to: r.new_slug.clone(),
        })
        .collect()
}

fn synchronize_backlinks(
    rc: &ResolvedConfig,
    pages: &[scan::ScannedPage],
    dry_run: bool,
    session: Option<&lk_vault::MutationSession>,
    read: &lk_vault::ReadControl,
) -> miette::Result<output::BacklinksSyncReport> {
    let policy = match rc.llm.provider {
        lk_core::config::LlmProvider::Queue => backlinks::SynthesisPolicy::Record,
        lk_core::config::LlmProvider::Noop => backlinks::SynthesisPolicy::Skip,
    };
    if dry_run {
        let (_, mut sync) =
            backlinks::plan_concept_backlinks(pages, &rc.root, &rc.vault_dirs, policy, read)
                .map_err(super::typed_error)?;
        sync.dry_run = true;
        return Ok(output::BacklinksSyncReport {
            changed: sync.updated.len(),
            sync,
            queued: 0,
        });
    }
    let _claim = if policy == backlinks::SynthesisPolicy::Record {
        super::queue::claim_writer(&rc.root.join(".lorekeeper/queue"), false)?
    } else {
        None
    };
    let (plan, report) = plan_backlinks_publication(rc, pages, policy, read)?;
    if report.changed > 0 || report.queued > 0 {
        read.check().map_err(super::typed_error)?;
        session
            .ok_or_else(|| {
                miette::miette!("backlinks publication requires a vault mutation session")
            })?
            .apply(plan)
            .map_err(super::typed_error)?;
    }
    Ok(report)
}

fn plan_backlinks_publication(
    rc: &ResolvedConfig,
    pages: &[scan::ScannedPage],
    policy: backlinks::SynthesisPolicy,
    read: &lk_vault::ReadControl,
) -> miette::Result<(lk_vault::MutationPlan, output::BacklinksSyncReport)> {
    let (mut plan, sync) =
        backlinks::plan_concept_backlinks_for_work(pages, &rc.root, &rc.vault_dirs, policy, read)
            .map_err(super::typed_error)?;
    // A task already waiting for the SAME INPUT is the same task. This sweep runs on every
    // pipeline pass and by hand, and re-queueing what a drain has not reached yet accumulates
    // identical jobs that all classify `current` — so `queue prune` keeps them and the drain
    // does the work again for each. The shared queue admission also reuses exact pending requests.
    //
    // Keyed on the input AND on the task still being alive — both, because a task can stop
    // being answerable in two independent ways. Its input can move on (an ordinary page
    // deletion changes a citation set), and it can lose its anchor while the input holds
    // still (`vault.locale` renames every heading, which the digest deliberately ignores).
    // Either way `queue count` counts only work, so the drain that would archive the file is
    // skipped, and a suppression that trusted the file's mere presence would pin the page
    // forever with a recorded input nothing can answer — the finding-that-never-clears
    // `SynthesisPolicy` exists to prevent, reached through a third door. So the aliveness
    // question is asked of `queue status`'s own classifier rather than of the bytes on disk.
    let owed_targets = sync
        .resynthesize
        .iter()
        .map(|entry| entry.path.to_string_lossy().into_owned())
        .collect();
    let pending = super::queue::pending_work_inputs(
        &rc.root,
        lk_queue::TargetKind::ConceptSynthesis,
        &owed_targets,
        read,
    );
    let owed: Vec<&backlinks::ConceptResynthesis> = sync
        .resynthesize
        .iter()
        .filter(|entry| {
            !pending.contains(&(
                entry.path.to_string_lossy().into_owned(),
                lk_core::concept::citation_digest(&entry.citations),
            ))
        })
        .collect();
    let queue = rc.root.join(".lorekeeper/queue");
    let client = lk_queue::QueueLlmClient::new(queue.clone());
    let mut tasks = Vec::new();
    for entry in owed {
        let task = client.build_task(
            "syn",
            lk_queue::TaskKind::SynthesizeConcept,
            lk_queue::ConceptSynthesisRequest {
                citations: entry.citations.clone(),
                locale: rc.locale,
                related_anchor: entry.related_anchor.clone(),
                target: lk_queue::TaskTarget {
                    vault_path: entry.path.to_string_lossy().into_owned(),
                    kind: lk_queue::TargetKind::ConceptSynthesis,
                    anchor: entry.anchor.clone(),
                },
            },
        );
        task.validate_retained_input()
            .map_err(miette::Report::msg)?;
        tasks.push(task);
    }
    let tasks = if tasks.is_empty() {
        tasks
    } else {
        lk_queue::new_requests(&queue, &tasks).map_err(miette::Report::msg)?
    };
    if !tasks.is_empty() {
        plan.create(
            PathBuf::from(".lorekeeper/queue").join(format!("{}.backlinks.jsonl", client.run_id())),
            lk_queue::serialize_tasks(&tasks).map_err(miette::Report::msg)?,
        );
    }
    Ok((
        plan,
        output::BacklinksSyncReport {
            changed: sync.updated.len(),
            sync,
            queued: tasks.len(),
        },
    ))
}

fn resolve_config_full(
    opts: &GlobalOptions,
    root_override: Option<PathBuf>,
) -> Result<(ResolvedConfig, super::ConfigurationPin), String> {
    let super::RootConfig { root, config, pin } =
        super::resolve_root_config(opts, root_override).map_err(|e| format!("{e}"))?;
    Ok((ResolvedConfig::from_config(root, config.as_ref()), pin))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "wiki/concepts/retry.md";

    fn fixture() -> (tempfile::TempDir, ResolvedConfig) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        std::fs::create_dir_all(root.path().join("wiki/documents")).unwrap();
        std::fs::write(root.path().join(TARGET), "---\ntype: concept\ntitle: Retry\nsource_count: 0\nllm_inputs:\n  synthesis: old\n  synthesis_done: old\n---\n## Synthesis\nPrior scoped answer.\n\n## Related\n\n## Sources\n").unwrap();
        std::fs::write(
            root.path().join("wiki/documents/source.md"),
            "---\ntype: document\n---\nRetry three times. [Retry](../concepts/retry.md)\n",
        )
        .unwrap();
        let config = ResolvedConfig {
            root: root.path().into(),
            graph: Default::default(),
            locale: Locale::En,
            vault_dirs: Default::default(),
            concept_categories: vec![],
            llm: Default::default(),
        };
        (root, config)
    }

    fn pages(config: &ResolvedConfig) -> Vec<scan::ScannedPage> {
        scan::scan_vault(&config.root, false).unwrap()
    }

    #[cfg(unix)]
    const FINDING: &str = "wiki/explorations/scope.md";

    #[cfg(unix)]
    fn write_review(root: &Path, path: &str, status: &str) {
        let source = "wiki/documents/source.md";
        let raw = std::fs::read_to_string(root.join(source)).unwrap();
        let revision = lk_core::concept::source_revision(&lk_vault::parse_page(&raw).unwrap());
        let resolution = (status == "resolved").then_some("The finding was addressed.");
        let review = serde_json::json!({"status":status,"kind":"conflict","subjects":[TARGET],
            "evidence":[{"path":source,"revision":revision}],"resolution":resolution});
        std::fs::create_dir_all(root.join("wiki/explorations")).unwrap();
        std::fs::write(
            root.join(path),
            format!("---\ntype: exploration\ntitle: Scope\nreview: {review}\n---\nThe synthesis misstates its source.\n"),
        ).unwrap();
    }

    #[cfg(unix)]
    fn write_audit_receipts(root: &Path, entries: serde_json::Value) {
        std::fs::create_dir_all(root.join(".lorekeeper")).unwrap();
        std::fs::write(
            root.join(".lorekeeper/knowledge-audit.json"),
            serde_json::json!({"entries":entries,"pending":[],"next_class":"changed"}).to_string(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn follow_up(file_revision: &str, review: &str) -> serde_json::Value {
        serde_json::json!({"path":TARGET,"file_revision":file_revision,
            "input_revision":"0".repeat(64),"disposition":"follow-up",
            "reason":"The synthesis misstates its source.","reviews":[review]})
    }

    #[cfg(unix)]
    fn sweep(config: &ResolvedConfig) -> ReviewCallouts {
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        review_callouts(
            config,
            &session,
            &lk_vault::ReadControl::default(),
            &mut scan::GraphScan::default(),
        )
        .unwrap()
    }

    /// A synthesis without a publication record is redone for a finding its audit recorded
    /// against the page exactly as it is, and for nothing else.
    #[cfg(unix)]
    #[test]
    fn an_unrecorded_synthesis_is_redone_for_the_follow_up_recorded_against_it() {
        let (root, mut config) = fixture();
        config.llm.provider = lk_core::config::LlmProvider::Queue;
        let root = root.path();
        write_review(root, FINDING, "open");
        let alias = "wiki/explorations/scope-alias.md";
        std::os::unix::fs::symlink("scope.md", root.join(alias)).unwrap();
        let record = |revision: &str| {
            write_audit_receipts(
                root,
                serde_json::json!({(TARGET):follow_up(revision, alias)}),
            );
        };

        assert!(
            sweep(&config).requested.is_empty(),
            "an open review alone never rewrites a synthesis without a record"
        );
        record(&"0".repeat(64));
        assert!(
            sweep(&config).requested.is_empty(),
            "a finding against another revision judged another synthesis"
        );
        let raw = std::fs::read_to_string(root.join(TARGET)).unwrap();
        record(&lk_core::concept::file_revision(&raw));
        write_review(root, FINDING, "resolved");
        write_review(root, "wiki/explorations/other.md", "open");
        assert!(
            sweep(&config).requested.is_empty(),
            "the only open review is outside the follow-up's recorded scope"
        );
        write_review(root, FINDING, "open");
        let source = root.join("wiki/documents/source.md");
        let before = std::fs::read_to_string(&source).unwrap();
        std::fs::write(&source, format!("{before}The retry limit changed.\n")).unwrap();
        assert!(
            sweep(&config).requested.is_empty(),
            "an open review with stale evidence cannot trigger a resynthesis"
        );
        write_review(root, FINDING, "open");
        assert_eq!(sweep(&config).requested, [PathBuf::from(TARGET)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_correction_its_audit_found_missing_is_owed_again() {
        let (root, mut config) = fixture();
        config.llm.provider = lk_core::config::LlmProvider::Queue;
        let root = root.path();
        write_review(root, FINDING, "open");
        let review = std::fs::read_to_string(root.join(FINDING)).unwrap();
        let revision = lk_core::concept::source_revision(&lk_vault::parse_page(&review).unwrap());
        let original = std::fs::read_to_string(root.join(TARGET)).unwrap();
        let requested = |referenced: bool, left_open: bool| {
            let record = serde_json::json!({(FINDING):
                {"kind":"conflict","revision":revision,"referenced":referenced}});
            let raw = original.replace(
                "llm_inputs:\n",
                &format!(
                    "llm_inputs:\n  synthesis_reviews: {}\n",
                    lk_core::concept::yaml_scalar(&record.to_string())
                ),
            );
            std::fs::write(root.join(TARGET), &raw).unwrap();
            let mut receipt = follow_up(&lk_core::concept::file_revision(&raw), FINDING);
            if left_open {
                receipt["review_refs"] = serde_json::json!([FINDING]);
            }
            write_audit_receipts(root, serde_json::json!({(TARGET):receipt}));
            sweep(&config).requested
        };
        assert!(
            requested(true, true).is_empty(),
            "the page already says the question is open"
        );
        assert!(requested(false, false).is_empty());
        assert_eq!(requested(false, true), [PathBuf::from(TARGET)]);
    }

    #[cfg(unix)]
    #[test]
    fn damaged_audit_receipts_hold_only_the_concepts_that_cannot_read_their_records() {
        let (root, mut config) = fixture();
        config.llm.provider = lk_core::config::LlmProvider::Queue;
        let root = root.path();
        let damaged = "wiki/concepts/damaged.md";
        let raw = std::fs::read_to_string(root.join(TARGET)).unwrap();
        std::fs::write(root.join(damaged), &raw).unwrap();
        write_review(root, FINDING, "open");
        write_audit_receipts(
            root,
            serde_json::json!({
                (TARGET):follow_up(&lk_core::concept::file_revision(&raw), FINDING),
                (damaged):{"path":damaged,"disposition":null}
            }),
        );

        let callouts = sweep(&config);
        assert_eq!(callouts.held, [PathBuf::from(damaged)]);
        assert_eq!(callouts.requested, [PathBuf::from(TARGET)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_recorded_review_owes_a_resynthesis_once_per_owner_and_prose_owes_none() {
        let (root, mut config) = fixture();
        config.llm.provider = lk_core::config::LlmProvider::Queue;
        let root = root.path();
        std::fs::create_dir_all(root.join("wiki/explorations")).unwrap();
        std::fs::write(
            root.join("wiki/explorations/gap.md"),
            format!("---\ntype: exploration\ntitle: Gap\nreview:\n  status: resolved\n  kind: evidence-gap\n  subjects: [{TARGET}]\n  evidence: []\n  resolution: Supported.\n---\nResolved.\n"),
        )
        .unwrap();
        let callout = "> [!gap] These defining claims await supporting evidence.\n> - A retry is bounded.\n>\n> Evidence gap review: [Gap](../explorations/gap.md)\n";
        let write = |record: &str| {
            std::fs::write(
                root.join(TARGET),
                format!("---\ntype: concept\ntitle: Retry\n{record}---\n## Synthesis\nAnswer.\n\n{callout}\n## Related\n\n## Sources\n"),
            )
            .unwrap()
        };
        let sweep = || {
            let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
            review_callouts(
                &config,
                &session,
                &lk_vault::ReadControl::default(),
                &mut scan::GraphScan::default(),
            )
            .unwrap()
        };

        write("");
        let unrecorded = sweep();
        assert!(unrecorded.requested.is_empty(), "{unrecorded:?}");
        assert_eq!(
            unrecorded.unrecorded,
            [PathBuf::from(TARGET)],
            "a callout without a record is reported, never rewritten"
        );

        let record = |record: &str| {
            format!(
                "llm_inputs:\n  synthesis_reviews: {}\n",
                serde_json::to_string(record).unwrap()
            )
        };
        write(&record(r#"{"wiki/explorations/gap.md":"#));
        let invalid = sweep();
        assert!(invalid.requested.is_empty(), "{invalid:?}");
        assert_eq!(
            invalid.invalid,
            [PathBuf::from(TARGET)],
            "an unreadable record is reported and its synthesis kept"
        );

        write(&record(
            r#"{"wiki/explorations/gap.md":{"kind":"evidence-gap","revision":"changed"}}"#,
        ));
        let damaged = sweep();
        assert!(damaged.requested.is_empty(), "{damaged:?}");
        assert_eq!(
            damaged.invalid,
            [PathBuf::from(TARGET)],
            "a readable record whose revision no capture writes is reported, never owed"
        );

        write(&record("{}"));
        let current = sweep();
        assert!(
            current.requested.is_empty() && current.invalid.is_empty(),
            "a record of no reviews is current while none is open: {current:?}"
        );

        std::os::unix::fs::symlink("retry.md", root.join("wiki/concepts/alias.md")).unwrap();
        std::fs::write(
            root.join("wiki/explorations/scope.md"),
            "---\ntype: exploration\ntitle: Scope\nreview:\n  status: open\n  kind: conflict\n  subjects: [wiki/concepts/alias.md]\n  evidence: []\n  resolution: null\n---\nThe sources disagree on scope.\n",
        )
        .unwrap();
        assert_eq!(
            sweep().requested,
            [PathBuf::from(TARGET)],
            "a review opened after publication owes the owner one request, never its alias"
        );

        std::fs::remove_file(root.join("wiki/documents/source.md")).unwrap();
        let uncited = sweep();
        assert!(uncited.requested.is_empty());
        assert_eq!(
            uncited.unresynthesizable,
            [PathBuf::from(TARGET)],
            "a concept without citations is reported, not fatal"
        );
    }

    #[cfg(unix)]
    #[test]
    fn graph_publication_uses_the_claimed_root_after_its_alias_changes() {
        use std::os::unix::fs::symlink;

        let (first, mut config) = fixture();
        let (second, _) = fixture();
        let target_before = std::fs::read(second.path().join(TARGET)).unwrap();
        std::fs::write(
            first.path().join("wiki/documents/extra.md"),
            "---\ntype: document\n---\nExtra [Retry](../concepts/retry.md).\n",
        )
        .unwrap();
        let aliases = tempfile::tempdir().unwrap();
        let alias = aliases.path().join("selected");
        symlink(first.path(), &alias).unwrap();
        config.root = alias.clone();
        config.llm.provider = lk_core::config::LlmProvider::Noop;
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        std::fs::remove_file(&alias).unwrap();
        symlink(second.path(), &alias).unwrap();

        assert!(
            !run_resolved(
                config,
                GraphCommand::BacklinksSync {
                    dry_run: false,
                    wait_for_vault: false,
                },
                true,
                Some(session),
            )
            .unwrap()
        );
        let updated = std::fs::read_to_string(first.path().join(TARGET)).unwrap();
        assert!(updated.contains("source_count: 2"), "{updated}");
        assert_eq!(
            std::fs::read(second.path().join(TARGET)).unwrap(),
            target_before
        );
        assert!(!second.path().join(".lorekeeper").exists());
    }

    #[test]
    fn backlinks_queue_contention_preserves_pages_and_preview_is_read_only() {
        let (_root, config) = fixture();
        let before = std::fs::read_to_string(config.root.join(TARGET)).unwrap();
        let preview = synchronize_backlinks(
            &config,
            &pages(&config),
            true,
            None,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(preview.changed, 1);
        assert_eq!(preview.queued, 0);
        assert!(!config.root.join(".lorekeeper").exists());
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        let _claim =
            super::super::queue::claim_writer(&config.root.join(".lorekeeper/queue"), false)
                .unwrap();
        assert!(
            synchronize_backlinks(
                &config,
                &pages(&config),
                false,
                Some(&session),
                &lk_vault::ReadControl::default(),
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(config.root.join(TARGET)).unwrap(),
            before
        );
        let preview = synchronize_backlinks(
            &config,
            &pages(&config),
            true,
            None,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(preview.sync.dry_run);
        assert!(
            !config
                .root
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn backlinks_queue_path_conflict_refuses_all_page_changes() {
        let (_root, config) = fixture();
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        let _claim =
            super::super::queue::claim_writer(&config.root.join(".lorekeeper/queue"), false)
                .unwrap();
        let before = std::fs::read_to_string(config.root.join(TARGET)).unwrap();
        let (plan, report) = plan_backlinks_publication(
            &config,
            &pages(&config),
            backlinks::SynthesisPolicy::Record,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(report.queued, 1);
        let serialized = serde_json::to_value(&plan).unwrap();
        let queue_path = serialized["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| {
                step["kind"] == "create"
                    && step["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with(".jsonl"))
            })
            .unwrap()["path"]
            .as_str()
            .unwrap();
        std::fs::write(config.root.join(queue_path), "occupied queue entry").unwrap();
        assert!(session.apply(plan).is_err());
        assert_eq!(
            std::fs::read_to_string(config.root.join(TARGET)).unwrap(),
            before
        );
        assert_eq!(
            std::fs::read_to_string(config.root.join(queue_path)).unwrap(),
            "occupied queue entry"
        );
        assert!(
            !config
                .root
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn backlinks_page_and_request_recover_together_and_reuse_pending_work() {
        let (_root, config) = fixture();
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        let claim =
            super::super::queue::claim_writer(&config.root.join(".lorekeeper/queue"), false)
                .unwrap();
        let (plan, report) = plan_backlinks_publication(
            &config,
            &pages(&config),
            backlinks::SynthesisPolicy::Record,
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(report.changed, 1);
        assert_eq!(report.queued, 1);
        let serialized = serde_json::to_value(plan).unwrap();
        let target_after = serialized["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["path"] == TARGET)
            .unwrap()["after"]
            .as_str()
            .unwrap();
        std::fs::write(config.root.join(TARGET), target_after).unwrap();
        let journal = serde_json::json!({"version":1,"plan":serialized});
        std::fs::write(
            config.root.join(".lorekeeper/mutation/pending.json"),
            journal.to_string(),
        )
        .unwrap();
        drop(claim);
        drop(session);
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        let hash = lk_core::concept::citation_digest(&report.sync.resynthesize[0].citations);
        let task = super::super::queue::current_synthesis_request(&config.root, TARGET, &hash)
            .unwrap()
            .unwrap();
        task.validate_retained_input().unwrap();
        assert_eq!(
            task.input["citations"],
            serde_json::to_value(&report.sync.resynthesize[0].citations).unwrap()
        );
        let repeated = synchronize_backlinks(
            &config,
            &pages(&config),
            false,
            Some(&session),
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(repeated.changed, 0);
        assert_eq!(repeated.queued, 0);
        let same = super::super::queue::current_synthesis_request(&config.root, TARGET, &hash)
            .unwrap()
            .unwrap();
        assert_eq!(task.task_id, same.task_id);
        assert!(
            !config
                .root
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn backlinks_noop_provider_does_not_require_the_queue_claim() {
        let (_root, mut config) = fixture();
        config.llm.provider = lk_core::config::LlmProvider::Noop;
        let session = lk_vault::MutationSession::acquire(&config.root).unwrap();
        let _claim =
            super::super::queue::claim_writer(&config.root.join(".lorekeeper/queue"), false)
                .unwrap();
        let result = synchronize_backlinks(
            &config,
            &pages(&config),
            false,
            Some(&session),
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(result.changed, 1);
        assert_eq!(result.queued, 0);
        let concept = std::fs::read_to_string(config.root.join(TARGET)).unwrap();
        assert!(concept.contains("source_count: 1"));
        assert!(concept.contains("synthesis: old"));
    }
}
