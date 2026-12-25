#![cfg_attr(not(test), warn(clippy::disallowed_methods))]
#[cfg(feature = "test-util")]
pub mod mock;
mod noop;
mod queue;

#[cfg(feature = "test-util")]
pub use mock::MockLlmClient;
pub use noop::NoopLlmClient;
pub use queue::{
    CORRUPT_SUBDIR, ConceptAdmission, ConceptOwner, ExtractionSelection, ExtractionSelectionPolicy,
    PROCESSED_SUBDIR, QueueClaim, QueueFile, QueueLlmClient, QueueTask, RESULTS_SUBDIR,
    ReportedConcept, ResultBatch, SECTION_RESULT_SUFFIX, SYNTHESIS_RESULT_SUFFIX, SectionResult,
    SynthesisResult, TaskKind, TaskResult, claim_queue, decode_tasks, is_retired, new_requests,
    read_results, read_tasks, read_tasks_snapshot, serialize_tasks, write_tasks_atomic,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use lk_core::concept::ExtractedConcept;
use lk_core::config::SourceType;
use lk_core::i18n::Locale;

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("{0}")]
    Api(String),
    #[error("queue I/O: {0}")]
    QueueIo(String),
}

impl QueueError {
    pub fn is_fatal(&self) -> bool {
        matches!(self, QueueError::QueueIo(_))
    }
}

fn deserialize_locale<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Locale, D::Error> {
    let tag = String::deserialize(deserializer)?;
    Locale::try_from_tag(&tag).ok_or_else(|| serde::de::Error::custom("unsupported input locale"))
}

/// What kind of vault content a semantic task produces. Used for classification/logging;
/// the actual section heading is carried in `TaskTarget.anchor`.
///
/// `EnumIter` exists for the skill-contract tests: the iterator is macro-generated
/// from the variant list itself, so iterating the full kind space can never drift
/// from the enum — no hand-maintained variant array to forget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::EnumIter)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    /// Daily page summary body.
    DailySummary,
    /// Daily page concept wiki-links + concept page creation/merge.
    DailyConcepts,
    /// Cross-source weekly synthesis narrative.
    WeeklySynthesisThemes,
    /// Personal weekly review narrative.
    WeeklyReviewNarrative,
    /// Personal monthly review narrative.
    MonthlyReviewNarrative,
    /// Personal quarterly review narrative.
    QuarterlyReviewNarrative,
    /// Personal annual review narrative.
    AnnualReviewNarrative,
    /// Cross-source topic synthesis for a work-log page.
    WorkLogSynthesis,
    /// Refine event bodies in-place: translate to locale language, distill raw
    /// content to knowledge summaries, remove noise, keep source links.
    DailyRefineEvents,
    /// Document page summary.
    DocumentSummary,
    /// Document page concept wiki-links.
    DocumentConcepts,
    /// Concept page synthesis, written from the pages that cite the concept.
    ConceptSynthesis,
}

