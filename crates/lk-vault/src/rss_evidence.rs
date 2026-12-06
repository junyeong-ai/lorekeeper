//! Explicit RSS concept selections, independently guarded from daily interpretation.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use crate::VaultError;
use lk_core::{
    concept::Citation,
    rss_evidence::{
        CONCEPT_EVIDENCE_FIELD, ConceptEvidence, RSS_EVIDENCE_SCHEMA, RssEventSelection,
        RssEventSelector, bindings,
    },
    rss_original::{
        MAX_RSS_EVENT_BYTES, RSS_ORIGINAL_FIELD, RSS_ORIGINAL_STORE, RssEventPayload,
        RssOriginalManifest, RssOriginalReference, verify_payload,
    },
};

mod capture;
pub use capture::{RssCitationInput, RssEvidenceCapture};

/// Why evidence cannot be derived or verified: `origin`, an RSS page, binds an event to the
/// immutable original at `capture` (an original store address), which is gone or altered
/// (`VaultError::RetainedCaptureChanged`). What depends on that binding waits for the original's
/// restoration; nothing else does.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct EvidenceHold {
    pub origin: std::path::PathBuf,
    pub capture: std::path::PathBuf,
}

impl std::fmt::Display for EvidenceHold {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "RSS original {} bound by {} is gone or altered",
            self.capture.display(),
            self.origin.display()
        )
    }
}

/// `holds` as one line, for a message.
pub fn describe_holds(holds: &std::collections::BTreeSet<EvidenceHold>) -> String {
    holds
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RssEvidencePreview {
    pub events: Vec<RssEventSelection>,
    pub total: usize,
    pub truncated: bool,
}

/// A bounded projection on the generated link itself, not every co-occurring link.
pub fn rss_link_previews(
    root: &Path,
    origin: &Path,
    raw: &str,
) -> Result<BTreeMap<usize, RssEvidencePreview>, VaultError> {
    let page = crate::parse_page(raw).map_err(err)?;
    let declarations = bindings(&page).map_err(err)?;
    let mut result = BTreeMap::new();
    if declarations.is_empty() {
        return Ok(result);
    }
    let section = crate::resolve_section(raw, |s| s.related_concepts)
        .ok_or_else(|| err("missing evidence section"))?;
    let start = section.body.as_ptr() as usize - raw.as_ptr() as usize;
    let mut selections: BTreeMap<String, Vec<RssEventSelection>> = BTreeMap::new();
    for binding in declarations {
        selections
            .entry(binding.concept)
            .or_default()
            .extend(binding.events);
    }
    for events in selections.values_mut() {
        events.sort();
        events.dedup();
    }
    let mut offsets = Vec::new();
    let mut offset = 0;
    for line in lk_core::markdown::lines_with_endings(raw) {
        offsets.push((offset, line.trim_end_matches(['\r', '\n'])));
        offset += line.len();
    }
    let mut entries = crate::ExistingEntryResolver::new(root);
    for occurrence in page_link_occurrences(raw)? {
        let (offset, line) = offsets[occurrence.line - 1];
        if offset < start
            || offset + line.len() > start + section.body.len()
            || !is_generated_link(line, &occurrence.link)
        {
            continue;
        }
        let Some(target) = lk_core::link::resolve_dest(origin, &occurrence.link.dest) else {
            continue;
        };
        let mut events = Vec::new();
        for (declared, selected) in &selections {
            if is_same_concept_address(&mut entries, declared, &target)? {
                events.extend(selected.iter().cloned());
            }
        }
        if events.is_empty() {
            continue;
        }
        events.sort();
        events.dedup();
        let total = events.len();
        result.insert(
            occurrence.line,
            RssEvidencePreview {
                events: events.iter().take(20).cloned().collect(),
                total,
                truncated: total > 20,
            },
        );
    }
    Ok(result)
}

/// Preserve physical page lines while treating only the original Markdown body as links.
fn page_link_occurrences(
    raw: &str,
) -> Result<Vec<lk_core::link::PageLinkOccurrence<'_>>, VaultError> {
    let offset = lk_core::frontmatter::body_offset(raw)
        .ok_or_else(|| err("RSS evidence page has unclosed frontmatter"))?;
    let lines = lk_core::markdown::lines_with_endings(&raw[..offset]).count();
    let mut occurrences = lk_core::link::extract_page_link_occurrences(&raw[offset..]);
    for occurrence in &mut occurrences {
        occurrence.line += lines;
    }
    Ok(occurrences)
}

fn is_generated_link(line: &str, link: &lk_core::link::PageLink) -> bool {
    line == format!(
        "- {}",
        lk_core::link::md_link(&link.text, &lk_core::link::encode_dest(&link.dest))
    )
}

fn is_same_concept_address(
    entries: &mut crate::ExistingEntryResolver,
    declared: &str,
    concept: &Path,
) -> Result<bool, VaultError> {
    Ok(Path::new(declared) == concept
        || entries.same_existing_entry(Path::new(declared), concept)?)
}

