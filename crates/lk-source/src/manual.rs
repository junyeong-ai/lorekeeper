//! User-curated inbox source. The user drops supported documents
//! into `<inbox_dir>` and `lore ingest` picks them
//! up through the same pipeline as automated sources — classify, concept
//! extraction, work-log routing.
//!
//! Archival is deferred to `archive_consumed_files()`, which the CLI calls only
//! after this source's page/request publication succeeds — so a
//! publication failure leaves files in the inbox for safe retry. Each file's
//! content-fingerprinted id makes a re-render idempotent.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;

use lk_core::event::RawItem;

use crate::{ExtractContext, Source, SourceError};

mod admission;
mod inventory;
mod retirement;
pub use admission::{ManualAdmission, ManualPublishedInput};
pub use inventory::ManualDependencyInventory;
pub use retirement::archive_verified_manual_originals;

pub struct ManualSource;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualParams {
    /// Directory the user drops files into. `~/` expands to the home directory,
    /// and a relative path resolves against the vault root — never the process
    /// CWD — so cron-scheduled and interactive runs read the same inbox
    /// (see [`resolve_inbox_dir`]).
    inbox_dir: PathBuf,
    /// File extensions the adapter consumes. Unknown extensions are left in
    /// place untouched so users can mix non-document files in the inbox without
    /// surprise deletion.
    #[serde(default)]
    extensions: Option<Vec<String>>,
    /// Archive consumed files under `<inbox_dir>/archived/{date}/` after the
    /// pipeline has written its pages.
    ///
    /// **Default: true** — archival is deferred to `archive_consumed_files()`,
    /// which the CLI calls only after durable page/request publication.
    /// Publication failure leaves entries available for an idempotent retry.
    #[serde(default = "default_archive")]
    archive_after_ingest: bool,
    #[serde(default)]
    pdf: Option<lk_core::content::PdfProjectionPolicy>,
    /// Bound an explicitly reserved admission turn, independently of inbox size.
    #[serde(default = "default_entry_limit")]
    max_entries_per_run: usize,
}

impl ManualParams {
    fn build_processing_config(
        &self,
        configured: Option<&lk_core::content::InputProcessingConfig>,
    ) -> Result<Option<lk_core::content::InputProcessingConfig>, SourceError> {
        let mut effective = configured.cloned();
        if let Some(policy) = &self.pdf {
            let documents = effective.as_mut().ok_or_else(|| {
                SourceError::InvalidParams("manual PDF policy requires ingest.documents".into())
            })?;
            if matches!(policy, lk_core::content::PdfProjectionPolicy::Visual { .. })
                && documents.vision.is_none()
            {
                return Err(SourceError::InvalidParams(
                    "manual PDF visual policy requires ingest.documents.vision".into(),
                ));
            }
            documents.pdf = Some(policy.clone());
            if let Some(ocr) = documents.ocr.as_mut() {
                ocr.pdf = false;
            }
        }
        Ok(effective)
    }

    fn selection(&self, extension: Option<&str>, ctx: &ExtractContext) -> ManualEntrySelection {
        if let Some(extensions) = &self.extensions {
            return if extension.is_some_and(|extension| {
                extensions
                    .iter()
                    .any(|value| value.eq_ignore_ascii_case(extension))
            }) {
                ManualEntrySelection::Eligible
            } else {
                ManualEntrySelection::Excluded
            };
        }
        let Some(format) = extension.and_then(lk_core::content::InputFormat::from_extension) else {
            return ManualEntrySelection::Unsupported;
        };
        if format.requires_processor() {
            let reason = match &ctx.documents {
                None => Some(UnprocessedReason::DocumentProcessorNotConfigured),
                Some(config)
                    if format.is_image() && config.ocr.is_none() && config.vision.is_none() =>
                {
                    Some(UnprocessedReason::ImageRecognitionNotConfigured)
                }
                Some(_) => None,
            };
            if let Some(reason) = reason {
                return ManualEntrySelection::Unprocessed { format, reason };
            }
        }
        ManualEntrySelection::Eligible
    }
}

enum ManualEntrySelection {
    Eligible,
    Unprocessed {
        format: lk_core::content::InputFormat,
        reason: UnprocessedReason,
    },
    Excluded,
    Unsupported,
}

fn default_archive() -> bool {
    true
}

fn default_entry_limit() -> usize {
    lk_core::manual_original::MAX_ORIGINAL_MEMBERS
}

pub fn entry_limit(params: &serde_json::Value) -> Result<usize, SourceError> {
    Ok(crate::parse_validated::<ManualParams>(params)?.max_entries_per_run)
}

#[derive(Debug, Default)]
pub struct ManualEntryInventory {
    pub eligible: BTreeSet<String>,
    pub unprocessed: Vec<UnprocessedInput>,
    pub excluded: BTreeSet<PathBuf>,
}

/// Classify direct files without capturing bytes or clipping the inventory.
pub fn entry_inventory(
    params: &serde_json::Value,
    ctx: &ExtractContext,
) -> Result<ManualEntryInventory, SourceError> {
    let params: ManualParams = crate::parse_validated(params)?;
    let mut effective = ctx.clone();
    effective.documents = params.build_processing_config(ctx.documents.as_ref())?;
    let inbox = resolve_inbox_dir(&params.inbox_dir, &ctx.vault_root, &ctx.vault_dirs)?;
    inventory_entries(&params, &effective, &inbox)
}

/// Enumerate eligible direct entries without capturing their bytes or clipping the inventory.
pub fn entry_names(
    params: &serde_json::Value,
    ctx: &ExtractContext,
) -> Result<BTreeSet<String>, SourceError> {
    Ok(entry_inventory(params, ctx)?.eligible)
}

fn inventory_entries(
    params: &ManualParams,
    ctx: &ExtractContext,
    inbox: &Path,
) -> Result<ManualEntryInventory, SourceError> {
    let mut inventory = ManualEntryInventory::default();
    for entry in std::fs::read_dir(inbox).map_err(|error| SourceError::Parse(error.to_string()))? {
        let entry = entry.map_err(|error| SourceError::Parse(error.to_string()))?;
        if !entry
            .file_type()
            .map_err(|error| SourceError::Parse(error.to_string()))?
            .is_file()
        {
            continue;
        }
        let path = entry.path();
        let extension = path.extension().and_then(|value| value.to_str());
        match params.selection(extension, ctx) {
            ManualEntrySelection::Eligible => {
                let name = entry.file_name().into_string().map_err(|_| {
                    SourceError::Parse("manual admission requires UTF-8 entry names".into())
                })?;
                inventory.eligible.insert(name);
            }
            ManualEntrySelection::Unprocessed { format, reason } => {
                inventory.unprocessed.push(UnprocessedInput {
                    path,
                    format,
                    reason,
                });
            }
            ManualEntrySelection::Excluded => {
                inventory.excluded.insert(path);
            }
            ManualEntrySelection::Unsupported => {}
        }
    }
    inventory
        .unprocessed
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(inventory)
}

pub async fn processing_revision(
    params: &serde_json::Value,
    ctx: &ExtractContext,
    format: lk_core::content::InputFormat,
) -> Result<String, SourceError> {
    let params: ManualParams = crate::parse_validated(params)?;
    let effective = params.build_processing_config(ctx.documents.as_ref())?;
    let decoder = crate::content::processing_recipe(format, effective.as_ref()).await?;
    let artifacts = [
        include_str!("manual.rs"),
        include_str!("manual_bundle.rs"),
        include_str!("../../lk-core/src/frontmatter.rs"),
        include_str!("../../lk-core/src/yaml.rs"),
    ]
    .map(lk_core::concept::file_revision);
    let recipe = serde_json::to_string(&(decoder, artifacts))
        .map_err(|error| SourceError::Parse(error.to_string()))?;
    Ok(lk_core::concept::file_revision(&recipe))
}

/// Validate this source's params at config-load time, before any I/O.
pub fn validate_params(params: &serde_json::Value) -> Result<(), SourceError> {
    crate::parse_validated::<ManualParams>(params).map(|_| ())
}

pub fn validate_processing(
    params: &serde_json::Value,
    documents: Option<&lk_core::content::InputProcessingConfig>,
) -> Result<(), SourceError> {
    let params: ManualParams = crate::parse_validated(params)?;
    params.build_processing_config(documents).map(|_| ())
}

/// Where a `manual` source reads from, resolved the way the adapter itself resolves it.
///
/// `lore fetch` writes into the same directory this scans, and the resolution is not a path
/// join: a `~` expands, a relative path anchors at the vault root rather than the process
/// CWD, and a path that reaches the vault root is refused. A caller re-deriving it would get
/// a different directory under a scheduler than under a shell.
pub fn inbox_dir(
    params: &serde_json::Value,
    vault_root: &Path,
    dirs: &lk_core::config::VaultDirs,
) -> Result<PathBuf, SourceError> {
    let p: ManualParams = crate::parse_validated(params)?;
    resolve_inbox_dir(&p.inbox_dir, vault_root, dirs)
}

impl crate::ValidatedParams for ManualParams {
    fn validate(&self) -> Result<(), SourceError> {
        if self.max_entries_per_run == 0 || self.max_entries_per_run > default_entry_limit() {
            return Err(SourceError::InvalidParams(
                "manual max_entries_per_run must be 1..=2048".into(),
            ));
        }
        if let Some(policy) = &self.pdf {
            policy
                .validate()
                .map_err(|error| SourceError::InvalidParams(error.to_string()))?;
        }
        // Enforced at consumption (both `extract` and `archive_consumed_files` route through
        // `parse_validated`), not just at the config boundary: an `inbox_dir` of `.` would
        // otherwise resolve to the vault root and the adapter would scan — and archive — vault
        // pages themselves.
        validate_inbox_dir(&self.inbox_dir)?;
        if self.extensions.as_ref().is_some_and(Vec::is_empty) {
            return Err(SourceError::InvalidParams(
                "manual `extensions` must list at least one file extension".into(),
            ));
        }
        for ext in self.extensions.iter().flatten() {
            if lk_core::content::InputFormat::from_extension(ext).is_none() {
                return Err(SourceError::InvalidParams(format!(
                    "unsupported manual extension '{ext}'; use supported document formats without a leading dot"
                )));
            }
        }
        Ok(())
    }
}

/// Reject any `inbox_dir` that could resolve to — or above — the vault root, where
/// the adapter would scan and (on success) ARCHIVE vault pages themselves. The check
/// is on path *components*, not a literal blacklist, so the whole escape class is closed
/// at once: a `..` component (`foo/..`, `../x`, `a/../..`) can climb to or past the root,
/// and a path with no `Normal` component (`""`, `.`, `./`, bare `/`) collapses onto the
/// base it joins. A valid inbox therefore has at least one real path segment and no
/// parent traversal — whether relative (anchored at the vault root) or absolute (its own
/// directory). Validating the raw configured path is sufficient: tilde expansion only
/// ever adds `Normal` components (an absolute home path), never a `..`. Mirrors the
/// component-based discipline of `lk_core`'s vault-dir validation rather than enumerating
/// bad strings.
fn validate_inbox_dir(inbox: &Path) -> Result<(), SourceError> {
    use std::path::Component;

    let mut has_normal = false;
    for component in inbox.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::ParentDir => {
                return Err(SourceError::InvalidParams(format!(
                    "manual `inbox_dir` ('{}') must not contain '..' — it could resolve \
                     above the vault root and scan/archive files outside a dedicated inbox",
                    inbox.display()
                )));
            }
            // RootDir / Prefix (absolute anchor) and CurDir are fine on their own; the
            // `has_normal` requirement below is what rejects a path that is ONLY those.
            _ => {}
        }
    }
    if !has_normal {
        return Err(SourceError::InvalidParams(format!(
            "manual `inbox_dir` ('{}') must name a dedicated directory: an empty, `.`, or \
             root-only path resolves to the vault root and would archive vault pages",
            inbox.display()
        )));
    }
    Ok(())
}

/// Resolve against the vault, keeping raw input separate from managed output and
/// private runtime state. Canonical prefixes also cover symlinks and first-run paths.
fn resolve_inbox_dir(
    configured: &Path,
    vault_root: &Path,
    dirs: &lk_core::config::VaultDirs,
) -> Result<PathBuf, SourceError> {
    let expanded = lk_core::config::expand_tilde(&configured.to_string_lossy());
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        vault_root.join(expanded)
    };

    let resolved_real = lk_core::fs::canonical_prefix(&resolved);
    let vault_real = lk_core::fs::canonical_prefix(vault_root);
    if resolved_real == vault_real || vault_real.starts_with(&resolved_real) {
        return Err(SourceError::InvalidParams(format!(
            "manual `inbox_dir` ('{}') resolves to the vault root or an ancestor of it \
             ('{}') — it would scan and archive the vault's own pages; point it at a \
             dedicated directory",
            configured.display(),
            vault_root.display()
        )));
    }
    for namespace in [
        &dirs.daily,
        &dirs.personal,
        &dirs.synthesis,
        &dirs.wiki,
        ".lorekeeper",
    ] {
        let managed = lk_core::fs::canonical_prefix(&vault_root.join(namespace));
        if resolved_real.starts_with(&managed) || managed.starts_with(&resolved_real) {
            return Err(SourceError::InvalidParams(format!(
                "manual `inbox_dir` ('{}') overlaps managed vault namespace ('{}'); \
                 use a dedicated input directory separate from managed pages and runtime state",
                configured.display(),
                vault_root.join(namespace).display()
            )));
        }
    }
    // Use the same verified location for capture, ownership and retirement, even
    // when the configured inbox (or an existing ancestor) is a directory alias.
    // canonical_prefix also leaves a first-run inbox available for creation.
    Ok(resolved_real)
}