impl TargetKind {
    /// Declared page format owned by this semantic target.
    pub fn page_format(self) -> &'static str {
        match self {
            Self::DailySummary | Self::DailyConcepts | Self::DailyRefineEvents => "daily",
            Self::DocumentSummary | Self::DocumentConcepts => "document",
            Self::WeeklySynthesisThemes => "weekly-synthesis",
            Self::WeeklyReviewNarrative => "weekly-review",
            Self::MonthlyReviewNarrative => "monthly-review",
            Self::QuarterlyReviewNarrative => "quarterly-review",
            Self::AnnualReviewNarrative => "annual-review",
            Self::WorkLogSynthesis => "work-log",
            Self::ConceptSynthesis => "concept",
        }
    }

    /// Whether the page covers one day or period, which its readers open for that date.
    pub fn is_dated(self) -> bool {
        match self {
            Self::DailySummary
            | Self::DailyConcepts
            | Self::DailyRefineEvents
            | Self::WorkLogSynthesis
            | Self::WeeklySynthesisThemes
            | Self::WeeklyReviewNarrative
            | Self::MonthlyReviewNarrative
            | Self::QuarterlyReviewNarrative
            | Self::AnnualReviewNarrative => true,
            Self::DocumentSummary | Self::DocumentConcepts | Self::ConceptSynthesis => false,
        }
    }

    /// The `llm_inputs.<key>` frontmatter field this task's result is cached under.
    /// One key per logical page section: the pipeline stamps the cache hash here at
    /// render time and the `/lore-process` skill compares against it (stale-task
    /// guard). This is the single source of truth for the mapping — the skill's key
    /// table mirrors it, and adding a `TargetKind` forces choosing its key here
    /// (compiler-checked exhaustiveness).
    pub fn llm_inputs_key(self) -> &'static str {
        match self {
            TargetKind::DailySummary | TargetKind::DocumentSummary => "summary",
            TargetKind::DailyRefineEvents => "refine_events",
            TargetKind::DailyConcepts | TargetKind::DocumentConcepts => "concepts",
            TargetKind::ConceptSynthesis => lk_core::frontmatter::field::SYNTHESIS,
            TargetKind::WorkLogSynthesis => "topic_summary",
            TargetKind::WeeklySynthesisThemes => "themes",
            TargetKind::WeeklyReviewNarrative
            | TargetKind::MonthlyReviewNarrative
            | TargetKind::QuarterlyReviewNarrative
            | TargetKind::AnnualReviewNarrative => "narrative",
        }
    }

    /// The `llm_inputs.<key>_done` frontmatter field that marks this section finished —
    /// always `llm_inputs_key()` + `_done`, DERIVED so the two can never drift (adding a
    /// `TargetKind` only ever touches `llm_inputs_key`).
    ///
    /// Completion is uniformly marker-signalled: the pipeline pre-stamps `llm_inputs_key()`
    /// with the current input hash (the stale-task reference), and `lore queue apply` stamps
    /// this companion `*_done` key once it has finished — **even when the result is empty**.
    /// A cache hit is `*_done == llm_inputs_key()`, never inferred from the body being
    /// non-empty. This is the single completion model precisely because emptiness is not a
    /// reliable "not done" signal: an extraction (concepts, themes) can find nothing, a
    /// focus-filtered summary can match nothing, the work-log skips trivial events, a
    /// review narrative can be empty when its inputs are, and the event refine is non-empty
    /// from the first render. Tying completion to a body would re-enqueue every such empty
    /// result forever, so no kind does.
    pub fn completion_key(self) -> String {
        lk_core::frontmatter::field::completion(self.llm_inputs_key())
    }
}

/// Where the result of a semantic task should land in the vault. Carried through the
/// LlmClient trait so queue-mode tasks have full target context for skill processing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskTarget {
    pub vault_path: String,
    pub kind: TargetKind,
    /// The exact section heading the pipeline wrote (e.g. `"## Summary"` or `"## 요약"`),
    /// resolved from i18n at queue time. The `/lore-process` skill uses this as the
    /// locate key instead of a hardcoded kind→heading table, so locale changes never
    /// break the semantic plane.
    pub anchor: String,
}

/// Structured theme extraction from combined multi-source text. Used by weekly
/// synthesis to replace free-text parsing with reliable JSON output.
#[derive(Debug, Clone, Deserialize)]
pub struct ThemeRequest {
    pub text: String,
    pub max_themes: usize,
    /// Part of the cache identity, because a week's themes are a materialized view: they
    /// are re-derived from the same text whenever that text moves, so a locale switch must
    /// re-derive them in the new language. Without that the stale-task guard would freeze
    /// wrong-language themes forever.
    #[serde(deserialize_with = "deserialize_locale")]
    pub locale: Locale,
    pub target: TaskTarget,
}

/// A single theme extracted by `identify_themes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Theme {
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SummarizeRequest {
    pub text: String,
    pub max_sentences: usize,
    /// Optional natural-language relevance criterion (the source's `focus`). When
    /// set, the summary covers only content matching it and ignores off-topic
    /// items — so a broad source (e.g. a news aggregator) yields a focused digest.
    pub focus: Option<String>,
    /// Part of the cache identity, for the reason [`ThemeRequest::locale`] records: a
    /// summary is a view over its input, so a locale switch re-derives it.
    #[serde(deserialize_with = "deserialize_locale")]
    pub locale: Locale,
    /// Originating source type, when the task summarizes a single source's content
    /// (daily / document). `None` for cross-source or derived tasks (work-log topic
    /// synthesis, period synthesis) where no single type applies. Lets the skill
    /// pick a source-type-aware synthesis strategy from the task instead of guessing
    /// from the vault path — so a config-driven source id like `eng-chat` is still
    /// recognized as Slack.
    pub source_type: Option<SourceType>,
    pub target: TaskTarget,
}

