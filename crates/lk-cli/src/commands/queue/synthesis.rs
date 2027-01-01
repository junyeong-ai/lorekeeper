use std::collections::BTreeMap;
use std::path::Path;

use lk_queue::{SectionResult, SynthesisResult};

use super::{TaskStatus, classify_task, read_pending_tasks, resolve_target_path};

pub(super) use lk_core::concept::file_revision as revision;

#[derive(Default)]
pub(super) struct ApplyResult {
    pub applied: usize,
    pub dropped: usize,
    pub failed: usize,
    pub unreadable: usize,
    pub quarantined: usize,
    pub report: super::application::Report,
}

/// Apply staged synthesis under the queue's writer lock, or preview it without a session. Sources
/// and the target are validated again at publication; failed results stay available for diagnosis.
pub(super) fn apply(
    root: &Path,
    queue: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    session: Option<&lk_vault::MutationSession>,
    orphaned: &std::collections::BTreeSet<(String, String)>,
    read: &lk_vault::ReadControl,
) -> miette::Result<ApplyResult> {
    let dry_run = session.is_none();
    let dir = queue.join(lk_queue::RESULTS_SUBDIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ApplyResult::default());
        }
        Err(error) => return Err(miette::miette!("read {}: {error}", dir.display())),
    };
    let mut paths = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| miette::miette!("{e}"))?;
    paths.retain(|p| {
        p.to_string_lossy()
            .ends_with(lk_queue::SYNTHESIS_RESULT_SUFFIX)
            || p.to_string_lossy()
                .ends_with(lk_queue::SECTION_RESULT_SUFFIX)
    });
    if paths.is_empty() {
        return Ok(ApplyResult::default());
    }
    paths.sort();
    let pending = read_pending_tasks(queue)?;

    let mut report = ApplyResult {
        report: super::application::Report::new(dry_run),
        ..Default::default()
    };
    let mut proposals: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for path in paths {
        let section = path
            .to_string_lossy()
            .ends_with(lk_queue::SECTION_RESULT_SUFFIX);
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) => {
                report.failed += 1;
                report.report.fail(miette::Report::msg(format!(
                    "read staged result {}: {error}",
                    path.display()
                )));
                return Ok(report);
            }
        };
        let decoded = if section {
            serde_json::from_slice::<SectionResult>(&raw).map(|result| SynthesisResult {
                task_id: result.task_id,
                cache_hash: result.cache_hash,
                target_revision: result.target_revision,
                context_revision: result.context_revision.unwrap_or_default(),
                synthesis: result.body,
                review_refs: None,
                gap_claims: None,
                related: None,
            })
        } else {
            serde_json::from_slice::<SynthesisResult>(&raw)
        };
        let result = match decoded {
            Ok(result) => result,
            Err(error) => {
                report.unreadable += 1;
                report.report.unreadable += 1;
                report.report.fail(miette::Report::msg(format!(
                    "unreadable staged section payload {}: {error}",
                    path.display()
                )));
                let moved = super::quarantine(
                    root,
                    &super::corrupt_store(),
                    &[(path.clone(), error.to_string())],
                    dry_run,
                );
                report.quarantined += moved;
                report.report.quarantined += moved;
                eprintln!(
                    "  ✗ {}: invalid staged section payload: {error}",
                    path.display()
                );
                return Ok(report);
            }
        };
        if orphaned.contains(&(result.task_id.clone(), result.cache_hash.clone())) {
            continue;
        }
        proposals
            .entry((section, result.task_id.clone(), result.cache_hash.clone()))
            .or_default()
            .push((path, result));
    }
    let mut formats = BTreeMap::new();
    for (section, task_id, cache_hash) in proposals.keys() {
        if formats.insert((task_id, cache_hash), section).is_some() {
            report.report.fail(miette::miette!(
                "one retained task has incompatible section and synthesis result formats"
            ));
            return Ok(report);
        }
    }
    let mut proposals = proposals.into_iter().collect::<Vec<_>>();
    proposals.sort_by(|left, right| left.1[0].0.cmp(&right.1[0].0));
    for ((section, _, _), group) in proposals {
        let (path, result) = &group[0];
        let captured = if section {
            let values = group
                .iter()
                .map(|(path, result)| {
                    (
                        path.clone(),
                        SectionResult {
                            context_revision: (!result.context_revision.is_empty())
                                .then(|| result.context_revision.clone()),
                            task_id: result.task_id.clone(),
                            cache_hash: result.cache_hash.clone(),
                            target_revision: result.target_revision.clone(),
                            body: result.synthesis.clone(),
                        },
                    )
                })
                .collect::<Vec<_>>();
            super::application::capture_group(root, &values)
        } else {
            super::application::capture_group(root, &group)
        };
        let snapshots = match captured {
            Ok(snapshots) => snapshots,
            Err(error) => {
                report.report.fail(error);
                return Ok(report);
            }
        };
        if pending.unparseable == 0
            && !pending
                .tasks
                .contains_key(&(result.task_id.clone(), result.cache_hash.clone()))
        {
            let quarantined = super::application::quarantine_group(
                root,
                super::application::ResultStore::Orphaned,
                &snapshots,
                ORPHANED,
                lk_vault::MutationPlan::default(),
                session,
            );
            if let Err(error) = quarantined {
                report.report.fail(error);
                return Ok(report);
            }
            eprintln!("  ✗ {}: {ORPHANED}", path.display());
            report.report.outcome(
                None,
                &snapshots,
                super::application::Outcome::Orphaned {
                    reason: ORPHANED.into(),
                },
            );
            continue;
        }
        let mut identity = None;
        let result = (|| -> miette::Result<bool> {
            let Some(task) = pending
                .tasks
                .get(&(result.task_id.clone(), result.cache_hash.clone()))
            else {
                return Err(miette::miette!(
                    "no matching readable task; repair unparseable queue lines before deciding this result's fate"
                ));
            };
            if section {
                let supported = task.kind.supports_target(task.target.kind)
                    && !matches!(
                        task.kind,
                        lk_queue::TaskKind::ExtractConcepts | lk_queue::TaskKind::SynthesizeConcept
                    );
                if !supported || task.anchors().len() != 1 {
                    return Err(miette::miette!(
                        "section result does not match a supported single-section task"
                    ));
                }
            } else if task.kind != lk_queue::TaskKind::SynthesizeConcept
                || task.target.kind != lk_queue::TargetKind::ConceptSynthesis
            {
                return Err(miette::miette!("result requires a concept synthesis task"));
            }
            let classification = super::classification::capture(root, task, &mut BTreeMap::new())?;
            match classification.status() {
                TaskStatus::Current => {}
                TaskStatus::Done
                | TaskStatus::Stale
                | TaskStatus::MissingTarget
                | TaskStatus::InvalidTarget => {
                    super::application::retire_group(
                        root,
                        task,
                        &snapshots,
                        classification,
                        session,
                    )?;
                    return Ok(false);
                }
                status @ (TaskStatus::Unreadable | TaskStatus::InvalidRequest) => {
                    let held = super::ResultHeld::of(task, status).expect("a held status");
                    return Err(miette::Report::new(held));
                }
            }
            identity = Some(super::application::TaskIdentity::capture(root, task)?);
            let expected = serde_json::to_value(result).map_err(|e| miette::miette!("{e}"))?;
            for (_, proposal) in group.iter().skip(1) {
                if serde_json::to_value(proposal).map_err(|e| miette::miette!("{e}"))? != expected {
                    return Err(super::application::rejection(
                        super::application::RejectionKind::ConflictingProposals,
                        "conflicting section/synthesis results for the same retained task and input; review and reconcile all retained proposals to one agreed value before retrying",
                    ));
                }
            }
            let target = resolve_target_path(&task.target.vault_path)
                .ok_or_else(|| miette::miette!("invalid target"))?;
            let original = super::read_page(root, &target).map_err(|e| miette::miette!("{e}"))?;
            if revision(&original) != result.target_revision {
                return Err(super::application::rejection(
                    super::application::RejectionKind::TargetChanged,
                    "target changed; read the current page and regenerate this result",
                ));
            }
            let mut plan = lk_vault::MutationPlan::default();
            let value = if section {
                serde_json::to_value(SectionResult {
                    context_revision: (!result.context_revision.is_empty())
                        .then(|| result.context_revision.clone()),
                    task_id: result.task_id.clone(),
                    cache_hash: result.cache_hash.clone(),
                    target_revision: result.target_revision.clone(),
                    body: result.synthesis.clone(),
                })
            } else {
                serde_json::to_value(result)
            }
            .map_err(|e| miette::miette!("{e}"))?;
            let reviews = super::super::work::guard_queue(
                root,
                config,
                config_revision,
                &result.task_id,
                value,
                &mut plan,
                read,
            )?;
            let published = reviews
                .callout
                .filter(|_| !result.synthesis.trim().is_empty())
                .map(|callout| SynthesisResult {
                    synthesis: format!("{}\n\n{callout}", result.synthesis.trim_end()),
                    ..result.clone()
                });
            let content = prepare_content(
                root,
                &target,
                &original,
                task,
                published.as_ref().unwrap_or(result),
            )?;
            task.generation_policy()
                .map_err(|e| miette::miette!("{e}"))?;
            let content = lk_vault::set_llm_input(
                &content,
                &task.target.kind.completion_key(),
                &serde_json::to_string(&task.cache_hash).expect("cache hash serializes"),
            )
            .ok_or_else(|| miette::miette!("cannot stamp completion"))?;
            let content = super::stamp_policy(&content, Some(task), task.target.kind)?;
            let content = match reviews.record {
                Some(record) => lk_vault::set_llm_input(
                    &content,
                    lk_core::frontmatter::field::SYNTHESIS_REVIEWS,
                    &lk_core::concept::yaml_scalar(&record),
                )
                .ok_or_else(|| miette::miette!("cannot record referenced reviews"))?,
                None => content,
            };
            // The bodies a concept synthesis wrote, so a request that read the concept before
            // can tell this rewrite from an authored correction (`work/snapshot.rs`). Section
            // results also apply here; their pages record nothing and are read as they are.
            let content = if task.kind == lk_queue::TaskKind::SynthesizeConcept {
                let headings = task
                    .anchors()
                    .into_iter()
                    .map(|anchor| {
                        anchor
                            .strip_prefix("## ")
                            .ok_or_else(|| miette::miette!("invalid section anchor"))
                    })
                    .collect::<miette::Result<Vec<_>>>()?;
                lk_vault::record_generated_sections(&content, &headings)
                    .ok_or_else(|| miette::miette!("cannot record the sections synthesis wrote"))?
            } else {
                content
            };
            if !dry_run {
                if classify_task(root, task, &mut BTreeMap::new())? != TaskStatus::Current
                    || super::read_page(root, &target).map_err(|e| miette::miette!("{e}"))?
                        != original
                {
                    return Err(miette::miette!(
                        "synthesis inputs changed before publication"
                    ));
                }
                validate_links(root, &target, &result.synthesis)?;
                if let Some(body) = &result.related {
                    validate_links(root, &target, body)?;
                }
                let citations: Vec<lk_core::concept::Citation> = task
                    .input
                    .get("citations")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| miette::miette!("{e}"))?
                    .unwrap_or_default();
                guard_citations(&mut plan, root, &target, &citations)?;
                plan.edit(&target, original, content);
                super::rejections::remove_matching(root, task, &mut plan)?;
                for snapshot in &snapshots {
                    plan.remove(&snapshot.proposal.path, snapshot.raw.clone());
                }
                session
                    .ok_or_else(|| miette::miette!("publication requires mutation session"))?
                    .apply(plan)
                    .map_err(crate::commands::typed_error)?;
            }
            Ok(true)
        })();
        match result {
            Ok(true) => {
                report.applied += 1;
                report
                    .report
                    .outcome(identity, &snapshots, super::application::Outcome::Applied);
            }
            Ok(false) => {
                report.dropped += group.len();
                report.report.outcome(
                    None,
                    &snapshots,
                    super::application::Outcome::Dropped {
                        reason: "done, stale, missing or invalid target".into(),
                    },
                );
            }
            Err(error) => {
                let held = report.report.held;
                report.failed += 1;
                eprintln!("  ✗ {}: {error}", path.display());
                let task = pending
                    .tasks
                    .get(&(group[0].1.task_id.clone(), group[0].1.cache_hash.clone()));
                if let Some(task) = task {
                    if let Err(fatal) = super::application::reject_group(
                        &mut report.report,
                        root,
                        config,
                        config_revision,
                        task,
                        &snapshots,
                        error,
                        session,
                    ) {
                        report.report.fail(fatal);
                        return Ok(report);
                    }
                    if report.report.held > held {
                        report.failed -= 1;
                    }
                } else {
                    report.report.fail(error);
                    return Ok(report);
                }
            }
        }
    }
    Ok(report)
}

