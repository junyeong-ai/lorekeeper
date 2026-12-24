#![cfg_attr(not(test), warn(clippy::disallowed_methods))]
mod classify;
mod concept_draft;
mod context;
mod dedup;
mod document_identity;
mod document_recipe;
mod event_log;
mod llm_cache;
mod normalize;
pub mod render;
mod synthesis;
mod work_log;

pub use concept_draft::RefusedAlias;
pub use context::PipelineContext;
pub use document_identity::{DocumentIdentity, DocumentOwnership};
pub use document_recipe::{DocumentProcessingRecipe, DocumentRenderRecipe};
pub use normalize::normalize_events;
pub use render::RenderResult;
pub use synthesis::{
    Synthesizer, completed_input, iso_week_range, month_range, owned_section, quarter_range,
};
pub use work_log::{WorkLogInputs, empty_work_log_input, work_log_inputs, work_log_scope};

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use lk_queue::TaskRequest;
use thiserror::Error;

use lk_core::concept::ExtractedConcept;
use lk_core::config::{ObservationUnit, SourceConfig};
use lk_core::event::{Event, RawItem};
use lk_vault::{FsVault, VaultStore};

use concept_draft::{ConceptDrafts, Grounding};

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error(transparent)]
    Input(#[from] lk_core::input::InputError),
    #[error("relocated manual Markdown exceeds the {max_bytes}-byte projection limit")]
    ProjectionLimit { max_bytes: usize },
    #[error("event-log: {0}")]
    EventLog(String),
    #[error("render: {0}")]
    Render(String),
    #[error("rejected semantic result: {0}")]
    RejectedResult(String),
    #[error(transparent)]
    Vault(#[from] lk_vault::VaultError),
    #[error(transparent)]
    Queue(#[from] lk_queue::QueueError),
}

pub struct IngestResult {
    pub source_id: String,
    /// What this source OBSERVED about the user's unfinished work.
    ///
    /// Carried out of the pipeline rather than acted on inside it: an observation may propose
    /// a task and never creates one, so the plane that owns intent decides what to do with it.
    /// Collected from the RAW items, before normalization drops what the vault has no page for
    /// — an open issue is a fact about now, not an event on a date.
    pub work: lk_core::event::WorkObserved,
    /// What a SCHEDULED source observed, for the agenda to report beside the day's tasks.
    ///
    /// Taken from the raw items for the same reason `open_work` is: it is a fact about the
    /// FETCH, not about the dates this run happened to render. Read off the rendered events
    /// instead, `lore ingest --date <past>` — a repair of one day — narrowed them to that date
    /// and the whole-snapshot write then blanked every other day the calendar holds.
    pub appointments: Vec<(jiff::Timestamp, String)>,
    pub events: Vec<Event>,
    pub concepts: Vec<ExtractedConcept>,
    pub daily_pages: Vec<RenderResult>,
    pub document_pages: Vec<RenderResult>,
    pub document_recipes: BTreeMap<String, DocumentRenderRecipe>,
}

impl IngestResult {
    pub fn is_empty(&self) -> bool {
        self.daily_pages.is_empty() && self.document_pages.is_empty()
    }

    /// Every section this run's writes replace with an empty one, as `{page}: {heading}`.
    ///
    /// Read off the pages themselves, so a loss cannot be reported for a page that is not
    /// written. The pipeline's own flow re-enqueues each one and a drain fills it again, so
    /// this is routine; it is reported because the same state describes a section somebody
    /// answered WITHOUT recording it — a body written by hand, or by a drain that never
    /// stamped — and rewriting the page is not reversible. A caller that prints nothing here
    /// leaves that loss to be discovered later, which is what made `lore doctor`'s own
    /// remediation destructive.
    pub fn discarded(&self) -> impl Iterator<Item = String> + '_ {
        self.daily_pages
            .iter()
            .chain(&self.document_pages)
            .flat_map(|page| {
                page.discarded
                    .iter()
                    .map(move |heading| format!("{}: {heading}", page.path))
            })
    }
}

pub struct IngestOptions {
    /// Anchor the fetch window and the kept-date filter to a specific day instead of
    /// today, for `lore ingest --date <past>` backfill / repair.
    pub target_date: Option<jiff::civil::Date>,
    /// Wall-clock today in the vault timezone — the realized/forecast boundary, independent
    /// of `target_date`. An event dated after `today` is a FORECAST (a calendar look-ahead
    /// event that hasn't happened): the vault never materializes a page for it (`Pipeline::plan`
    /// skips the date entirely), so a forecast becomes knowledge only once its date arrives.
    /// The work-log gate (`render_work_log`) and the synthesis read cap
    /// (`Synthesizer::read_date_range`) enforce the same boundary on the event- and
    /// read-driven paths as defense in depth.
    pub today: jiff::civil::Date,
    /// Preview only: plan normally (reading the event log to reflect what WOULD be
    /// written) but never mutate it, so a dry-run leaves the vault untouched.
    pub dry_run: bool,
}

pub struct Pipeline {
    vault_root: std::path::PathBuf,
    ctx: Arc<PipelineContext>,
    reader: Arc<dyn VaultStore>,
    /// Durable per-date record of observed events. A daily page is a projection of it,
    /// so a streaming source (RSS) never loses an item that has scrolled out of its feed.
    event_log: event_log::EventLog,
    /// Concept accumulation spans the WHOLE run, not a single `plan` call: a concept
    /// page is a cross-source aggregate, so two sources mentioning the same slug merge
    /// into one page, rendered once via `render_concept_pages` after all sources are
    /// planned. Exclusive `&mut self` access keeps this run-level state coherent.
    concept_drafts: ConceptDrafts,
    /// Document slugs claimed so far THIS run, across every source. Document pages share one
    /// flat `<wiki>/documents/` namespace (unlike daily pages, which are keyed by
    /// source+date), so two manual sources with a same-titled file would otherwise both
    /// claim the bare slug — and since pages are written after all sources are planned,
    /// neither sees the other's page on disk. Run-level reservation makes the later one
    /// disambiguate by its own identity instead of silently overwriting the earlier page.
    document_slugs: std::collections::HashSet<String>,
    document_addresses: Option<DocumentOwnership>,
    input_budgets: PlanningInputBudgets,
}

#[derive(Clone)]
struct PlanningInputBudgets {
    events: lk_core::input::InputBudget,
    projections: lk_core::input::InputBudget,
    rss_original_bytes: usize,
}

const MAX_RUN_RSS_CAPTURE_BYTES: usize = 256 * 1024 * 1024;

impl PlanningInputBudgets {
    fn admit_events(&mut self, events: &[Event], source_limit: usize) -> Result<(), PipelineError> {
        let mut source = lk_core::input::InputBudget::new(source_limit);
        source.admit_all(events)?;
        self.events.admit_all(events)?;
        Ok(())
    }

    fn admit_rss_originals(&mut self, bytes: usize) -> Result<(), PipelineError> {
        let total = self.rss_original_bytes.checked_add(bytes);
        let Some(total) = total.filter(|total| *total <= MAX_RUN_RSS_CAPTURE_BYTES) else {
            return Err(PipelineError::Render(
                "RSS originals exceed ingest-wide 256 MiB limit; split the ingest".into(),
            ));
        };
        self.rss_original_bytes = total;
        Ok(())
    }
}

/// Document addresses reserve room for their disambiguation suffix and extension.
const ADDRESS_BUDGET: usize = 212;

/// Cut a slug to [`ADDRESS_BUDGET`] on a character boundary, leaving no trailing separator.
fn bounded_address(slug: &str) -> String {
    if slug.len() <= ADDRESS_BUDGET {
        return slug.to_string();
    }
    let cut = (0..=ADDRESS_BUDGET)
        .rev()
        .find(|n| slug.is_char_boundary(*n))
        .unwrap_or(0);
    slug[..cut].trim_end_matches('-').to_string()
}

impl Pipeline {
    pub fn new(vault_root: &Path, ctx: Arc<PipelineContext>) -> Self {
        let input_budgets = PlanningInputBudgets {
            events: lk_core::input::InputBudget::new(ctx.input_limits.max_run_bytes.get()),
            projections: lk_core::input::InputBudget::new(ctx.input_limits.max_run_bytes.get()),
            rss_original_bytes: 0,
        };
        Self {
            vault_root: vault_root.to_owned(),
            ctx,
            reader: Arc::new(FsVault::new(vault_root)),
            event_log: event_log::EventLog::new(vault_root),
            concept_drafts: ConceptDrafts::new(),
            document_slugs: std::collections::HashSet::new(),
            document_addresses: None,
            input_budgets,
        }
    }

    /// Build a source's daily (or document) pages and accumulate its concepts.
    ///
    /// A daily page is re-rendered IN FULL each run, so a re-run reproduces it
    /// byte-identically. A complete-refetch source renders from the fetch; a STREAMING
    /// source (RSS) renders from the union of the fetch and its per-date event log, so a
    /// scrolled-out item is never lost and a deleted page self-heals from the log. The log
    /// is the source of truth, never a suppression cache — it only ever adds to what a page
    /// can show.
    ///
    /// `plan` takes `&mut self`: one `Pipeline` drives one ingest run with exclusive
    /// access. The caller plans every source, then writes all pages — distinct phases
    /// over the whole source list — while concept drafts accumulate run-wide across the
    /// `plan` calls and render once in `render_concept_pages`.
    pub async fn plan(
        &mut self,
        source_id: &str,
        config: &SourceConfig,
        items: Vec<RawItem>,
        options: &IngestOptions,
    ) -> Result<IngestResult, PipelineError> {
        let mut source_inputs =
            lk_core::input::InputBudget::new(self.ctx.input_limits.max_source_bytes.get());
        source_inputs.admit_all(&items)?;
        // Taken before the plan runs, because normalization is where a `RawItem` becomes
        // something the vault will render and a proposal is not a page — and taken on every
        // exit, because a source can declare open work in a run that renders nothing: an issue
        // still assigned and unfinished is a fact about now, not an event on a date.
        let work = lk_core::event::WorkObserved::from_items(&items);
        let appointments: Vec<_> = if config.source_type.descriptor().scheduled {
            items
                .iter()
                .map(|item| (item.timestamp, item.title.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let mut input_budgets = self.input_budgets.clone();
        let result = self
            .plan_pages(source_id, config, items, options, &mut input_budgets)
            .await;
        if result.is_err() {
            self.concept_drafts.discard_staging();
        }
        let mut result = result?;
        self.input_budgets = input_budgets;
        result.work = work;
        result.appointments = appointments;
        Ok(result)
    }

    async fn plan_pages(
        &mut self,
        source_id: &str,
        config: &SourceConfig,
        items: Vec<RawItem>,
        options: &IngestOptions,
        input_budgets: &mut PlanningInputBudgets,
    ) -> Result<IngestResult, PipelineError> {
        let mut events =
            normalize::normalize_events(source_id, config.source_type, items, &self.ctx.timezone);
        if config.source_type.descriptor().unit == ObservationUnit::Document {
            events.retain(|event| event.date <= options.today);
        }
        tracing::info!(source = source_id, raw = events.len(), "normalized");

        if let Some(target) = options.target_date {
            events.retain(|e| e.date == target);
            tracing::info!(target = %target, kept = events.len(), "filtered by --date");
        }

        // Collapse repeats of the SAME item within this single fetch (same event-id —
        // exact identity, e.g. paginated history overlap).
        if config.source_type.descriptor().unit == ObservationUnit::Document {
            dedup::ensure_document_events_consistent(&events)?;
        }
        let before = events.len();
        events = dedup::deduplicate(events);
        if events.len() != before {
            tracing::info!(source = source_id, kept = events.len(), "intra-batch dedup");
        }

        // A document source writes one page per observation and keeps no per-date log: what it
        // reads is a whole document, so the day that carried it is not what makes it legible.
        if config.source_type.descriptor().unit == ObservationUnit::Document {
            if events.is_empty() {
                return Ok(empty_result(source_id));
            }
            classify::assign_labels(&mut events, &config.labels);
            classify::assign_personal(
                &mut events,
                self.ctx
                    .personal
                    .as_ref()
                    .is_some_and(|p| p.is_tracked(source_id)),
            );
            classify::classify_by_keywords(&mut events, &config.classify);
            input_budgets.admit_events(&events, self.ctx.input_limits.max_source_bytes.get())?;
            return self
                .plan_documents(source_id, config, events, input_budgets)
                .await;
        }

        // A STREAMING source (RSS) fetches a rolling, capped window that can't reproduce a
        // past day, so its daily page is a projection of the per-date event log: union this
        // fetch with the stored events (fresh wins on id) so a scrolled-out item is never
        // lost and a deleted page self-heals from the log. `--date` is folded in so a repair
        // run renders from the log even when the feed returns nothing for that day. Only
        // dates present in the fetch (or `--date`) are re-rendered — a date that lives only
        // in the log keeps its already-correct frozen page rather than being churned.
        // Complete-refetch sources reproduce their whole window on demand, so they render
        // directly from the fetch and keep no log (nothing to accumulate).
        if config.source_type.descriptor().streaming {
            events = self.accumulate_with_log(
                source_id,
                events,
                options.target_date,
                self.ctx
                    .input_limits
                    .max_source_bytes
                    .get()
                    .min(input_budgets.events.remaining()),
            )?;
        }

        if events.is_empty() {
            return Ok(empty_result(source_id));
        }

        // Canonical order BEFORE any bucketing, hashing, or rendering, so a complete-refetch
        // source whose API returns the same set in a different order still produces the same
        // page bytes and the same LLM-input hash (zero spurious re-enqueue). The streaming
        // path already arrives sorted from `merge_by_id`; sorting again here is idempotent and
        // single-sources the order for every source type through one comparator.
        events.sort_by(Event::canonical_cmp);

        // Preserve the collection contract before configuration-derived labels/ownership.
        // Capture only realized days; the payload excludes every classification field.
        let mut rss_originals = std::collections::BTreeMap::new();
        if config.source_type == lk_core::config::SourceType::Rss {
            let mut raw_days: BTreeMap<_, Vec<&Event>> = BTreeMap::new();
            for event in &events {
                raw_days.entry(event.date).or_default().push(event);
            }
            let mut bytes = 0usize;
            for (date, raw) in raw_days {
                let capture = lk_core::rss_original::RssOriginalCapture::from_events(&raw)
                    .map_err(PipelineError::Render)?;
                if date > options.today {
                    continue;
                }
                bytes += capture.payloads.iter().map(Vec::len).sum::<usize>();
                if bytes > lk_core::rss_original::MAX_RSS_CAPTURE_BYTES {
                    return Err(PipelineError::Render(
                        "RSS originals exceed 64 MiB per source; split the ingest".into(),
                    ));
                }
                rss_originals.insert(date, capture);
            }
            input_budgets.admit_rss_originals(bytes)?;
        }

        if config.source_type.descriptor().streaming && !options.dry_run {
            let mut raw_days: BTreeMap<_, Vec<&Event>> = BTreeMap::new();
            for event in &events {
                raw_days.entry(event.date).or_default().push(event);
            }
            for (date, raw) in raw_days {
                self.event_log.write(source_id, date, &raw)?;
            }
        }

        // Classification is a render-time derivation of current config — re-applied to the
        // whole set so a config change reaches preserved events too. A streaming source's
        // log stores pre-classification, pre-refine events: the source of truth, untouched
        // by the LLM, so a re-render always feeds refine raw text.
        classify::assign_labels(&mut events, &config.labels);
        classify::assign_personal(
            &mut events,
            self.ctx
                .personal
                .as_ref()
                .is_some_and(|p| p.is_tracked(source_id)),
        );
        classify::classify_by_keywords(&mut events, &config.classify);
        input_budgets.admit_events(&events, self.ctx.input_limits.max_source_bytes.get())?;

        let mut by_date: BTreeMap<jiff::civil::Date, Vec<usize>> = BTreeMap::new();
        for (i, event) in events.iter().enumerate() {
            by_date.entry(event.date).or_default().push(i);
        }

        let mut daily_pages: Vec<RenderResult> = Vec::new();
        // Concepts are staged per date and merged into the run-level accumulator only after
        // the whole source plan succeeds, so a mid-source render failure (`?`) contributes
        // nothing to the cross-source concept pages — the same commit-on-success contract the
        // queue gives buffered tasks.
        let mut staged_concepts: Vec<(ExtractedConcept, jiff::civil::Date)> = Vec::new();

        // Normalize once: blank focus = no filter, identical across every provider path.
        let focus = config.normalized_focus();

        let strings = self.ctx.locale.strings();
        let item_kind = config.source_type.descriptor().item_kind;
        let summary_heading = strings.summary;
        let events_heading = item_kind.heading(strings);
        let concepts_heading = strings.related_concepts;

        let mut projected_inputs =
            lk_core::input::InputBudget::new(self.ctx.input_limits.max_source_bytes.get());
        for (date, day_indices) in &by_date {
            // A date after today is a FORECAST (a calendar look-ahead event that hasn't
            // happened): it isn't knowledge yet, so the vault never materializes a page for
            // it. The events already served their timezone-boundary purpose during fetch;
            // skipping the date here means no page, no concepts, and therefore nothing any
            // downstream consumer (work-log, synthesis, backlinks, orphans) can leak from a
            // not-yet-real day. The normal ingest writes the page once the date becomes today.
            if *date > options.today {
                continue;
            }
            let day_events: Vec<&Event> = day_indices.iter().map(|&i| &events[i]).collect();
            let combined: String = day_events
                .iter()
                .map(|e| format!("{}\n{}", e.title, e.body))
                .collect::<Vec<_>>()
                .join("\n---\n");
            projected_inputs.admit(&combined)?;
            input_budgets.projections.admit(&combined)?;

            let daily_path =
                lk_core::vault_path::VaultPath::daily(&self.ctx.dirs, source_id, *date).to_string();

            // Read the existing page ONCE per date so all three section decisions
            // share the same view; the new render plus splice produces the final bytes.
            // `read_page` already maps NotFound to Ok(None); only real I/O or YAML
            // errors propagate. Silently degrading those to "cache miss" would let
            // a transient failure overwrite LLM-owned bodies — abort instead.
            let existing = self.reader.read_page(Path::new(&daily_path)).await?;

            let summary_req = lk_queue::SummarizeRequest {
                text: combined.clone(),
                max_sentences: 5,
                focus: focus.clone(),
                locale: self.ctx.locale,
                source_type: Some(config.source_type),
                target: lk_queue::TaskTarget {
                    vault_path: daily_path.clone(),
                    kind: lk_queue::TargetKind::DailySummary,
                    anchor: format!("## {summary_heading}"),
                },
            };
            let summary_decision = llm_cache::lookup(
                existing.as_ref(),
                summary_req.target.kind,
                |s| s.summary,
                summary_req.cache_hash(),
            );

            let refine_req = lk_queue::SummarizeRequest {
                text: combined.clone(),
                // Refine rewrites each event body in place (2–5 sentences per event,
                // per the skill); it does not emit a flat N-sentence summary. This is a
                // loose upper bound, NOT coupled to the event count — coupling it would
                // churn the cache hash every time a same-day source gains an event.
                max_sentences: 20,
                focus: focus.clone(),
                locale: self.ctx.locale,
                source_type: Some(config.source_type),
                target: lk_queue::TaskTarget {
                    vault_path: daily_path.clone(),
                    kind: lk_queue::TargetKind::DailyRefineEvents,
                    anchor: format!("## {events_heading}"),
                },
            };
            let refine_decision = llm_cache::lookup(
                existing.as_ref(),
                refine_req.target.kind,
                |s| item_kind.heading(s),
                refine_req.cache_hash(),
            );

            let summary = if summary_decision.enqueue() {
                match self.ctx.llm.summarize(summary_req).await {
                    Ok(s) => s,
                    Err(e) if e.is_fatal() => return Err(PipelineError::Queue(e)),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            source = source_id,
                            date = %date,
                            "summarize failed; continuing without summary"
                        );
                        String::new()
                    }
                }
            } else {
                tracing::debug!(source = source_id, date = %date, "summary cached; skipping enqueue");
                String::new()
            };

            if refine_decision.enqueue()
                && let Err(e) = self.ctx.llm.summarize(refine_req).await
            {
                if e.is_fatal() {
                    return Err(PipelineError::Queue(e));
                }
                tracing::warn!(error = %e, "refine-events task failed; events stay as raw");
            } else if !refine_decision.enqueue() {
                tracing::debug!(source = source_id, date = %date, "refine-events cached; skipping enqueue");
            }

            let (concepts_decision, day_concepts) = if config.concept_policy.is_enabled() {
                let concepts_req = lk_queue::ExtractConceptsRequest {
                    concept_policy: config.concept_policy,
                    rss_original: rss_originals
                        .get(date)
                        .map(|capture| capture.manifest.clone()),
                    text: combined.clone(),
                    source_id: source_id.to_string(),
                    source_type: config.source_type,
                    date: *date,
                    focus: focus.clone(),
                    locale: self.ctx.locale,
                    target: lk_queue::TaskTarget {
                        vault_path: daily_path.clone(),
                        kind: lk_queue::TargetKind::DailyConcepts,
                        anchor: format!("## {concepts_heading}"),
                    },
                    categories: self.ctx.concept_categories.clone(),
                };
                let decision = llm_cache::lookup(
                    existing.as_ref(),
                    concepts_req.target.kind,
                    |s| s.related_concepts,
                    concepts_req.cache_hash(),
                );
                let extracted = if decision.enqueue() {
                    match self.ctx.llm.extract_concepts(concepts_req).await {
                        Ok(c) => filter_valid_concepts(c, &self.ctx.concept_categories),
                        Err(e) if e.is_fatal() => return Err(PipelineError::Queue(e)),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                source = source_id,
                                date = %date,
                                "concept extraction failed; continuing without concepts"
                            );
                            vec![]
                        }
                    }
                } else {
                    tracing::debug!(source = source_id, date = %date, "concepts cached; skipping enqueue");
                    vec![]
                };
                (Some(decision), extracted)
            } else {
                (None, vec![])
            };

            // Resolve before rendering so the link carries the slug the fold will use —
            // resolution records its decision, so the fold below cannot pick another.
            // Nothing is staged here; that still happens after every page renders.
            let mut extracted = Vec::with_capacity(day_concepts.len());
            for c in &day_concepts {
                extracted.push(
                    self.concept_drafts
                        .resolve_identity(
                            &c.name,
                            self.reader.as_ref(),
                            &self.ctx.dirs,
                            config.concept_policy,
                        )
                        .await?,
                );
            }
            let retained_concepts = render::existing_concept_section(existing.as_ref())?;
            let concept_names = render::accumulate_concepts(
                // Read under ANY locale's spelling. These links only ever accumulate, and a
                // `vault.locale` switch renames the heading a page was written under — so a
                // read that searched only the current one finds nothing to carry, drops every
                // citation the page holds, and the next backlink sweep strips those concepts
                // of the evidence justifying them. Nothing records what was lost.
                retained_concepts,
                extracted,
                &daily_path,
                &self.ctx.dirs,
            );

            let labels: Vec<String> = {
                let mut set = std::collections::BTreeSet::new();
                for e in &day_events {
                    set.extend(e.labels.iter().cloned());
                }
                set.into_iter().collect()
            };

            // The `summary`/`refine_events`/`concepts` input keys are pre-stamped with the
            // current-input hash (the stale-task reference). A `*_done` completion marker is
            // valid ONLY for the input it was stamped against, so emit it only on a cache
            // hit — where `lookup` proved it equals the current hash. A miss drops it (the
            // skill re-stamps after processing), so a stale marker can never ride a
            // changed-input render forward and later false-hit on a revert to the earlier
            // input.
            let summary_done = summary_decision
                .cached
                .then_some(summary_decision.hash.as_str());
            let refine_events_done = refine_decision
                .cached
                .then_some(refine_decision.hash.as_str());
            let concepts_done = concepts_decision
                .as_ref()
                .filter(|d| d.cached)
                .map(|d| d.hash.as_str());

            let llm_inputs = render::DailyLlmInputHashes {
                summary: &summary_decision.hash,
                summary_done,
                refine_events: &refine_decision.hash,
                refine_events_done,
                concepts: concepts_decision.as_ref().map(|d| d.hash.as_str()),
                concepts_done,
            };

            let fresh = render::render_daily_page(
                &render::DailyRenderContext {
                    source_id,
                    source_type: config.source_type,
                    date: *date,
                    events: &day_events,
                    labels: &labels,
                    summary: &summary,
                    concepts: &concept_names,
                    extract_concepts: config.concept_policy.is_enabled()
                        || retained_concepts.is_some(),
                    highlights: &config.highlights,
                    locale: self.ctx.locale,
                    llm_inputs,
                },
                &self.ctx.engine,
                &self.ctx.dirs,
            )?;

            let mut splices: Vec<(&str, &llm_cache::SectionDecision)> = vec![
                (summary_heading, &summary_decision),
                (events_heading, &refine_decision),
            ];
            if let Some(d) = concepts_decision.as_ref() {
                splices.push((concepts_heading, d));
            }
            // A cached body that can't be spliced (a custom template heading diverged
            // from the configured one) yields `None`; skip the write so the previous
            // on-disk page — and its LLM body — is left intact.
            let content = if config.concept_policy.is_enabled() {
                fresh.content
            } else {
                render::retain_concept_section(fresh.content, concepts_heading, retained_concepts)?
            };
            match render::splice_preserved_sections(content, splices) {
                Some(spliced) => {
                    let mut output = render::RenderResult::spliced(fresh.path, spliced)
                        .with_original(existing.as_ref())?;
                    if let Some(capture) = rss_originals.remove(date) {
                        let mut record = existing
                            .as_ref()
                            .and_then(|p| p.frontmatter.get("source_record"))
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}));
                        let fields = record.as_object_mut().ok_or_else(|| {
                            PipelineError::Render("daily source_record must be a mapping".into())
                        })?;
                        fields.insert(
                            lk_core::rss_original::RSS_ORIGINAL_FIELD.into(),
                            serde_json::to_value(
                                capture
                                    .manifest
                                    .reference()
                                    .map_err(PipelineError::Render)?,
                            )
                            .map_err(|e| PipelineError::Render(e.to_string()))?,
                        );
                        output.content = lk_vault::set_frontmatter_field(
                            &output.content,
                            "source_record",
                            &serde_json::to_string(&record)
                                .map_err(|e| PipelineError::Render(e.to_string()))?,
                        )
                        .ok_or_else(|| {
                            PipelineError::Render("RSS daily template omitted frontmatter".into())
                        })?;
                        output.rss_original = Some(capture);
                    }
                    if let Some(value) = existing.as_ref().and_then(|page| {
                        page.frontmatter
                            .get(lk_core::rss_evidence::CONCEPT_EVIDENCE_FIELD)
                    }) {
                        output.content = lk_vault::set_frontmatter_field(
                            &output.content,
                            lk_core::rss_evidence::CONCEPT_EVIDENCE_FIELD,
                            &serde_json::to_string(value)
                                .map_err(|e| PipelineError::Render(e.to_string()))?,
                        )
                        .ok_or_else(|| {
                            PipelineError::Render("missing evidence frontmatter".into())
                        })?;
                    }
                    daily_pages.push(output);
                }
                // A cached section heading is absent from the freshly rendered template
                // (almost always a custom template that renamed it). The previous on-disk
                // page is kept intact; warn so the divergence is observable instead of a
                // silently frozen page. Any task enqueued above targets that existing page
                // (a preserved body implies a prior page), so no orphan-to-missing results.
                None => tracing::warn!(
                    source = source_id,
                    date = %date,
                    "daily page write skipped: a cached section heading is missing from the \
                     rendered template; keeping the previous page"
                ),
            }

            staged_concepts.extend(day_concepts.into_iter().map(|c| (c, *date)));
        }

        // Commit staged concepts into the run-level accumulator (shared across all sources,
        // so a concept mentioned by several sources aggregates into one page) now that every
        // page rendered. Every read first, then every fold: reading and folding one
        // concept at a time would let a read failing on the third leave the first two in the
        // accumulator that `render_concept_pages` emits unconditionally — concept pages
        // written for an origin page this failed plan never wrote, landing as orphans.
        let mut reads = Vec::with_capacity(staged_concepts.len());
        for (concept, date) in &staged_concepts {
            reads.push((
                self.concept_drafts
                    .stage(
                        concept,
                        self.reader.as_ref(),
                        &self.ctx.dirs,
                        config.concept_policy,
                    )
                    .await?,
                *date,
            ));
        }
        for (staged, date) in reads {
            self.concept_drafts.commit(staged, date);
        }
        let all_concepts: Vec<_> = staged_concepts.into_iter().map(|(c, _)| c).collect();

        Ok(IngestResult {
            source_id: source_id.into(),
            work: lk_core::event::WorkObserved::default(),
            appointments: vec![],
            events,
            concepts: all_concepts,
            daily_pages,
            document_pages: vec![],
            document_recipes: BTreeMap::new(),
        })
    }

    /// Union this run's freshly-fetched events with the durable per-date event log, per
    /// date, and return the full merged set the page will project.
    /// `target_date` is folded in so a `--date` repair run reads the
    /// log for that day even when the fetch returned nothing for it.
    fn accumulate_with_log(
        &self,
        source_id: &str,
        fresh: Vec<Event>,
        target_date: Option<jiff::civil::Date>,
        max_input_bytes: usize,
    ) -> Result<Vec<Event>, PipelineError> {
        let mut fresh_by_date: BTreeMap<jiff::civil::Date, Vec<Event>> = BTreeMap::new();
        for event in fresh {
            fresh_by_date.entry(event.date).or_default().push(event);
        }
        let mut dates: std::collections::BTreeSet<jiff::civil::Date> =
            fresh_by_date.keys().copied().collect();
        dates.extend(target_date);

        let mut merged_all = Vec::new();
        let mut input_budget = lk_core::input::InputBudget::new(max_input_bytes);
        for date in dates {
            let stored = self.event_log.read(source_id, date)?;
            let fresh_for_date = fresh_by_date.remove(&date).unwrap_or_default();
            let merged = event_log::merge_streaming_events(stored, fresh_for_date)?;
            input_budget.admit_all(&merged)?;
            merged_all.extend(merged);
        }
        Ok(merged_all)
    }

    /// Materialize the concepts a drained queue task produced.
    ///
    /// Extraction is the LLM's half of the work; deciding where each concept lands is this
    /// crate's, and it is the same decision `plan` makes when an LLM answers synchronously:
    /// invalid categories dropped, slugs normalized, the origin page's related-concepts
    /// section rendered from `concept_links`, and each concept page created-or-merged with
    /// its `## Synthesis`, aliases and citation count preserved. Routing the queue's results
    /// back through it is what keeps that logic in one place rather than restated as prose
    /// the drain has to follow.
    ///
    /// Returns the rewritten origin page. Concept pages accumulate and are emitted together
    /// by [`Self::render_concept_pages`], so a concept named by several pages produces one
    /// page rather than a last-writer-wins race.
    pub async fn apply_concept_result(
        &mut self,
        result: &lk_queue::TaskResult,
        page: &str,
    ) -> Result<String, PipelineError> {
        self.apply_concept_result_with_manifest(result, page, None)
            .await
    }

    pub async fn apply_concept_result_with_manifest(
        &mut self,
        result: &lk_queue::TaskResult,
        page: &str,
        manifest: Option<&lk_core::rss_original::RssOriginalManifest>,
    ) -> Result<String, PipelineError> {
        let outcome = self.stage_concept_result(result, page, manifest).await;
        if outcome.is_err() {
            self.concept_drafts.discard_staging();
        }
        outcome
    }

    async fn stage_concept_result(
        &mut self,
        result: &lk_queue::TaskResult,
        page: &str,
        manifest: Option<&lk_core::rss_original::RssOriginalManifest>,
    ) -> Result<String, PipelineError> {
        if !result.concept_policy.is_enabled() {
            return Err(PipelineError::RejectedResult(
                "concept extraction is disabled".into(),
            ));
        }
        // Both edits are settled before any concept is folded into the run's drafts.
        // `render_concept_pages` emits those drafts whatever happens here, so a result that
        // failed afterwards would leave concept pages behind with nothing citing them while
        // its own file waits for a retry.
        //
        // The heading comes from the task's own anchor, which is the value the queue
        // contract carries for exactly this purpose. Deriving it from the CURRENT locale
        // instead would break the moment `vault.locale` changed between the drain and the
        // apply: the page still carries the old heading, the task still classifies current,
        // and every later run would abort on a section it could not find.
        let heading = result.target.anchor.strip_prefix("## ").ok_or_else(|| {
            PipelineError::Render(format!(
                "{}: task anchor `{}` is not an H2 heading",
                result.target.vault_path, result.target.anchor
            ))
        })?;
        // A missing section is an error, not a quiet pass: `replace_section` returns the page
        // untouched when the heading is absent, so the links would vanish while the result
        // was consumed and reported as applied.
        if lk_vault::section_body(page, heading).is_none() {
            return Err(PipelineError::Render(format!(
                "{}: no `{}` section to receive concept links",
                result.target.vault_path, result.target.anchor
            )));
        }
        // The completion marker rides the same edit as the links. `llm_cache` decides a
        // section's fate purely on this marker, never on whether the body looks filled, so
        // links written without one are erased by the next render and the task re-enqueued
        // forever. The marker lives in frontmatter and the links in a section body, so
        // stamping first yields the same page and keeps every failure ahead of the merge.
        let stamp = serde_json::to_string(&result.cache_hash)
            .map_err(|e| PipelineError::Render(format!("serialize cache hash: {e}")))?;
        let stamped = lk_vault::set_llm_input(page, &result.target.kind.completion_key(), &stamp)
            .ok_or_else(|| {
            PipelineError::Render(format!(
                "{}: no `{}` frontmatter mapping to record completion in",
                result.target.vault_path,
                lk_core::frontmatter::field::LLM_INPUTS,
            ))
        })?;

        // Stage every concept before folding any. Staging is the only fallible half (it
        // reads the vault), so a failure on the third concept cannot leave the first two in
        // the run's drafts — `render_concept_pages` emits that accumulator unconditionally,
        // and a half-folded result would write concept pages this origin page was never
        // updated to cite.
        for body in result
            .concepts
            .iter()
            .filter_map(|concept| concept.synthesis.as_deref())
        {
            lk_core::markdown::validate_generated_body(body)
                .map_err(|error| PipelineError::RejectedResult(error.to_string()))?;
        }
        if let Some(manifest) = manifest {
            manifest
                .validate()
                .map_err(lk_vault::VaultError::Original)?;
        }
        let mut staged = Vec::with_capacity(result.concepts.len());
        for reported in &result.concepts {
            if manifest.is_some() && reported.rss_evidence.is_empty() {
                return Err(PipelineError::RejectedResult(
                    "each RSS concept requires selected article evidence from the task manifest"
                        .into(),
                ));
            }
            if !reported.rss_evidence.is_empty() {
                let provided = manifest.ok_or_else(|| {
                    PipelineError::RejectedResult(
                        "RSS selections require a versioned task manifest".into(),
                    )
                })?;
                for selection in &reported.rss_evidence {
                    if !provided.events.iter().any(|event| {
                        event.event_id == selection.event_id && event.revision == selection.revision
                    }) {
                        return Err(PipelineError::RejectedResult(
                            "RSS selection not in provided manifest".into(),
                        ));
                    }
                    lk_vault::load_rss_selected_payload(&self.vault_root, provided, selection)?;
                }
            }

            // Categories share the allowlist; invalid names refuse the entire typed result.
            let concept =
                filter_valid_concepts(vec![reported.concept.clone()], &self.ctx.concept_categories)
                    .pop()
                    .ok_or_else(|| {
                        PipelineError::RejectedResult("reported concept has no valid name".into())
                    })?;
            let selected = match &reported.admission {
                lk_queue::ConceptAdmission::New => {
                    if reported
                        .synthesis
                        .as_deref()
                        .is_none_or(|text| text.trim().is_empty())
                    {
                        return Err(PipelineError::RejectedResult(
                            "a new concept requires a nonempty source-grounded synthesis".into(),
                        ));
                    }
                    self.concept_drafts
                        .stage_new(
                            &concept,
                            self.reader.as_ref(),
                            &self.ctx.dirs,
                            result.concept_policy,
                        )
                        .await?
                }
                lk_queue::ConceptAdmission::Reuse { owner } => {
                    self.concept_drafts
                        .stage_reuse(&concept, owner, self.reader.as_ref(), &self.ctx.dirs)
                        .await?
                }
            };
            if let Some(body) = reported.synthesis.as_deref() {
                selected.check_grounding(body)?;
            }
            staged.push((
                selected,
                reported.synthesis.as_deref(),
                reported.rss_evidence.clone(),
            ));
        }
        let identities: Vec<_> = staged.iter().map(|(s, _, _)| s.identity()).collect();

        let concepts = render::accumulate_concepts(
            // The links to CARRY are read under any locale, for the reason accumulation
            // exists; the anchor above is where they are written back, which must stay the
            // heading the task named.
            lk_vault::resolve_section(&stamped, |s| s.related_concepts).map(|section| section.body),
            identities,
            &result.target.vault_path,
            &self.ctx.dirs,
        );
        let links = render::concept_links(&concepts, &result.target.vault_path, &self.ctx.dirs);
        let updated = lk_vault::replace_section(&stamped, heading, &links.join("\n"));
        let selections = staged
            .iter()
            .map(|(s, _, events)| {
                (
                    lk_core::vault_path::VaultPath::concept(&self.ctx.dirs, &s.identity().slug)
                        .to_string(),
                    events.clone(),
                )
            })
            .collect::<Vec<_>>();
        let updated = lk_vault::accumulate_rss_evidence(
            &self.vault_root,
            Path::new(&result.target.vault_path),
            &updated,
            manifest,
            &selections,
        )?;
        let page = lk_core::frontmatter::parse_page(&updated)
            .map_err(|e| PipelineError::Render(e.to_string()))?;
        let citation = lk_core::concept::Citation::new(Path::new(&result.target.vault_path), &page);
        let event_citations = lk_vault::rss_concept_citations(
            &self.vault_root,
            Path::new(&result.target.vault_path),
            &updated,
        )?;
        for (mut concept, synthesis, _) in staged {
            if let Some(text) = synthesis {
                concept.ground(Grounding {
                    text,
                    citation: event_citations
                        .get(
                            &lk_core::vault_path::VaultPath::concept(
                                &self.ctx.dirs,
                                &concept.identity().slug,
                            )
                            .to_string(),
                        )
                        .filter(|set| set.len() == 1)
                        .map(|set| set[0].clone())
                        .unwrap_or_else(|| citation.clone()),
                });
            }
            self.concept_drafts.commit(concept, result.date);
        }
        Ok(updated)
    }

    /// Render the concept pages accumulated across every `plan` call in this run.
    /// Call once after all sources are planned.
    pub async fn render_concept_pages(&self) -> Result<Vec<RenderResult>, PipelineError> {
        self.concept_drafts
            .render_pages(&self.ctx.engine, &self.ctx.dirs, self.ctx.locale)
    }

    pub async fn render_work_log(
        &self,
        personal_events: &[Event],
        today: jiff::civil::Date,
    ) -> Result<Vec<RenderResult>, PipelineError> {
        work_log::render_work_log(personal_events, today, &self.ctx, self.reader.as_ref()).await
    }

    async fn load_document_addresses(&mut self) -> Result<(), PipelineError> {
        if self.document_addresses.is_some() {
            return Ok(());
        }
        self.document_addresses =
            Some(DocumentOwnership::load(self.reader.as_ref(), &self.ctx.dirs).await?);
        Ok(())
    }

    fn event_document_identity(event: &Event) -> Result<Option<DocumentIdentity>, PipelineError> {
        DocumentIdentity::from_fields(
            event.metadata.get("source_identity"),
            event
                .metadata
                .get("source_file")
                .and_then(|value| value.as_str()),
            event.url.as_deref(),
        )
    }

    async fn legacy_document_address(
        &self,
        event: &Event,
        identity: Option<&DocumentIdentity>,
    ) -> Result<Option<String>, PipelineError> {
        let Some(DocumentIdentity::Stable(lk_core::source_identity::SourceIdentity::Repository {
            document,
            ..
        })) = identity
        else {
            return Ok(None);
        };
        let legacy = DocumentIdentity::from_fields(
            None,
            event
                .metadata
                .get("source_file")
                .and_then(|value| value.as_str()),
            event.url.as_deref(),
        )?;
        let Some(addresses) = legacy
            .as_ref()
            .and_then(|key| self.document_addresses.as_ref()?.get(key))
        else {
            return Ok(None);
        };
        let mut matches = Vec::new();
        for address in addresses {
            let path =
                lk_core::vault_path::VaultPath::document(&self.ctx.dirs, address).to_string();
            let page = self
                .reader
                .read_page(Path::new(&path))
                .await?
                .ok_or_else(|| PipelineError::Render(format!("document disappeared: {path}")))?;
            let source_document = page
                .frontmatter
                .get("source_record")
                .and_then(|record| record.get("id"))
                .and_then(|id| id.as_str());
            if source_document.is_none() {
                return Err(PipelineError::Render(format!(
                    "document migration requires verified source identity for {path}; matching location alone cannot authorize adoption"
                )));
            }
            if page
                .frontmatter
                .get("source_identity")
                .is_none_or(|value| value.is_null())
                && page
                    .frontmatter
                    .get("source_record")
                    .and_then(|record| record.get("id"))
                    .and_then(|id| id.as_str())
                    == Some(document.as_str())
            {
                matches.push(address.clone());
            }
        }
        if matches.len() > 1
            || (!matches.is_empty()
                && identity
                    .and_then(|key| self.document_addresses.as_ref()?.get(key))
                    .is_some())
        {
            return Err(PipelineError::Render(format!(
                "ambiguous legacy document ownership for {}: {}",
                document,
                matches.join(", ")
            )));
        }
        if matches
            .iter()
            .any(|address| self.document_slugs.contains(address))
        {
            return Err(PipelineError::Render(format!(
                "legacy document {} is already planned",
                document
            )));
        }
        Ok(matches.pop())
    }

    async fn plan_documents(
        &mut self,
        source_id: &str,
        config: &SourceConfig,
        events: Vec<Event>,
        input_budgets: &mut PlanningInputBudgets,
    ) -> Result<IngestResult, PipelineError> {
        self.load_document_addresses().await?;
        let mut identities = std::collections::BTreeSet::new();
        for event in &events {
            let Some(identity) = Self::event_document_identity(event)? else {
                continue;
            };
            if !identities.insert(identity.clone()) {
                return Err(PipelineError::Render(format!(
                    "repeated document source {identity}: one source plan must contain one observation per document"
                )));
            }
            if let Some(addresses) = self
                .document_addresses
                .as_ref()
                .and_then(|addresses| addresses.get(&identity))
                && addresses
                    .iter()
                    .any(|address| self.document_slugs.contains(address))
            {
                return Err(PipelineError::Render(format!(
                    "document source {identity} is already planned in this run; remove overlapping document collection before retrying"
                )));
            }
        }
        // Canonical order so slug-collision disambiguation (first occurrence keeps the clean
        // slug) is stable across runs — the same comparator the daily path and event log use.
        let mut events = events;
        events.sort_by(Event::canonical_cmp);

        let focus = config.normalized_focus();

        let strings = self.ctx.locale.strings();
        let summary_heading = strings.summary;
        let concepts_heading = strings.related_concepts;

        let mut document_pages: Vec<RenderResult> = Vec::new();
        let mut document_recipes = BTreeMap::new();
        // Run-level state (slug claims, concept drafts) is staged locally and committed to
        // `self` only after the whole source plan succeeds, so a mid-source render failure
        // (which returns `Err` and is rolled back by the CLI) never poisons the shared slug
        // namespace nor leaks half a source's concepts — the same commit-on-success contract
        // the queue's begin_source/rollback_source gives buffered tasks.
        let mut claimed_slugs: Vec<(String, Option<DocumentIdentity>)> = Vec::new();
        let mut staged_concepts: Vec<(lk_core::concept::ExtractedConcept, jiff::civil::Date)> =
            Vec::new();
        let mut manual_projection_bytes = 0usize;
        let mut projected_inputs =
            lk_core::input::InputBudget::new(self.ctx.input_limits.max_source_bytes.get());
        // Two documents can share a title — and therefore a base slug — whether in one batch
        // or across two sources in the same run. Disambiguate a collision by the document's
        // OWN stable identity (the trailing hash of its `EventId`), so a same-titled later
        // document gets its own page instead of silently overwriting the first. First
        // occurrence keeps the clean slug; the suffix is content-derived (stable across runs),
        // never a positional counter (which would shift if order or membership changed).
        // `self.document_slugs` is run-level so a second source sees the first's claims even
        // though pages are not written to disk until every source is planned.

        for event in &events {
            let identity = Self::event_document_identity(event)?;
            let adopted = self
                .legacy_document_address(event, identity.as_ref())
                .await?;
            if adopted
                .as_ref()
                .is_some_and(|address| claimed_slugs.iter().any(|(slug, _)| slug == address))
            {
                return Err(PipelineError::Render(
                    "overlapping legacy document adoption in one source".into(),
                ));
            }

            let established = identity
                .as_ref()
                .map(|identity| {
                    self.document_addresses
                        .as_ref()
                        .expect("document addresses loaded")
                        .resolve(identity)
                })
                .transpose()?
                .flatten()
                .map(str::to_owned)
                .or_else(|| adopted.clone());
            let base_slug = if let Some(address) = established {
                address
            } else if let Some(slug) = lk_core::concept::slugify(&event.title).or_else(|| {
                event
                    .metadata
                    .get("source_file")
                    .and_then(|value| value.as_str())
                    .and_then(lk_core::concept::slugify)
            }) {
                bounded_address(&slug)
            } else if let Some(DocumentIdentity::Stable(identity)) = &identity {
                let key = serde_json::to_string(&identity.key())
                    .map_err(|error| PipelineError::Render(error.to_string()))?;
                format!("document-{}", &lk_core::concept::file_revision(&key)[..16])
            } else {
                return Err(PipelineError::Render(format!(
                    "document {} has no usable address: provide a title/source_file containing letters or numbers, or a structured source_identity",
                    event.id
                )));
            };

            // Resolve a collision-free slug, starting with the existing source address
            // or a title-derived address for a new document;
            // on any collision — a slug already claimed in this batch, OR an on-disk page
            // owned by a DIFFERENT document — the document's own `EventId` hash is appended,
            // lengthened, and finally given a numeric tail. The candidate ALWAYS keeps
            // changing, so termination never depends on hash uniqueness, and a candidate is
            // claimed ONLY when it is free or already this document's own page — a different
            // document's page is never overwritten.
            let hash = event.id.content_hash();
            let mut suffix_len: Option<usize> = None;
            let (slug, existing) = loop {
                let candidate = match suffix_len {
                    None => base_slug.clone(),
                    Some(n) if n <= hash.len() => format!("{base_slug}-{}", &hash[..n]),
                    // Past the full hash (astronomically unlikely): a numeric tail guarantees
                    // the candidate never saturates, so the loop always reaches a free slug.
                    Some(n) => format!("{base_slug}-{hash}-{}", n - hash.len()),
                };
                if !self.document_slugs.contains(&candidate)
                    && !claimed_slugs.iter().any(|(s, _)| *s == candidate)
                {
                    let path = lk_core::vault_path::VaultPath::document(&self.ctx.dirs, &candidate)
                        .to_string();
                    let existing = self.reader.read_page(Path::new(&path)).await?;
                    let owner = existing
                        .as_ref()
                        .map(|page| DocumentIdentity::from_page(&page.frontmatter))
                        .transpose()?
                        .flatten();
                    // Claim only a free slug OR a page provably THIS document (owner present
                    // and equal). A page with NO owner can't be proven to be ours, so it is
                    // never taken over — we disambiguate around it rather than overwrite an
                    // unidentifiable page.
                    if existing.is_none()
                        || (owner.is_some() && owner == identity)
                        || adopted.as_deref() == Some(candidate.as_str())
                    {
                        break (candidate, existing);
                    }
                }
                suffix_len = Some(suffix_len.map_or(6, |n| n + 2));
            };
            claimed_slugs.push((slug.clone(), identity.clone()));

            let vault_path =
                lk_core::vault_path::VaultPath::document(&self.ctx.dirs, &slug).to_string();

            let projected_event = if event
                .metadata
                .get("source_record")
                .and_then(|record| record.get(lk_core::manual_original::MANUAL_ORIGINAL_FIELD))
                .is_some()
            {
                let body = lk_vault::relocate_markdown_links(
                    &event.body,
                    &lk_core::vault_path::documents_dir(&self.ctx.dirs).join("document.md"),
                    Path::new(&vault_path),
                )
                .map_err(|error| PipelineError::Render(error.to_string()))?;
                manual_projection_bytes = manual_projection_bytes.saturating_add(body.len());
                if body.len() > self.ctx.manual_projection_limit {
                    return Err(PipelineError::ProjectionLimit {
                        max_bytes: self.ctx.manual_projection_limit,
                    });
                }
                if manual_projection_bytes > lk_core::manual_original::MAX_MANUAL_BATCH_BYTES {
                    return Err(PipelineError::ProjectionLimit {
                        max_bytes: lk_core::manual_original::MAX_MANUAL_BATCH_BYTES,
                    });
                }
                let mut projected = event.clone();
                projected.body = body;
                Some(projected)
            } else {
                None
            };
            let event = projected_event.as_ref().unwrap_or(event);

            let summary_request = |event: &Event| lk_queue::SummarizeRequest {
                text: match event.metadata.get("source_record") {
                    Some(record) => {
                        format!("{}\nSource record: {record}\n{}", event.title, event.body)
                    }
                    None => format!("{}\n{}", event.title, event.body),
                },
                max_sentences: 5,
                focus: focus.clone(),
                locale: self.ctx.locale,
                source_type: Some(config.source_type),
                target: lk_queue::TaskTarget {
                    vault_path: vault_path.clone(),
                    kind: lk_queue::TargetKind::DocumentSummary,
                    anchor: format!("## {summary_heading}"),
                },
            };
            let recorded_event =
                render::with_recorded_source(event, existing.as_ref()).filter(|recorded| {
                    llm_cache::stored_hash(
                        existing.as_ref(),
                        lk_queue::TargetKind::DocumentSummary.llm_inputs_key(),
                    ) == Some(summary_request(recorded).cache_hash().as_str())
                });
            let event = recorded_event.as_ref().unwrap_or(event);
            let summary_req = summary_request(event);
            let combined = summary_req.text.clone();
            projected_inputs.admit(&combined)?;
            input_budgets.projections.admit(&combined)?;

            let summary_decision = llm_cache::lookup(
                existing.as_ref(),
                summary_req.target.kind,
                |s| s.summary,
                summary_req.cache_hash(),
            );

            let summary = if summary_decision.enqueue() {
                match self.ctx.llm.summarize(summary_req).await {
                    Ok(s) => s,
                    Err(e) if e.is_fatal() => return Err(PipelineError::Queue(e)),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            source = source_id,
                            slug = %slug,
                            "document summarize failed; continuing without summary"
                        );
                        String::new()
                    }
                }
            } else {
                tracing::debug!(source = source_id, slug = %slug, "document summary cached; skipping enqueue");
                String::new()
            };

            let (concepts_decision, doc_concepts) = if config.concept_policy.is_enabled() {
                let concepts_req = lk_queue::ExtractConceptsRequest {
                    concept_policy: config.concept_policy,
                    rss_original: None,
                    text: combined.clone(),
                    source_id: source_id.to_string(),
                    source_type: config.source_type,
                    date: event.date,
                    focus: focus.clone(),
                    locale: self.ctx.locale,
                    target: lk_queue::TaskTarget {
                        vault_path: vault_path.clone(),
                        kind: lk_queue::TargetKind::DocumentConcepts,
                        anchor: format!("## {concepts_heading}"),
                    },
                    categories: self.ctx.concept_categories.clone(),
                };
                let decision = llm_cache::lookup(
                    existing.as_ref(),
                    concepts_req.target.kind,
                    |s| s.related_concepts,
                    concepts_req.cache_hash(),
                );
                let extracted = if decision.enqueue() {
                    match self.ctx.llm.extract_concepts(concepts_req).await {
                        Ok(c) => filter_valid_concepts(c, &self.ctx.concept_categories),
                        Err(e) if e.is_fatal() => return Err(PipelineError::Queue(e)),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                source = source_id,
                                slug = %slug,
                                "document concept extraction failed; continuing without concepts"
                            );
                            vec![]
                        }
                    }
                } else {
                    tracing::debug!(source = source_id, slug = %slug, "document concepts cached; skipping enqueue");
                    vec![]
                };
                (Some(decision), extracted)
            } else {
                (None, vec![])
            };

            // Resolve before rendering so the link carries the slug the fold will use;
            // resolution records its decision, so the fold below cannot pick another.
            let mut extracted = Vec::with_capacity(doc_concepts.len());
            for c in &doc_concepts {
                extracted.push(
                    self.concept_drafts
                        .resolve_identity(
                            &c.name,
                            self.reader.as_ref(),
                            &self.ctx.dirs,
                            config.concept_policy,
                        )
                        .await?,
                );
            }
            let retained_concepts = render::existing_concept_section(existing.as_ref())?;
            let concept_names = render::accumulate_concepts(
                // Read under ANY locale's spelling. These links only ever accumulate, and a
                // `vault.locale` switch renames the heading a page was written under — so a
                // read that searched only the current one finds nothing to carry, drops every
                // citation the page holds, and the next backlink sweep strips those concepts
                // of the evidence justifying them. Nothing records what was lost.
                retained_concepts,
                extracted,
                &vault_path,
                &self.ctx.dirs,
            );

            // Completion markers are valid only on a cache hit — see the daily path.
            let summary_done = summary_decision
                .cached
                .then_some(summary_decision.hash.as_str());
            let concepts_done = concepts_decision
                .as_ref()
                .filter(|d| d.cached)
                .map(|d| d.hash.as_str());
            let llm_inputs = render::DocumentLlmInputHashes {
                summary: &summary_decision.hash,
                summary_done,
                concepts: concepts_decision.as_ref().map(|d| d.hash.as_str()),
                concepts_done,
            };

            let (fresh, template_inputs) = render::render_document_page_with_inputs(
                &render::DocumentRenderContext {
                    slug: &slug,
                    event,
                    created: existing
                        .as_ref()
                        .and_then(|pg| pg.frontmatter.get("created"))
                        .and_then(|v| v.as_str()),
                    summary: &summary,
                    concepts: &concept_names,
                    extract_concepts: config.concept_policy.is_enabled()
                        || retained_concepts.is_some(),
                    locale: self.ctx.locale,
                    llm_inputs,
                },
                &self.ctx.engine,
                &self.ctx.dirs,
            )?;

            let mut splices: Vec<(&str, &llm_cache::SectionDecision)> =
                vec![(summary_heading, &summary_decision)];
            if let Some(d) = concepts_decision.as_ref() {
                splices.push((concepts_heading, d));
            }
            let content = if config.concept_policy.is_enabled() {
                fresh.content
            } else {
                render::retain_concept_section(fresh.content, concepts_heading, retained_concepts)?
            };
            match render::splice_preserved_sections(content, splices) {
                Some(spliced) => {
                    let recipe = self.document_render_recipe(source_id, config, template_inputs)?;
                    document_recipes.insert(fresh.path.to_string(), recipe);
                    document_pages.push(
                        render::RenderResult::spliced(fresh.path, spliced)
                            .with_original(existing.as_ref())?,
                    );
                }
                None => tracing::warn!(
                    source = source_id,
                    slug = %slug,
                    "document page write skipped: a cached section heading is missing from the \
                     rendered template; keeping the previous page"
                ),
            }

            staged_concepts.extend(doc_concepts.into_iter().map(|c| (c, event.date)));
        }

        // Commit staged run-level state now that every page rendered. Every concept read
        // happens before any fold and before the infallible slug commit, so a read failure
        // leaves nothing half-committed — folding one concept at a time would leave the
        // earlier ones in the accumulator `render_concept_pages` emits unconditionally,
        // writing concept pages for a document page this failed plan never wrote.
        let mut reads = Vec::with_capacity(staged_concepts.len());
        for (concept, date) in &staged_concepts {
            reads.push((
                self.concept_drafts
                    .stage(
                        concept,
                        self.reader.as_ref(),
                        &self.ctx.dirs,
                        config.concept_policy,
                    )
                    .await?,
                *date,
            ));
        }
        for (staged, date) in reads {
            self.concept_drafts.commit(staged, date);
        }
        let all_concepts: Vec<_> = staged_concepts.into_iter().map(|(c, _)| c).collect();
        for (slug, identity) in claimed_slugs {
            self.document_slugs.insert(slug.clone());
            if let Some(identity) = identity {
                self.document_addresses
                    .as_mut()
                    .expect("document addresses loaded")
                    .insert(identity, vec![slug]);
            }
        }

        Ok(IngestResult {
            source_id: source_id.into(),
            work: lk_core::event::WorkObserved::default(),
            appointments: vec![],
            events,
            concepts: all_concepts,
            daily_pages: vec![],
            document_pages,
            document_recipes,
        })
    }
}