/// Rewrite one concept page's synthesis from the pages that currently cite it.
///
/// Each citation carries its vault-relative path and authored revision. The drain reads
/// those pages; queue classification checks that they still match before work begins.
#[derive(Debug, Clone, Deserialize)]
pub struct ConceptSynthesisRequest {
    /// Source paths and revisions observed by `lore graph backlinks-sync`.
    pub citations: Vec<lk_core::concept::Citation>,
    /// The language to write in when the page carries no prose to answer the question
    /// itself. A rewrite normally matches what the page already says, which is why a locale
    /// switch leaves an authored synthesis alone — but a page created with no grounding
    /// sentence says nothing, and inferring a language from the sources would write the
    /// vault in whatever language its inputs happened to arrive in.
    #[serde(deserialize_with = "deserialize_locale")]
    pub locale: Locale,
    /// The page's related-concepts heading, or `None` where it carries none.
    ///
    /// A concept's relations answer to the same evidence its synthesis does, so they are owed
    /// by the same move and written by the same act — one task, one input, one marker. This
    /// carries the second heading for the same reason [`TaskTarget::anchor`] carries the
    /// first: the writer must not resolve a heading from the locale table. Payload only, like
    /// `source_type` on the other requests — a heading is not part of what the answer would
    /// be, and `vault.locale` renaming one must not re-queue every concept in the vault.
    pub related_anchor: Option<String>,
    pub target: TaskTarget,
}

impl ConceptSynthesisRequest {
    pub fn cache_identity(&self) -> Identity {
        let mut v = Identity::new();
        v.insert(
            "citations".into(),
            serde_json::to_value(&self.citations).expect("serializable"),
        );
        v
    }
}

impl TaskRequest for ConceptSynthesisRequest {
    fn evidence_policy(&self) -> Option<&'static str> {
        self.citations
            .iter()
            .any(|c| c.rss_event.is_some())
            .then_some(lk_core::rss_evidence::SYNTHESIS_POLICY)
    }
    fn locale(&self) -> Locale {
        self.locale
    }

    fn task_input(&self) -> Identity {
        let mut v = self.cache_identity();
        if let Some(anchor) = &self.related_anchor {
            v.insert("related_anchor".into(), anchor.clone().into());
        }
        v
    }

    /// The evidence digest, computed by the one function `lore graph backlinks-sync` records
    /// on the page — so the task's input and the page's `llm_inputs.synthesis` are the same
    /// string by construction rather than by two implementations agreeing.
    ///
    /// `vault.locale` is deliberately absent. A concept page's authored body is never
    /// translated by a locale switch — `capture_section` finds it under every locale's
    /// heading precisely so a switch renames the heading and leaves the prose — so folding
    /// the locale in here would rewrite every synthesis in the vault the first time it moved.
    fn cache_hash(&self) -> String {
        lk_core::concept::citation_digest(&self.citations)
    }

    fn into_target(self) -> TaskTarget {
        self.target
    }
}

/// Category definition passed to the LLM for concept classification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryReference {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExtractConceptsRequest {
    pub concept_policy: lk_core::config::ConceptPolicy,
    #[serde(default)]
    pub rss_original: Option<lk_core::rss_original::RssOriginalManifest>,
    pub text: String,
    pub source_id: String,
    /// Originating source type. Concept extraction always runs against a single
    /// source (daily / document), so this is never absent. Lets the skill apply
    /// source-type-aware extraction without inferring from the vault path.
    pub source_type: SourceType,
    pub date: jiff::civil::Date,
    /// Optional natural-language relevance criterion (the source's `focus`). When
    /// set, concepts are extracted only from content matching it, so off-topic
    /// items in a broad source never pollute the knowledge graph.
    pub focus: Option<String>,
    /// Deliberately OUTSIDE the cache identity, unlike a summary's. What an extraction
    /// writes is a concept page — an authored body that accumulates across every source
    /// that ever cites it — and a locale switch does not retranslate those, so hashing the
    /// locale here would re-enqueue an extraction for every daily page and document in the
    /// vault to produce the same concepts under a different grounding sentence.
    #[serde(deserialize_with = "deserialize_locale")]
    pub locale: Locale,
    pub target: TaskTarget,
    /// Valid category IDs the LLM may assign to each concept. Empty = no categorization.
    #[serde(default)]
    pub categories: Vec<CategoryReference>,
}

/// The JSON object a request projects itself into — both the payload the queue serializes
/// and the identity it hashes. A `Map` rather than a `Value` so every projection is an
/// object by construction: the queue writes the vault's language into each one, and a
/// projection that could be a bare scalar would make that write a conditional with a
/// silent no-op branch.
pub type Identity = serde_json::Map<String, serde_json::Value>;