pub(in crate::commands) fn prepare_content(
    root: &Path,
    target: &Path,
    original: &str,
    task: &lk_queue::QueueTask,
    result: &SynthesisResult,
) -> miette::Result<String> {
    if task.kind == lk_queue::TaskKind::SynthesizeConcept && result.synthesis.trim().is_empty() {
        return Err(super::application::rejection(
            super::application::RejectionKind::InvalidSection,
            "synthesis must state the evidence or its limits",
        ));
    }
    if task.kind == lk_queue::TaskKind::RefineEvents {
        let heading = task
            .target
            .anchor
            .strip_prefix("## ")
            .ok_or_else(|| miette::miette!("invalid section anchor"))?;
        let previous = lk_vault::section_body(original, heading)
            .ok_or_else(|| miette::miette!("missing event section"))?;
        if event_headings(previous) != event_headings(&result.synthesis) {
            return Err(super::application::rejection(
                super::application::RejectionKind::InvalidSection,
                "refinement must preserve the event heading sequence",
            ));
        }
    }
    let anchors = task.anchors();
    if (anchors.len() == 2) != result.related.is_some() {
        return Err(super::application::rejection(
            super::application::RejectionKind::InvalidSection,
            "related section must match the task's anchors",
        ));
    }
    let invalid = |error: lk_core::markdown::SectionBodyError| {
        super::application::rejection(
            super::application::RejectionKind::InvalidSection,
            error.to_string(),
        )
    };
    let mut sections = Vec::new();
    for (anchor, body) in anchors
        .iter()
        .zip(std::iter::once(&result.synthesis).chain(result.related.iter()))
    {
        lk_core::markdown::validate_generated_body(body).map_err(invalid)?;
        validate_links(root, target, body)?;
        let heading = anchor
            .strip_prefix("## ")
            .ok_or_else(|| miette::miette!("invalid section anchor"))?;
        sections.push((heading, body.as_str()));
    }
    match lk_vault::replace_generated_sections(original, &sections) {
        Ok(content) => Ok(content),
        Err(lk_vault::VaultError::SectionBody(error)) => Err(invalid(error)),
        Err(error) => Err(miette::miette!("{error}")),
    }
}

