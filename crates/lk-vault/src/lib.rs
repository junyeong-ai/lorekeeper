#![cfg_attr(not(test), warn(clippy::disallowed_methods))]
mod address;
mod body_search;
mod brief;
mod capture_change;
mod citations;
mod context;
mod discovery;
mod document;
mod fragment;
mod indexed_links;
mod knowledge;
mod links;
mod log;
mod manual_original;
mod mutation;
mod navigation;
mod neighbors;
mod original_io;
mod provenance;
mod provenance_index;
mod read;
mod review;
mod rss_evidence;
mod rss_original;
mod search;
mod search_index;
mod section;
mod store;
mod summary;
mod synthesis_reviews;
mod template;
mod writer;

// Frontmatter parsing is pure and lives in lk-core; re-exported so the vault crate's
// public surface exposes the page types alongside the I/O that produces them.
pub use lk_core::frontmatter::{Frontmatter, VaultPage, parse_page};

pub use self::address::{
    ExistingEntryResolver, ExistingPageResolver, VaultRoot, WalkOwners, canonical_page,
    find_page_owner, is_dangling, known_address, page_path, page_read_failure, resolve_page_owner,
    same_existing_entry, writable_page_path,
};
pub use self::body_search::{
    BodyContextLine, BodySearchHit, BodySearchOptions, BodySearchResult, search_body,
};
pub use self::brief::{Brief, BriefEntry, build_brief};
pub use self::capture_change::{
    CaptureChange, CaptureChangeCounts, CaptureFileState, CapturePath, CaptureResolutionState,
    CaptureRevision, CitationCaptureError,
};
pub use self::citations::{
    CitationOptions, ConceptCitationProjection, ConceptCitationSet, ConceptCitations,
    inspect_concept_citations,
};
pub use self::context::{
    ContextEvidence, ContextOptions, ContextRelations, ContextReviews, PageContext, ReviewCounts,
    inspect_page_context,
};
pub use self::discovery::{
    DISCOVERY_CAPTURE_POLICY, DISCOVERY_CARD_MAX_BYTES, DiscoveryCandidate, DiscoveryCandidateCard,
    DiscoveryCapture, DiscoveryCaptureMetrics, DiscoveryHeading, DiscoveryMatch, DiscoveryPreview,
    DiscoveryQuery, DiscoveryQueryCoverage, DiscoveryQueryMatches, DiscoveryReadMetrics,
    DiscoveryRecipe, DiscoveryRoster, DiscoveryText, RankedMatch, capture_discovery,
    capture_discovery_batch, capture_discovery_batch_controlled, capture_discovery_batch_measured,
    capture_discovery_batch_with_inventory, capture_discovery_with_reviews, discover_queries,
    discover_queries_controlled, discover_query_matches_controlled,
    discover_ranked_query_matches_controlled,
};
pub use self::document::{
    DocumentContent, DocumentOptions, DocumentSection, DocumentView, inspect_document,
};
pub use self::fragment::{relocate_markdown_links, render_markdown_fragment};
pub use self::indexed_links::{
    IndexedLink, IndexedLinkOptions, IndexedLinks, LinkDirection, inspect_indexed_links,
};
pub use self::knowledge::{
    CategoryUpdate, ConceptCuration, CurationPlan, CurationResult, PageRevision, ReviewCuration,
    ReviewPublication, curate, plan_curation, plan_review_publications, preview_curation,
    review_address,
};
pub use self::links::{LinkDetail, LinkDetails, LinkOptions, inspect_links};
pub use self::log::{IngestLog, LogEntry, LogStatus, SourceIngestState};
pub use self::manual_original::{
    OriginalOptions, OriginalView, inspect_original, is_manual_original,
    load_manual_original_manifest, publish_manual_original,
};
pub use self::mutation::{MutationClaim, MutationPlan, MutationSession, Pin, Pinned};
pub use self::navigation::{NAVIGATION_ENTRY_MARKER, plan_navigation_entry};
pub use self::neighbors::{
    IndexedNeighbor, IndexedNeighborOptions, IndexedNeighbors, NeighborDirection,
    inspect_indexed_neighbors,
};
pub use self::provenance::{
    ProvenanceDirection, ProvenanceOptions, ProvenanceReport, inspect_provenance,
};
#[cfg(unix)]
pub use self::read::settled_file_states;
pub use self::read::{ReadControl, VerifiedFileRevision};
pub use self::review::{
    EvidenceReport, KnowledgeReview, ReviewEffectiveState, ReviewHealth, ReviewInventory,
    ReviewKind, ReviewPublisher, ReviewReport, ReviewStatus, archive_evidence,
    evaluate_review_publication, evidence_archive_path, find_rss_evidence_binding,
    inspect_evidence, is_archived_evidence, list_reviews, list_reviews_controlled,
    load_archived_evidence, load_archived_evidence_controlled,
    load_retained_rss_payload_controlled, plan_document_publication, plan_review_repointing,
    plan_review_resolution, publication_digest, publish_document, publish_document_expected,
    publish_document_expected_with_plan,
};
pub use self::rss_evidence::{
    EvidenceHold, RssCitationInput, RssConceptEvidence, RssEvidenceCapture, RssEvidencePreview,
    accumulate_rss_evidence, describe_holds, guard_rss_citation, guard_rss_citation_controlled,
    guard_rss_evidence, guard_rss_evidence_holding, has_rss_citation, has_rss_citation_in_page,
    inspect_rss_citation, inspect_rss_evidence_inventory, load_rss_manifest,
    load_rss_manifest_controlled, load_rss_selected_payload, load_rss_selected_payload_controlled,
    repoint_rss_evidence, rss_concept_citations, rss_concept_citations_controlled,
    rss_concept_evidence_controlled, rss_link_previews, validate_rss_citation,
    validate_rss_citation_controlled, write_bindings,
};
pub use self::rss_original::{
    RssOriginalOptions, RssOriginalView, guard_rss_original, inspect_rss_original,
    publish_rss_original,
};
pub use self::search::{
    BrowseSort, CreatedStatus, ExcerptKind, FacetPage, MatchField, SearchHit, SearchOptions,
    SearchResult, SynthesisFreshness, SynthesisInputStatus, parse_created_date, search,
};
pub use self::search_index::{
    SearchSnapshot, inspect_search_snapshot, prepare_search, prepare_search_with_citations,
    prepare_search_with_verified_citations,
};
pub use self::section::{
    PageSection, SectionKey, clear_llm_input, generated_body_digest, generated_sections,
    record_generated_sections, record_llm_input, replace_generated_sections, replace_section,
    replace_section_checked, replace_section_in_body, resolve_section, resolve_section_in_body,
    section_body, section_headings, section_in_body, set_frontmatter_field, set_llm_input,
};
pub use self::store::{
    FsVault, InMemoryVault, MarkdownInventory, VaultStore, load_concept_registry,
    load_markdown_inventory, load_markdown_inventory_controlled,
};
pub use self::synthesis_reviews::{AnsweredReview, SynthesisReviews};
pub use self::template::{TemplateEngine, TemplateInputs, embedded_templates};
pub use self::writer::VaultWriter;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error(transparent)]
    CitationCapture(#[from] Box<CitationCaptureError>),
    #[error("vault read cancelled; incomplete capture discarded")]
    Cancelled,
    #[error("vault mutation is busy: lock acquisition would block")]
    MutationBusy,
    /// A file a plan expects differed from the vault at preflight: a writer outside the
    /// session changed it after the plan was derived. Nothing was journaled or written.
    #[error(
        "mutation conflict at {}: it changed after the plan was derived; nothing was written",
        .0.display()
    )]
    MutationConflict(std::path::PathBuf),
    /// An immutable capture is gone or differs from the bytes it was captured with: a read of
    /// it found it so, or a plan that pins it (`Pin::Retained`) found it so at preflight and
    /// wrote nothing. No writer edits a capture, so this is an integrity failure to repair,
    /// never a conflict with a writer.
    #[error(
        "retained capture {} is gone or differs from the bytes it was captured with",
        .0.display()
    )]
    RetainedCaptureChanged(std::path::PathBuf),
    /// A session's publication precondition refused a plan before it was journaled.
    #[error("{0}")]
    PublicationRefused(String),
    #[error("section: {0}")]
    SectionBody(#[from] lk_core::markdown::SectionBodyError),
    #[error("missing or duplicate section: {0}")]
    MissingSection(String),
    /// An RSS citation's origin page no longer carries it: a writer removed the page, or
    /// edited away its binding to that event, after the citation was derived. An
    /// immutable original that is missing or altered is `RetainedCaptureChanged`, never this.
    #[error("RSS citation origin changed after the citation was derived: {0}")]
    RssOriginChanged(String),
    /// A page a writer removed after it was enumerated or named.
    #[error("page is no longer in the vault: {}", .0.display())]
    PageRemoved(std::path::PathBuf),
    /// A new review that cannot publish as it is (`plan_review_publications`): its metadata, its
    /// directory, or a link to a concept.
    #[error("review publication refused: {0}")]
    ReviewRefused(String),
    #[error("original: {0}")]
    Original(String),
    #[error("search index: {0}")]
    SearchIndex(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frontmatter: {0}")]
    Frontmatter(String),
    #[error("template: {0}")]
    Template(#[from] minijinja::Error),
    #[error("serialization: {0}")]
    Serialization(String),
}

impl VaultError {
    /// Whether the search index was busy with another connection, which a later attempt
    /// can outlast; the previous snapshot is unchanged.
    pub fn is_search_index_busy(&self) -> bool {
        matches!(
            self,
            Self::SearchIndex(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }
}