fn has_selected_membership(
    entries: &mut crate::ExistingEntryResolver,
    map: &BTreeMap<String, Vec<Citation>>,
    concept: &Path,
    citation: &Citation,
    read: &crate::ReadControl,
) -> Result<bool, VaultError> {
    read.check()?;
    for (declared, set) in map {
        read.check()?;
        if set.contains(citation) && is_same_concept_address(entries, declared, concept)? {
            read.check()?;
            return Ok(true);
        }
    }
    read.check()?;
    Ok(false)
}

fn find_binding(
    entries: &mut crate::ExistingEntryResolver,
    page: &crate::VaultPage,
    concept: &Path,
    selection: &RssEventSelection,
    read: &crate::ReadControl,
) -> Result<ConceptEvidence, VaultError> {
    read.check()?;
    for binding in bindings(page).map_err(err)? {
        read.check()?;
        if binding.events.contains(selection)
            && is_same_concept_address(entries, &binding.concept, concept)?
        {
            read.check()?;
            return Ok(binding);
        }
    }
    read.check()?;
    Err(err("RSS selection membership changed"))
}

fn err(message: impl std::fmt::Display) -> VaultError {
    VaultError::Original(message.to_string())
}

pub fn load_rss_manifest(
    root: &Path,
    reference: &RssOriginalReference,
) -> Result<RssOriginalManifest, VaultError> {
    crate::rss_original::read_manifest(root, reference)
}

pub fn load_rss_manifest_controlled(
    root: &Path,
    reference: &RssOriginalReference,
    read: &crate::ReadControl,
) -> Result<RssOriginalManifest, VaultError> {
    crate::rss_original::read_manifest_controlled(root, reference, read)
}

fn scope(root: &Path, raw: &str) -> Result<(crate::VaultPage, RssOriginalManifest), VaultError> {
    let page = crate::parse_page(raw).map_err(err)?;
    if page.frontmatter.get("type").and_then(|v| v.as_str()) != Some("daily") {
        return Err(err("RSS evidence requires a daily page"));
    }
    let reference: RssOriginalReference = serde_json::from_value(
        page.frontmatter
            .get("source_record")
            .and_then(|v| v.get(RSS_ORIGINAL_FIELD))
            .cloned()
            .ok_or_else(|| err("RSS evidence requires a bound original"))?,
    )
    .map_err(err)?;
    let manifest = load_rss_manifest(root, &reference)?;
    if page.frontmatter.get("source").and_then(|v| v.as_str()) != Some(manifest.source_id.as_str())
        || page.frontmatter.get("created").and_then(|v| v.as_str())
            != Some(manifest.date.to_string().as_str())
    {
        return Err(err("RSS evidence source/date differs from bound original"));
    }
    Ok((page, manifest))
}

pub fn load_rss_selected_payload(
    root: &Path,
    manifest: &RssOriginalManifest,
    selection: &RssEventSelection,
) -> Result<RssEventPayload, VaultError> {
    load_rss_selected_payload_controlled(root, manifest, selection, &crate::ReadControl::default())
}

pub fn load_rss_selected_payload_controlled(
    root: &Path,
    manifest: &RssOriginalManifest,
    selection: &RssEventSelection,
    read: &crate::ReadControl,
) -> Result<RssEventPayload, VaultError> {
    read.check()?;
    manifest.validate().map_err(err)?;
    let entry = manifest
        .events
        .iter()
        .find(|e| e.event_id == selection.event_id && e.revision == selection.revision)
        .ok_or_else(|| err("RSS selection not in provided manifest"))?;
    let bytes = crate::rss_original::read_capture_controlled(
        root,
        &lk_core::rss_original::event_payload_path(&entry.revision),
        MAX_RSS_EVENT_BYTES,
        read,
        |bytes| {
            lk_core::rss_original::decode_event_payload(&bytes, &entry.revision)?;
            Ok(bytes)
        },
    )?;
    let payload = verify_payload(manifest, entry, &bytes).map_err(err)?;
    read.check()?;
    Ok(payload)
}

/// All bindings must have real standalone generated links. Other occurrences keep page evidence.
pub fn rss_concept_citations(
    root: &Path,
    origin: &Path,
    raw: &str,
) -> Result<BTreeMap<String, Vec<Citation>>, VaultError> {
    rss_concept_citations_controlled(root, origin, raw, &crate::ReadControl::default())
}

pub fn rss_concept_citations_controlled(
    root: &Path,
    origin: &Path,
    raw: &str,
    read: &crate::ReadControl,
) -> Result<BTreeMap<String, Vec<Citation>>, VaultError> {
    let mut originals = capture::Originals::build(root, read)?;
    let mut entries = crate::ExistingEntryResolver::new(root);
    rss_concept_citations_captured(&mut originals, &mut entries, origin, raw, true)
}

fn rss_concept_evidence_mode(
    root: &Path,
    entries: &mut crate::ExistingEntryResolver,
    origin: &Path,
    raw: &str,
    payloads: bool,
) -> Result<RssConceptEvidence, VaultError> {
    let mut originals = capture::Originals::build(root, &crate::ReadControl::default())?;
    rss_concept_evidence_captured(&mut originals, entries, origin, raw, payloads)
}