fn guard_citations(
    plan: &mut lk_vault::MutationPlan,
    root: &Path,
    target: &Path,
    citations: &[lk_core::concept::Citation],
) -> miette::Result<()> {
    let mut rss = None;
    for citation in citations {
        if citation.rss_event.is_some() {
            if rss.is_none() {
                rss = Some(
                    lk_vault::RssEvidenceCapture::build(root, &lk_vault::ReadControl::default())
                        .map_err(crate::commands::typed_error)?,
                );
            }
            rss.as_mut()
                .expect("RSS capture initialized")
                .load_citation(target, citation)
                .map_err(crate::commands::typed_error)?;
        } else {
            let path = resolve_target_path(&citation.path)
                .ok_or_else(|| miette::miette!("invalid citation path: {}", citation.path))?;
            let content = super::read_page(root, &path)
                .map_err(|error| miette::miette!("read {}: {error}", path.display()))?;
            let page = lk_core::frontmatter::parse_page(&content)
                .map_err(|error| miette::miette!("parse {}: {error}", path.display()))?;
            if lk_core::concept::source_revision(&page) != citation.revision {
                return Err(miette::Report::new(
                    crate::commands::work::SourceChanged::new(format!(
                        "synthesis citation changed before publication: {}",
                        path.display()
                    )),
                ));
            }
            plan.require(path, content, lk_vault::Pin::Editable);
        }
    }
    if let Some(rss) = rss {
        rss.guard(plan).map_err(crate::commands::typed_error)?;
    }
    Ok(())
}

