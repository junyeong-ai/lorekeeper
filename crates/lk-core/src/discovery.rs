use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScreeningDecision {
    Inspect,
    NotSelected,
    Defer,
}

impl ScreeningDecision {
    /// Whether the candidate is admitted for full-body reading, within the reading bounds of
    /// the work that admits it. A card the screener could not settle (`Defer`) is settled by
    /// that reading, so it never holds its subject back.
    pub fn admits_reading(self) -> bool {
        matches!(self, Self::Inspect | Self::Defer)
    }
}

/// Explicit lexical discovery instructions, never semantic identity or support.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryQuery {
    pub query: String,
    #[serde(default)]
    pub phrase: bool,
    #[serde(default)]
    pub spacing: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("discovery query must be nonblank, at most 4096 UTF-8 bytes and contain no NUL")]
pub struct InvalidDiscoveryQuery;

impl DiscoveryQuery {
    pub fn validate(&self) -> Result<(), InvalidDiscoveryQuery> {
        if self.query.trim().is_empty() || self.query.len() > 4096 || self.query.contains('\0') {
            return Err(InvalidDiscoveryQuery);
        }
        Ok(())
    }
}