fn empty_result(source_id: &str) -> IngestResult {
    IngestResult {
        source_id: source_id.into(),
        work: lk_core::event::WorkObserved::default(),
        appointments: vec![],
        events: vec![],
        concepts: vec![],
        daily_pages: vec![],
        document_pages: vec![],
        document_recipes: BTreeMap::new(),
    }
}

/// Drop concepts the model invented outside the configured slate. The pipeline
/// already accepts free-text categories from the skill side; here we strip any
/// `category` field that names an unknown id, so the rest of the system never
/// sees a non-existent category.
fn filter_valid_concepts(
    raw: Vec<ExtractedConcept>,
    categories: &[lk_queue::CategoryReference],
) -> Vec<ExtractedConcept> {
    let valid_cat_ids: Vec<&str> = categories.iter().map(|c| c.id.as_str()).collect();
    raw.into_iter()
        .filter(concept_draft::has_valid_slug)
        .map(|mut ec| {
            if let Some(ref cat) = ec.category
                && !valid_cat_ids.contains(&cat.as_str())
            {
                // Observable parity with the queue-path `graph lint`: a category the
                // LLM invented (or a config id that was renamed) is dropped, but never
                // silently — otherwise ingest-path drift is invisible.
                tracing::warn!(
                    concept = %ec.name,
                    category = %cat,
                    "dropping concept category not in configured slate"
                );
                ec.category = None;
            }
            ec
        })
        .collect()
}