/// Why a staged result whose exact identity matches no pending task is quarantined.
pub(super) const ORPHANED: &str = "no matching pending task for this result's exact task id and cache hash: its request was retired or the identity is invalid; the result is quarantined under results/orphaned and independent work continues";

/// The shared parser ignores external URLs, images, code and local anchors. Every
/// page reference introduced by a staged section must already have a destination.
fn validate_links(root: &Path, target: &Path, body: &str) -> miette::Result<()> {
    for destination in lk_core::link::extract_dests(body) {
        let path = lk_core::link::resolve_dest(target, &destination).ok_or_else(|| {
            super::application::rejection(
                super::application::RejectionKind::InvalidResultLink,
                format!("section link escapes the vault: {destination}"),
            )
        })?;
        if path.as_os_str().is_empty() {
            return Err(super::application::rejection(
                super::application::RejectionKind::InvalidResultLink,
                format!("section link must address a page: {destination}"),
            ));
        }
        let full = lk_vault::page_path(root, &path)
            .map_err(|error| miette::miette!("invalid section link {destination}: {error}"))?;
        let metadata = match lk_core::fs::metadata(full) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(miette::miette!(
                    "read section link {}: {error}",
                    path.display()
                ));
            }
        };
        if metadata.is_none_or(|metadata| !metadata.is_file()) {
            return Err(super::application::rejection(
                super::application::RejectionKind::InvalidResultLink,
                format!("section links to a missing page: {}", path.display()),
            ));
        }
    }
    Ok(())
}