impl ManualSource {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ManualSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Source for ManualSource {
    async fn extract(
        &self,
        params: &serde_json::Value,
        ctx: &ExtractContext,
    ) -> Result<Vec<RawItem>, SourceError> {
        Ok(capture_manual(params, ctx).await?.items)
    }
}

/// Read one inbox file into a `RawItem`, promoting its first root Markdown H1
/// when present and otherwise using the file stem.
#[cfg(test)]
async fn read_item(path: &Path) -> Result<RawItem, SourceError> {
    let root = path
        .parent()
        .ok_or_else(|| SourceError::Parse("manual entry has no parent".into()))?
        .canonicalize()
        .map_err(|e| SourceError::Parse(e.to_string()))?;
    let canonical = root.join(
        path.file_name()
            .ok_or_else(|| SourceError::Parse("manual filename".into()))?,
    );
    let capture = crate::manual_bundle::capture(&root, &canonical)?;
    let ctx = ExtractContext {
        target_date: jiff::civil::date(2026, 5, 24),
        timezone: jiff::tz::TimeZone::UTC,
        locale: Default::default(),
        identity: Default::default(),
        vault_root: root,
        vault_dirs: Default::default(),
        documents: None,
        projection_cache: None,
        originals: Default::default(),
        max_input_bytes: lk_core::config::IngestInputLimits::default()
            .max_source_bytes
            .get(),
    };
    read_captured_item(path, &capture, &ctx).await
}

async fn read_captured_item(
    path: &Path,
    capture: &lk_core::manual_original::ManualBundleCapture,
    ctx: &ExtractContext,
) -> Result<RawItem, SourceError> {
    let at = capture
        .manifest
        .members
        .iter()
        .position(|m| m.path == capture.manifest.entry)
        .ok_or_else(|| SourceError::Parse("missing manual entry".into()))?;
    let captured = &capture.contents[at];
    // Integrity hash of the file's raw bytes AS READ HERE. `archive_consumed_files` re-reads
    // the file and re-hashes before moving it: a mismatch means the file was swapped (same
    // name, new content) between extract and archive, so the new content has NOT been
    // materialized into the vault yet and must be left in the inbox for the next ingest —
    // never archived away on the strength of the path merely still existing.
    let source_hash = captured.revision().value.clone();

    // Convert HTML to Markdown so the vault stores clean content, not raw tags.
    // The user dropped this file deliberately, so when readability can't isolate an
    // article core, convert the whole page — there is no cleaner source to keep.
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let format = extension
        .as_deref()
        .and_then(lk_core::content::InputFormat::from_extension)
        .ok_or_else(|| SourceError::Parse("unsupported manual entry format".into()))?;
    let projection = if format.requires_processor() {
        Some(
            crate::content::project_file_with_cache(
                captured,
                format,
                ctx.documents.as_ref(),
                ctx.projection_cache.as_ref(),
            )
            .await?,
        )
    } else {
        None
    };
    let raw = if projection.is_none() {
        String::from_utf8(
            captured
                .read_bytes(projection_limit(ctx))
                .map_err(|error| SourceError::Parse(error.to_string()))?,
        )
        .map_err(|_| SourceError::Parse("manual text requires UTF-8".into()))?
    } else {
        String::new()
    };
    // A page states its title in `<title>` or its own heading, which the Markdown conversion
    // no longer carries; readability reads it while both are still visible.
    let mut readable_title = None;
    let body = match (extension.as_deref(), projection.as_ref()) {
        (_, Some(projection)) => crate::content::render_markdown(projection)?,
        (Some("html" | "htm"), _) => match readable_page(&raw) {
            Ok(article) => {
                readable_title = article.title;
                article.markdown
            }
            Err(error) => {
                tracing::warn!(file = %path.display(), %error, "manual: converting the whole page");
                crate::markdown::html_to_markdown(&raw)
            }
        },
        (Some("txt"), _) => crate::fetch::literal_markdown(&raw)?,
        _ => raw,
    };

    if body.len() > projection_limit(ctx) {
        return Err(SourceError::Parse(
            "manual derived Markdown exceeds the configured projection limit".into(),
        ));
    }
    let Some(mtime) = lk_core::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| jiff::Timestamp::from_second(d.as_secs() as i64).ok())
    else {
        return Err(SourceError::Parse(format!(
            "unreadable timestamp: {}",
            path.display()
        )));
    };

    // Fingerprint everything the file contributes to the vault — its frontmatter as well as
    // its prose — so re-dropping a file with the SAME name but EDITED content on the same day
    // yields a distinct `EventId`; the pipeline still reuses the document owned by this
    // source_file location and archives its prior evidence. An unchanged re-drop keeps a
    // stable event id. Taken before the split because the title and
    // the source address reach the page too: a re-fetch that corrected only the title would
    // otherwise dedup away and leave the page stating the old one.
    let fingerprint_input = serde_json::to_vec(&(
        &body,
        format,
        projection.as_ref().map(|projection| {
            (
                &projection.policy,
                &projection.packages,
                &projection.ocr,
                &projection.vision,
                &projection.pdf,
            )
        }),
    ))
    .map_err(|error| SourceError::Parse(error.to_string()))?;
    let fingerprint = blake3::hash(&fingerprint_input).to_hex().to_string();

