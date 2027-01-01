use std::path::{Path, PathBuf};

use miette::IntoDiagnostic;
use serde_json::{Value, json};

use super::state::{RequestHold, Standing};
use super::{Prepared, Subject};

pub(in crate::commands) struct Section {
    pub request: Value,
    pub max_response_bytes: usize,
    prepared: Prepared,
    result: lk_queue::SectionResult,
    binding: super::preparation::Binding,
}

pub(in crate::commands) enum Preparation {
    Ready(Box<Section>),
    NeedsAction(String),
    /// Why no whole request of the section fits its bounds.
    Capacity(String),
}

impl Section {
    pub fn validate_response(
        &self,
        response: &crate::commands::execution::finalization::SectionResponse,
    ) -> miette::Result<()> {
        if let crate::commands::execution::finalization::SectionResponse::Complete(body) = response
        {
            super::validate_section_response(&self.request, body)?;
        }
        Ok(())
    }
}

use super::action::{Action, SECTION, digest};

fn action_path(task_id: &str, cache_hash: &str) -> PathBuf {
    SECTION.path(task_id, cache_hash)
}
fn read_action(
    root: &Path,
    task_id: &str,
    cache_hash: &str,
) -> miette::Result<Option<(String, Action)>> {
    SECTION.read(root, task_id, cache_hash)
}
pub(in crate::commands) fn plan_prune(
    root: &Path,
    pending: &std::collections::BTreeSet<(String, String)>,
    plan: &mut lk_vault::MutationPlan,
    damaged: &mut super::host::DamagedRecords,
) -> miette::Result<usize> {
    SECTION.plan_prune(root, pending, plan, damaged)
}

#[cfg(test)]
pub(in crate::commands) fn prepare(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    task_id: &str,
) -> miette::Result<Preparation> {
    prepare_controlled(
        &lk_vault::MutationSession::acquire(root).into_diagnostic()?,
        config,
        config_revision,
        task_id,
        &lk_vault::ReadControl::default(),
    )
}