/// Content-addressable hash of an LLM task's cache identity. The page-side
/// frontmatter (`llm_inputs.<key>`) records the same value, so a re-ingest whose
/// input is unchanged matches exactly and the LLM call is skipped. 32 hex chars
/// of BLAKE3 — 128 bits.
///
/// 128 bits is overkill for per-page collision avoidance, but a single false
/// positive preserves stale LLM content forever under a colliding new hash, so
/// the extra 16 bytes per cache key is trivial insurance against a severe failure.
pub fn cache_hash(identity: &Identity) -> String {
    let bytes = serde_json::to_vec(identity).expect("serde_json::Value always serializes");
    let hex = blake3::hash(&bytes).to_hex();
    hex[..32].to_string()
}

/// What every semantic task has in common, and the reason the queue can treat them alike.
///
/// All of them end as prose on a page — a day's summary, a week's themes, a concept's
/// grounding sentence, a concept's synthesis — so all of them need to know the language the
/// vault is authored in. `vault.locale` is that one declaration. Two kinds carried no field
/// for it and the drain inferred a language from whatever the surrounding pages happened to
/// be written in, which keeps a vault in its language by accident rather than by contract
/// and fails outright where there is nothing to infer from: the first concept page a new
/// vault writes. Asking for the locale HERE is what makes the answer unforgettable — a
/// request type that cannot be enqueued without one — and the queue writes it into every
/// payload from the single place that builds them.
///
/// Whether the locale ALSO belongs in `cache_identity` is a separate question, and each type
/// answers it from what its section is rather than from a shared rule. A materialized view
/// is re-derived from its input, so a locale switch has to re-derive it in the new language.
/// An authored body that accumulates across sources is never retranslated by a switch, so
/// hashing the locale there would rewrite every concept page in the vault the first time it
/// moved.
pub trait TaskRequest {
    fn evidence_policy(&self) -> Option<&'static str> {
        None
    }
    /// The language the vault is authored in.
    fn locale(&self) -> Locale;

    /// What the queue serializes for `/lore-process`: the cache identity plus the fields
    /// that steer HOW the drain works without changing what its answer would be. The
    /// vault's language is added by the queue, not here.
    fn task_input(&self) -> Identity;

    /// BLAKE3-128 over the fields that decide WHETHER the answer would differ.
    fn cache_hash(&self) -> String;

    /// Where the result lands. Consumes the request, which is the last thing the queue
    /// does with it.
    fn into_target(self) -> TaskTarget;
}

// Each request type exposes two JSON projections:
//
// - `task_input()` — what the queue serializes for `/lore-process`. Carries every
//   field the skill needs to do its work: the cache identity PLUS the originating
//   `source_type` — a payload field that steers HOW the skill extracts (per-source-type
//   scoping) but doesn't change the output's cache identity.
// - `cache_identity()` — what `cache_hash` digests. Restricted to the fields that
//   determine WHETHER the output would differ. Per-page-invariant context
//   (`source_type` never changes for a given page) is excluded, so it can't cause
//   spurious cache misses and never triggers a full re-hash to record a value that
//   never varies per page.

impl SummarizeRequest {
    pub fn cache_identity(&self) -> Identity {
        let mut v = Identity::new();
        v.insert("text".into(), self.text.clone().into());
        v.insert("max_sentences".into(), self.max_sentences.into());
        v.insert("locale".into(), self.locale.tag().into());
        if let Some(focus) = &self.focus {
            v.insert("focus".into(), focus.clone().into());
        }
        v
    }
}

impl TaskRequest for SummarizeRequest {
    fn locale(&self) -> Locale {
        self.locale
    }

    fn task_input(&self) -> Identity {
        let mut v = self.cache_identity();
        if let Some(st) = self.source_type {
            v.insert(
                "source_type".into(),
                serde_json::to_value(st).expect("serializable"),
            );
        }
        v
    }

    fn cache_hash(&self) -> String {
        cache_hash(&self.cache_identity())
    }

    fn into_target(self) -> TaskTarget {
        self.target
    }
}

