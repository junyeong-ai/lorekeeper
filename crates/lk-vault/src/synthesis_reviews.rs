//! The open reviews a concept's published synthesis answered, as its page records them
//! (`llm_inputs.synthesis_reviews`, JSON text like every `llm_inputs` value).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::ReviewKind;

/// An open review as the published synthesis recorded it: its kind and authored revision, and
/// whether the synthesis referenced it. Records written before unreferenced reviews were kept
/// hold only referenced ones.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnsweredReview {
    pub kind: Option<ReviewKind>,
    pub revision: String,
    #[serde(default = "referenced")]
    pub referenced: bool,
    /// Whether a synthesis was already asked to correct the defect the review records, which an
    /// unreferenced review implies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attempted: bool,
}

fn referenced() -> bool {
    true
}

/// What a concept page's record holds, by each review's address.
pub enum SynthesisReviews {
    /// Published before references were recorded, or never synthesized.
    Absent,
    /// The page or its record cannot be read, which never decides that a synthesis is owed.
    Damaged,
    Recorded(BTreeMap<String, AnsweredReview>),
}

impl SynthesisReviews {
    /// The record of the concept page `raw`.
    pub fn read(raw: &str) -> Self {
        let Ok(page) = crate::parse_page(raw) else {
            return Self::Damaged;
        };
        let Some(recorded) = page
            .frontmatter
            .get(lk_core::frontmatter::field::LLM_INPUTS)
            .and_then(|inputs| inputs.get(lk_core::frontmatter::field::SYNTHESIS_REVIEWS))
        else {
            return Self::Absent;
        };
        let Some(Ok(recorded)) = recorded.as_str().map(|text| {
            lk_core::json::decode_object(text.as_bytes())
                .and_then(serde_json::from_value::<BTreeMap<String, AnsweredReview>>)
        }) else {
            return Self::Damaged;
        };
        // Every entry names a review page by its vault address and the source revision read; any
        // other value is a damaged record.
        if recorded.iter().all(|(path, recorded)| {
            lk_core::vault_path::is_page_address(path)
                && lk_core::concept::is_source_revision(&recorded.revision)
        }) {
            Self::Recorded(recorded)
        } else {
            Self::Damaged
        }
    }

    /// The reviews the synthesis read and left unreferenced: those it holds settled, which only
    /// an audit closes.
    pub fn settled(&self) -> BTreeSet<&str> {
        self.select(|review| !review.referenced)
    }

    /// The reviews whose defect a synthesis was already asked to correct.
    pub fn attempted(&self) -> BTreeSet<&str> {
        self.select(|review| !review.referenced || review.attempted)
    }

    fn select(&self, holds: impl Fn(&AnsweredReview) -> bool) -> BTreeSet<&str> {
        match self {
            Self::Recorded(recorded) => recorded
                .iter()
                .filter(|(_, review)| holds(review))
                .map(|(path, _)| path.as_str())
                .collect(),
            Self::Absent | Self::Damaged => BTreeSet::new(),
        }
    }
}
