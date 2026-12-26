//! The vault a scheduled run last reconciled completely, as one digest under the workflow lease.
//! An absent or unreadable record matches no vault, so the next run reconciles.

use std::path::Path;

use miette::IntoDiagnostic;

const RECORD: &str = ".lorekeeper/reconciled-vault";

pub(super) fn load(root: &Path) -> Option<String> {
    std::fs::read_to_string(lk_vault::page_path(root, Path::new(RECORD)).ok()?).ok()
}

pub(super) fn save(root: &Path, vault: &str) -> miette::Result<()> {
    if load(root).as_deref() == Some(vault) {
        return Ok(());
    }
    let path = lk_vault::writable_page_path(root, Path::new(RECORD)).into_diagnostic()?;
    lk_core::fs::write_atomic(&path, vault.as_bytes(), Some(0o600)).into_diagnostic()
}