#[cfg(test)]
mod input_admission_tests {
    use super::*;
    use lk_queue::LlmClient;

    fn item(bytes: usize) -> RawItem {
        RawItem {
            external_id: Some("entry".into()),
            title: "Article".into(),
            body: "x".repeat(bytes),
            url: None,
            author: None,
            timestamp: "2026-10-20T12:00:00Z".parse().unwrap(),
            is_self: false,
            work: None,
            labels: vec![],
            metadata: serde_json::Value::Null,
        }
    }

    fn rss_bytes(source: &str, item: &RawItem) -> usize {
        let events = normalize::normalize_events(
            source,
            lk_core::config::SourceType::Rss,
            vec![item.clone()],
            &jiff::tz::TimeZone::UTC,
        );
        lk_core::rss_original::RssOriginalCapture::from_events(&events.iter().collect::<Vec<_>>())
            .unwrap()
            .payloads
            .iter()
            .map(Vec::len)
            .sum()
    }

    fn pipeline(root: &Path, llm: Arc<dyn LlmClient>) -> Pipeline {
        let mut config: lk_core::config::Config = lk_core::yaml::from_str(
            "vault: {root: vault, timezone: UTC, locale: en}\nidentity: {name: Test, email: test@example.invalid}\nsources: {}\n",
        )
        .unwrap();
        config.vault.root = root.to_path_buf();
        Pipeline::new(
            root,
            Arc::new(PipelineContext::build(None, llm, &config).unwrap()),
        )
    }