/// Event identity is structural; prose and source attribution remain semantic judgments.
fn event_headings(body: &str) -> Vec<&str> {
    lk_core::markdown::root_headings(body)
        .into_iter()
        .filter(|heading| heading.level as usize == 3)
        .map(|heading| body[heading.range].trim_end())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_link_is_a_typed_invalid_page_address() {
        let root = tempfile::tempdir().unwrap();
        let body = "See [root](/).";
        assert_eq!(lk_core::link::extract_dests(body), vec!["/"]);
        let error =
            validate_links(root.path(), Path::new("wiki/documents/source.md"), body).unwrap_err();
        assert!(
            matches!(error.downcast_ref::<super::super::application::PublicationRejection>(), Some(rejection) if rejection.kind == super::super::application::RejectionKind::InvalidResultLink)
        );
    }

    #[test]
    fn rss_citation_batch_guards_unique_dependencies_and_rejects_changed_payload() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let origin = Path::new("daily/rss.md");
        let target = Path::new("wiki/concepts/topic.md");
        let before = "---\ntype: concept\n---\nA scoped claim.\n";
        let events = (0..2)
            .map(|index| {
                serde_json::from_value::<lk_core::event::Event>(serde_json::json!({
                    "id": format!("rss:2026-10-18:{index:016x}"),
                    "source_id": "rss", "source_type": "rss",
                    "timestamp": "2026-10-18T00:00:00Z", "date": "2026-10-18",
                    "title": format!("Article {index}"), "body": format!("Evidence {index}."),
                    "url": null, "author": null, "labels": [], "category": null,
                    "performance_category": null, "is_self": false, "is_personal": false,
                    "metadata": {},
                }))
                .unwrap()
            })
            .collect::<Vec<_>>();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(
            &events.iter().collect::<Vec<_>>(),
        )
        .unwrap();
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
        drop(session);
        let bindings = serde_json::json!([{
            "schema": lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
            "concept": "wiki/concepts/topic.md", "manifest": reference,
            "events": capture.manifest.events.iter().map(|event| serde_json::json!({
                "event_id": event.event_id, "revision": event.revision,
            })).collect::<Vec<_>>(),
        }]);
        let raw = format!(
            "---\ntype: daily\nsource: rss\ncreated: 2026-10-18\nsource_record: {{rss_original: {}}}\nconcept_evidence: {bindings}\n---\n## Related Concepts\n- [Topic](../wiki/concepts/topic.md)\n",
            serde_json::to_string(&reference).unwrap()
        );
        std::fs::create_dir_all(root.join("daily")).unwrap();
        std::fs::create_dir_all(root.join("wiki/concepts")).unwrap();
        std::fs::write(root.join(origin), &raw).unwrap();
        std::fs::write(root.join(target), before).unwrap();
        let citations = lk_vault::rss_concept_citations(root, origin, &raw)
            .unwrap()
            .remove("wiki/concepts/topic.md")
            .unwrap();
        assert_eq!(citations.len(), 2);
        let mut plan = lk_vault::MutationPlan::default();
        guard_citations(&mut plan, root, target, &citations).unwrap();
        let encoded = serde_json::to_value(&plan).unwrap();
        let steps = encoded["steps"].as_array().unwrap();
        assert_eq!(
            steps.len(),
            4,
            "one origin, one manifest and two selected payloads"
        );
        let paths = steps
            .iter()
            .map(|step| Path::new(step["path"].as_str().unwrap()).to_path_buf())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(paths.len(), 4);
        assert!(paths.contains(origin));
        assert!(paths.contains(Path::new(&reference.manifest_path)));
        plan.edit(
            target,
            before.into(),
            format!("{before}Published synthesis.\n"),
        );
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        std::fs::write(
            root.join(format!(
                "{}/events/{}.json",
                lk_core::rss_original::RSS_ORIGINAL_STORE,
                citations[1].revision,
            )),
            "changed selected payload",
        )
        .unwrap();
        assert!(session.apply(plan).is_err());
        assert_eq!(std::fs::read_to_string(root.join(target)).unwrap(), before);
    }

    #[test]
    fn ordinary_citation_guards_refuse_changes_before_publication_and_recovery() {
        const ORIGINAL: &str = "---\ntype: document\ntitle: Evidence\n---\nOriginal evidence.\n";
        const CHANGED: &str = "---\ntype: document\ntitle: Evidence\n---\nChanged evidence.\n";
        let source = Path::new("source.md");
        let target = Path::new("concept.md");
        let citation = lk_core::concept::Citation::new(
            source,
            &lk_core::frontmatter::parse_page(ORIGINAL).unwrap(),
        );
        for replacement in [Some(ORIGINAL), Some(CHANGED), None] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join(source), ORIGINAL).unwrap();
            std::fs::write(root.path().join(target), "before").unwrap();
            let mut plan = lk_vault::MutationPlan::default();
            guard_citations(
                &mut plan,
                root.path(),
                target,
                std::slice::from_ref(&citation),
            )
            .unwrap();
            plan.edit(target, "before".into(), "synthesis and completion".into());
            let state = root.path().join(".lorekeeper/mutation");
            std::fs::create_dir_all(&state).unwrap();
            let journal = serde_json::json!({"version": 1, "plan": plan}).to_string();
            std::fs::write(state.join("pending.json"), &journal).unwrap();
            match replacement {
                Some(content) => std::fs::write(root.path().join(source), content).unwrap(),
                None => std::fs::remove_file(root.path().join(source)).unwrap(),
            }
            let recovered = lk_vault::MutationSession::acquire(root.path());
            if replacement == Some(ORIGINAL) {
                assert!(recovered.is_ok());
                assert_eq!(
                    std::fs::read_to_string(root.path().join(target)).unwrap(),
                    "synthesis and completion"
                );
                assert!(!state.join("pending.json").exists());
            } else {
                assert!(recovered.is_err());
                assert_eq!(
                    std::fs::read_to_string(root.path().join(target)).unwrap(),
                    "before"
                );
                assert_eq!(
                    std::fs::read_to_string(state.join("pending.json")).unwrap(),
                    journal
                );
                assert!(
                    guard_citations(
                        &mut lk_vault::MutationPlan::default(),
                        root.path(),
                        target,
                        std::slice::from_ref(&citation)
                    )
                    .is_err()
                );
            }
        }
    }
}