/// The RSS evidence one daily page binds: each bound concept's citations, and each bound concept
/// whose bindings rest on manifests or payloads that are gone or altered, with every such
/// capture. The page's own declared manifest is every binding's, so its loss is the page's
/// `VaultError::RetainedCaptureChanged`.
#[derive(Debug, Default)]
pub struct RssConceptEvidence {
    pub citations: BTreeMap<String, Vec<Citation>>,
    pub lost: BTreeMap<String, BTreeSet<PathBuf>>,
}

/// The evidence `raw` binds, judged binding by binding: a concept whose binding names a lost
/// capture is `lost` and contributes no citation, while every other concept derives as it would
/// without it. Any other failure is the page's.
pub fn rss_concept_evidence_controlled(
    root: &Path,
    origin: &Path,
    raw: &str,
    read: &crate::ReadControl,
) -> Result<RssConceptEvidence, VaultError> {
    let mut originals = capture::Originals::build(root, read)?;
    let mut entries = crate::ExistingEntryResolver::new(root);
    rss_concept_evidence_captured(&mut originals, &mut entries, origin, raw, true)
}

fn rss_concept_citations_captured(
    originals: &mut capture::Originals,
    entries: &mut crate::ExistingEntryResolver,
    origin: &Path,
    raw: &str,
    payloads: bool,
) -> Result<BTreeMap<String, Vec<Citation>>, VaultError> {
    let evidence = rss_concept_evidence_captured(originals, entries, origin, raw, payloads)?;
    match evidence.lost.into_values().flatten().next() {
        Some(capture) => Err(VaultError::RetainedCaptureChanged(capture)),
        None => Ok(evidence.citations),
    }
}