    let (front, body) = if format == lk_core::content::InputFormat::Markdown {
        split_frontmatter(&body, path)
    } else {
        (None, body)
    };
    let (title, content) = match front
        .as_ref()
        .and_then(|f| f.get("title"))
        .and_then(|v| v.as_str())
    {
        Some(stated) => (stated.trim().to_string(), body.clone()),
        None => match readable_title {
            Some(stated) => (stated, body.clone()),
            None => split_title(&body, path),
        },
    };
    // Full filename (with extension) so `note.md` and `note.txt` get distinct ids.
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("manual")
        .to_string();
    let mut metadata = serde_json::json!({
        "source_file": path.display().to_string(),
        "source_hash": source_hash,
    });
    metadata["source_record"] = serde_json::json!({});
    metadata["source_record"]["input_format"] =
        serde_json::to_value(format).map_err(|error| SourceError::Parse(error.to_string()))?;
    if let Some(projection) = projection {
        metadata["source_record"]["projection"] = serde_json::json!({"policy": projection.policy, "packages": projection.packages, "ocr": projection.ocr, "vision": projection.vision, "pdf": projection.pdf, "warnings": projection.warnings});
    }
    metadata["source_record"][lk_core::manual_original::MANUAL_ORIGINAL_FIELD] =
        serde_json::to_value(capture.manifest.reference().map_err(SourceError::Parse)?)
            .map_err(|e| SourceError::Parse(e.to_string()))?;
    if let Some(front) = front.as_ref() {
        // Source provenance, not page authority: imported machine-looking keys and lifecycle
        // declarations stay inside the source namespace. The pipeline includes this record in
        // semantic input and the document page without promoting them to its own fields.
        metadata["source_record"]["manual_frontmatter"] = serde_json::json!(front.fields);
    }
    Ok(RawItem {
        labels: Vec::new(),
        external_id: Some(format!("manual:{file_name}:{fingerprint}")),
        title,
        body: content,
        // Where the document came from, where it says so. A file the user saved from the web
        // carries the page's address, and it is the citation a reader follows back — deriving
        // one from the filename instead would invent provenance.
        url: front
            .as_ref()
            .and_then(|f| f.get("source_url"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        author: None,
        timestamp: mtime,
        is_self: false,
        work: None,
        metadata,
    })
}

/// Separate a dropped file's frontmatter from its prose.
///
/// A note written in Obsidian carries frontmatter, and reading it as prose would render the
/// block into the vault page as text. A file whose leading `---` is not YAML has no
/// frontmatter — it is prose that happens to start with a rule — so it is kept whole and the
/// mismatch is reported rather than costing the user the file.
pub(super) fn split_frontmatter(
    raw: &str,
    path: &Path,
) -> (Option<lk_core::frontmatter::Frontmatter>, String) {
    let parts = lk_core::frontmatter::split_page(raw);
    if !parts.closed || parts.yaml.trim().is_empty() {
        return (None, raw.to_string());
    }
    match lk_core::frontmatter::parse_page(raw) {
        Ok(page) => {
            let offset = lk_core::frontmatter::body_offset(raw)
                .expect("parsed frontmatter has a closed original block");
            (Some(page.frontmatter), raw[offset..].to_owned())
        }
        Err(e) => {
            tracing::warn!(
                file = %path.display(),
                error = %e,
                "manual: leading `---` block is not YAML, reading the file as prose"
            );
            (None, raw.to_string())
        }
    }
}

/// Promote a first-block root H1 to a scalar title, preserving all other source bytes.
/// A dropped page's readable core, its references left as the page wrote them for the bundle
/// to resolve.
///
/// The bundle was captured from the page, so the core is kept only while it references nothing
/// the page does not: readability promotes lazy-image attributes into sources.
fn readable_page(raw: &str) -> Result<crate::fetch::ReadableArticle, SourceError> {
    crate::markdown::readable_article(raw, None, |core| {
        let (page, _) = crate::manual_bundle::html_references(raw);
        let (derived, _) = crate::manual_bundle::html_references(core);
        match derived
            .into_iter()
            .find(|reference| !page.contains(reference))
        {
            Some(reference) => Err(crate::fetch::NoArticle::IntroducedReference(reference).into()),
            None => Ok(crate::markdown::html_to_markdown(core)),
        }
    })
}

fn split_title(body: &str, path: &Path) -> (String, String) {
    use pulldown_cmark::{Event, HeadingLevel, Tag, TagEnd};

    let markdown = lk_core::markdown::MarkdownInput::from_text(body);
    let mut events = markdown.offset_events(lk_core::markdown::OPTIONS);
    if let Some((
        Event::Start(Tag::Heading {
            level: HeadingLevel::H1,
            ..
        }),
        range,
    )) = events.next()
    {
        // Match document-outline titles: inline text/code supply the scalar value;
        // markup and destinations do not. Multiline Setext headings remain one scalar.
        let mut title = String::new();
        for (event, _) in events {
            match event {
                Event::Text(text) | Event::Code(text) => title.push_str(&text),
                Event::SoftBreak | Event::HardBreak => title.push(' '),
                Event::End(TagEnd::Heading(_)) => break,
                _ => {}
            }
        }
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if !title.is_empty() {
            // The parser starts at the heading marker/text after its legal indentation.
            // That indentation belongs to the removed heading, not the next source block.
            let start = body[..range.start]
                .rfind(['\r', '\n'])
                .map_or(0, |line_end| line_end + 1);
            let mut content = body[..start].to_owned();
            content.push_str(&body[range.end..]);
            return (title, content);
        }
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .replace(['_', '-'], " ");
    (stem, body.to_string())
}

/// Move every consumed inbox file into `<inbox>/archived/{date}/` after the pipeline
/// durably published pages and their semantic requests. Unchanged-byte checks preserve
/// edited inputs; any publication failure leaves entries available for retry.
pub fn archive_consumed_files(
    params: &serde_json::Value,
    events: &[lk_core::event::Event],
    ctx: &ExtractContext,
) -> Result<(), SourceError> {
    archive_consumed_with_captures(params, events, &[], ctx)
}

fn archive_consumed_with_captures(
    params: &serde_json::Value,
    events: &[lk_core::event::Event],
    captures: &[lk_core::manual_original::ManualBundleCapture],
    ctx: &ExtractContext,
) -> Result<(), SourceError> {
    let p: ManualParams = crate::parse_validated(params)?;
    if !p.archive_after_ingest || events.is_empty() {
        return Ok(());
    }
    let inbox = resolve_inbox_dir(&p.inbox_dir, &ctx.vault_root, &ctx.vault_dirs)?;
    let archive_dir = inbox.join("archived").join(ctx.target_date.to_string());
    let inbox_real = lk_core::fs::canonicalize(&inbox)
        .map_err(|e| SourceError::Parse(format!("resolve inbox: {e}")))?;
    let archive_real = lk_core::fs::canonical_prefix(&archive_dir);
    if archive_real == inbox_real || !archive_real.starts_with(&inbox_real) {
        return Err(SourceError::InvalidParams(
            "manual archive directory must remain within its inbox".into(),
        ));
    }
    std::fs::create_dir_all(&archive_dir)
        .map_err(|e| SourceError::Parse(format!("create archive dir: {e}")))?;
    for event in events {
        let Some(src_str) = event.metadata.get("source_file").and_then(|v| v.as_str()) else {
            continue;
        };
        let src = std::path::PathBuf::from(src_str);
        if src
            .parent()
            .and_then(|parent| lk_core::fs::canonicalize(parent).ok())
            .as_ref()
            != Some(&inbox_real)
        {
            continue;
        }
        if !lk_core::fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_file()) {
            continue;
        }
        // Re-read and re-hash: only archive the EXACT bytes we extracted. If the file is gone,
        // unreadable, or its content changed since extract (a same-name mid-run swap), skip it —
        // the next ingest will pick up whatever is there now. This is what makes "archive only
        // after the vault write succeeded" honest: we never evict content we didn't materialize.
        let borrowed = captures
            .iter()
            .find(|capture| capture.source_file == src_str)
            .and_then(|capture| {
                capture
                    .manifest
                    .members
                    .iter()
                    .position(|member| member.path == capture.manifest.entry)
                    .map(|index| &capture.contents[index])
            });
        let owned = if borrowed.is_none() {
            let Ok(file) = std::fs::File::open(&src) else {
                continue;
            };
            let Ok(captured) = lk_core::captured_file::CapturedFile::capture(
                file,
                ctx.originals.max_entry_bytes.get(),
            ) else {
                continue;
            };
            Some(captured)
        } else {
            None
        };
        let current = borrowed
            .or(owned.as_ref())
            .expect("entry has borrowed or owned capture");
        let expected_hash = event.metadata.get("source_hash").and_then(|v| v.as_str());
        if expected_hash != Some(current.revision().value.as_str())
            || !original_unchanged(&src, current)
        {
            tracing::warn!(
                file = %src.display(),
                "manual: inbox file changed since extract; leaving it for the next ingest"
            );
            continue;
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        if let Err(e) = preserve_captured_archive(&archive_dir, name, current) {
            tracing::warn!(file = %src.display(), error = %e, "manual: archive failed; retaining inbox original");
            continue;
        }
        // Publication can take time: do not clear a replacement that arrived while preserving
        // the extracted bytes. The archive is already durable, so retaining the input on an
        // uncertain read is safe and a later ingest can retry.
        let still_consumed = original_unchanged(&src, current);
        if still_consumed {
            if let Err(e) = std::fs::remove_file(&src) {
                tracing::warn!(file = %src.display(), error = %e, "manual: failed to remove archived inbox file");
            }
        } else {
            tracing::warn!(file = %src.display(), "manual: inbox file changed during archival; retaining it");
        }
    }
    Ok(())
}

fn original_unchanged(path: &Path, captured: &lk_core::captured_file::CapturedFile) -> bool {
    use std::io::Read;
    lk_core::fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_file() && metadata.len() == captured.byte_len() as u64
    }) && std::fs::File::open(path)
        .and_then(|file| {
            lk_core::captured_file::hash_reader(file.take(captured.byte_len() as u64 + 1))
        })
        .is_ok_and(|(bytes, revision)| {
            bytes == captured.byte_len() && &revision == captured.revision()
        })
}

#[cfg(test)]
fn preserve_archive(
    archive_dir: &Path,
    name: &std::ffi::OsStr,
    contents: &[u8],
) -> std::io::Result<PathBuf> {
    let captured = lk_core::captured_file::CapturedFile::capture(contents, contents.len())?;
    preserve_captured_archive(archive_dir, name, &captured)
}

/// Every candidate is checked by exclusive publication, including suffix candidates. A hash
/// narrows a name; it never authorizes overwriting bytes already held at that address.
fn preserve_captured_archive(
    archive_dir: &Path,
    name: &std::ffi::OsStr,
    contents: &lk_core::captured_file::CapturedFile,
) -> std::io::Result<PathBuf> {
    let hash = &contents.revision().value;
    let name_path = Path::new(name);
    let stem = name_path.file_stem().unwrap_or(name).to_string_lossy();
    let extension = name_path.extension().map(|ext| ext.to_string_lossy());
    let mut suffix_len = None;
    loop {
        let dest = match suffix_len {
            None => archive_dir.join(name),
            Some(n) => {
                let suffix = if n <= hash.len() {
                    hash[..n].to_owned()
                } else {
                    format!("{hash}-{}", n - hash.len())
                };
                // The original may already consume the filesystem's 255-byte component
                // budget. Reserve the suffix/extension first and truncate only at a UTF-8
                // boundary; an unusually long configured extension uses a digest address.
                let ending = match extension.as_ref() {
                    Some(ext) => format!(".{suffix}.{ext}"),
                    None => format!(".{suffix}"),
                };
                let candidate = if ending.len() < 255 {
                    let mut keep = stem.len().min(255 - ending.len());
                    while !stem.is_char_boundary(keep) {
                        keep -= 1;
                    }
                    format!("{}{ending}", &stem[..keep])
                } else {
                    format!("archive.{suffix}.raw")
                };
                archive_dir.join(candidate)
            }
        };
        match lk_core::fs::publish_exclusive_from(&dest, contents.reader()?, Some(0o600))? {
            lk_core::fs::PublishOutcome::Created | lk_core::fs::PublishOutcome::Reused => {
                return Ok(dest);
            }
            lk_core::fs::PublishOutcome::Occupied => {
                suffix_len = Some(suffix_len.map_or(8, |n| n + 2));
            }
        }
    }
}

/// One bounded manual source capture, retained beside the source's planned pages.
pub struct ManualExtraction {
    pub items: Vec<RawItem>,
    /// Includes refused projections so their dependencies still protect other entries.
    pub originals: Vec<lk_core::manual_original::ManualBundleCapture>,
    /// Per-entry refusal remains visible to the CLI even when other entries succeeded.
    pub failures: Vec<String>,
    pub unprocessed: Vec<UnprocessedInput>,
    pub deferred: Vec<String>,
    projection_limit: usize,
    max_input_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnprocessedInput {
    pub path: PathBuf,
    pub format: lk_core::content::InputFormat,
    pub reason: UnprocessedReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnprocessedReason {
    DocumentProcessorNotConfigured,
    ImageRecognitionNotConfigured,
}

impl std::fmt::Display for UnprocessedReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DocumentProcessorNotConfigured => "ingest.documents is not configured",
            Self::ImageRecognitionNotConfigured => {
                "image recognition requires ingest.documents.ocr or ingest.documents.vision"
            }
        })
    }
}
impl ManualExtraction {
    fn new(ctx: &ExtractContext) -> Self {
        Self {
            items: Vec::new(),
            originals: Vec::new(),
            failures: Vec::new(),
            unprocessed: Vec::new(),
            deferred: Vec::new(),
            projection_limit: projection_limit(ctx),
            max_input_bytes: ctx.max_input_bytes,
        }
    }
    pub fn project_links(&mut self, documents: &Path) -> Result<(), SourceError> {
        let attempted = self.items.len();
        let originals = self
            .originals
            .iter()
            .map(|capture| (capture.source_file.as_str(), capture))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut input_budget = lk_core::input::InputBudget::new(self.max_input_bytes);
        let mut input_error = None;
        self.items.retain_mut(|item| {
            if input_error.is_some() {
                return false;
            }
            let source_file = item.metadata.get("source_file").and_then(|v| v.as_str());
            let projected = (|| {
                let capture = source_file
                    .and_then(|source_file| originals.get(source_file))
                    .ok_or_else(|| SourceError::Parse("manual entry has no captured original".into()))?;
                let path = Path::new(&capture.source_file);
                let root = lk_core::fs::canonicalize(path
                    .parent()
                    .ok_or_else(|| SourceError::Parse("manual parent".into()))?)
                    .map_err(|e| SourceError::Parse(e.to_string()))?;
                let entry = root.join(
                    path.file_name()
                        .ok_or_else(|| SourceError::Parse("manual filename".into()))?,
                );
                crate::manual_bundle::project_links(
                    &item.body,
                    &root,
                    &entry,
                    capture,
                    documents,
                    self.projection_limit,
                )
            })();
            match projected {
                Ok(body) => {
                    item.body = body;
                    if let Err(error) = input_budget.admit(item) {
                        input_error = Some(error);
                        return false;
                    }
                    true
                }
                Err(error) => {
                    tracing::warn!(file = ?source_file, %error, "manual: entry projection refused; retaining input");
                    self.failures.push(match source_file {
                        Some(path) => format!("{path}: {error}"),
                        None => error.to_string(),
                    });
                    false
                }
            }
        });
        if let Some(error) = input_error {
            return Err(error.into());
        }
        crate::require_any_observation("inbox file", self.items.len(), attempted)?;
        if self.items.iter().map(|item| item.body.len()).sum::<usize>()
            > lk_core::manual_original::MAX_MANUAL_BATCH_BYTES
        {
            return Err(SourceError::Parse(
                "manual projected source batch exceeds 256 MiB; use a smaller self-contained batch"
                    .into(),
            ));
        }
        Ok(())
    }
    pub fn byte_len(&self) -> usize {
        self.originals
            .iter()
            .map(lk_core::manual_original::ManualBundleCapture::byte_len)
            .sum()
    }
}

fn projection_limit(ctx: &ExtractContext) -> usize {
    ctx.documents
        .as_ref()
        .map(|config| config.max_output_bytes.get())
        .unwrap_or(lk_core::manual_original::MAX_ORIGINAL_ENTRY_BYTES)
}

async fn capture_entry(
    root: &Path,
    path: &Path,
    ctx: &ExtractContext,
    remaining: usize,
) -> Result<(RawItem, lk_core::manual_original::ManualBundleCapture), SourceError> {
    let canonical = root.join(
        path.file_name()
            .ok_or_else(|| SourceError::Parse("manual entry has no filename".into()))?,
    );
    let mut capture = crate::manual_bundle::capture_with_limits(
        root,
        &canonical,
        remaining,
        &ctx.originals,
        projection_limit(ctx),
    )?;
    capture.source_file = path.display().to_string();
    let item = read_captured_item(path, &capture, ctx).await?;
    Ok((item, capture))
}