impl ExtractConceptsRequest {
    /// Hashable identity. `categories` is sorted by `id` so configuration ordering
    /// can't perturb the hash.
    pub fn cache_identity(&self) -> Identity {
        let mut categories = self.categories.clone();
        categories.sort_by(|a, b| a.id.cmp(&b.id));

        let mut v = Identity::new();
        if let Some(original) = &self.rss_original {
            v.insert(
                "rss_original".into(),
                serde_json::to_value(original).expect("RSS manifest serializes"),
            );
        }
        v.insert(
            "concept_policy".into(),
            serde_json::to_value(self.concept_policy).expect("concept policy serializes"),
        );
        v.insert("text".into(), self.text.clone().into());
        v.insert("source_id".into(), self.source_id.clone().into());
        v.insert("date".into(), self.date.to_string().into());
        if let Some(focus) = &self.focus {
            v.insert("focus".into(), focus.clone().into());
        }
        if !categories.is_empty() {
            v.insert(
                "categories".into(),
                serde_json::to_value(&categories).expect("serializable"),
            );
        }
        v
    }
}

impl TaskRequest for ExtractConceptsRequest {
    fn evidence_policy(&self) -> Option<&'static str> {
        self.rss_original
            .as_ref()
            .map(|_| lk_core::rss_evidence::EXTRACTION_POLICY)
    }
    fn locale(&self) -> Locale {
        self.locale
    }

    /// Queue payload: identity fields PLUS the source type the skill needs to apply
    /// source-type-aware extraction.
    fn task_input(&self) -> Identity {
        let mut v = self.cache_identity();
        v.insert(
            "source_type".into(),
            serde_json::to_value(self.source_type).expect("serializable"),
        );
        v
    }

    fn cache_hash(&self) -> String {
        cache_hash(&self.cache_identity())
    }

    fn into_target(self) -> TaskTarget {
        self.target
    }
}

impl ThemeRequest {
    pub fn cache_identity(&self) -> Identity {
        let mut v = Identity::new();
        v.insert("text".into(), self.text.clone().into());
        v.insert("max_themes".into(), self.max_themes.into());
        v.insert("locale".into(), self.locale.tag().into());
        v
    }
}

impl TaskRequest for ThemeRequest {
    fn locale(&self) -> Locale {
        self.locale
    }

    fn task_input(&self) -> Identity {
        self.cache_identity()
    }

    fn cache_hash(&self) -> String {
        cache_hash(&self.cache_identity())
    }

    fn into_target(self) -> TaskTarget {
        self.target
    }
}

#[async_trait]
pub trait LlmClient: Send + Sync {
    async fn summarize(&self, req: SummarizeRequest) -> Result<String, QueueError>;

    async fn extract_concepts(
        &self,
        req: ExtractConceptsRequest,
    ) -> Result<Vec<ExtractedConcept>, QueueError>;

    /// Open a per-source transaction boundary. The CLI calls this immediately before it
    /// plans a source. Buffered tasks accumulate across sources for one atomic flush, but
    /// a source whose plan fails PARTWAY has already buffered some tasks pointing at pages
    /// that will never be written — flushing them would break the invariant that a queued
    /// task always targets a written page. Pairing this with [`Self::rollback_source`] lets
    /// the CLI discard exactly that source's tasks while keeping earlier sources' valid ones.
    /// Default no-op: providers that don't buffer (noop/mock) need no boundary.
    async fn begin_source(&self) {}

    /// Discard every task buffered since the last [`Self::begin_source`], used when a source's
    /// plan errors so its half-produced tasks never reach the flushed queue file. Default
    /// no-op.
    async fn rollback_source(&self) {}

    /// Transfer buffered requests into the caller's guarded page publication plan.
    /// Unpublished targets must never be admitted separately from that plan.
    async fn take_requests(&self) -> Vec<QueueTask> {
        Vec::new()
    }

    /// Extract structured themes from combined multi-source text. Returns a JSON-parsed
    /// list of themes with titles and descriptions. The default returns an empty vec,
    /// which suffices for noop and mock clients; queue mode emits a deferred task and
    /// returns empty (the skill fills the section later).
    async fn identify_themes(&self, _req: ThemeRequest) -> Result<Vec<Theme>, QueueError> {
        Ok(vec![])
    }

    /// Rewrite a concept page's synthesis from the pages citing it. Called by `lore graph
    /// backlinks-sync` when its source paths or authored revisions change. The default
    /// returns an empty body, which suffices for noop and mock clients; queue mode emits a
    /// deferred task and the drain fills the section.
    async fn synthesize_concept(
        &self,
        _req: ConceptSynthesisRequest,
    ) -> Result<String, QueueError> {
        Ok(String::new())
    }

    /// Admit requests whose targets are already durable. Page producers instead
    /// transfer requests into the same mutation journal as their target writes.
    async fn flush(&self) -> Result<(), QueueError> {
        Ok(())
    }
}