fn rss_concept_evidence_captured(
    originals: &mut capture::Originals,
    entries: &mut crate::ExistingEntryResolver,
    origin: &Path,
    raw: &str,
    payloads: bool,
) -> Result<RssConceptEvidence, VaultError> {
    let read = originals.read.clone();
    read.check()?;
    let parsed = crate::parse_page(raw).map_err(err)?;
    let declarations = bindings(&parsed).map_err(err)?;
    if declarations.is_empty() {
        return Ok(RssConceptEvidence::default());
    }
    if parsed
        .frontmatter
        .get("type")
        .and_then(|value| value.as_str())
        != Some("daily")
    {
        return Err(err("RSS evidence requires a daily page"));
    }
    let reference: RssOriginalReference = serde_json::from_value(
        parsed
            .frontmatter
            .get("source_record")
            .and_then(|record| record.get(RSS_ORIGINAL_FIELD))
            .cloned()
            .ok_or_else(|| err("RSS evidence requires a bound original"))?,
    )
    .map_err(err)?;
    let current = originals.manifest(&reference)?;
    if parsed
        .frontmatter
        .get("source")
        .and_then(|value| value.as_str())
        != Some(current.source_id.as_str())
        || parsed
            .frontmatter
            .get("created")
            .and_then(|value| value.as_str())
            != Some(current.date.to_string().as_str())
    {
        return Err(err("RSS evidence source/date differs from bound original"));
    }
    let section = crate::resolve_section(raw, |s| s.related_concepts)
        .ok_or_else(|| err("RSS concept evidence lacks generated links section"))?;
    let start = section.body.as_ptr() as usize - raw.as_ptr() as usize;
    let end = start + section.body.len();
    let mut lines = Vec::new();
    let mut offset = 0;
    for line in lk_core::markdown::lines_with_endings(raw) {
        read.check()?;
        lines.push((offset, line.trim_end_matches(['\r', '\n'])));
        offset += line.len();
    }
    let mut occurrences: BTreeMap<std::path::PathBuf, (usize, bool)> = BTreeMap::new();
    for occurrence in page_link_occurrences(raw)? {
        read.check()?;
        let Some(target) = lk_core::link::resolve_dest(origin, &occurrence.link.dest) else {
            continue;
        };
        let (offset, line) = lines[occurrence.line - 1];
        let (generated, other) = occurrences.entry(target).or_default();
        if offset >= start
            && offset + line.len() <= end
            && is_generated_link(line, &occurrence.link)
        {
            *generated += 1;
        } else {
            *other = true;
        }
    }
    let mut result: BTreeMap<String, Vec<Citation>> = BTreeMap::new();
    let mut lost = BTreeMap::<String, BTreeSet<PathBuf>>::new();
    // Every binding is judged in full, a lost one included, so a loss neither hides another
    // capture's loss nor an error of the page's own.
    for binding in declarations {
        read.check()?;
        let mut generated = 0;
        let mut other = false;
        for (target, (count, extra)) in &occurrences {
            read.check()?;
            if is_same_concept_address(entries, &binding.concept, target)? {
                generated += *count;
                other |= *extra;
            }
        }
        if generated == 0 {
            return Err(err(
                "RSS evidence requires a standalone generated concept link",
            ));
        }
        let historical = match originals.manifest(&binding.manifest) {
            Ok(manifest) => manifest,
            Err(VaultError::RetainedCaptureChanged(capture)) => {
                lost.entry(binding.concept).or_default().insert(capture);
                continue;
            }
            Err(error) => return Err(error),
        };
        if historical.source_id != current.source_id || historical.date != current.date {
            return Err(err("RSS evidence original source/date changed"));
        }
        let mut selected = Vec::with_capacity(binding.events.len());
        let mut captures = BTreeSet::new();
        for selection in &binding.events {
            read.check()?;
            originals.entry(&binding.manifest, selection)?;
            if payloads {
                match originals.payload(&binding.manifest, selection) {
                    Ok(_) => {}
                    Err(VaultError::RetainedCaptureChanged(capture)) => {
                        captures.insert(capture);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            selected.push(Citation {
                path: origin
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
                revision: selection.revision.clone(),
                rss_event: Some(RssEventSelector {
                    schema: RSS_EVIDENCE_SCHEMA.into(),
                    event_id: selection.event_id.clone(),
                }),
            });
        }
        if !captures.is_empty() {
            lost.entry(binding.concept).or_default().extend(captures);
            continue;
        }
        let citations = result.entry(binding.concept.clone()).or_default();
        citations.extend(selected);
        if other {
            citations.push(Citation::new(origin, &parsed));
        }
    }
    result.retain(|concept, _| !lost.contains_key(concept));
    for citations in result.values_mut() {
        citations.sort();
        citations.dedup();
    }
    read.check()?;
    Ok(RssConceptEvidence {
        citations: result,
        lost,
    })
}

/// Verify the exact selected membership, not the origin's unrelated prose revision.
pub fn validate_rss_citation(
    root: &Path,
    concept: &Path,
    citation: &Citation,
) -> Result<(), VaultError> {
    validate_rss_citation_controlled(root, concept, citation, &crate::ReadControl::default())
}

pub fn validate_rss_citation_controlled(
    root: &Path,
    concept: &Path,
    citation: &Citation,
    read: &crate::ReadControl,
) -> Result<(), VaultError> {
    RssEvidenceCapture::build(root, read)?.validate_citation(concept, citation)
}

pub fn has_rss_citation(
    root: &Path,
    concept: &Path,
    citation: &Citation,
) -> Result<bool, VaultError> {
    RssEvidenceCapture::build(root, &crate::ReadControl::default())?.has_citation(concept, citation)
}

/// Check the supplied origin snapshot; its caller owns currentness and publication guards.
pub fn has_rss_citation_in_page(
    root: &Path,
    concept: &Path,
    citation: &Citation,
    raw: &str,
) -> Result<bool, VaultError> {
    RssEvidenceCapture::build(root, &crate::ReadControl::default())?
        .has_citation_in_page(concept, citation, raw)
}

pub fn inspect_rss_citation(
    root: &Path,
    concept: &Path,
    citation: &Citation,
    offset: usize,
    limit: usize,
) -> Result<crate::rss_original::RssOriginalText, VaultError> {
    if !(1..=65536).contains(&limit) {
        return Err(err("RSS text-limit must be 1..65536"));
    }
    validate_rss_citation(root, concept, citation)?;
    let raw = std::fs::read_to_string(crate::page_path(root, Path::new(&citation.path))?)?;
    let mut entries = crate::ExistingEntryResolver::new(root);
    let evidence =
        rss_concept_evidence_mode(root, &mut entries, Path::new(&citation.path), &raw, false)?;
    if !has_selected_membership(
        &mut entries,
        &evidence.citations,
        concept,
        citation,
        &crate::ReadControl::default(),
    )? {
        return Err(err("RSS membership changed during read"));
    }
    let page = crate::parse_page(&raw).map_err(err)?;
    let event = citation.rss_event.as_ref().expect("validated selector");
    let selection = RssEventSelection {
        event_id: event.event_id.clone(),
        revision: citation.revision.clone(),
    };
    let binding = find_binding(
        &mut entries,
        &page,
        concept,
        &selection,
        &crate::ReadControl::default(),
    )?;
    let manifest = load_rss_manifest(root, &binding.manifest)?;
    let payload = load_rss_selected_payload(root, &manifest, &selection)?;
    let normalized = format!("{}\n\n{}", payload.title, payload.body);
    let total = normalized.chars().count();
    let text: String = normalized.chars().skip(offset).take(limit).collect();
    let end = offset.saturating_add(text.chars().count());
    if std::fs::read_to_string(crate::page_path(root, Path::new(&citation.path))?)? != raw {
        return Err(err("RSS membership changed during read"));
    }
    Ok(crate::rss_original::RssOriginalText {
        text_format: "title_then_blank_line_then_body",
        payload_path: Some(format!(
            "{RSS_ORIGINAL_STORE}/events/{}.json",
            selection.revision
        )),
        event_id: selection.event_id,
        revision: selection.revision,
        event_timestamp: payload.event_timestamp,
        captured_at: payload.captured_at,
        offset,
        limit,
        total_characters: total,
        text,
        next_offset: (end < total).then_some(end),
    })
}

/// New selections must belong to the task's provided manifest; old declarations remain pinned.
pub fn accumulate_rss_evidence(
    root: &Path,
    origin: &Path,
    raw: &str,
    manifest: Option<&RssOriginalManifest>,
    selections: &[(String, Vec<RssEventSelection>)],
) -> Result<String, VaultError> {
    let page = crate::parse_page(raw).map_err(err)?;
    let mut declarations = bindings(&page).map_err(err)?;
    let mut entries = crate::ExistingEntryResolver::new(root);
    let mut manifest_reference = None;
    for (concept, events) in selections.iter().filter(|(_, events)| !events.is_empty()) {
        let provided =
            manifest.ok_or_else(|| err("RSS selections require versioned task manifest"))?;
        if manifest_reference.is_none() {
            let (_, current) = scope(root, raw)?;
            let reference = provided.reference().map_err(err)?;
            if current.reference().map_err(err)? != reference {
                return Err(err("RSS extraction manifest changed"));
            }
            manifest_reference = Some(reference);
        }
        for event in events {
            load_rss_selected_payload(root, provided, event)?;
        }
        let mut events = events.clone();
        events.sort();
        events.dedup();
        for existing in &declarations {
            if is_same_concept_address(&mut entries, &existing.concept, Path::new(concept))? {
                events.retain(|e| !existing.events.contains(e));
            }
        }
        if !events.is_empty() {
            declarations.push(ConceptEvidence {
                schema: RSS_EVIDENCE_SCHEMA.into(),
                concept: concept.clone(),
                manifest: manifest_reference
                    .as_ref()
                    .expect("verified task manifest")
                    .clone(),
                events,
            });
        }
    }
    if declarations.is_empty() {
        return Ok(raw.into());
    }
    let updated = write_bindings(raw, &declarations)?;
    rss_concept_citations(root, origin, &updated)?;
    Ok(updated)
}

pub fn write_bindings(raw: &str, declarations: &[ConceptEvidence]) -> Result<String, VaultError> {
    let mut declarations = declarations.to_vec();
    declarations.sort_by(|a, b| {
        (&a.concept, &a.manifest.revision).cmp(&(&b.concept, &b.manifest.revision))
    });
    let mut seen = std::collections::BTreeSet::new();
    for binding in &mut declarations {
        binding.events.sort();
        binding.events.dedup();
        binding
            .events
            .retain(|event| seen.insert((binding.concept.clone(), event.clone())));
    }
    declarations.retain(|b| !b.events.is_empty());
    crate::set_frontmatter_field(
        raw,
        CONCEPT_EVIDENCE_FIELD,
        &serde_json::to_string(&declarations).map_err(err)?,
    )
    .ok_or_else(|| err("missing concept evidence frontmatter"))
}

/// The same filesystem identity as Markdown link rewrites, never concept-name inference.
pub fn repoint_rss_evidence(
    root: &Path,
    raw: &str,
    replacements: &[(std::path::PathBuf, std::path::PathBuf)],
) -> Result<String, VaultError> {
    let page = crate::parse_page(raw).map_err(err)?;
    let mut declarations = bindings(&page).map_err(err)?;
    if declarations.is_empty() {
        return Ok(raw.into());
    }
    for binding in &mut declarations {
        for (from, into) in replacements {
            if crate::same_existing_entry(root, Path::new(&binding.concept), from)? {
                let destination = into
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                if !lk_core::rss_evidence::is_page_address(&destination) {
                    return Err(err("invalid RSS concept evidence destination"));
                }
                binding.concept = destination;
                break;
            }
        }
    }
    write_bindings(raw, &declarations)
}

pub fn guard_rss_evidence(
    plan: &mut crate::MutationPlan,
    root: &Path,
    origin: &Path,
    raw: &str,
) -> Result<(), VaultError> {
    guard_rss_evidence_holding(plan, root, origin, raw, &BTreeSet::new())
}

/// Guards the originals `raw`'s bindings rest on, except the bindings of the concepts in
/// `held`, which a derivation found lost (`RssConceptEvidence::lost`) and a plan leaves as
/// recorded. Any other capture lost since that derivation refuses the plan.
pub fn guard_rss_evidence_holding(
    plan: &mut crate::MutationPlan,
    root: &Path,
    origin: &Path,
    raw: &str,
    held: &BTreeSet<String>,
) -> Result<(), VaultError> {
    let evidence =
        rss_concept_evidence_controlled(root, origin, raw, &crate::ReadControl::default())?;
    if let Some(capture) = evidence
        .lost
        .iter()
        .filter(|(concept, _)| !held.contains(*concept))
        .find_map(|(_, captures)| captures.first())
    {
        return Err(VaultError::RetainedCaptureChanged(capture.clone()));
    }
    let page = crate::parse_page(raw).map_err(err)?;
    let declarations = bindings(&page).map_err(err)?;
    if declarations.is_empty() {
        return Ok(());
    }
    let (_, current) = scope(root, raw)?;
    let mut dependencies = BTreeMap::new();
    let reference = current.reference().map_err(err)?;
    dependencies.insert(
        reference.manifest_path,
        lk_core::rss_original::canonical_bytes(&current).map_err(err)?,
    );
    for binding in declarations {
        if held.contains(&binding.concept) {
            continue;
        }
        if !dependencies.contains_key(&binding.manifest.manifest_path) {
            let manifest = load_rss_manifest(root, &binding.manifest)?;
            dependencies.insert(
                binding.manifest.manifest_path.clone(),
                lk_core::rss_original::canonical_bytes(&manifest).map_err(err)?,
            );
        }
        let manifest: RssOriginalManifest =
            serde_json::from_slice(&dependencies[&binding.manifest.manifest_path]).map_err(err)?;
        for selection in binding.events {
            let relative = format!("{RSS_ORIGINAL_STORE}/events/{}.json", selection.revision);
            if let std::collections::btree_map::Entry::Vacant(entry) = dependencies.entry(relative)
            {
                let payload = load_rss_selected_payload(root, &manifest, &selection)?;
                entry.insert(lk_core::rss_original::canonical_bytes(&payload).map_err(err)?);
            }
        }
    }
    for (relative, bytes) in dependencies {
        plan.require(
            relative,
            String::from_utf8(bytes).map_err(err)?,
            crate::Pin::Retained,
        );
    }
    Ok(())
}

/// Pin the current semantic membership and immutable dependencies in a publication journal.
pub fn guard_rss_citation(
    plan: &mut crate::MutationPlan,
    root: &Path,
    concept: &Path,
    citation: &Citation,
) -> Result<(), VaultError> {
    guard_rss_citation_controlled(
        plan,
        root,
        concept,
        citation,
        &crate::ReadControl::default(),
    )
}

pub fn guard_rss_citation_controlled(
    plan: &mut crate::MutationPlan,
    root: &Path,
    concept: &Path,
    citation: &Citation,
    read: &crate::ReadControl,
) -> Result<(), VaultError> {
    RssEvidenceCapture::build(root, read)?.guard_citation(plan, concept, citation)
}

#[derive(serde::Serialize)]
pub struct RssEvidenceInventory {
    pub origin: String,
    pub concept: String,
    pub revision: String,
    pub events: Vec<RssEventSelection>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub next_offset: Option<usize>,
}

pub fn inspect_rss_evidence_inventory(
    root: &Path,
    origin: &Path,
    concept: &Path,
    revision: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<RssEvidenceInventory, VaultError> {
    if !(1..=100).contains(&limit) {
        return Err(err("RSS evidence limit must be 1..100"));
    }
    let raw = std::fs::read_to_string(crate::page_path(root, origin)?)?;
    let mut entries = crate::ExistingEntryResolver::new(root);
    let evidence = rss_concept_evidence_mode(root, &mut entries, origin, &raw, false)?;
    for (declared, captures) in &evidence.lost {
        if is_same_concept_address(&mut entries, declared, concept)?
            && let Some(capture) = captures.first()
        {
            return Err(VaultError::RetainedCaptureChanged(capture.clone()));
        }
    }
    let mut citations = Vec::new();
    for (declared, set) in &evidence.citations {
        if is_same_concept_address(&mut entries, declared, concept)? {
            citations.extend(set);
        }
    }
    if citations.is_empty() {
        return Err(err("no explicit RSS evidence for concept"));
    }
    let mut selections = citations
        .into_iter()
        .filter_map(|c| {
            c.rss_event.as_ref().map(|e| RssEventSelection {
                event_id: e.event_id.clone(),
                revision: c.revision.clone(),
            })
        })
        .collect::<Vec<_>>();
    selections.sort();
    selections.dedup();
    let identity = lk_core::rss_original::digest(
        &lk_core::rss_original::canonical_bytes(&(origin, concept, &selections)).map_err(err)?,
    );
    if revision.is_some_and(|r| r != identity) {
        return Err(err("RSS evidence membership changed"));
    }
    let total = selections.len();
    let events = selections
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let end = offset.saturating_add(events.len());
    if std::fs::read_to_string(crate::page_path(root, origin)?)? != raw {
        return Err(err("RSS evidence changed during discovery"));
    }
    Ok(RssEvidenceInventory {
        origin: origin.to_string_lossy().into(),
        concept: concept.to_string_lossy().into(),
        revision: identity,
        events,
        total,
        offset,
        limit,
        next_offset: (end < total).then_some(end),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lost capture withholds only the bindings that name it: an event payload holds the
    /// concept selecting it and a historical manifest the concept bound through it, while the
    /// page's declared manifest is every binding's.
    #[test]
    fn a_lost_capture_withholds_only_the_bindings_that_name_it() {
        let root = tempfile::tempdir().unwrap();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let event = |n: u64| -> lk_core::event::Event {
            serde_json::from_value(serde_json::json!({
                "id": format!("rss:2026-10-18:{n:016x}"), "source_id":"rss", "source_type":"rss",
                "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title": format!("Title {n}"),
                "body": format!("Evidence {n}."), "url":"https://example.com", "author":null,
                "labels":[], "category":null, "performance_category":null, "is_self":false,
                "is_personal":false, "metadata":{}
            }))
            .unwrap()
        };
        let events = [event(1), event(2), event(3)];
        let historical =
            lk_core::rss_original::RssOriginalCapture::from_events(&[&events[0]]).unwrap();
        let current = lk_core::rss_original::RssOriginalCapture::from_events(
            &events.iter().collect::<Vec<_>>(),
        )
        .unwrap();
        let historical_reference = crate::publish_rss_original(&session, &historical).unwrap();
        let current_reference = crate::publish_rss_original(&session, &current).unwrap();
        let selection = |index: usize| current.manifest.events[index].clone();
        let bindings = serde_json::json!([
            {"schema":RSS_EVIDENCE_SCHEMA, "concept":"wiki/concepts/a.md", "manifest":historical_reference,
             "events":[{"event_id":selection(0).event_id,"revision":selection(0).revision}]},
            {"schema":RSS_EVIDENCE_SCHEMA, "concept":"wiki/concepts/b.md", "manifest":current_reference,
             "events":[{"event_id":selection(1).event_id,"revision":selection(1).revision}]},
            {"schema":RSS_EVIDENCE_SCHEMA, "concept":"wiki/concepts/c.md", "manifest":current_reference,
             "events":[{"event_id":selection(2).event_id,"revision":selection(2).revision}]}
        ]);
        let origin = Path::new("daily/rss.md");
        let raw = format!(
            "---\ntype: daily\nsource: rss\ncreated: 2026-10-18\nsource_record: {{rss_original: {}}}\nconcept_evidence: {bindings}\n---\n## Related Concepts\n- [A](../wiki/concepts/a.md)\n- [B](../wiki/concepts/b.md)\n- [C](../wiki/concepts/c.md)\n",
            serde_json::to_string(&current_reference).unwrap()
        );
        std::fs::create_dir_all(root.path().join("daily")).unwrap();
        std::fs::write(root.path().join(origin), &raw).unwrap();
        let read = crate::ReadControl::default();
        let evidence = || rss_concept_evidence_controlled(root.path(), origin, &raw, &read);
        let concepts = |names: &[&str]| {
            names
                .iter()
                .map(|name| format!("wiki/concepts/{name}.md"))
                .collect::<BTreeSet<_>>()
        };
        let citation = |index: usize| Citation {
            path: "daily/rss.md".into(),
            revision: selection(index).revision,
            rss_event: Some(RssEventSelector {
                schema: RSS_EVIDENCE_SCHEMA.into(),
                event_id: selection(index).event_id,
            }),
        };
        let cites = |name: &str, index: usize| {
            RssEvidenceCapture::build(root.path(), &read)
                .unwrap()
                .has_citation_in_page(
                    Path::new(&format!("wiki/concepts/{name}.md")),
                    &citation(index),
                    &raw,
                )
        };
        let intact = evidence().unwrap();
        assert!(intact.lost.is_empty());
        assert_eq!(
            intact.citations.keys().cloned().collect::<BTreeSet<_>>(),
            concepts(&["a", "b", "c"])
        );

        let payload = root.path().join(lk_core::rss_original::event_payload_path(
            &selection(1).revision,
        ));
        let payload_bytes = std::fs::read(&payload).unwrap();
        std::fs::write(&payload, "corrupt").unwrap();
        let held = evidence().unwrap();
        assert_eq!(
            held.lost,
            BTreeMap::from([(
                "wiki/concepts/b.md".to_owned(),
                BTreeSet::from([PathBuf::from(lk_core::rss_original::event_payload_path(
                    &selection(1).revision
                ))])
            )])
        );
        assert_eq!(
            held.citations.keys().cloned().collect::<BTreeSet<_>>(),
            concepts(&["a", "c"])
        );
        assert_eq!(
            held.citations["wiki/concepts/c.md"],
            intact.citations["wiki/concepts/c.md"]
        );
        assert!(matches!(
            rss_concept_citations(root.path(), origin, &raw),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        let mut plan = crate::MutationPlan::default();
        assert!(matches!(
            guard_rss_evidence(&mut plan, root.path(), origin, &raw),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        let mut plan = crate::MutationPlan::default();
        guard_rss_evidence_holding(&mut plan, root.path(), origin, &raw, &concepts(&["b"]))
            .unwrap();
        assert!(cites("c", 2).unwrap());
        assert!(matches!(
            cites("b", 1),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        std::fs::write(&payload, payload_bytes).unwrap();

        let manifest = root.path().join(&historical_reference.manifest_path);
        let manifest_bytes = std::fs::read(&manifest).unwrap();
        std::fs::remove_file(&manifest).unwrap();
        let held = evidence().unwrap();
        assert_eq!(
            held.lost.keys().cloned().collect::<BTreeSet<_>>(),
            concepts(&["a"])
        );
        assert!(cites("b", 1).unwrap());
        assert!(matches!(
            cites("a", 0),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        let b = Path::new("wiki/concepts/b.md");
        inspect_rss_citation(root.path(), b, &citation(1), 0, 100).unwrap();
        inspect_rss_evidence_inventory(root.path(), origin, b, None, 0, 10).unwrap();
        assert!(matches!(
            inspect_rss_evidence_inventory(
                root.path(),
                origin,
                Path::new("wiki/concepts/a.md"),
                None,
                0,
                10
            ),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        let subjects = [
            "wiki/concepts/a.md".to_owned(),
            "wiki/concepts/b.md".to_owned(),
        ];
        assert!(
            crate::find_rss_evidence_binding(root.path(), &subjects, &citation(1), &raw, &read)
                .unwrap()
                .is_some(),
            "a subject that proves the event decides the binding, whatever precedes it"
        );
        assert!(matches!(
            crate::find_rss_evidence_binding(
                root.path(),
                &subjects[..1],
                &citation(0),
                &raw,
                &read
            ),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        let unlinked = raw.replace(
            "- [A](../wiki/concepts/a.md)",
            "See [A](../wiki/concepts/a.md).",
        );
        assert!(
            matches!(
                rss_concept_evidence_controlled(root.path(), origin, &unlinked, &read),
                Err(VaultError::Original(_))
            ),
            "a lost binding still needs its generated link"
        );
        std::fs::write(&manifest, manifest_bytes).unwrap();

        std::fs::remove_file(root.path().join(&current_reference.manifest_path)).unwrap();
        assert!(matches!(
            evidence(),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
    }

    #[test]
    fn rss_body_links_preserve_selected_evidence_and_physical_lines_after_yaml_fences() {
        let root = tempfile::tempdir().unwrap();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let event: lk_core::event::Event = serde_json::from_value(serde_json::json!({
            "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Title", "body":"Original evidence.",
            "url":"https://example.com", "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        })).unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let reference = crate::publish_rss_original(&session, &capture).unwrap();
        let selected = &capture.manifest.events[0];
        let bindings = serde_json::json!([{
            "schema":RSS_EVIDENCE_SCHEMA, "concept":"wiki/concepts/topic.md", "manifest":reference,
            "events":[{"event_id":selected.event_id,"revision":selected.revision}]
        }]);
        let prefix = format!(
            "\u{feff}---\r\ntype: daily\r\nsource: rss\r\ncreated: 2026-10-18\r\nsource_record: {{rss_original: {}}}\r\nconcept_evidence: {bindings}\r\nliteral: |\r\n  ```\r\n  [Metadata](../wiki/concepts/topic.md)\r\n---\r\n\r\n",
            serde_json::to_string(&reference).unwrap()
        );
        let origin = Path::new("daily/rss.md");
        for ending in ["\n", "\r\n", "\r"] {
            let raw = format!(
                "{prefix}{}",
                "<div>\n[HTML](../wiki/concepts/topic.md)\n</div>\n\n<!--\n```\n-->\n\n## Related Concepts\n- [Topic](../wiki/concepts/topic.md)\n".replace('\n', ending)
            );
            for authored in [false, true] {
                let raw = if authored {
                    format!(
                        "{raw}{ending}An authored [Topic](../wiki/concepts/topic.md) reference.{ending}"
                    )
                } else {
                    raw.clone()
                };
                let previews = rss_link_previews(root.path(), origin, &raw).unwrap();
                assert_eq!(previews.len(), 1);
                assert_eq!(previews[&21].total, 1);
                assert_eq!(previews[&21].events[0].revision, selected.revision);
                let citations = rss_concept_citations(root.path(), origin, &raw).unwrap();
                let citations = &citations["wiki/concepts/topic.md"];
                assert_eq!(citations.len(), 1 + usize::from(authored));
                assert_eq!(
                    citations
                        .iter()
                        .filter(|citation| citation.rss_event.is_some())
                        .count(),
                    1
                );
                let mut plan = crate::MutationPlan::default();
                guard_rss_evidence(&mut plan, root.path(), origin, &raw).unwrap();
                session.apply(plan).unwrap();
            }
        }
        #[cfg(unix)]
        {
            let origin = Path::new(r"daily/rss\entry.md");
            let raw = format!(
                "{prefix}## Related Concepts\n- [Topic](../wiki/concepts/topic.md)\n\nAn authored [Topic](../wiki/concepts/topic.md) reference.\n"
            );
            let map = rss_concept_citations(root.path(), origin, &raw).unwrap();
            let citations = &map["wiki/concepts/topic.md"];
            assert_eq!(citations.len(), 2);
            assert!(
                citations
                    .iter()
                    .all(|citation| citation.path == origin.to_str().unwrap())
            );
            let from = Path::new("wiki/concepts/topic.md");
            let into = Path::new(r"wiki/concepts/a\b.md");
            std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
            for path in [from, into] {
                std::fs::write(
                    root.path().join(path),
                    "---\ntype: concept\n---\nConcept.\n",
                )
                .unwrap();
            }
            let error =
                repoint_rss_evidence(root.path(), &raw, &[(from.into(), into.into())]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("invalid RSS concept evidence destination")
            );
        }
    }
}