fn admit_batch_input(
    budget: &mut lk_core::input::InputBudget,
    item: &impl serde::Serialize,
) -> Result<bool, SourceError> {
    match budget.admit(item) {
        Ok(()) => Ok(true),
        Err(lk_core::input::InputError::Limit { .. }) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Capture only an explicitly reserved admission turn. `deferred` names capacity
/// refusals within this turn; omitted inventory entries remain outside its scope.
/// This operation never establishes complete inbox coverage or retires input.
pub async fn capture_manual_batch(
    params: &serde_json::Value,
    ctx: &ExtractContext,
    entries: &[String],
    documents: &Path,
) -> Result<ManualExtraction, SourceError> {
    let params: ManualParams = crate::parse_validated(params)?;
    if entries.len() > params.max_entries_per_run {
        return Err(SourceError::InvalidParams(
            "manual admission turn exceeds max_entries_per_run".into(),
        ));
    }
    let mut names = BTreeSet::new();
    for name in entries {
        lk_core::manual_original::validate_member_path(name).map_err(SourceError::InvalidParams)?;
        if Path::new(name).components().count() != 1 || !names.insert(name) {
            return Err(SourceError::InvalidParams(
                "manual admission requires unique direct entry names".into(),
            ));
        }
    }
    let mut effective = ctx.clone();
    effective.documents = params.build_processing_config(ctx.documents.as_ref())?;
    let ctx = &effective;
    let inbox = resolve_inbox_dir(&params.inbox_dir, &ctx.vault_root, &ctx.vault_dirs)?;
    let root =
        lk_core::fs::canonicalize(&inbox).map_err(|error| SourceError::Parse(error.to_string()))?;
    let available = inventory_entries(&params, ctx, &inbox)?.eligible;
    if entries.iter().any(|name| !available.contains(name)) {
        return Err(SourceError::InvalidParams(
            "manual admission names an entry outside the current selected inbox inventory".into(),
        ));
    }
    let mut result = ManualExtraction::new(ctx);
    let mut originals = 0usize;
    let mut members = 0usize;
    let mut derived = 0usize;
    let mut budget = lk_core::input::InputBudget::new(ctx.max_input_bytes);
    for name in entries {
        let path = inbox.join(name);
        let observation = async {
            let (mut item, capture) =
                capture_entry(&root, &path, ctx, ctx.originals.max_source_bytes.get()).await?;
            item.body = crate::manual_bundle::project_links(
                &item.body,
                &root,
                &root.join(name),
                &capture,
                documents,
                projection_limit(ctx),
            )?;
            Ok::<_, SourceError>((item, capture))
        }
        .await;
        let (item, capture) = match observation {
            Ok(value) => value,
            Err(error) => {
                result.failures.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let next_originals = originals.saturating_add(capture.byte_len());
        let next_members = members.saturating_add(capture.manifest.members.len());
        let next_derived = derived.saturating_add(item.body.len());
        let mut next_budget = budget.clone();
        let input_fit = admit_batch_input(&mut next_budget, &item)?;
        if next_originals > ctx.originals.max_source_bytes.get()
            || next_members > 8192
            || next_derived > lk_core::manual_original::MAX_MANUAL_BATCH_BYTES
            || !input_fit
        {
            result.deferred.push(name.clone());
            continue;
        }
        budget = next_budget;
        originals = next_originals;
        members = next_members;
        derived = next_derived;
        result.items.push(item);
        result.originals.push(capture);
    }
    Ok(result)
}

fn current_member(root: &Path, relative: &Path) -> Result<Option<PathBuf>, SourceError> {
    match crate::manual_bundle::direct_member(root, relative) {
        Ok(path) => Ok(Some(path)),
        Err(failure) => {
            // direct_member intentionally exposes only the source error surface.
            // Inspect a refusal with typed IO errors so unreadable data cannot
            // masquerade as a changed/missing member that was actually checked.
            let mut path = root.to_path_buf();
            for component in relative.components() {
                path.push(component);
                match lk_core::fs::symlink_metadata(&path) {
                    Ok(metadata)
                        if metadata.file_type().is_symlink()
                            || (!metadata.is_file() && !metadata.is_dir()) =>
                    {
                        return Ok(None);
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(SourceError::Parse(error.to_string())),
                }
            }
            if !lk_core::fs::metadata(&path)
                .map_err(|error| SourceError::Parse(error.to_string()))?
                .is_file()
            {
                return Ok(None);
            }
            Err(failure)
        }
    }
}

/// Compare every preserved bundle member with its current inbox bytes without decoding.
/// Manifest paths are inbox-relative; the `files/` store prefix belongs only to references.
pub fn original_current(
    inbox: &Path,
    manifest: &lk_core::manual_original::ManualBundleManifest,
) -> Result<bool, SourceError> {
    use std::io::Read;

    manifest.validate().map_err(SourceError::Parse)?;
    let root = match lk_core::fs::canonicalize(inbox) {
        Ok(root) => root,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(SourceError::Parse(error.to_string())),
    };
    if !lk_core::fs::metadata(&root)
        .map_err(|error| SourceError::Parse(error.to_string()))?
        .is_dir()
    {
        return Ok(false);
    }
    for member in &manifest.members {
        let relative = Path::new(&member.path);
        let Some(path) = current_member(&root, relative)? else {
            return Ok(false);
        };
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(SourceError::Parse(error.to_string())),
        };
        let metadata = lk_core::fs::file_metadata(&file)
            .map_err(|error| SourceError::Parse(error.to_string()))?;
        if !metadata.is_file() || metadata.len() != member.bytes as u64 {
            return Ok(false);
        }
        let (bytes, revision) =
            lk_core::captured_file::hash_reader(file.take(member.bytes as u64 + 1))
                .map_err(|error| SourceError::Parse(error.to_string()))?;
        if bytes != member.bytes
            || revision != member.revision
            || current_member(&root, relative)?.is_none()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub async fn capture_manual(
    params: &serde_json::Value,
    ctx: &ExtractContext,
) -> Result<ManualExtraction, SourceError> {
    let p: ManualParams = crate::parse_validated(params)?;
    let mut effective_context = ctx.clone();
    effective_context.documents = p.build_processing_config(ctx.documents.as_ref())?;
    let ctx = &effective_context;
    let inbox = resolve_inbox_dir(&p.inbox_dir, &ctx.vault_root, &ctx.vault_dirs)?;
    let root = lk_core::fs::canonicalize(&inbox)
        .map_err(|e| SourceError::Parse(format!("read inbox: {e}")))?;
    let mut result = ManualExtraction::new(ctx);
    let mut total = 0usize;
    let mut total_members = 0usize;
    let mut total_derived = 0usize;
    let mut attempted = 0;
    let mut input_budget = lk_core::input::InputBudget::new(ctx.max_input_bytes);
    let mut entries = std::fs::read_dir(&inbox)
        .map_err(|e| SourceError::Parse(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SourceError::Parse(e.to_string()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let kind = lk_core::fs::symlink_metadata(&path)
            .map_err(|e| SourceError::Parse(e.to_string()))?
            .file_type();
        if !kind.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|s| s.to_str());
        match p.selection(ext, ctx) {
            ManualEntrySelection::Eligible => {}
            ManualEntrySelection::Unprocessed { format, reason } => {
                result.unprocessed.push(UnprocessedInput {
                    path,
                    format,
                    reason,
                });
                continue;
            }
            ManualEntrySelection::Excluded | ManualEntrySelection::Unsupported => continue,
        }
        attempted += 1;
        if attempted > lk_core::manual_original::MAX_ORIGINAL_MEMBERS {
            return Err(SourceError::Parse(
                "manual batch exceeds 2048 entries; split the inbox batch".into(),
            ));
        }
        let observation = capture_entry(
            &root,
            &path,
            ctx,
            ctx.originals.max_source_bytes.get().saturating_sub(total),
        )
        .await;
        match observation {
            Ok((item, capture)) => {
                total_members += capture.manifest.members.len();
                total_derived += item.body.len();
                if total_members > 8192
                    || total_derived > lk_core::manual_original::MAX_MANUAL_BATCH_BYTES
                {
                    return Err(SourceError::Parse("manual source batch exceeds 8192 member records or 256 MiB derived text; use a smaller self-contained batch".into()));
                }
                total = total.checked_add(capture.byte_len()).ok_or_else(|| {
                    SourceError::Parse("manual source batch size overflow".into())
                })?;
                if total > ctx.originals.max_source_bytes.get() {
                    return Err(SourceError::Parse(
                        "manual source batch exceeds ingest.originals.max_source_bytes".into(),
                    ));
                }
                input_budget.admit(&item)?;
                result.items.push(item);
                result.originals.push(capture);
            }
            Err(error) => {
                tracing::warn!(file=%path.display(),error=%error,"manual: entry refused; retaining input");
                result.failures.push(format!("{}: {error}", path.display()));
            }
        }
    }
    crate::require_any_observation("inbox file", result.items.len(), attempted)?;
    Ok(result)
}

/// Optional input retirement is never the original store. Assets are never removed.
pub fn archive_manual_originals(
    params: &serde_json::Value,
    events: &[lk_core::event::Event],
    captures: &[lk_core::manual_original::ManualBundleCapture],
    ctx: &ExtractContext,
) -> Result<(), SourceError> {
    let filtered: Vec<_> = events
        .iter()
        .filter(|event| {
            let Some(path) = event.metadata.get("source_file").and_then(|v| v.as_str()) else {
                return false;
            };
            let Some(capture) = captures.iter().find(|c| c.source_file == path) else {
                return false;
            };
            if captures.iter().any(|other| other.manifest.entry!=capture.manifest.entry && other.manifest.members.iter().any(|member|member.path==capture.manifest.entry)) {
                tracing::warn!(file=path,"manual: entry is another bundle's dependency; retaining it as a shared attachment");
                return false;
            }
            if !capture.manifest.unsupported.is_empty() {
                tracing::warn!(
                    file = path,
                    "manual: original retained; unsupported dependency constructs"
                );
                return false;
            }
            let Some(parent) = Path::new(path).parent() else {
                return false;
            };
            let Ok(root) = lk_core::fs::canonicalize(parent) else {
                return false;
            };
            if !crate::manual_bundle::unchanged(&root, capture) {
                tracing::warn!(
                    file = path,
                    "manual: original bundle changed; retaining input"
                );
                return false;
            }
            true
        })
        .cloned()
        .collect();
    archive_consumed_with_captures(params, &filtered, captures, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
    }

    fn new_capture_context(vault_root: PathBuf) -> ExtractContext {
        ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: Default::default(),
            identity: Default::default(),
            vault_root,
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        }
    }

    #[tokio::test]
    async fn entry_inventory_distinguishes_capability_gaps_and_explicit_exclusions_without_decoding()
     {
        let root = TempDir::new().unwrap();
        let inbox = root.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        for (name, bytes) in [
            ("note.md", b"# Note\n\nRetained source.\n".as_slice()),
            ("source.PDF", b"not decoded".as_slice()),
            ("image.PnG", b"not decoded".as_slice()),
            ("unknown.bin", b"untouched".as_slice()),
            ("README", b"untouched".as_slice()),
        ] {
            std::fs::write(inbox.join(name), bytes).unwrap();
        }
        let params = serde_json::json!({"inbox_dir":"inbox"});
        let mut context = new_capture_context(root.path().to_owned());
        let first = entry_inventory(&params, &context).unwrap();
        assert_eq!(first.eligible, BTreeSet::from(["note.md".into()]));
        assert_eq!(first.unprocessed.len(), 2);
        assert!(
            first
                .unprocessed
                .iter()
                .all(|input| input.reason == UnprocessedReason::DocumentProcessorNotConfigured)
        );
        assert!(first.excluded.is_empty());
        let captured = capture_manual(&params, &context).await.unwrap();
        assert_eq!(captured.unprocessed, first.unprocessed);
        assert_eq!(captured.items.len(), 1);

        context.documents =
            Some(serde_json::from_value(serde_json::json!({"python":"/not-invoked"})).unwrap());
        let native = entry_inventory(&params, &context).unwrap();
        assert_eq!(
            native.eligible,
            BTreeSet::from(["note.md".into(), "source.PDF".into()])
        );
        assert_eq!(native.unprocessed.len(), 1);
        assert_eq!(
            native.unprocessed[0].reason,
            UnprocessedReason::ImageRecognitionNotConfigured
        );
        context.documents.as_mut().unwrap().ocr = Some(
            serde_json::from_value(
                serde_json::json!({"tessdata_dir":"/not-read","languages":["eng"]}),
            )
            .unwrap(),
        );
        let recognized = entry_inventory(&params, &context).unwrap();
        assert_eq!(recognized.eligible.len(), 3);
        assert!(recognized.unprocessed.is_empty());

        let documents = context.documents.as_mut().unwrap();
        documents.ocr = None;
        documents.vision = Some(serde_json::from_value(serde_json::json!({"engine":"paddle-ocr-vl","python":"/not-invoked","vlm_python":"/not-invoked","models_dir":"/not-read"})).unwrap());
        let visual = entry_inventory(&params, &context).unwrap();
        assert_eq!(visual.eligible, recognized.eligible);
        assert!(visual.unprocessed.is_empty());

        context.documents = None;
        for extension in ["md", "PDF"] {
            let filtered = entry_inventory(
                &serde_json::json!({"inbox_dir":"inbox","extensions":[extension]}),
                &context,
            )
            .unwrap();
            assert_eq!(
                filtered.eligible,
                BTreeSet::from([if extension == "md" {
                    "note.md"
                } else {
                    "source.PDF"
                }
                .into()])
            );
            assert!(filtered.unprocessed.is_empty());
            assert_eq!(filtered.excluded.len(), 4);
        }
        assert_eq!(
            std::fs::read(inbox.join("source.PDF")).unwrap(),
            b"not decoded"
        );
    }

    mod bounded_admission {
        use super::*;

        fn setup() -> (TempDir, ExtractContext, serde_json::Value) {
            let temp = TempDir::new().unwrap();
            std::fs::create_dir(temp.path().join("inbox")).unwrap();
            let context = new_capture_context(temp.path().to_path_buf());
            (temp, context, serde_json::json!({"inbox_dir":"inbox"}))
        }

        fn names(entries: &[&str]) -> Vec<String> {
            entries.iter().map(|entry| (*entry).into()).collect()
        }

        async fn batch(
            params: &serde_json::Value,
            ctx: &ExtractContext,
            entries: &[&str],
        ) -> ManualExtraction {
            capture_manual_batch(params, ctx, &names(entries), Path::new("wiki/documents"))
                .await
                .unwrap()
        }

        #[test]
        fn configuration_limits_explicit_turns_without_clipping_inventory() {
            for value in [serde_json::json!(1), serde_json::json!(2048)] {
                let params = serde_json::json!({"inbox_dir":"inbox","max_entries_per_run":value});
                validate_params(&params).unwrap();
                assert_eq!(
                    entry_limit(&params).unwrap(),
                    value.as_u64().unwrap() as usize
                );
            }
            for value in [
                serde_json::json!(0),
                serde_json::json!(2049),
                serde_json::json!(-1),
                serde_json::json!(1.5),
                serde_json::json!(true),
                serde_json::json!("1"),
                serde_json::Value::Null,
            ] {
                assert!(
                    validate_params(&serde_json::json!({
                        "inbox_dir":"inbox", "max_entries_per_run":value
                    }))
                    .is_err()
                );
            }
        }

        #[tokio::test]
        async fn inventory_beyond_2048_can_be_captured_in_complete_reserved_turns() {
            let (temp, ctx, mut params) = setup();
            params["max_entries_per_run"] = serde_json::json!(1024);
            for index in 0..2049 {
                write(
                    &temp.path().join(format!("inbox/{index:04}.md")),
                    "Observed source.",
                );
            }
            let inventory = entry_names(&params, &ctx).unwrap();
            assert_eq!(inventory.len(), 2049);
            let inventory = inventory.into_iter().collect::<Vec<_>>();
            let mut observed = BTreeSet::new();
            for entries in inventory.chunks(1024) {
                let result =
                    capture_manual_batch(&params, &ctx, entries, Path::new("wiki/documents"))
                        .await
                        .unwrap();
                assert_eq!(result.items.len(), entries.len());
                assert_eq!(result.originals.len(), entries.len());
                assert!(result.failures.is_empty());
                assert!(result.deferred.is_empty());
                observed.extend(
                    result
                        .originals
                        .iter()
                        .map(|capture| capture.manifest.entry.clone()),
                );
            }
            assert_eq!(observed.len(), 2049);
            assert_eq!(entry_names(&params, &ctx).unwrap().len(), 2049);
            assert!(!temp.path().join(".lorekeeper").exists());
        }

        #[tokio::test]
        async fn closures_keep_shared_attachments_entry_links_and_cycles_indivisible() {
            let (temp, ctx, params) = setup();
            let inbox = temp.path().join("inbox");
            write(
                &inbox.join("a.md"),
                "# A\n\n[B](b.md)\n![shared](asset.png)\n",
            );
            write(
                &inbox.join("b.md"),
                "# B\n\n[A](a.md)\n![shared](asset.png)\n",
            );
            std::fs::write(inbox.join("asset.png"), b"preserved binary attachment").unwrap();
            let mut observed = BTreeSet::new();
            for entry in ["a.md", "b.md"] {
                let result = batch(&params, &ctx, &[entry]).await;
                assert_eq!(result.items.len(), 1);
                assert!(result.failures.is_empty());
                let capture = &result.originals[0];
                assert_eq!(capture.manifest.members.len(), 3);
                assert_eq!(capture.contents.len(), 3);
                assert!(original_current(&inbox, &capture.manifest).unwrap());
                assert!(
                    result.items[0]
                        .body
                        .contains(".lorekeeper/evidence/manual/")
                );
                observed.insert(capture.manifest.entry.clone());
            }
            assert_eq!(observed, BTreeSet::from(["a.md".into(), "b.md".into()]));
            let inventory = ManualDependencyInventory::capture(&inbox, 4096).unwrap();
            assert!(inventory.is_referenced("a.md"));
            assert!(inventory.is_referenced("b.md"));
            assert_eq!(
                std::fs::read(inbox.join("asset.png")).unwrap(),
                b"preserved binary attachment"
            );
        }

        #[tokio::test]
        async fn refused_closures_do_not_block_later_independent_entries() {
            let (temp, mut ctx, params) = setup();
            let inbox = temp.path().join("inbox");
            write(&inbox.join("a-malformed.md"), "[missing](absent.png)");
            write(&inbox.join("b-oversized.md"), "[large](large.bin)");
            std::fs::write(inbox.join("large.bin"), vec![0; 4097]).unwrap();
            write(&inbox.join("c-good.md"), "# Good\n\nAn independent source.");
            ctx.originals.max_entry_bytes = std::num::NonZeroUsize::new(4096).unwrap();
            ctx.originals.max_member_bytes = std::num::NonZeroUsize::new(4096).unwrap();
            ctx.originals.max_source_bytes = std::num::NonZeroUsize::new(4096).unwrap();
            let result = batch(
                &params,
                &ctx,
                &["a-malformed.md", "b-oversized.md", "c-good.md"],
            )
            .await;
            assert_eq!(result.items.len(), 1);
            assert_eq!(result.items[0].title, "Good");
            assert_eq!(result.failures.len(), 2);
            assert!(
                result
                    .failures
                    .iter()
                    .any(|failure| failure.contains("a-malformed.md"))
            );
            assert!(
                result
                    .failures
                    .iter()
                    .any(|failure| failure.contains("b-oversized.md"))
            );
            assert!(result.deferred.is_empty());
            assert_eq!(result.originals[0].manifest.entry, "c-good.md");
            assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 4);
        }

        #[tokio::test]
        async fn capacity_defers_whole_entries_and_later_fitting_entries_progress() {
            let (temp, ctx, params) = setup();
            let inbox = temp.path().join("inbox");
            for (entry, size) in [("a.md", 800), ("b.md", 1600), ("c.md", 100)] {
                write(&inbox.join(entry), &"x".repeat(size));
            }
            let mut sizes = Vec::new();
            for entry in ["a.md", "b.md", "c.md"] {
                let result = batch(&params, &ctx, &[entry]).await;
                sizes.push(serde_json::to_vec(&result.items[0]).unwrap().len());
            }
            assert!(sizes[1] <= sizes[0] + sizes[2]);
            for original_limit in [false, true] {
                let mut bounded = ctx.clone();
                if original_limit {
                    bounded.originals.max_entry_bytes = std::num::NonZeroUsize::new(2048).unwrap();
                    bounded.originals.max_member_bytes = std::num::NonZeroUsize::new(2048).unwrap();
                    bounded.originals.max_source_bytes = std::num::NonZeroUsize::new(2048).unwrap();
                } else {
                    bounded.max_input_bytes = sizes[0] + sizes[2];
                }
                let result = batch(&params, &bounded, &["a.md", "b.md", "c.md"]).await;
                assert_eq!(result.deferred, names(&["b.md"]));
                assert!(result.failures.is_empty());
                assert_eq!(result.items.len(), 2);
                assert_eq!(
                    result
                        .originals
                        .iter()
                        .map(|capture| capture.manifest.entry.as_str())
                        .collect::<Vec<_>>(),
                    vec!["a.md", "c.md"]
                );
                let next = batch(&params, &bounded, &["b.md"]).await;
                assert_eq!(next.items.len(), 1);
                assert!(next.deferred.is_empty());
                assert!(next.failures.is_empty());
            }
        }

        #[tokio::test]
        async fn explicit_turns_refuse_duplicates_foreign_names_and_over_limit_selections() {
            let (temp, ctx, mut params) = setup();
            write(&temp.path().join("inbox/a.md"), "A source");
            write(&temp.path().join("inbox/b.txt"), "Another source");
            std::fs::create_dir(temp.path().join("inbox/directory.md")).unwrap();
            for entries in [
                names(&["a.md", "a.md"]),
                names(&["../a.md"]),
                names(&["/a.md"]),
                names(&["nested/a.md"]),
                names(&["C:/a.md"]),
                names(&["absent.md"]),
                names(&["directory.md"]),
            ] {
                assert!(matches!(
                    capture_manual_batch(&params, &ctx, &entries, Path::new("wiki/documents"))
                        .await,
                    Err(SourceError::InvalidParams(_))
                ));
            }
            params["extensions"] = serde_json::json!(["md"]);
            assert!(
                capture_manual_batch(
                    &params,
                    &ctx,
                    &names(&["b.txt"]),
                    Path::new("wiki/documents")
                )
                .await
                .is_err()
            );
            params["extensions"] = serde_json::Value::Null;
            params["max_entries_per_run"] = serde_json::json!(1);
            assert!(
                capture_manual_batch(
                    &params,
                    &ctx,
                    &names(&["a.md", "b.txt"]),
                    Path::new("wiki/documents")
                )
                .await
                .is_err()
            );
            assert_eq!(
                capture_manual(&params, &ctx).await.unwrap().items.len(),
                2,
                "the legacy full capture retains its established behavior"
            );
        }

        #[test]
        fn input_serialization_errors_propagate_instead_of_becoming_capacity_deferrals() {
            struct InvalidInput;
            impl serde::Serialize for InvalidInput {
                fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                    Err(serde::ser::Error::custom("invalid input fixture"))
                }
            }
            let mut budget = lk_core::input::InputBudget::new(1024);
            assert!(matches!(
                admit_batch_input(&mut budget, &InvalidInput),
                Err(SourceError::Input(
                    lk_core::input::InputError::Serialization
                ))
            ));
            assert_eq!(budget.bytes(), 0);
            let mut budget = lk_core::input::InputBudget::new(1);
            assert!(!admit_batch_input(&mut budget, &"too large").unwrap());
            assert_eq!(budget.bytes(), 0);
        }

        #[tokio::test]
        async fn current_original_checks_all_exact_member_bytes_without_decoding() {
            let (temp, ctx, params) = setup();
            let inbox = temp.path().join("inbox");
            std::fs::create_dir(inbox.join("files")).unwrap();
            write(&inbox.join("a.md"), "[member](files/asset.bin)");
            std::fs::write(inbox.join("files/asset.bin"), b"first bytes").unwrap();
            let result = batch(&params, &ctx, &["a.md"]).await;
            let manifest = &result.originals[0].manifest;
            assert!(original_current(&inbox, manifest).unwrap());
            std::fs::write(inbox.join("files/asset.bin"), b"other bytes").unwrap();
            assert!(
                !original_current(&inbox, manifest).unwrap(),
                "equal byte lengths still require exact hashes"
            );
            std::fs::write(inbox.join("files/asset.bin"), b"first bytes").unwrap();
            assert!(
                original_current(&inbox, manifest).unwrap(),
                "a real files/ directory must not be stripped"
            );
            std::fs::remove_file(inbox.join("files/asset.bin")).unwrap();
            assert!(!original_current(&inbox, manifest).unwrap());
            std::fs::create_dir(inbox.join("files/asset.bin")).unwrap();
            assert!(!original_current(&inbox, manifest).unwrap());
            let mut invalid = manifest.clone();
            invalid.members[0].path = "../outside".into();
            assert!(original_current(&inbox, &invalid).is_err());
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn current_original_refuses_symlink_members_and_propagates_unreadable_files() {
            use std::os::unix::fs::{PermissionsExt, symlink};

            let (temp, ctx, params) = setup();
            let inbox = temp.path().join("inbox");
            write(&inbox.join("a.md"), "[member](asset.bin)");
            std::fs::write(inbox.join("asset.bin"), b"preserved").unwrap();
            let result = batch(&params, &ctx, &["a.md"]).await;
            let manifest = &result.originals[0].manifest;
            std::fs::rename(inbox.join("asset.bin"), inbox.join("renamed.bin")).unwrap();
            symlink(inbox.join("renamed.bin"), inbox.join("asset.bin")).unwrap();
            assert!(!original_current(&inbox, manifest).unwrap());
            std::fs::remove_file(inbox.join("asset.bin")).unwrap();
            std::fs::rename(inbox.join("renamed.bin"), inbox.join("asset.bin")).unwrap();
            std::fs::set_permissions(
                inbox.join("asset.bin"),
                std::fs::Permissions::from_mode(0o0),
            )
            .unwrap();
            if std::fs::File::open(inbox.join("asset.bin")).is_err() {
                assert!(original_current(&inbox, manifest).is_err());
            }
            std::fs::set_permissions(
                inbox.join("asset.bin"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn plain_text_entry_preserves_literal_markup_through_projection() {
        use pulldown_cmark::{Event, Parser, Tag};

        let tmp = TempDir::new().unwrap();
        let inbox = tmp.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        let text = "[example](missing.md)\n<img src='missing.png'>\n[drive](C:/outside.txt)\n";
        write(&inbox.join("examples.TXT"), text);
        let ctx = new_capture_context(tmp.path().to_path_buf());
        let params = serde_json::json!({"inbox_dir": "inbox"});
        let mut captured = capture_manual(&params, &ctx).await.unwrap();
        captured.project_links(Path::new("wiki/documents")).unwrap();
        assert!(captured.failures.is_empty());
        assert_eq!(captured.items.len(), 1);
        let mut visible = String::new();
        for event in Parser::new(&captured.items[0].body) {
            match event {
                Event::Start(Tag::Link { .. } | Tag::Image { .. })
                | Event::Html(_)
                | Event::InlineHtml(_) => panic!("plain text became markup"),
                Event::Text(text) => visible.push_str(&text),
                _ => {}
            }
        }
        assert!(visible.contains("[example](missing.md)"));
        assert!(visible.contains("<img src='missing.png'>"));
        assert!(visible.contains("[drive](C:/outside.txt)"));
        assert_eq!(captured.originals[0].manifest.members.len(), 1);
    }

    #[tokio::test]
    async fn link_projection_isolates_entries_and_keeps_failed_dependency_captures() {
        let tmp = TempDir::new().unwrap();
        let inbox = tmp.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        write(
            &inbox.join("a-refused.md"),
            "# Refused\n\n<a href='b-good.md'>Shared entry</a>\n",
        );
        write(&inbox.join("b-good.md"), "# Good\n\n![chart](asset.png)\n");
        write(
            &inbox.join("c-refused.md"),
            "# Refused too\n\n<img src='asset.png'>\n",
        );
        write(
            &inbox.join("d-other.md"),
            "# Other\n\n![chart](asset.png)\n",
        );
        std::fs::write(inbox.join("asset.png"), b"opaque attachment").unwrap();
        let ctx = new_capture_context(tmp.path().to_path_buf());
        let params = serde_json::json!({"inbox_dir": "inbox", "extensions": ["md"]});
        let mut captured = capture_manual(&params, &ctx).await.unwrap();
        captured.project_links(Path::new("wiki/documents")).unwrap();
        assert_eq!(captured.failures.len(), 2);
        assert!(captured.failures[0].contains("a-refused.md"));
        assert!(captured.failures[1].contains("c-refused.md"));
        assert_eq!(captured.originals.len(), 4);
        assert!(
            captured.originals[0]
                .manifest
                .members
                .iter()
                .any(|member| member.path == "b-good.md")
        );
        assert_eq!(
            captured
                .items
                .iter()
                .map(|item| item.title.as_str())
                .collect::<Vec<_>>(),
            ["Good", "Other"]
        );
        for item in &captured.items {
            let capture = captured
                .originals
                .iter()
                .find(|capture| item.metadata["source_file"] == capture.source_file)
                .unwrap();
            let reference = capture.manifest.reference().unwrap();
            let base = reference.manifest_path.rsplit_once('/').unwrap().0;
            assert!(item.body.contains(&format!("../../{base}/files/asset.png")));
        }

        let events = captured
            .items
            .iter()
            .map(|item| lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: item.url.clone(),
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            })
            .collect::<Vec<_>>();
        archive_manual_originals(&params, &events, &captured.originals, &ctx).unwrap();
        assert!(
            inbox.join("b-good.md").exists(),
            "a refused entry still owns its dependency"
        );
        assert!(inbox.join("a-refused.md").exists());
        assert!(inbox.join("c-refused.md").exists());
        assert!(inbox.join("asset.png").exists());
        assert!(!inbox.join("d-other.md").exists());
        assert!(inbox.join("archived/2026-05-24/d-other.md").exists());
    }

    #[tokio::test]
    async fn all_link_projection_failures_are_not_an_empty_success() {
        let tmp = TempDir::new().unwrap();
        let inbox = tmp.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        write(&inbox.join("refused.md"), "<img src='asset.png'>");
        std::fs::write(inbox.join("asset.png"), b"opaque attachment").unwrap();
        let ctx = new_capture_context(tmp.path().to_path_buf());
        let params = serde_json::json!({"inbox_dir": "inbox", "extensions": ["md"]});
        let mut captured = capture_manual(&params, &ctx).await.unwrap();
        assert!(matches!(
            captured.project_links(Path::new("wiki/documents")),
            Err(SourceError::NothingObserved { attempted: 1, .. })
        ));
        assert!(captured.items.is_empty());
        assert_eq!(captured.failures.len(), 1);
        assert_eq!(captured.originals.len(), 1);
        assert!(inbox.join("refused.md").exists());
    }

    async fn one_item(dir: &Path) -> RawItem {
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let params = serde_json::json!({ "inbox_dir": dir, "archive_after_ingest": false });
        let mut items = ManualSource::new().extract(&params, &ctx).await.unwrap();
        assert_eq!(items.len(), 1);
        items.remove(0)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inbox_alias_capture_keeps_one_owner_and_preserves_originals_on_retirement() {
        for archive in [false, true] {
            let tmp = TempDir::new().unwrap();
            let vault = tmp.path().join("vault");
            let inbox = vault.join("inbox");
            let alias = vault.join("inbox-alias");
            std::fs::create_dir_all(&inbox).unwrap();
            std::os::unix::fs::symlink(&inbox, &alias).unwrap();
            let entry = inbox.join("report.md");
            let raw = "---\ntitle: Report\nsource_file: authored-location\ncreated: 2001-01-01\n---\nCapacity is two.\n";
            write(&entry, raw);
            let timestamp: jiff::Timestamp = "2026-05-24T12:00:00Z".parse().unwrap();
            std::fs::File::open(&entry)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_secs(timestamp.as_second() as u64),
                )
                .unwrap();
            let ctx = ExtractContext {
                target_date: jiff::civil::date(2026, 5, 24),
                timezone: jiff::tz::TimeZone::UTC,
                locale: Default::default(),
                identity: Default::default(),
                vault_root: vault,
                vault_dirs: Default::default(),
                documents: None,
                projection_cache: None,
                originals: Default::default(),
                max_input_bytes: lk_core::config::IngestInputLimits::default()
                    .max_source_bytes
                    .get(),
            };
            let direct_params =
                serde_json::json!({"inbox_dir": "inbox", "archive_after_ingest": archive});
            let alias_params =
                serde_json::json!({"inbox_dir": "inbox-alias", "archive_after_ingest": archive});
            let direct = capture_manual(&direct_params, &ctx).await.unwrap();
            let through_alias = capture_manual(&alias_params, &ctx).await.unwrap();
            assert_eq!(
                direct.items.len(),
                1,
                "an actual eligible entry must be read"
            );
            assert_eq!(through_alias.items.len(), 1);
            let item = &through_alias.items[0];
            assert_eq!(item.timestamp, timestamp);
            assert_eq!(item.metadata, direct.items[0].metadata);
            assert_eq!(
                item.metadata["source_file"],
                entry.canonicalize().unwrap().to_str().unwrap()
            );
            assert_eq!(
                item.metadata["source_record"]["manual_frontmatter"]["source_file"],
                "authored-location"
            );
            assert_eq!(
                through_alias.originals[0].manifest,
                direct.originals[0].manifest
            );
            assert_eq!(std::fs::read(&entry).unwrap(), raw.as_bytes());
            let event = lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            };
            archive_manual_originals(&alias_params, &[event], &through_alias.originals, &ctx)
                .unwrap();
            assert_eq!(entry.exists(), !archive);
            let retained = if archive {
                inbox.join("archived/2026-05-24/report.md")
            } else {
                entry
            };
            assert_eq!(std::fs::read(retained).unwrap(), raw.as_bytes());
        }
    }

    #[cfg(unix)]
    #[test]
    fn missing_inbox_bootstraps_below_a_verified_alias_parent() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        let alias = tmp.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let vault = alias.join("new-vault");
        let params = serde_json::json!({"inbox_dir": "new/inbox"});
        let resolved = inbox_dir(&params, &vault, &Default::default()).unwrap();
        assert_eq!(
            resolved,
            real.canonicalize().unwrap().join("new-vault/new/inbox")
        );
        assert!(!resolved.exists(), "resolution must not create the inbox");
        std::fs::create_dir_all(&resolved).unwrap();
        assert_eq!(resolved.canonicalize().unwrap(), resolved);
    }

    #[test]
    fn archive_checks_occupied_suffixes_instead_of_overwriting_originals() {
        let tmp = TempDir::new().unwrap();
        let raw = b"newly collected original";
        let hash = blake3::hash(raw).to_hex();
        let name = std::ffi::OsStr::new("note.md");
        write(&tmp.path().join(name), "first original");
        let occupied_suffix = tmp.path().join(format!("note.{}.md", &hash[..8]));
        write(
            &occupied_suffix,
            "another original whose filename happens to match the suffix",
        );
        let destination = preserve_archive(tmp.path(), name, raw).unwrap();
        assert_ne!(destination, occupied_suffix);
        assert_eq!(std::fs::read(&destination).unwrap(), raw);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(name)).unwrap(),
            "first original"
        );
        assert_eq!(
            std::fs::read_to_string(&occupied_suffix).unwrap(),
            "another original whose filename happens to match the suffix"
        );
        assert_eq!(
            preserve_archive(tmp.path(), name, raw).unwrap(),
            destination
        );
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 3);
    }

    #[test]
    fn archive_collision_with_maximum_length_filename_keeps_original_and_retries_stably() {
        let tmp = TempDir::new().unwrap();
        for (i, filename) in [
            format!("{}.md", "a".repeat(252)),
            format!("{}.md", "가".repeat(84)),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(filename.len(), 255);
            let dir = tmp.path().join(i.to_string());
            std::fs::create_dir(&dir).unwrap();
            write(&dir.join(&filename), "previous original");
            let raw = b"new exact raw original";
            let destination = preserve_archive(&dir, std::ffi::OsStr::new(&filename), raw).unwrap();
            assert!(destination.file_name().unwrap().to_str().unwrap().len() <= 255);
            assert_eq!(std::fs::read(&destination).unwrap(), raw);
            assert_eq!(
                std::fs::read_to_string(dir.join(&filename)).unwrap(),
                "previous original"
            );
            assert_eq!(
                preserve_archive(&dir, std::ffi::OsStr::new(&filename), raw).unwrap(),
                destination
            );
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        }
    }

    #[test]
    fn concurrent_archivers_preserve_each_distinct_original() {
        let tmp = TempDir::new().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let dir = tmp.path().to_owned();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let raw = format!("distinct raw original {i}");
                    barrier.wait();
                    let destination =
                        preserve_archive(&dir, std::ffi::OsStr::new("note.md"), raw.as_bytes())
                            .unwrap();
                    (destination, raw)
                })
            })
            .collect();
        let mut destinations = std::collections::HashSet::new();
        for handle in handles {
            let (destination, raw) = handle.join().unwrap();
            assert_eq!(std::fs::read_to_string(&destination).unwrap(), raw);
            assert!(destinations.insert(destination));
        }
        assert_eq!(destinations.len(), 8);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 8);
    }

    #[tokio::test]
    async fn unreadable_eligible_files_are_not_a_quiet_inbox() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), [0xff, 0xfe]).unwrap();
        std::fs::write(tmp.path().join("b.md"), [0x80]).unwrap();
        let params = serde_json::json!({"inbox_dir": tmp.path()});
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        assert!(matches!(
            ManualSource::new().extract(&params, &ctx).await,
            Err(SourceError::NothingObserved { attempted: 2, .. })
        ));
        // Partial failures retain the readable observations.
        write(&tmp.path().join("good.md"), "# Good\nReadable.");
        let items = ManualSource::new().extract(&params, &ctx).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Good");
        // Unsupported files and nested files are not failed read attempts.
        std::fs::remove_file(tmp.path().join("a.txt")).unwrap();
        std::fs::remove_file(tmp.path().join("b.md")).unwrap();
        std::fs::remove_file(tmp.path().join("good.md")).unwrap();
        std::fs::write(tmp.path().join("binary.zip"), [0xff]).unwrap();
        std::fs::create_dir(tmp.path().join("nested")).unwrap();
        std::fs::write(tmp.path().join("nested/bad.txt"), [0xff]).unwrap();
        assert!(
            ManualSource::new()
                .extract(&params, &ctx)
                .await
                .unwrap()
                .is_empty()
        );
        std::fs::write(tmp.path().join("binary.pdf"), [0xff]).unwrap();
        let retained = capture_manual(&params, &ctx).await.unwrap();
        assert!(retained.items.is_empty());
        assert_eq!(retained.unprocessed.len(), 1);
        assert!(retained.failures.is_empty());
        let params = serde_json::json!({"inbox_dir":tmp.path(), "extensions":["PDF"]});
        assert!(matches!(
            ManualSource::new().extract(&params, &ctx).await,
            Err(SourceError::NothingObserved { attempted: 1, .. })
        ));
    }

    #[tokio::test]
    async fn html_conversion_uses_the_same_case_insensitive_extension_as_selection() {
        let tmp = TempDir::new().unwrap();
        let html = "<html><body><h1>Heading</h1><p>Retained paragraph.</p></body></html>";
        let lower = tmp.path().join("lower.html");
        let upper = tmp.path().join("upper.HTML");
        write(&lower, html);
        write(&upper, html);
        let lower = read_item(&lower).await.unwrap();
        let upper = read_item(&upper).await.unwrap();
        assert_eq!(upper.body, lower.body);
        assert!(upper.body.contains("Retained paragraph."));
        assert!(!upper.body.contains("<html>"));
    }

    fn saved_page(article_extra: &str) -> String {
        let paragraph = "Retries back off with jitter so callers do not synchronize. ".repeat(12);
        format!(
            "<html><head><title>Retry budgets in practice</title></head><body>\
             <nav><a href=\"https://example.com/\">Site navigation</a></nav><article>\
             <h1>Retry budgets in practice</h1><p>{paragraph}</p>{article_extra}</article>\
             </body></html>"
        )
    }

    /// A saved web page names itself in `<title>`, which the Markdown conversion drops; the
    /// filename is only what the browser chose to save it as. Its local references stay
    /// relative for the bundle to resolve.
    #[tokio::test]
    async fn an_html_entry_takes_its_readable_core_and_the_title_its_page_states() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("saved_page_123.html");
        write(
            &path,
            &saved_page("<p><img src=\"saved_files/chart.png\" alt=\"chart\"></p>"),
        );
        std::fs::create_dir(tmp.path().join("saved_files")).unwrap();
        std::fs::write(tmp.path().join("saved_files/chart.png"), b"png").unwrap();
        let item = read_item(&path).await.unwrap();
        assert_eq!(item.title, "Retry budgets in practice");
        assert!(item.body.contains("Retries back off with jitter"));
        assert!(item.body.contains("saved_files/chart.png"));
        assert!(!item.body.contains("Site navigation"));
    }

    #[test]
    fn a_readable_core_that_references_what_the_page_does_not_is_refused() {
        let promoted = saved_page("<p><img data-src=\"/images/lazy.png\" alt=\"lazy\"></p>");
        assert!(matches!(
            readable_page(&promoted),
            Err(SourceError::NoArticle(
                crate::fetch::NoArticle::IntroducedReference(reference)
            )) if reference == "/images/lazy.png"
        ));
        assert!(readable_page(&saved_page("")).is_ok());
    }

    /// What a file states about itself belongs in the fields the page is built from, not in
    /// the prose it renders — an Obsidian note dropped here used to have its whole frontmatter
    /// block read into the vault as body text.
    #[tokio::test]
    async fn a_files_frontmatter_states_its_title_and_address_rather_than_becoming_prose() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("note.md"),
            "---\ntitle: \"Stated title\"\nsource_url: \"https://example.com/a\"\n---\n\nbody line\n",
        );
        let item = one_item(tmp.path()).await;
        assert_eq!(item.title, "Stated title");
        assert_eq!(item.url.as_deref(), Some("https://example.com/a"));
        assert_eq!(item.body.trim(), "body line");
    }

    #[tokio::test]
    async fn original_frontmatter_is_source_provenance_not_machine_authority() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("note.md");
        write(
            &path,
            "---\ntitle: History\ncreated: 2025-01-02\nstatus: superseded\nllm_inputs: {summary_done: forged}\nsource_identity: {repository: forged, document: forged}\nnested: {items: [1, true, null]}\n---\nOriginal prose.\n",
        );
        let item = read_item(&path).await.unwrap();
        let expected =
            lk_core::frontmatter::parse_page(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            item.metadata["source_record"]["manual_frontmatter"],
            serde_json::json!(expected.frontmatter.fields)
        );
        assert_eq!(
            item.metadata["source_record"]["manual_frontmatter"]["status"],
            "superseded"
        );
        assert_eq!(
            item.metadata["source_record"]["manual_frontmatter"]["created"],
            "2025-01-02"
        );
        assert!(item.metadata.get("source_identity").is_none());
        assert!(item.metadata.get("llm_inputs").is_none());
        assert!(item.metadata["source_record"].get("status").is_none());
        assert!(item.body.contains("Original prose."));
        // Invalid/non-mapping YAML remains prose using the shared parser's existing rule.
        write(&tmp.path().join("scalar.md"), "---\na scalar\n---\nBody.");
        let scalar = read_item(&tmp.path().join("scalar.md")).await.unwrap();
        assert!(scalar.body.contains("a scalar"));
        assert!(
            scalar.metadata["source_record"]
                .get("manual_frontmatter")
                .is_none()
        );
        assert!(
            scalar.metadata["source_record"]
                .get("manual_original")
                .is_some()
        );
    }

    /// Whether a file HAS frontmatter is `parse_page`'s question and no other — every vault
    /// page is read by it, and a second rule here would be a second answer. So a block that
    /// will not parse is not frontmatter, and the file is prose that happens to open with a
    /// rule: kept whole rather than costing the user the lines above the fence.
    #[tokio::test]
    async fn a_leading_block_that_will_not_parse_is_not_frontmatter() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("note.md"),
            "---\ntitle: \"unterminated\n: also broken\n---\n\nbody\n",
        );
        let item = one_item(tmp.path()).await;
        assert!(
            item.body.contains(": also broken"),
            "nothing above the fence may be dropped: {}",
            item.body
        );
        assert!(item.url.is_none());
    }

    /// The id has to move when anything the page will state moves. A re-fetch that corrected
    /// only the title leaves the prose identical, and an id taken over the prose alone would
    /// dedup it away against the page still stating the old one.
    #[tokio::test]
    async fn correcting_only_the_title_is_a_distinct_observation() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("note.md");
        write(&path, "---\ntitle: \"Old\"\n---\n\nsame body\n");
        let before = one_item(tmp.path()).await.external_id;
        write(&path, "---\ntitle: \"Corrected\"\n---\n\nsame body\n");
        let after = one_item(tmp.path()).await.external_id;
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn extracts_markdown_with_h1_title() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("note.md"), "# My Note\n\nbody line\n");

        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": false,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "My Note");
        assert!(items[0].body.contains("body line"));
    }

    #[test]
    fn title_promotion_preserves_remaining_source_bytes() {
        for (source, expected_title, expected_body) in [
            (
                "# Title\n\n    [literal](missing.md)\n    second line\n",
                "Title",
                "\n    [literal](missing.md)\n    second line\n",
            ),
            (
                "\r\n  # **운영** `Title` &amp; [label](https://example.com) ###\r\n\r\n\tcode\r\n\r\n<pre>\n\nkept\n</pre>\r",
                "운영 Title & label",
                "\r\n\r\n\tcode\r\n\r\n<pre>\n\nkept\n</pre>\r",
            ),
            ("# EOF", "EOF", ""),
            ("# EOF ###", "EOF", ""),
            ("#\tTabbed\nBody\n", "Tabbed", "Body\n"),
            ("Title\n=====\n\n    code\n", "Title", "\n    code\n"),
            (
                "First *line*\r\nsecond `line`\r\n======\r\n\r\n    code\r\n",
                "First line second line",
                "\r\n    code\r\n",
            ),
            ("Title\n=====", "Title", ""),
            ("\r# CR\r\r    code\r", "CR", "\r\r    code\r"),
            (
                "# CR\r\r```text\r# Literal\r```\r\rBody\r",
                "CR",
                "\r```text\r# Literal\r```\r\rBody\r",
            ),
            ("# One&#10;Two\nBody", "One Two", "Body"),
        ] {
            let (title, body) = split_title(source, Path::new("fallback_note.md"));
            assert_eq!(title, expected_title, "{source:?}");
            assert_eq!(body, expected_body, "{source:?}");
        }
    }

    #[test]
    fn title_promotion_requires_a_nonempty_first_root_h1() {
        for source in [
            "    # This is code, not a title\n    print(1)\n",
            "```markdown\n# Literal\n```\n",
            "```markdown\r# Literal\r```\r\r# Later\r",
            "```markdown\r\n# Literal\r```\n\r# Later\r\n",
            "> # Quoted\n> paragraph\n",
            "- # Listed\n  paragraph\n",
            "Opening paragraph.\n\n# Later\nBody\n",
            "<!-- before -->\n# Later\nBody\n",
            "## H2\nBody\n",
            "# \n\nBody\n",
        ] {
            let (title, body) = split_title(source, Path::new("fallback_note.md"));
            assert_eq!(title, "fallback note", "{source:?}");
            assert_eq!(body, source, "{source:?}");
        }
    }

    #[tokio::test]
    async fn title_promotion_respects_literal_text_html_and_decoder_structure() {
        let temp = TempDir::new().unwrap();
        let text = temp.path().join("plain_note.txt");
        write(&text, "# Literal title\n\n    [literal](missing.md)\n");
        let item = read_item(&text).await.unwrap();
        assert_eq!(item.title, "plain note");
        assert!(lk_core::link::extract_page_links(&item.body).is_empty());

        let html = temp.path().join("converted.html");
        let source = "<h1>Converted <em>title</em></h1><pre><code># literal\n\nkept\n</code></pre>";
        let converted = crate::markdown::html_to_markdown(source);
        let (title, body) = split_title(&converted, &html);
        assert_eq!(title, "Converted title");
        assert!(body.contains("# literal\n\nkept\n"));
        write(&html, source);
        let item = read_item(&html).await.unwrap();
        // Readability may remove the HTML title; its remaining code is never a title.
        assert_eq!(item.title, "converted");
        assert!(item.body.contains("# literal\n\nkept\n"));

        let projection = serde_json::from_value(serde_json::json!({
            "policy": lk_core::content::PROJECTION_POLICY,
            "format": "docx", "packages": {}, "warnings": [],
            "units": [{"location": {"kind": "document"}, "method": "native",
                "representation": "markdown", "text": "# Decoded heading\n\nBody\n"}],
        }))
        .unwrap();
        let decoded = crate::content::render_markdown(&projection).unwrap();
        let (title, body) = split_title(&decoded, Path::new("native_note.docx"));
        assert_eq!(title, "native note");
        assert_eq!(body, decoded);
    }

    #[tokio::test]
    async fn frontmatter_separation_preserves_original_body_bytes() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("source.md");
        for prefix in [
            "---\ntitle: Stated\nexample: |\n  # YAML heading\n  ```\n---\n",
            "\u{feff}---\r\ntitle: Stated\r\nexample: |\r\n  # YAML heading\r\n  ```\r\n---\r\n",
        ] {
            let body = "\r\n    # Code heading\r\n    [literal](missing.md)\r\n\r\n<pre>\n\nkept\r\n</pre>\r";
            let raw = format!("{prefix}{body}");
            let (frontmatter, content) = split_frontmatter(&raw, &path);
            assert_eq!(content, body);
            assert_eq!(
                frontmatter.unwrap().get("title").and_then(|v| v.as_str()),
                Some("Stated")
            );
            write(&path, &raw);
            let item = read_item(&path).await.unwrap();
            assert_eq!(item.body, body);
            assert_eq!(item.title, "Stated");
            assert_eq!(
                item.metadata["source_hash"],
                blake3::hash(raw.as_bytes()).to_hex().to_string()
            );
        }
    }

    #[tokio::test]
    async fn falls_back_to_file_stem_when_no_h1() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("my_topic.txt"), "raw content");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": false,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "my topic");
    }

    #[tokio::test]
    async fn extract_rejects_unsafe_inbox_dir_at_consumption() {
        // The `inbox_dir` invariant is enforced in `extract` itself, not only in the
        // offline `validate_params`: `.` resolves to the vault root, where the adapter
        // would scan — and archive — vault pages. `extract` routes params through
        // `parse_validated`, so it rejects the unsafe config before touching the disk.
        let src = ManualSource::new();
        let params = serde_json::json!({ "inbox_dir": ".", "extensions": ["md"] });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let err = src.extract(&params, &ctx).await.unwrap_err();
        assert!(
            matches!(err, SourceError::InvalidParams(_)),
            "extract must reject an unsafe inbox_dir at consumption, got {err:?}"
        );
    }

    #[tokio::test]
    async fn archives_consumed_files() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("a.md"), "# A\n\nx");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": true,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        // After extract(), file is still in inbox (archival is deferred).
        assert!(tmp.path().join("a.md").exists());

        // Build minimal Event structs carrying the source_file metadata.
        let events: Vec<lk_core::event::Event> = items
            .iter()
            .map(|item| lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            })
            .collect();

        archive_consumed_files(&params, &events, &ctx).unwrap();
        assert!(!tmp.path().join("a.md").exists());
        assert!(tmp.path().join("archived/2026-05-24/a.md").exists());
    }

    #[tokio::test]
    async fn archives_every_scanned_file() {
        // Every file the run consumed is archived so nothing lingers in the inbox to be
        // re-scanned on the next run.
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("one.md"), "# One\n\nx");
        write(&tmp.path().join("two.md"), "# Two\n\ny");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": true,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        let events: Vec<lk_core::event::Event> = items
            .iter()
            .map(|item| lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            })
            .collect();
        archive_consumed_files(&params, &events, &ctx).unwrap();

        // Every scanned file is gone from the inbox top level and present under
        // archived/ — nothing lingers to be re-scanned.
        assert!(!tmp.path().join("one.md").exists());
        assert!(!tmp.path().join("two.md").exists());
        assert!(tmp.path().join("archived/2026-05-24/one.md").exists());
        assert!(tmp.path().join("archived/2026-05-24/two.md").exists());
    }

    #[tokio::test]
    async fn archive_skips_file_swapped_since_extract() {
        // A same-name file replaced with NEW content between extract and archive must NOT be
        // archived — its new content was never materialized into the vault. The integrity hash
        // catches the swap and leaves the file in the inbox for the next ingest.
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("a.md"), "# A\n\noriginal");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": true,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        let events: Vec<lk_core::event::Event> = items
            .iter()
            .map(|item| lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            })
            .collect();

        // Swap the file's content AFTER extract but BEFORE archive.
        write(&tmp.path().join("a.md"), "# A\n\nedited after extract");

        archive_consumed_files(&params, &events, &ctx).unwrap();

        // The swapped file stays in the inbox (NOT archived); its new content is intact so the
        // next ingest can materialize it.
        assert!(
            tmp.path().join("a.md").exists(),
            "a file changed since extract must be left in the inbox"
        );
        assert!(!tmp.path().join("archived/2026-05-24/a.md").exists());
        let kept = std::fs::read_to_string(tmp.path().join("a.md")).unwrap();
        assert!(kept.contains("edited after extract"));
    }

    #[tokio::test]
    async fn archive_disambiguates_same_name_collision() {
        // A same-name file already archived under this date must NOT be clobbered when a
        // different-content file of the same name is consumed the same day — each is its own
        // vault page (content-fingerprinted id), so both originals must be preserved.
        let tmp = TempDir::new().unwrap();
        let archived = tmp.path().join("archived/2026-05-24");
        std::fs::create_dir_all(&archived).unwrap();
        std::fs::write(archived.join("note.md"), "first original").unwrap();

        write(&tmp.path().join("note.md"), "# Note\n\nsecond original");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": true,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        let events: Vec<lk_core::event::Event> = items
            .iter()
            .map(|item| lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            })
            .collect();
        archive_consumed_files(&params, &events, &ctx).unwrap();

        // The earlier archived original is intact; the new one is archived under a distinct
        // (fingerprint-suffixed) name — two files, nothing overwritten.
        assert_eq!(
            std::fs::read_to_string(archived.join("note.md")).unwrap(),
            "first original",
            "pre-existing archived original must not be overwritten"
        );
        let archived_count = std::fs::read_dir(&archived).unwrap().count();
        assert_eq!(archived_count, 2, "both originals preserved");
        assert!(!tmp.path().join("note.md").exists(), "inbox emptied");
    }

    #[tokio::test]
    async fn archive_same_content_redrop_is_a_noop() {
        // The same file re-dropped after it was archived must NOT create a duplicate archive
        // entry — the content is already preserved; only the inbox copy is cleared.
        let tmp = TempDir::new().unwrap();
        let archived = tmp.path().join("archived/2026-05-24");
        std::fs::create_dir_all(&archived).unwrap();
        std::fs::write(archived.join("note.md"), "# Note\n\nsame body").unwrap();

        write(&tmp.path().join("note.md"), "# Note\n\nsame body");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": tmp.path(),
            "archive_after_ingest": true,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: std::path::PathBuf::new(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        let events: Vec<lk_core::event::Event> = items
            .iter()
            .map(|item| lk_core::event::Event {
                id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
                source_id: "manual".into(),
                source_type: lk_core::config::SourceType::Manual,
                timestamp: item.timestamp,
                date: ctx.target_date,
                title: item.title.clone(),
                body: item.body.clone(),
                url: None,
                author: None,
                labels: vec![],
                category: None,
                performance_category: None,
                is_self: false,
                is_personal: false,
                metadata: item.metadata.clone(),
            })
            .collect();
        archive_consumed_files(&params, &events, &ctx).unwrap();

        // Exactly one archived file (no duplicate), and the inbox copy is cleared.
        assert_eq!(
            std::fs::read_dir(&archived).unwrap().count(),
            1,
            "same-content re-drop must not add a duplicate archive entry"
        );
        assert!(!tmp.path().join("note.md").exists(), "inbox copy cleared");
    }

    #[test]
    fn archive_after_ingest_defaults_to_true() {
        let params = serde_json::json!({
            "inbox_dir": "/tmp/inbox",
        });
        let p: ManualParams = serde_json::from_value(params).unwrap();
        assert!(p.archive_after_ingest);
    }

    #[test]
    fn validate_rejects_dotted_extension() {
        let bad = serde_json::json!({
            "inbox_dir": "/tmp",
            "extensions": [".md"],
        });
        assert!(validate_params(&bad).is_err());
    }

    #[test]
    fn validate_rejects_empty_extensions() {
        let bad = serde_json::json!({
            "inbox_dir": "/tmp",
            "extensions": [],
        });
        assert!(validate_params(&bad).is_err());
    }

    #[test]
    fn validate_rejects_inbox_that_resolves_to_or_above_vault_root() {
        // The whole escape class — not just the literal empty/dot strings — must be
        // rejected: paths that collapse onto the vault root (`""`, `.`, `./`, `/`) and
        // paths that climb out via `..` (`foo/..`, `../x`, `a/../..`). A literal
        // blacklist would miss every form but the first two; the component check
        // closes all of them.
        for bad in ["", ".", "..", "./", "/", "foo/..", "../x", "a/../.."] {
            let params = serde_json::json!({ "inbox_dir": bad });
            assert!(
                validate_params(&params).is_err(),
                "inbox_dir {bad:?} must be rejected (resolves to or above the vault root)"
            );
        }
    }

    #[test]
    fn validate_accepts_dedicated_inbox_dirs() {
        // A real segment with no parent traversal is fine, relative or absolute,
        // including the `~/…` shell form (expansion only adds Normal components).
        for ok in ["inbox", "a/b", "/abs/inbox", "~/Documents/inbox"] {
            let params = serde_json::json!({ "inbox_dir": ok });
            assert!(
                validate_params(&params).is_ok(),
                "inbox_dir {ok:?} must be accepted"
            );
        }
    }

    #[test]
    fn inbox_dir_resolution_is_cwd_independent() {
        // Non-existent paths exercise the lexical fallback (canonicalize can't run),
        // which is the pure resolution contract under test here.
        // Absolute paths pass through untouched.
        assert_eq!(
            resolve_inbox_dir(
                Path::new("/abs/inbox"),
                Path::new("/vault"),
                &Default::default()
            )
            .unwrap(),
            PathBuf::from("/abs/inbox")
        );
        // A relative path anchors at the vault root, never the process CWD —
        // a cron run and an interactive run must read the same inbox.
        assert_eq!(
            resolve_inbox_dir(Path::new("inbox"), Path::new("/vault"), &Default::default())
                .unwrap(),
            PathBuf::from("/vault/inbox")
        );
        // `~/` expands to the home directory (the example config's shape), and where there is
        // no home the tilde is left as written and anchors at the vault like any other relative
        // path. Decided by the same predicate `expand_tilde` uses — guarding on `var("HOME")`
        // admits `Ok("")`, which the expansion treats as no home, so the guard would let in
        // exactly the case it exists to exclude and then assert the answer for the other one.
        let resolved = resolve_inbox_dir(
            Path::new("~/inbox"),
            Path::new("/vault"),
            &Default::default(),
        )
        .unwrap();
        match std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|home| !home.is_empty())
        {
            Some(home) => assert_eq!(resolved, PathBuf::from(home).join("inbox")),
            None => assert_eq!(resolved, PathBuf::from("/vault/~/inbox")),
        }
    }

    #[test]
    fn resolve_rejects_inbox_aliasing_the_vault_root() {
        // The lexical `validate_inbox_dir` can't see the vault root; this resolve-time
        // guard is the layer that does. An absolute inbox equal to the vault root, an
        // ancestor of it, and a symlink whose target IS the vault root must all be
        // rejected before any scan/archive — caught by canonicalized comparison.
        let tmp = TempDir::new().unwrap();
        let vault = tmp.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();

        // Inbox == vault root (absolute).
        assert!(resolve_inbox_dir(&vault, &vault, &Default::default()).is_err());
        // Inbox is an ancestor of the vault root.
        assert!(resolve_inbox_dir(tmp.path(), &vault, &Default::default()).is_err());
        // A descendant inbox is the normal, allowed shape.
        assert!(resolve_inbox_dir(Path::new("inbox"), &vault, &Default::default()).is_ok());

        // A symlinked inbox whose target is the vault root is caught by canonicalize,
        // even though its lexical path looks like an innocent descendant.
        #[cfg(unix)]
        {
            let link = tmp.path().join("link-to-vault");
            std::os::unix::fs::symlink(&vault, &link).unwrap();
            assert!(
                resolve_inbox_dir(&link, &vault, &Default::default()).is_err(),
                "a symlink resolving to the vault root must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_symlinked_ancestor_of_an_absent_vault_root() {
        // The mixed-basis trap: the inbox EXISTS through a symlink while the vault root
        // does NOT yet exist (first run — the vault is created later, in the write phase).
        // Comparing a symlink-resolved inbox against a lexical vault root would miss that
        // the inbox is the vault's ancestor. `canonical_prefix` resolves the shared real
        // prefix on both sides, so the ancestor relationship survives.
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        // `link` -> `real`; the vault will live under `link/vault` but doesn't exist yet.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let absent_vault = link.join("vault");
        // inbox = `link` (exists via symlink) is an ancestor of the absent vault root.
        assert!(
            resolve_inbox_dir(&link, &absent_vault, &Default::default()).is_err(),
            "an existing (symlinked) ancestor of a not-yet-created vault root must be rejected"
        );
        // A genuine descendant of the same absent vault root is still allowed.
        assert!(resolve_inbox_dir(Path::new("inbox"), &absent_vault, &Default::default()).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retirement_refuses_archive_aliases_and_unowned_entries() {
        let tmp = TempDir::new().unwrap();
        let vault = tmp.path().join("vault");
        let inbox = vault.join("inbox");
        let managed = vault.join("wiki/concepts");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(&managed).unwrap();
        write(&inbox.join("note.md"), "# Note\n\nEvidence");
        write(&managed.join("existing.md"), "Curated knowledge");
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: Default::default(),
            identity: Default::default(),
            vault_root: vault,
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let params = serde_json::json!({"inbox_dir": "inbox"});
        let capture = capture_manual(&params, &ctx).await.unwrap();
        let item = &capture.items[0];
        let mut event = lk_core::event::Event {
            id: lk_core::event::EventId::new("manual", ctx.target_date, &item.title),
            source_id: "manual".into(),
            source_type: lk_core::config::SourceType::Manual,
            timestamp: item.timestamp,
            date: ctx.target_date,
            title: item.title.clone(),
            body: item.body.clone(),
            url: None,
            author: None,
            labels: vec![],
            category: None,
            performance_category: None,
            is_self: false,
            is_personal: false,
            metadata: item.metadata.clone(),
        };
        std::fs::create_dir(inbox.join("archived")).unwrap();
        let archive_date = inbox.join("archived/2026-05-24");
        for destination in [&inbox, &managed] {
            std::os::unix::fs::symlink(destination, &archive_date).unwrap();
            assert!(archive_consumed_files(&params, &[event.clone()], &ctx).is_err());
            assert!(inbox.join("note.md").exists());
            assert!(!managed.join("note.md").exists());
            std::fs::remove_file(&archive_date).unwrap();
        }
        event.metadata["source_file"] = managed
            .join("existing.md")
            .to_string_lossy()
            .to_string()
            .into();
        event.metadata["source_hash"] = blake3::hash(b"Curated knowledge")
            .to_hex()
            .to_string()
            .into();
        archive_consumed_files(&params, &[event], &ctx).unwrap();
        assert_eq!(
            std::fs::read_to_string(managed.join("existing.md")).unwrap(),
            "Curated knowledge"
        );
        assert!(!archive_date.join("existing.md").exists());
    }

    #[test]
    fn inboxes_are_separate_from_custom_managed_roots_before_creation() {
        let tmp = TempDir::new().unwrap();
        let vault = tmp.path().join("vault");
        let dirs = lk_core::config::VaultDirs {
            wiki: "knowledge/pages".into(),
            daily: "observations".into(),
            personal: "personal".into(),
            synthesis: "reviews".into(),
            ..Default::default()
        };
        for path in [
            "knowledge",
            "knowledge/pages",
            "knowledge/pages/concepts",
            "observations/input",
            "personal/inbox",
            "reviews/input",
            ".lorekeeper/queue",
        ] {
            let params = serde_json::json!({"inbox_dir": path});
            assert!(inbox_dir(&params, &vault, &dirs).is_err(), "{path}");
        }
        for path in [
            "inbox",
            "knowledge/raw",
            "wiki",
            "weekly",
            "observations-raw",
        ] {
            let params = serde_json::json!({"inbox_dir": path});
            assert!(inbox_dir(&params, &vault, &dirs).is_ok(), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn inboxes_cannot_alias_managed_roots_in_either_direction() {
        let tmp = TempDir::new().unwrap();
        let vault = tmp.path().join("vault");
        let external = tmp.path().join("external");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::create_dir_all(&external).unwrap();
        std::os::unix::fs::symlink(&external, vault.join("wiki")).unwrap();
        let alias = tmp.path().join("raw-alias");
        std::os::unix::fs::symlink(&external, &alias).unwrap();
        for path in [&external, &alias, &alias.join("not-yet-created")] {
            let params = serde_json::json!({"inbox_dir": path});
            assert!(inbox_dir(&params, &vault, &Default::default()).is_err());
        }
        let params = serde_json::json!({"inbox_dir": "inbox"});
        assert!(inbox_dir(&params, &vault, &Default::default()).is_ok());
    }

    #[tokio::test]
    async fn relative_inbox_dir_reads_under_vault_root() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("inbox")).unwrap();
        write(&tmp.path().join("inbox/note.md"), "# N\n\nx");
        let src = ManualSource::new();
        let params = serde_json::json!({
            "inbox_dir": "inbox",
            "archive_after_ingest": false,
        });
        let ctx = ExtractContext {
            target_date: jiff::civil::date(2026, 5, 24),
            timezone: jiff::tz::TimeZone::UTC,
            locale: lk_core::i18n::Locale::default(),
            identity: lk_core::config::Identity::default(),
            vault_root: tmp.path().to_path_buf(),
            vault_dirs: Default::default(),
            documents: None,
            projection_cache: None,
            originals: Default::default(),
            max_input_bytes: lk_core::config::IngestInputLimits::default()
                .max_source_bytes
                .get(),
        };
        let items = src.extract(&params, &ctx).await.unwrap();
        assert_eq!(
            items.len(),
            1,
            "relative inbox must resolve under the vault root"
        );
    }
}