pub(in crate::commands) fn prepare_controlled(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    task_id: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<Preparation> {
    let root = session.root();
    let task = crate::commands::queue::current_task_controlled(root, task_id, read)?;
    if !crate::commands::execution::finalization::supports(task.kind) {
        return Err(miette::miette!("task requires interactive processing"));
    }
    let mut original = super::resources::task_controlled(root, config, task_id, read)?;
    let work = super::expected(root, &mut original, config, config_revision)?;
    if work.plan.parts.len() != 1 || work.is_planned(root)? {
        return Err(miette::Report::new(super::SourceChanged::new(
            "existing or partitioned work requires its guarded Work protocol",
        )));
    }
    let prepared = super::resources::section_task_controlled(root, config, task_id, read)?;
    let WholeRequest {
        result,
        request,
        max_response_bytes,
    } = match whole_request(root, config, config_revision, &task, &prepared) {
        Ok(whole) => whole,
        Err(error)
            if error
                .downcast_ref::<super::generation::ResultCapacity>()
                .is_some() =>
        {
            return Ok(Preparation::Capacity(error.to_string()));
        }
        Err(error) => return Err(error),
    };
    let bounds = super::limits(config)?;
    let request_bytes = serde_json::to_vec(&request).into_diagnostic()?.len();
    if request_bytes > bounds.max_input_bytes {
        return Ok(Preparation::Capacity(format!(
            "complete section request needs {request_bytes} bytes, above max_input_bytes {}; the next plan routes it to bounded Work when that route fits",
            bounds.max_input_bytes
        )));
    }
    let request_revision = digest(&request)?;
    let context_revision = prepared.revision(config_revision)?;
    // The request states its context, so an action of that request under another context is a
    // record its store never writes.
    let action =
        match read_action(root, task_id, &task.cache_hash).and_then(|action| match action {
            Some((_, action))
                if action.request_revision == request_revision
                    && action.context_revision != context_revision =>
            {
                Err(super::host::DamagedHold::report(
                    &super::action::SECTION.path(task_id, &task.cache_hash),
                    "section action context differs from its request",
                ))
            }
            action => Ok(action),
        }) {
            Ok(action) => action,
            Err(error) => {
                return super::host::DamagedHold::reason(&error)
                    .map(Preparation::NeedsAction)
                    .ok_or(error);
            }
        };
    if let Some((_, action)) = action
        && action.request_revision == request_revision
        && let Some(reason) = super::rejudgment::standing(action.judged, action.reason)
    {
        return Ok(Preparation::NeedsAction(reason));
    }
    let binding = super::preparation::Binding::build(
        super::preparation::Key::WholeSection {
            task_id: task.task_id,
            cache_hash: task.cache_hash,
        },
        task.target.vault_path,
        result.target_revision.clone(),
        &json!({"work":request["work"],"events":request["events"]}),
        &request,
        &crate::commands::execution::finalization::schema(&request),
    )?;
    if let Some(reason) = binding.held(root)? {
        return Ok(Preparation::NeedsAction(reason));
    }
    Ok(Preparation::Ready(Box::new(Section {
        request,
        max_response_bytes,
        prepared,
        result,
        binding,
    })))
}

struct WholeRequest {
    result: lk_queue::SectionResult,
    request: Value,
    max_response_bytes: usize,
}

/// The whole-input request answering `task` from its section capture `prepared`.
fn whole_request(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    task: &lk_queue::QueueTask,
    prepared: &Prepared,
) -> miette::Result<WholeRequest> {
    let result = lk_queue::SectionResult {
        task_id: task.task_id.clone(),
        cache_hash: task.cache_hash.clone(),
        target_revision: match &prepared.subject {
            Subject::Queue {
                target_revision, ..
            } => target_revision.clone(),
            _ => unreachable!("queue task"),
        },
        context_revision: Some(prepared.revision(config_revision)?),
        body: String::new(),
    };
    let events = (task.kind == lk_queue::TaskKind::RefineEvents)
        .then(|| super::refinement_events(root, prepared, task))
        .transpose()?;
    let max_response_bytes = max_response_bytes(
        &result,
        events.as_ref(),
        super::limits(config)?.max_result_bytes,
    )?;
    let input = json!({"context":{"subject":prepared.subject,"purpose":prepared.context["purpose"]},
        "context_revision":prepared.revision(config_revision)?,"resources":prepared.resources});
    let request = crate::commands::execution::finalization::whole_request(
        &input,
        events,
        max_response_bytes,
    )?;
    Ok(WholeRequest {
        result,
        request,
        max_response_bytes,
    })
}

/// What the complete reply of `result`, a section result with an empty body, may take under
/// `max_result_bytes`: its `max_response_bytes`. A refinement's reply returns only the text of
/// each of its `events`, around which Rust writes their headings and source links
/// (`finalization::minimum_body_bytes`), so a result bound below those bytes and the result's
/// identity leaves no reply that completes it: a `ResultCapacity`, refused before any call on
/// either route.
pub(super) fn max_response_bytes(
    result: &lk_queue::SectionResult,
    events: Option<&Value>,
    max_result_bytes: usize,
) -> miette::Result<usize> {
    use crate::commands::execution::finalization;
    let events = events.and_then(Value::as_array);
    let minimum_bytes = serde_json::to_vec(result).into_diagnostic()?.len()
        + events.map_or(0, |events| finalization::minimum_body_bytes(events));
    if minimum_bytes > max_result_bytes {
        return Err(super::generation::ResultCapacity {
            minimum_bytes,
            max_result_bytes,
        }
        .into());
    }
    Ok(max_result_bytes - minimum_bytes
        + finalization::empty_response_bytes(events.map(Vec::as_slice)))
}

/// The bytes of `task`'s complete whole-input request. A section whose request does not fit
/// `max_input_bytes` is answered through its bounded Work, as an oversized extraction is.
pub(in crate::commands) fn whole_request_bytes(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    task: &lk_queue::QueueTask,
    read: &lk_vault::ReadControl,
) -> miette::Result<usize> {
    let prepared = super::resources::section_task_controlled(root, config, &task.task_id, read)?;
    let WholeRequest { request, .. } =
        whole_request(root, config, config_revision, task, &prepared)?;
    Ok(serde_json::to_vec(&request).into_diagnostic()?.len())
}

/// `section` as it prepares now, or none once its request changed. Inputs that no longer prepare a
/// section are a typed drift.
fn load_current(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    section: &Section,
) -> miette::Result<Option<Box<Section>>> {
    Ok(
        match prepare_controlled(
            session,
            config,
            config_revision,
            &section.result.task_id,
            section.prepared.read_control(),
        )? {
            Preparation::Ready(current) if current.request == section.request => Some(current),
            _ => None,
        },
    )
}

pub(in crate::commands) fn standing(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    section: &Section,
) -> miette::Result<Standing> {
    super::drift_as_changed(
        load_current(session, config, config_revision, section)
            .map(|current| current.map_or(Standing::Changed, |_| Standing::Open(()))),
    )
}

pub(in crate::commands) fn hold(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    section: Section,
    failure: super::state::InvocationFailure,
) -> miette::Result<RequestHold> {
    let read = section.prepared.read_control().clone();
    let current = match load_current(session, config, config_revision, &section) {
        Ok(Some(current)) => current,
        Ok(None) => return Ok(RequestHold::Changed),
        Err(error) if super::is_work_input_changed(&error) => return Ok(RequestHold::Changed),
        Err(error) => return Err(error),
    };
    let mut plan = current.binding.plan_record(
        session.root(),
        super::preparation::Disposition::invocation_failed(failure),
    )?;
    current.prepared.guard_pages(&mut plan);
    let _queue =
        crate::commands::queue::claim_writer(&session.root().join(".lorekeeper/queue"), false)?;
    let task = match crate::commands::queue::current_task_controlled(
        session.root(),
        &section.result.task_id,
        &read,
    ) {
        Ok(task) => task,
        Err(error) if super::is_work_input_changed(&error) => return Ok(RequestHold::Changed),
        Err(error) => return Err(error),
    };
    crate::commands::queue::guard_current_task(session.root(), &task, &mut plan)?;
    read.check().into_diagnostic()?;
    session.apply(plan).map_err(crate::commands::typed_error)?;
    current
        .binding
        .held(session.root())?
        .map(RequestHold::Held)
        .ok_or_else(|| miette::miette!("section hold changed after recording"))
}

pub(in crate::commands) fn finish(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    section: Section,
    response: crate::commands::execution::finalization::SectionResponse,
) -> miette::Result<Option<String>> {
    let root = session.root();
    let read = section.prepared.read_control().clone();
    let Some(current) = load_current(session, config, config_revision, &section)? else {
        return Err(miette::Report::new(super::SourceChanged::new(
            "section inputs changed; retained work must be reread",
        )));
    };
    let path = action_path(&section.result.task_id, &section.result.cache_hash);
    let (before, prior) =
        read_action(root, &section.result.task_id, &section.result.cache_hash)?.unzip();
    let mut plan = lk_vault::MutationPlan::default();
    current.prepared.guard_pages(&mut plan);
    match response {
        crate::commands::execution::finalization::SectionResponse::NeedsAction(reason)
        | crate::commands::execution::finalization::SectionResponse::InvalidBody(reason) => {
            let mut action = Action {
                schema: SECTION.schema.into(),
                task_id: section.result.task_id,
                cache_hash: section.result.cache_hash,
                context_revision: current.prepared.revision(config_revision)?,
                request_revision: digest(&section.request)?,
                reason: reason.clone(),
                exhausted: false,
                judged: None,
            };
            action.judged = Some(action.judgment_after(prior.as_ref()));
            plan.publish_expected(
                root,
                path,
                before,
                serde_json::to_string(&action).into_diagnostic()?,
            )
            .into_diagnostic()?;
            read.check().into_diagnostic()?;
            session.apply(plan).map_err(crate::commands::typed_error)?;
            Ok(Some(reason))
        }
        crate::commands::execution::finalization::SectionResponse::Complete(body) => {
            super::validate_section_response(&section.request, &body)?;
            let result = lk_queue::SectionResult {
                body,
                ..section.result
            };
            let raw = serde_json::to_string(&result).into_diagnostic()?;
            if raw.len() > super::limits(config)?.max_result_bytes {
                return Err(miette::miette!(
                    "complete section result exceeds max_result_bytes"
                ));
            }
            let value = serde_json::to_value(&result).into_diagnostic()?;
            super::guard_queue_controlled(
                root,
                config,
                config_revision,
                &result.task_id,
                value.clone(),
                None,
                &mut plan,
                &read,
            )?;
            let destination = super::queue_result_path(
                crate::commands::queue::current_task(root, &result.task_id)?.kind,
                &value,
            )?;
            plan.publish_expected(root, destination, None, raw)
                .into_diagnostic()?;
            if let Some(before) = before {
                plan.remove(path, before);
            }
            read.check().into_diagnostic()?;
            session.apply(plan).map_err(crate::commands::typed_error)?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn staged_sections_reject_new_scoped_reviews_without_retagging() {
        for bounded in [false, true] {
            assert_staged_review_scope(bounded, false);
        }
        assert_staged_review_scope(true, true);
    }

    /// The configuration of a summary fixture under `max_input_bytes`.
    #[cfg(unix)]
    fn load_summary_config(
        root: &Path,
        max_input_bytes: usize,
    ) -> (lk_core::config::Config, String) {
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path, format!(
            "vault: {{root: ., locale: en}}\nidentity: {{name: Test, email: test@example.com}}\nsources:\n  notes: {{type: manual, params: {{inbox_dir: inbox}}}}\nexecution:\n  work: {{max_input_bytes: {max_input_bytes}, max_result_bytes: 1024}}\n")).unwrap();
        lk_core::config::Config::load_with_revision(&config_path).unwrap()
    }

    /// A pending summary of a 150-line document, and the size of its complete whole request. Its
    /// source type has rules long enough that the whole request outgrows the one inspection that
    /// would read the same input.
    #[cfg(unix)]
    fn summary_fixture(root: &Path) -> (lk_queue::QueueTask, usize) {
        let queue = root.join(".lorekeeper/queue");
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        let target = "wiki/documents/source.md";
        let task = lk_queue::QueueLlmClient::new(queue.clone()).build_task(
            "fixture",
            lk_queue::TaskKind::Summarize,
            serde_json::from_value::<lk_queue::SummarizeRequest>(json!({"text":"A proposed decision, not a verified deployment.\n".repeat(150),"max_sentences":3,
                "locale":"en","source_type":"nodex","target":{"vault_path":target,"anchor":"## Summary","kind":"document-summary"}})).unwrap(),
        );
        std::fs::write(root.join(target), format!("---\ntype: document\ntitle: Source\nllm_inputs:\n  summary: {}\n---\n# Source\n\n## Summary\n\n## Content\n{}",task.cache_hash, "A proposed decision, not a verified deployment.\n".repeat(150))).unwrap();
        lk_queue::write_tasks_atomic(&queue.join("tasks.jsonl"), std::slice::from_ref(&task))
            .unwrap();
        let (config, revision) = load_summary_config(root, 1 << 20);
        let Preparation::Ready(section) = prepare(root, &config, &revision, &task.task_id).unwrap()
        else {
            panic!("ready section");
        };
        let whole = serde_json::to_vec(&section.request).unwrap().len();
        (task, whole)
    }

    #[cfg(unix)]
    #[test]
    fn a_section_whose_whole_request_exceeds_its_bound_is_answered_through_bounded_work() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let load = |max_input_bytes| load_summary_config(&root, max_input_bytes);
        let (task, whole) = summary_fixture(&root);
        let target = &task.target.vault_path;
        let route = |max_input_bytes| {
            let (config, revision) = load(max_input_bytes);
            let session = lk_vault::MutationSession::acquire(&root).unwrap();
            super::super::prepare_task(&session, &config, &revision, &task.task_id)
                .unwrap()
                .work
        };
        assert!(matches!(
            route(whole),
            super::super::TaskWork::WholeInput { .. }
        ));
        assert!(
            matches!(route(whole - 1), super::super::TaskWork::Partitioned { .. }),
            "a whole request one byte over its bound plans the section's Work"
        );
        assert!(
            matches!(route(whole - 1), super::super::TaskWork::Partitioned { .. }),
            "a planned section resumes its Work"
        );
        let (config, revision) = load(whole - 1);
        assert!(prepare(&root, &config, &revision, &task.task_id).is_err());

        let plans = || {
            walkdir::WalkDir::new(root.join(".lorekeeper/work"))
                .into_iter()
                .map(Result::unwrap)
                .filter(|entry| entry.file_name() == "plan.json")
                .count()
        };
        let saved = plans();
        let review = root.join("wiki/explorations/large-review.md");
        std::fs::create_dir_all(review.parent().unwrap()).unwrap();
        std::fs::write(&review, format!(
            "---\ntype: exploration\ntitle: Large review\nreview:\n  status: unresolved\n  subjects: [{target}]\n---\n# Large review\n{}\n",
            "Scoped review evidence. ".repeat(2000)
        )).unwrap();
        assert!(
            matches!(route(whole), super::super::TaskWork::Admission { .. }),
            "a section neither route can answer is held"
        );
        assert_eq!(plans(), saved, "and saves no plan");
        std::fs::remove_file(&review).unwrap();
        assert!(
            matches!(route(whole), super::super::TaskWork::WholeInput { .. }),
            "so its whole route answers it once that fits again"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_root_observation_its_finalizer_cannot_take_is_compacted_before_finalization() {
        use super::super::{TaskWork, prepare_task};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (task, whole) = summary_fixture(&root);
        let planned = |max_input_bytes| {
            let (config, revision) = load_summary_config(&root, max_input_bytes);
            let session = lk_vault::MutationSession::acquire(&root).unwrap();
            let work = prepare_task(&session, &config, &revision, &task.task_id)
                .unwrap()
                .work;
            drop(session);
            (config, revision, work)
        };
        let (config, revision, TaskWork::Partitioned { id }) = planned(whole - 1) else {
            panic!("a whole request over its bound plans its Work");
        };
        let (work, prepared) = super::super::load(&root, &config, &revision, &id).unwrap();
        let floor = super::super::section_floor(&root, &config, &revision, &task, &work, &prepared)
            .unwrap();
        let bound = floor + 400;
        assert!(bound < whole);
        let (config, revision, TaskWork::Partitioned { id }) = planned(bound) else {
            panic!("the section plans its Work under the tighter bound");
        };
        let (work, prepared) = super::super::load(&root, &config, &revision, &id).unwrap();
        let observe = |summary: &str| {
            let session = lk_vault::MutationSession::acquire(&root).unwrap();
            while let (_, Some(request)) =
                work.prepare_inspection(&root, &prepared.resources).unwrap()
            {
                let output = super::super::state::WorkOutput {
                    work_id: id.clone(),
                    node_id: request["node_id"].as_str().unwrap().into(),
                    input_revision: request["input_revision"].as_str().unwrap().into(),
                    summary: summary.into(),
                    findings: Vec::new(),
                    source_questions: Vec::new(),
                    unresolved: Vec::new(),
                    resolutions: Vec::new(),
                };
                work.record(&session, output, &prepared.resources).unwrap();
            }
        };
        observe(&"A proposed decision, not a verified deployment. ".repeat(12));
        assert!(
            matches!(planned(bound).2, TaskWork::Partitioned { .. }),
            "a root its finalizer cannot take is asked again"
        );
        let compactions: Value = serde_json::from_slice(
            &std::fs::read(root.join(format!(".lorekeeper/work/{id}/inspection-compactions.json")))
                .unwrap(),
        )
        .unwrap();
        let (_, compaction) = compactions["nodes"]
            .as_object()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        assert!(compaction["replaces"].is_string());
        assert!(compaction["excess_bytes"].as_u64() > Some(0));

        observe("A proposed decision.");
        assert!(
            matches!(planned(bound).2, TaskWork::RootFinalization { .. }),
            "its compacted root fits the finalizer"
        );
    }

    #[cfg(unix)]
    fn assert_staged_review_scope(bounded: bool, published: bool) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path,
            "vault: {root: ., locale: en}\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes: {type: manual, params: {inbox_dir: inbox}}\n").unwrap();
        let (config, revision) = lk_core::config::Config::load_with_revision(&config_path).unwrap();
        let queue = root.join(".lorekeeper/queue");
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        let target = "wiki/documents/source.md";
        let task = lk_queue::QueueLlmClient::new(queue.clone()).build_task(
            "fixture",
            lk_queue::TaskKind::Summarize,
            serde_json::from_value::<lk_queue::SummarizeRequest>(json!({"text":"A proposed decision.","max_sentences":3,
                "locale":"en","source_type":"manual","target":{"vault_path":target,"anchor":"## Summary","kind":"document-summary"}})).unwrap(),
        );
        std::fs::write(root.join(target), format!("---\ntype: document\ntitle: Source\nllm_inputs:\n  summary: {}\n---\n# Source\n\n## Summary\n\n## Content\nA proposed decision.\n",task.cache_hash)).unwrap();
        lk_queue::write_tasks_atomic(&queue.join("tasks.jsonl"), std::slice::from_ref(&task))
            .unwrap();
        let body = "A proposal, not a verified deployment.".to_string();
        let result = if bounded {
            let mut prepared =
                super::super::resources::task(&root, &config, &task.task_id).unwrap();
            let id = {
                let session = lk_vault::MutationSession::acquire(&root).unwrap();
                let work =
                    super::super::persist_prepared(&session, &config, &revision, &mut prepared)
                        .unwrap();
                loop {
                    let (progress, request) =
                        work.prepare_inspection(&root, &prepared.resources).unwrap();
                    if progress.complete {
                        break;
                    }
                    let request = request.unwrap();
                    work.record(
                        &session,
                        super::super::WorkOutput {
                            work_id: work.plan.id.clone(),
                            node_id: request["node_id"].as_str().unwrap().into(),
                            input_revision: request["input_revision"].as_str().unwrap().into(),
                            summary: "Exact saved source read.".into(),
                            findings: vec![],
                            source_questions: vec![],
                            unresolved: vec![],
                            resolutions: vec![],
                        },
                        &prepared.resources,
                    )
                    .unwrap();
                }
                work.plan.id
            };
            let super::super::FinalizationPreparation::Ready(section) =
                super::super::prepare_finalization(&root, &config, &revision, &id).unwrap()
            else {
                panic!("ready bounded section");
            };
            let result = lk_queue::SectionResult {
                body: body.clone(),
                ..section.result.clone()
            };
            super::super::finish_section(
                &lk_vault::MutationSession::acquire(&root).unwrap(),
                &config,
                &revision,
                &id,
                *section,
                body,
                &lk_vault::ReadControl::default(),
            )
            .unwrap();
            result
        } else {
            let Preparation::Ready(section) =
                prepare(&root, &config, &revision, &task.task_id).unwrap()
            else {
                panic!("ready section");
            };
            let result = lk_queue::SectionResult {
                body: body.clone(),
                ..section.result.clone()
            };
            finish(
                &lk_vault::MutationSession::acquire(&root).unwrap(),
                &config,
                &revision,
                *section,
                crate::commands::execution::finalization::SectionResponse::Complete(body),
            )
            .unwrap();
            result
        };
        let value = serde_json::to_value(&result).unwrap();
        super::super::prepare_queue_publication(
            &root,
            &config,
            &revision,
            &task.task_id,
            value.clone(),
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("wiki/explorations")).unwrap();
        std::fs::write(root.join("wiki/explorations/review.md"),
            format!("---\ntype: exploration\ntitle: Review\nreview:\n  status: unresolved\n  subjects: [{target}]\n---\n# Review\nNew scoped issue.\n")).unwrap();
        let error = super::super::prepare_queue_publication(
            &root,
            &config,
            &revision,
            &task.task_id,
            value,
            &lk_vault::ReadControl::default(),
        )
        .err()
        .expect("changed review scope refuses");
        assert!(
            error
                .to_string()
                .contains("section review/read scope changed"),
            "{error}"
        );
        let path =
            super::super::queue_result_path(task.kind, &serde_json::to_value(&result).unwrap())
                .unwrap();
        let retained: lk_queue::SectionResult =
            serde_json::from_slice(&std::fs::read(root.join(&path)).unwrap()).unwrap();
        assert_eq!(retained.context_revision, result.context_revision);
        if bounded {
            let mut prepared =
                super::super::resources::task(&root, &config, &task.task_id).unwrap();
            let work = super::super::expected(&root, &mut prepared, &config, &revision).unwrap();
            let nodes = root
                .join(".lorekeeper/work")
                .join(&work.plan.id)
                .join("nodes");
            let paid = std::fs::read_dir(&nodes)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (path.clone(), std::fs::read(path).unwrap())
                })
                .collect::<Vec<_>>();
            assert!(!super::super::is_finished(&root, &config, &revision, &work.plan.id).unwrap());
            let session = lk_vault::MutationSession::acquire(&root).unwrap();
            assert!(
                super::super::restage_finished(
                    &session,
                    &config,
                    &revision,
                    &work.plan.id,
                    &lk_vault::ReadControl::default()
                )
                .is_err()
            );
            if published {
                let mut publication = lk_vault::MutationPlan::default();
                work.plan_publication(
                    &mut publication,
                    &root,
                    &serde_json::to_value(&result).unwrap(),
                )
                .unwrap();
                session.apply(publication).unwrap();
                assert!(
                    super::super::is_finished(&root, &config, &revision, &work.plan.id).is_err()
                );
            } else {
                let mut guards = lk_vault::MutationPlan::default();
                let (_, completions) = super::super::plan_section_recovery(
                    &root,
                    &config,
                    &revision,
                    &task,
                    &result,
                    &mut guards,
                    &lk_vault::ReadControl::default(),
                )
                .unwrap()
                .unwrap();
                assert_eq!(completions.len(), 2);
                let final_path = Path::new(".lorekeeper/work")
                    .join(&work.plan.id)
                    .join("final.json");
                assert_eq!(
                    serde_json::from_str::<Value>(&completions[&final_path]).unwrap(),
                    serde_json::to_value(&result).unwrap()
                );
                session.apply(guards).unwrap();
                std::fs::remove_file(root.join(&path)).unwrap();
                let super::super::FinalizationPreparation::Ready(fresh) =
                    super::super::prepare_finalization(&root, &config, &revision, &work.plan.id)
                        .unwrap()
                else {
                    panic!("fresh section");
                };
                assert_ne!(fresh.result.context_revision, result.context_revision);
                super::super::finish_section(
                    &session,
                    &config,
                    &revision,
                    &work.plan.id,
                    *fresh,
                    "A summary of the source with the current review.".into(),
                    &lk_vault::ReadControl::default(),
                )
                .unwrap();
                assert!(
                    super::super::is_finished(&root, &config, &revision, &work.plan.id).unwrap()
                );
            }
            for (path, raw) in paid {
                assert_eq!(std::fs::read(path).unwrap(), raw);
            }
        }
    }

    #[test]
    fn a_refinement_reply_takes_only_what_its_result_leaves_beyond_the_written_events() {
        use crate::commands::execution::finalization::{empty_response_bytes, minimum_body_bytes};
        let result = lk_queue::SectionResult {
            task_id: "task".into(),
            cache_hash: "cache".into(),
            target_revision: "target".into(),
            context_revision: None,
            body: String::new(),
        };
        let envelope = serde_json::to_vec(&result).unwrap().len();
        assert_eq!(
            max_response_bytes(&result, None, envelope).unwrap(),
            empty_response_bytes(None),
            "a result without events may complete with an empty body"
        );
        let events = json!([
            {"index":0,"heading":"### Event","inline_links":["[🔗 Source](https://a.invalid)"]},
        ]);
        let written = minimum_body_bytes(events.as_array().unwrap());
        assert_eq!(
            max_response_bytes(&result, Some(&events), envelope + written + 5).unwrap(),
            empty_response_bytes(Some(events.as_array().unwrap())) + 5,
            "the reply takes the bytes the written events leave"
        );
        let error = max_response_bytes(&result, Some(&events), envelope + written - 1).unwrap_err();
        assert!(
            error
                .downcast_ref::<super::super::generation::ResultCapacity>()
                .is_some()
        );
    }

    /// A pending refinement of `count` events, each a short heading over a source link of more
    /// than a hundred bytes.
    #[cfg(unix)]
    fn events_fixture(root: &Path, count: usize) -> lk_queue::QueueTask {
        let queue = root.join(".lorekeeper/queue");
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        let target = "wiki/documents/events.md";
        let text = (0..count)
            .map(|index| {
                format!(
                    "### Event {index}\n\nAn observation.\n[🔗 Source](https://example.com/{index}/{})\n",
                    "x".repeat(100)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let task = lk_queue::QueueLlmClient::new(queue.clone()).build_task(
            "fixture",
            lk_queue::TaskKind::RefineEvents,
            serde_json::from_value::<lk_queue::SummarizeRequest>(json!({"text":text,"max_sentences":3,
                "locale":"en","source_type":"manual","target":{"vault_path":target,"anchor":"## Events","kind":"daily-refine-events"}})).unwrap(),
        );
        std::fs::write(
            root.join(target),
            format!(
                "---\ntype: {}\ntitle: Events\nllm_inputs:\n  {}: {}\n---\n# Events\n\n## Events\n\n{text}\n## Content\n{text}",
                task.target.kind.page_format(),
                task.target.kind.llm_inputs_key(),
                task.cache_hash
            ),
        )
        .unwrap();
        lk_queue::write_tasks_atomic(&queue.join("tasks.jsonl"), std::slice::from_ref(&task))
            .unwrap();
        task
    }

    #[cfg(unix)]
    #[test]
    fn a_refinement_whose_written_events_its_result_cannot_hold_is_never_asked() {
        use super::super::TaskWork;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let task = events_fixture(&root, 12);
        let (config, revision) = load_summary_config(&root, 1 << 20);
        let route = || {
            let session = lk_vault::MutationSession::acquire(&root).unwrap();
            super::super::prepare_task(&session, &config, &revision, &task.task_id)
                .unwrap()
                .work
        };
        let capacity = "the smallest complete native result takes";
        let TaskWork::Admission { reason } = route() else {
            panic!("a refinement its result bound cannot hold is deferred");
        };
        assert!(reason.starts_with(capacity), "{reason}");
        assert!(!root.join(".lorekeeper/work").exists(), "and saves no plan");
        assert!(matches!(
            prepare(&root, &config, &revision, &task.task_id).unwrap(),
            Preparation::Capacity(reason) if reason.starts_with(capacity)
        ));

        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        let mut prepared =
            super::super::task_for_plan(&root, &config, &revision, &task.task_id, None).unwrap();
        let work =
            super::super::persist_prepared(&session, &config, &revision, &mut prepared).unwrap();
        while let (_, Some(request)) = work.prepare_inspection(&root, &prepared.resources).unwrap()
        {
            let output = super::super::state::WorkOutput {
                work_id: work.plan.id.clone(),
                node_id: request["node_id"].as_str().unwrap().into(),
                input_revision: request["input_revision"].as_str().unwrap().into(),
                summary: "Each event is an observation.".into(),
                findings: Vec::new(),
                source_questions: Vec::new(),
                unresolved: Vec::new(),
                resolutions: Vec::new(),
            };
            work.record(&session, output, &prepared.resources).unwrap();
        }
        drop(session);
        let TaskWork::Admission { reason } = route() else {
            panic!("an explicitly planned Work is held at its finalization");
        };
        assert!(reason.starts_with(capacity), "{reason}");
    }
}