    fn source() -> SourceConfig {
        serde_json::from_value(serde_json::json!({
            "type": "rss",
            "concept_policy": "supported-new",
        }))
        .unwrap()
    }

    fn options() -> IngestOptions {
        IngestOptions {
            target_date: None,
            today: jiff::civil::date(2026, 10, 21),
            dry_run: true,
        }
    }

    #[tokio::test]
    async fn rejected_rss_originals_leave_logs_replayable_for_fitting_retries() {
        for rejected_day in [20, 22] {
            let root = tempfile::tempdir().unwrap();
            let queue = Arc::new(lk_queue::QueueLlmClient::new(root.path().join("queue")));
            let mut pipeline = pipeline(root.path(), queue);
            let mut options = options();
            options.dry_run = false;
            pipeline
                .plan("feed", &source(), vec![item(32)], &options)
                .await
                .unwrap();
            let log = root.path().join(".lorekeeper/events/feed/2026-10-20.jsonl");
            let retained = std::fs::read(&log).unwrap();
            let mut oversize = item(lk_core::rss_original::MAX_RSS_EVENT_BYTES);
            oversize.timestamp = format!("2026-10-{rejected_day}T12:00:00Z").parse().unwrap();
            let mut earlier = item(32);
            earlier.external_id = Some("earlier".into());
            earlier.timestamp = "2026-10-19T12:00:00Z".parse().unwrap();
            let error = pipeline
                .plan("feed", &source(), vec![earlier, oversize], &options)
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains("oversize RSS original"));
            assert!(
                std::fs::read(&log).unwrap() == retained,
                "accepted log changed"
            );
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/events/feed/2026-10-19.jsonl")
                    .exists()
            );
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/events/feed/2026-10-22.jsonl")
                    .exists()
            );
            options.target_date = Some(jiff::civil::date(2026, 10, 20));
            assert_eq!(
                pipeline
                    .plan("feed", &source(), Vec::new(), &options)
                    .await
                    .unwrap()
                    .events
                    .len(),
                1
            );
            let mut next = item(32);
            next.external_id = Some("next".into());
            assert_eq!(
                pipeline
                    .plan("feed", &source(), vec![next], &options)
                    .await
                    .unwrap()
                    .events
                    .len(),
                2
            );
        }
    }

    #[tokio::test]
    async fn rss_run_cap_rejects_one_source_without_reserving_inputs_or_staging_requests() {
        let root = tempfile::tempdir().unwrap();
        let queue = Arc::new(lk_queue::QueueLlmClient::new(root.path().join("queue")));
        let mut pipeline = pipeline(root.path(), queue.clone());
        let small = item(32);
        let remaining = rss_bytes("small", &small);
        let prior = MAX_RUN_RSS_CAPTURE_BYTES - remaining;
        pipeline.input_budgets.rss_original_bytes = prior;

        let error = pipeline
            .plan("large", &source(), vec![item(2048)], &options())
            .await
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("RSS originals exceed ingest-wide")
        );
        assert_eq!(pipeline.input_budgets.rss_original_bytes, prior);
        assert_eq!(pipeline.input_budgets.events.bytes(), 0);
        assert_eq!(pipeline.input_budgets.projections.bytes(), 0);
        assert!(queue.take_requests().await.is_empty());
        assert!(pipeline.render_concept_pages().await.unwrap().is_empty());
        assert!(pipeline.document_slugs.is_empty());

        let result = pipeline
            .plan("small", &source(), vec![small], &options())
            .await
            .unwrap();
        assert_eq!(result.daily_pages.len(), 1);
        assert_eq!(
            pipeline.input_budgets.rss_original_bytes,
            MAX_RUN_RSS_CAPTURE_BYTES
        );
        assert!(!queue.take_requests().await.is_empty());
    }

    #[tokio::test]
    async fn later_source_failure_rolls_back_admitted_rss_original_bytes() {
        let root = tempfile::tempdir().unwrap();
        let queue = Arc::new(lk_queue::QueueLlmClient::new(root.path().join("queue")));
        let mut pipeline = pipeline(root.path(), queue.clone());
        let raw = item(32);
        let remaining = rss_bytes("a-one", &raw).max(rss_bytes("b-two", &raw));
        let prior = MAX_RUN_RSS_CAPTURE_BYTES - remaining;
        pipeline.input_budgets.rss_original_bytes = prior;
        let path = root.path().join("daily/a-one/2026-10-20.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "---\ntitle: [broken\n---\n").unwrap();

        assert!(
            pipeline
                .plan("a-one", &source(), vec![raw.clone()], &options())
                .await
                .is_err()
        );
        assert_eq!(pipeline.input_budgets.rss_original_bytes, prior);
        assert!(queue.take_requests().await.is_empty());
        assert_eq!(
            pipeline
                .plan("b-two", &source(), vec![raw], &options())
                .await
                .unwrap()
                .daily_pages
                .len(),
            1
        );
    }
}
