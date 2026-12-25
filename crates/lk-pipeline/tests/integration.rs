use std::sync::Arc;

use tempfile::TempDir;

use lk_core::concept::ExtractedConcept;
use lk_core::config::{Config, SourceConfig, SourceType};
use lk_core::event::RawItem;
use lk_pipeline::{IngestOptions, Pipeline, PipelineContext, Synthesizer};
use lk_queue::{LlmClient, MockLlmClient, NoopLlmClient};

fn base_config(vault_root: &std::path::Path) -> Config {
    serde_json::from_value(serde_json::json!({
        "vault": {"root":vault_root,"timezone":"UTC"},
        "identity": {"name":"Test User","email":"test@example.com"},
        "sources": {"test-source": {"type":"gmail","params":{},"labels":["test"],"concept_policy":"supported-new"}},
        "personal": {}
    }))
    .unwrap()
}

fn reuse_concept(vault: &std::path::Path, slug: &str) -> lk_queue::ConceptAdmission {
    let path = format!("wiki/concepts/{slug}.md");
    let original = std::fs::read_to_string(vault.join(&path)).unwrap();
    lk_queue::ConceptAdmission::Reuse {
        owner: lk_queue::ConceptOwner {
            path,
            revision: lk_core::concept::file_revision(&original),
        },
    }
}

fn raw_item(title: &str, body: &str, external_id: &str, when: jiff::Timestamp) -> RawItem {
    RawItem {
        labels: Vec::new(),
        external_id: Some(external_id.into()),
        title: title.into(),
        body: body.into(),
        url: Some(format!("https://example.com/{external_id}")),
        author: Some("alice@example.com".into()),
        timestamp: when,
        is_self: false,
        work: None,
        metadata: serde_json::Value::Null,
    }
}

fn build_ctx(config: &Config, llm: Arc<dyn LlmClient>) -> Arc<PipelineContext> {
    Arc::new(PipelineContext::build(None, llm, config).unwrap())
}

/// A `today` far enough ahead that no test event is a forecast, so the realized/forecast
/// gate never fires in tests that don't deliberately exercise it.
fn far_future() -> jiff::civil::Date {
    jiff::civil::date(2099, 1, 1)
}

#[tokio::test]
async fn failed_normalized_input_admission_does_not_reserve_run_capacity() {
    let dir = TempDir::new().unwrap();
    let mut config = base_config(dir.path());
    let items = (0..3)
        .map(|index| {
            raw_item(
                &format!("Item {index}"),
                &"x".repeat(1000),
                &format!("id-{index}"),
                "2026-05-23T10:00:00Z".parse().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    let events = lk_pipeline::normalize_events(
        "test-source",
        SourceType::Gmail,
        items.clone(),
        &jiff::tz::TimeZone::UTC,
    );
    let raw_bytes = items
        .iter()
        .map(|item| serde_json::to_vec(item).unwrap().len())
        .sum::<usize>();
    let event_bytes = events
        .iter()
        .map(|event| serde_json::to_vec(event).unwrap().len())
        .sum::<usize>();
    assert!(event_bytes > raw_bytes);
    let limit = event_bytes - 1;
    config.ingest.inputs.max_source_bytes = std::num::NonZeroUsize::new(limit).unwrap();
    config.ingest.inputs.max_run_bytes = std::num::NonZeroUsize::new(limit).unwrap();
    let source = config.sources["test-source"].clone();
    let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: true,
    };
    let error = pipeline
        .plan("test-source", &source, items.clone(), &options)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, lk_pipeline::PipelineError::Input(_)));
    let result = pipeline
        .plan("test-source", &source, vec![items[0].clone()], &options)
        .await
        .unwrap();
    assert_eq!(result.daily_pages.len(), 1);
}

#[tokio::test]
async fn retained_stream_events_cannot_bypass_current_planning_admission() {
    let dir = TempDir::new().unwrap();
    let mut config = base_config(dir.path());
    let mut source = config.sources["test-source"].clone();
    source.source_type = SourceType::Rss;
    let item = raw_item(
        "Stored",
        &"x".repeat(3000),
        "stored",
        "2026-05-23T10:00:00Z".parse().unwrap(),
    );
    let options = IngestOptions {
        target_date: Some(jiff::civil::date(2026, 5, 23)),
        today: far_future(),
        dry_run: false,
    };
    Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
        .plan("test-source", &source, vec![item], &options)
        .await
        .unwrap();
    let log = dir
        .path()
        .join(".lorekeeper/events/test-source/2026-05-23.jsonl");
    let before = std::fs::read(&log).unwrap();
    config.ingest.inputs.max_source_bytes = std::num::NonZeroUsize::new(1024).unwrap();
    let error = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
        .plan("test-source", &source, Vec::new(), &options)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, lk_pipeline::PipelineError::Input(_)));
    assert_eq!(std::fs::read(log).unwrap(), before);
}

#[tokio::test]
async fn projected_source_record_is_counted_before_semantic_request_clones() {
    let dir = TempDir::new().unwrap();
    let mut config = base_config(dir.path());
    let mut source = config.sources["test-source"].clone();
    source.source_type = SourceType::GoogleDrive;
    let mut item = raw_item(
        "Document",
        "Body",
        "document",
        "2026-05-23T10:00:00Z".parse().unwrap(),
    );
    item.metadata = serde_json::json!({
        "source_identity": {"provider": "google-drive", "namespace": "files", "document": "document"},
        "source_record": {"status": "active", "declarations": "\"".repeat(1000)},
    });
    let event = lk_pipeline::normalize_events(
        "test-source",
        SourceType::GoogleDrive,
        vec![item.clone()],
        &jiff::tz::TimeZone::UTC,
    )
    .remove(0);
    let limit = serde_json::to_vec(&event).unwrap().len() + 32;
    config.ingest.inputs.max_source_bytes = std::num::NonZeroUsize::new(limit).unwrap();
    let error = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
        .plan(
            "test-source",
            &source,
            vec![item],
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: true,
            },
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(error, lk_pipeline::PipelineError::Input(_)));
    assert!(!dir.path().join("wiki").exists());
}

#[tokio::test]
async fn disabled_policy_retains_published_concepts_without_claiming_completion() {
    use lk_core::config::ConceptPolicy;
    for source_type in [SourceType::Gmail, SourceType::Manual, SourceType::Rss] {
        let dir = TempDir::new().unwrap();
        let mut config = base_config(dir.path());
        config.vault.locale = Some("en".into());
        let mut source = config.sources["test-source"].clone();
        source.source_type = source_type;
        source.concept_policy = ConceptPolicy::Disabled;
        let item = raw_item(
            "Observation",
            "Recorded evidence.",
            "stable",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        let mut item = item;
        if source_type == SourceType::Manual {
            item.metadata =
                serde_json::json!({"source_file": dir.path().join("inbox/observation.md")});
        }
        let llm: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(
            dir.path().join(".lorekeeper/queue"),
        ));
        let plan = |source: &SourceConfig| {
            let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, llm.clone()));
            let source = source.clone();
            let item = item.clone();
            let options = IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            };
            async move {
                pipeline
                    .plan("test-source", &source, vec![item], &options)
                    .await
                    .unwrap()
            }
        };
        let control = plan(&source).await;
        let output = control
            .daily_pages
            .first()
            .or_else(|| control.document_pages.first())
            .unwrap();
        assert!(lk_vault::resolve_section(&output.content, |s| s.related_concepts).is_none());
        assert!(
            llm.take_requests()
                .await
                .iter()
                .all(|task| task.kind != lk_queue::TaskKind::ExtractConcepts)
        );
        assert!(control.concepts.is_empty());

        source.concept_policy = ConceptPolicy::SupportedNew;
        let enabled = plan(&source).await;
        let output = enabled
            .daily_pages
            .first()
            .or_else(|| enabled.document_pages.first())
            .unwrap();
        let first_tasks = llm.take_requests().await;
        let first_extraction = first_tasks
            .iter()
            .find(|task| task.kind == lk_queue::TaskKind::ExtractConcepts)
            .unwrap();
        let target = output.path.as_ref();
        let retained = format!(
            "\n- {}\n\nRetained context, not renewed approval.\n\n",
            lk_core::link::md_link(
                "Stored",
                &lk_core::link::relative_dest(
                    target,
                    std::path::Path::new("wiki/concepts/nested/stored.md")
                )
            )
        );
        let section = lk_vault::resolve_section(&output.content, |s| s.related_concepts).unwrap();
        let start = section.body.as_ptr() as usize - output.content.as_ptr() as usize;
        let mut published = output.content.clone();
        published.replace_range(start..start + section.body.len(), &retained);
        std::fs::create_dir_all(dir.path().join(target).parent().unwrap()).unwrap();
        std::fs::write(dir.path().join(target), &published).unwrap();

        source.concept_policy = ConceptPolicy::Disabled;
        let disabled = plan(&source).await;
        let output = disabled
            .daily_pages
            .first()
            .or_else(|| disabled.document_pages.first())
            .unwrap();
        assert_eq!(
            lk_vault::resolve_section(&output.content, |s| s.related_concepts)
                .unwrap()
                .body,
            retained
        );
        let page = lk_vault::parse_page(&output.content).unwrap();
        let inputs = page.frontmatter.get("llm_inputs").unwrap();
        assert!(inputs.get("concepts").is_none());
        assert!(inputs.get("concepts_done").is_none());
        assert_eq!(
            inputs.get("summary"),
            lk_vault::parse_page(&published)
                .unwrap()
                .frontmatter
                .get("llm_inputs")
                .unwrap()
                .get("summary")
        );
        assert!(disabled.concepts.is_empty());
        assert!(
            llm.take_requests()
                .await
                .iter()
                .all(|task| task.kind != lk_queue::TaskKind::ExtractConcepts)
        );
        std::fs::write(dir.path().join(target), &output.content).unwrap();

        source.concept_policy = ConceptPolicy::SupportedNew;
        let reenabled = plan(&source).await;
        let tasks = llm.take_requests().await;
        let extraction = tasks
            .iter()
            .find(|task| task.kind == lk_queue::TaskKind::ExtractConcepts)
            .unwrap();
        assert_eq!(extraction.cache_hash, first_extraction.cache_hash);
        let output = reenabled
            .daily_pages
            .first()
            .or_else(|| reenabled.document_pages.first())
            .unwrap();
        assert!(
            lk_vault::resolve_section(&output.content, |s| s.related_concepts)
                .unwrap()
                .body
                .contains("Stored")
        );
        assert!(
            lk_vault::parse_page(&output.content)
                .unwrap()
                .frontmatter
                .get("llm_inputs")
                .unwrap()
                .get("concepts_done")
                .is_none()
        );
    }
}

#[tokio::test]
async fn manual_projection_relocation_preserves_observation_identity_and_enforces_output_limits() {
    use lk_core::manual_original::{
        ManualBundleManifest, ManualBundleMember, ORIGINAL_SCHEME, OriginalDigest,
    };
    let raw = "# Note\n\n[Proof](proof.txt)\n";
    let proof = "Retained evidence.";
    let manifest = ManualBundleManifest {
        schema: ORIGINAL_SCHEME.into(),
        entry: "note.md".into(),
        members: vec![
            ManualBundleMember {
                path: "note.md".into(),
                bytes: raw.len(),
                revision: OriginalDigest::of(raw.as_bytes()),
            },
            ManualBundleMember {
                path: "proof.txt".into(),
                bytes: proof.len(),
                revision: OriginalDigest::of(proof.as_bytes()),
            },
        ],
        unsupported: vec![],
    };
    let reference = manifest.reference().unwrap();
    let entry = reference.entry_vault_path().unwrap();
    let member = std::path::Path::new(&entry)
        .parent()
        .unwrap()
        .join("proof.txt");
    let from = std::path::Path::new("wiki/documents/document.md");
    let link = lk_core::link::relative_dest(from, &member);
    let body = format!("[Proof]({link})\n\n![Image]({link})\n\n[Again]({link})\n");
    for limited in [false, true] {
        let dir = TempDir::new().unwrap();
        let mut config = base_config(dir.path());
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        if limited {
            config.ingest.documents = Some(
                serde_json::from_value(serde_json::json!({
                    "python": "/unused/python", "max_output_bytes": body.len(),
                }))
                .unwrap(),
            );
        }
        let source = config.sources["test-source"].clone();
        let llm: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(
            dir.path().join(".lorekeeper/queue"),
        ));
        let mut item = raw_item(
            "Note",
            &body,
            "original-observation",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        item.metadata = serde_json::json!({
            "source_file": dir.path().join("inbox/note.md"),
            "source_hash": OriginalDigest::of(raw.as_bytes()).value,
            "source_record": {"manual_original": reference, "input_format": "markdown"},
        });
        let options = IngestOptions {
            target_date: None,
            today: far_future(),
            dry_run: false,
        };
        let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, llm.clone()));
        let first = pipeline
            .plan("test-source", &source, vec![item.clone()], &options)
            .await
            .unwrap();
        let first_requests = llm.take_requests().await;
        let page = &first.document_pages[0];
        let flat_path = dir.path().join(page.path.as_ref());
        std::fs::create_dir_all(flat_path.parent().unwrap()).unwrap();
        std::fs::write(&flat_path, &page.content).unwrap();
        let nested = std::path::Path::new("wiki/documents/nested/note.md");
        std::fs::create_dir_all(dir.path().join(nested).parent().unwrap()).unwrap();
        std::fs::rename(&flat_path, dir.path().join(nested)).unwrap();

        let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, llm.clone()));
        let second = pipeline
            .plan("test-source", &source, vec![item], &options)
            .await;
        if limited {
            assert!(
                matches!(second, Err(lk_pipeline::PipelineError::ProjectionLimit { max_bytes }) if max_bytes == body.len())
            );
            assert!(llm.take_requests().await.is_empty());
            assert_eq!(
                std::fs::read_to_string(dir.path().join(nested)).unwrap(),
                page.content
            );
            continue;
        }
        let second = second.unwrap();
        assert_eq!(
            second.events, first.events,
            "presentation cannot change raw observations"
        );
        assert_eq!(second.events[0].body, body);
        assert_eq!(second.document_pages[0].path.as_ref(), nested);
        let relocated = lk_core::link::relative_dest(nested, &member);
        assert!(second.document_pages[0].content.contains(&relocated));
        let requests = llm.take_requests().await;
        assert_eq!(requests.len(), 2);
        for request in requests {
            request.validate_retained_input().unwrap();
            assert!(request.input["text"].as_str().unwrap().contains(&relocated));
            assert_ne!(
                request.cache_hash,
                first_requests
                    .iter()
                    .find(|old| old.kind == request.kind)
                    .unwrap()
                    .cache_hash
            );
        }
    }
}

#[tokio::test]
async fn literal_source_content_reaches_pages_and_semantic_requests() {
    let code = "value = \"\"\"first\n\n\nsecond\"\"\"\n";
    let body = format!("```python\n{code}```\n\n<pre>\n# literal heading\n\n\ntext\n</pre>\n");
    for source_type in [SourceType::Gmail, SourceType::Manual] {
        let directory = TempDir::new().unwrap();
        let mut config = base_config(directory.path());
        config.sources.get_mut("test-source").unwrap().source_type = source_type;
        let llm: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(
            directory.path().join(".lorekeeper/queue"),
        ));
        let mut pipeline = Pipeline::new(directory.path(), build_ctx(&config, llm.clone()));
        let result = pipeline
            .plan(
                "test-source",
                &config.sources["test-source"],
                vec![raw_item(
                    "Source example",
                    &body,
                    "example",
                    "2026-05-23T10:00:00Z".parse().unwrap(),
                )],
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(result.events[0].body, body);
        let page = result
            .daily_pages
            .iter()
            .chain(&result.document_pages)
            .next()
            .unwrap();
        assert!(page.content.contains(code), "{}", page.content);
        assert!(
            page.content
                .contains("<pre>\n# literal heading\n\n\ntext\n</pre>")
        );
        let requests = llm.take_requests().await;
        assert!(!requests.is_empty());
        for request in requests {
            assert!(
                request.input["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(&body)),
                "{:?}",
                request.input
            );
        }
    }
}

#[tokio::test]
async fn concept_pages_written_with_merge() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vec![ExtractedConcept {
        name: "Claude Code".into(),
        category: None,
        aliases: Vec::new(),
    }];

    let llm: Arc<dyn LlmClient> = Arc::new(MockLlmClient::build_with_concepts(concepts));
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let items = vec![raw_item("Anthropic releases new model", "...", "MSG-1", ts)];

    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };

    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            items,
            &options,
        )
        .await
        .unwrap();

    assert_eq!(result.concepts.len(), 1);
    let concept_pages = pipeline.render_concept_pages().await.unwrap();
    let concept_output = concept_pages
        .iter()
        .find(|o| o.path.to_string().contains("wiki/concepts/claude-code"))
        .expect("concept page must be rendered");

    let writer = lk_vault::VaultWriter::new(vault);
    for out in result.daily_pages.iter().chain(concept_pages.iter()) {
        writer
            .write_page(out.path.as_ref(), &out.content)
            .await
            .unwrap();
    }

    // Re-ingest on a different date with a FRESH pipeline, so the merge reads the
    // on-disk concept page (exercising the created/updated round-trip).
    drop(pipeline);
    let llm2: Arc<dyn LlmClient> =
        Arc::new(MockLlmClient::build_with_concepts(vec![ExtractedConcept {
            name: "Claude Code".into(),
            category: None,
            aliases: Vec::new(),
        }]));
    let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2));
    let ts2: jiff::Timestamp = "2026-05-24T10:00:00Z".parse().unwrap();
    let items2 = vec![raw_item("Anthropic releases v2", "...", "MSG-2", ts2)];
    pipeline2
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            items2,
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
    let concept_pages2 = pipeline2.render_concept_pages().await.unwrap();
    let concept_output2 = concept_pages2
        .iter()
        .find(|o| o.path.to_string().contains("claude-code"))
        .unwrap();

    assert!(
        concept_output2.content.contains("source_count: 0"),
        "ingest never counts citations — backlinks-sync is the sole owner of \
         source_count and re-derives it from the link graph:\n{}",
        concept_output2.content
    );
    assert!(
        concept_output2.content.contains("created: 2026-05-23"),
        "first_seen (created) must survive re-ingest, not reset to today:\n{}",
        concept_output2.content
    );
    assert!(
        concept_output2.content.contains("updated: 2026-05-24"),
        "last_seen (updated) must advance to the new date"
    );
    assert!(
        concept_output2
            .content
            .contains(r#"aliases: ["Claude Code"]"#),
        "concept page must carry its name as an alias for the dedup registry:\n{}",
        concept_output2.content
    );
    let _ = concept_output;
}

#[tokio::test]
async fn timezone_affects_vault_date() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.vault.timezone = Some("Asia/Seoul".into());

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);

    // 2026-05-22 23:00 UTC == 2026-05-23 08:00 KST
    let ts: jiff::Timestamp = "2026-05-22T23:00:00Z".parse().unwrap();
    let items = vec![raw_item("KST morning email", "body", "M1", ts)];

    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            items,
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();

    let daily_path = result
        .daily_pages
        .iter()
        .find(|o| o.path.to_string().contains("daily/test-source"))
        .unwrap()
        .path
        .to_string();

    assert!(
        daily_path.contains("2026-05-23"),
        "KST date should be 2026-05-23, got: {daily_path}"
    );
}

#[tokio::test]
async fn target_date_filters_events() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);

    let day1: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let day2: jiff::Timestamp = "2026-05-24T10:00:00Z".parse().unwrap();
    let items = vec![
        raw_item("Day 1 event", "", "D1", day1),
        raw_item("Day 2 event", "", "D2", day2),
    ];

    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            items,
            &IngestOptions {
                target_date: Some(jiff::civil::date(2026, 5, 23)),
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].date, jiff::civil::date(2026, 5, 23));
}

#[tokio::test]
async fn multi_date_events_produce_multiple_daily_pages() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);

    let day1: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let day2: jiff::Timestamp = "2026-05-24T10:00:00Z".parse().unwrap();
    let items = vec![
        raw_item("Day 1 event", "", "D1", day1),
        raw_item("Day 2 event", "", "D2", day2),
    ];

    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            items,
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();

    let daily_count = result.daily_pages.len();
    assert_eq!(daily_count, 2, "expected one daily page per date");
}

#[tokio::test]
async fn concept_accumulates_across_sources_in_one_run() {
    // Two different sources mention the same concept in a single run. The concept page
    // must merge into ONE page — not be overwritten by whichever source is written last.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.sources.insert(
        "second-source".to_string(),
        SourceConfig {
            source_type: SourceType::Gmail,
            instance: None,
            enabled: true,
            params: serde_json::Value::Object(Default::default()),
            classify: Default::default(),
            labels: vec![],
            concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
            collection_timeout_seconds: None,
            focus: None,
            highlights: vec![],
        },
    );

    let llm: Arc<dyn LlmClient> =
        Arc::new(MockLlmClient::build_with_concepts(vec![ExtractedConcept {
            name: "Shared Concept".into(),
            category: None,
            aliases: Vec::new(),
        }]));
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let opts = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    for sid in ["test-source", "second-source"] {
        pipeline
            .plan(
                sid,
                config.sources.get(sid).unwrap(),
                vec![raw_item("Anthropic ships", "...", &format!("{sid}-1"), ts)],
                &opts,
            )
            .await
            .unwrap();
    }

    let pages = pipeline.render_concept_pages().await.unwrap();
    let shared = pages
        .iter()
        .find(|o| o.path.to_string().contains("shared-concept"))
        .expect("one merged concept page");
    assert_eq!(
        pages
            .iter()
            .filter(|o| o.path.to_string().contains("shared-concept"))
            .count(),
        1,
        "concept must be a single merged page, not one per source"
    );
    // Citation counting belongs to `backlinks-sync` (covered in lk-graph), which
    // re-derives both `source_count` and the `## 출처` ref list from the link
    // graph. Ingest writes neither — the merged page leaves the count at 0.
    assert!(
        shared.content.contains("source_count: 0"),
        "ingest must not count citations; backlinks-sync owns source_count:\n{}",
        shared.content
    );
}

#[tokio::test]
async fn llm_failure_does_not_break_pipeline() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let llm: Arc<dyn LlmClient> = Arc::new(MockLlmClient::build_failing());
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let items = vec![raw_item("Subject", "Body", "M1", ts)];

    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            items,
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(result.events.len(), 1);
    assert!(result.concepts.is_empty());
    assert_eq!(
        result.daily_pages.len(),
        1,
        "daily page should still be produced"
    );
    assert!(
        pipeline.render_concept_pages().await.unwrap().is_empty(),
        "a failing LLM yields no concept pages"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn write_failure_keeps_events_novel_for_retry() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);
    let sc = config.sources.get("test-source").unwrap().clone();

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let build_items = || vec![raw_item("Subject", "Body", "M1", ts)];

    let opts = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };

    // Phase 1: Plan succeeds
    let result = pipeline
        .plan("test-source", &sc, build_items(), &opts)
        .await
        .unwrap();
    assert!(!result.daily_pages.is_empty());

    // Phase 2: Make the daily directory read-only to force a write failure
    let daily_dir = vault.join("daily").join("test-source");
    tokio::fs::create_dir_all(&daily_dir).await.unwrap();
    let original_perms = tokio::fs::metadata(&daily_dir).await.unwrap().permissions();
    let mut readonly = original_perms.clone();
    readonly.set_mode(0o555);
    tokio::fs::set_permissions(&daily_dir, readonly)
        .await
        .unwrap();

    // A privileged process ignores directory permissions, so `0o555` denies nothing when the
    // suite runs as root — which is the default in every `rust:*` container. Probe rather than
    // assume, and restore the mode BEFORE asserting so a failure does not strand the TempDir.
    let denies_writes = std::fs::write(daily_dir.join("probe"), b"x").is_err();

    let writer = lk_vault::VaultWriter::new(vault);
    let write_outcome = writer
        .write_page(
            result.daily_pages[0].path.as_ref(),
            &result.daily_pages[0].content,
        )
        .await;

    tokio::fs::set_permissions(&daily_dir, original_perms)
        .await
        .unwrap();
    if !denies_writes {
        return;
    }
    assert!(
        write_outcome.is_err(),
        "write should fail in read-only directory"
    );

    // The run is idempotent: a daily page is a projection of its event log, re-rendered
    // in full each run. A write that failed is simply reproduced on the next plan.
    let result2 = pipeline
        .plan("test-source", &sc, build_items(), &opts)
        .await
        .unwrap();
    assert_eq!(
        result2.events.len(),
        1,
        "re-plan reproduces the event for retry — the page is a materialized view"
    );
}

#[tokio::test]
async fn re_plan_reproduces_the_same_events_idempotently() {
    // No persisted dedup: re-planning the same window always yields the same events, so a
    // deleted page self-heals and a re-run is byte-identical.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);
    let sc = config.sources.get("test-source").unwrap().clone();

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let items = || vec![raw_item("Subject", "Body", "M1", ts)];
    let opts = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };

    let r1 = pipeline
        .plan("test-source", &sc, items(), &opts)
        .await
        .unwrap();
    assert_eq!(r1.events.len(), 1);

    let r2 = pipeline
        .plan("test-source", &sc, items(), &opts)
        .await
        .unwrap();
    assert_eq!(r2.events.len(), 1, "re-plan reproduces the event");
    assert_eq!(
        r1.daily_pages[0].content, r2.daily_pages[0].content,
        "re-render is byte-identical"
    );
}

#[tokio::test]
async fn intra_batch_duplicates_collapse_in_one_plan() {
    // The literal same item surfaced twice in one fetch (same external_id → same EventId)
    // is one observation. Distinct ids survive — even when title/body match, since only the
    // EventId is a merge signal.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let ctx = build_ctx(&config, llm);
    let mut pipeline = Pipeline::new(vault, ctx);
    let sc = config.sources.get("test-source").unwrap().clone();

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    // Same external_id twice (pagination overlap) collapses; a same-titled item with a
    // DISTINCT id is a distinct observation and survives.
    let dup_a = raw_item("First", "Body", "M1", ts);
    let dup_b = raw_item("First", "Body", "M1", ts);
    let other = raw_item("First", "Body", "M2", ts);
    let opts = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };

    let r = pipeline
        .plan("test-source", &sc, vec![dup_a, dup_b, other], &opts)
        .await
        .unwrap();
    assert_eq!(
        r.events.len(),
        2,
        "same-id pair collapses, distinct-id item survives"
    );
}

#[tokio::test]
async fn daily_page_accumulates_across_feed_depletion() {
    // The core streaming fix: an item observed on day N must survive a later re-render
    // where the fetch no longer returns it (an RSS item scrolled out of the feed). The
    // per-date event log makes the page a projection that only ever grows.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let mut sc = config.sources.get("test-source").unwrap().clone();
    sc.source_type = SourceType::Rss; // streaming → projects from the event log
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let opts = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };

    // Run 1: the feed carries A and B.
    let mut p1 = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    let r1 = p1
        .plan(
            "test-source",
            &sc,
            vec![raw_item("A", "", "A", ts), raw_item("B", "", "B", ts)],
            &opts,
        )
        .await
        .unwrap();
    assert_eq!(r1.events.len(), 2);
    drop(p1);

    // Run 2: the feed now returns ONLY A (B scrolled off). The page must still carry B.
    let mut p2 = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    let r2 = p2
        .plan("test-source", &sc, vec![raw_item("A", "", "A", ts)], &opts)
        .await
        .unwrap();
    assert_eq!(
        r2.events.len(),
        2,
        "B is preserved from the event log, not depleted by the partial fetch"
    );
    assert!(r2.events.iter().any(|e| e.title == "B"));
}

#[tokio::test]
async fn dry_run_does_not_write_the_event_log() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let mut sc = config.sources.get("test-source").unwrap().clone();
    sc.source_type = SourceType::Rss; // streaming → would write the log if not dry-run
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();

    let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    pipeline
        .plan(
            "test-source",
            &sc,
            vec![raw_item("A", "", "A", ts)],
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: true,
            },
        )
        .await
        .unwrap();

    assert!(
        !vault.join(".lorekeeper").join("events").exists(),
        "a dry-run must not create the event log"
    );
}

#[tokio::test]
async fn queue_mode_emits_jsonl_tasks_with_targets() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config
        .sources
        .get_mut("test-source")
        .unwrap()
        .concept_policy = lk_core::config::ConceptPolicy::SupportedNew;

    let queue_dir = vault.join(".lorekeeper").join("queue");
    let llm = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
    let ctx = build_ctx(&config, llm.clone());
    let mut pipeline = Pipeline::new(vault, ctx);
    let sc = config.sources.get("test-source").unwrap();

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let items = vec![raw_item("Test event", "Body", "M1", ts)];

    let result = pipeline
        .plan(
            "test-source",
            sc,
            items,
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();

    // Queue mode: daily page exists but summary section is empty
    assert_eq!(result.daily_pages.len(), 1);
    assert!(result.concepts.is_empty(), "concepts deferred to skill");

    // Tasks buffer in memory until flush — the queue dir doesn't even exist yet.
    assert!(
        !queue_dir.exists(),
        "queue dir must not be created before flush"
    );

    // Simulate the CLI's end-of-run commit.
    llm.flush().await.expect("flush should succeed");

    // After flush: a single JSONL file with both tasks.
    let content = tokio::fs::read_to_string(llm.queue_path()).await.unwrap();
    let tasks: Vec<serde_json::Value> = content
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        tasks.iter().any(|t| t["kind"] == "summarize"),
        "should have a summarize task"
    );
    assert!(
        tasks.iter().any(|t| t["kind"] == "extract-concepts"),
        "should have an extract-concepts task"
    );
    for task in &tasks {
        let path = task["target"]["vault_path"].as_str().unwrap();
        assert!(
            path.contains("daily/test-source/2026-05-23"),
            "target should point at daily page: {path}"
        );
    }
}

#[tokio::test]
async fn weekly_synthesis_is_opt_in_via_include_sources() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();

    // A daily page exists in the target ISO week (Mon 2026-05-18 .. Sun 2026-05-24).
    let daily = vault.join("daily").join("test-source");
    std::fs::create_dir_all(&daily).unwrap();
    std::fs::write(
        daily.join("2026-05-20.md"),
        "---\nid: test-source-2026-05-20\n---\n\n# News\n\nbody\n",
    )
    .unwrap();

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);

    // Empty include_sources → the source is NOT swept into a cross-source themes page,
    // even though its daily page sits in range. Knowledge feeds stay out of the digest.
    let config = base_config(vault);
    let synth = Synthesizer::new(
        vault,
        build_ctx(&config, llm.clone()),
        &config,
        far_future(),
    );
    assert!(
        synth
            .try_weekly_synthesis(jiff::civil::date(2026, 5, 23))
            .await
            .unwrap()
            .is_none(),
        "empty include_sources must produce no cross-source themes page"
    );

    // Listing the source opts it in → a themes page is produced.
    let mut config = base_config(vault);
    config.synthesis.weekly.include_sources = vec!["test-source".into()];
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    assert!(
        synth
            .try_weekly_synthesis(jiff::civil::date(2026, 5, 23))
            .await
            .unwrap()
            .is_some(),
        "a source listed in include_sources opts into the weekly themes page"
    );
}

#[tokio::test]
async fn empty_weekly_themes_is_cached_not_re_enqueued() {
    // Themes extraction can legitimately find no cross-source theme. A stamped
    // `themes_done` marks the empty section done; a re-render must NOT re-enqueue and
    // must carry the marker through weekly-synthesis.md.jinja (guards the template
    // emission). Were completion inferred from a non-empty body it would re-enqueue
    // every ingest forever.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let daily = vault.join("daily").join("test-source");
    std::fs::create_dir_all(&daily).unwrap();
    std::fs::write(
        daily.join("2026-05-20.md"),
        "---\nid: test-source-2026-05-20\n---\n\n# News\n\nbody\n",
    )
    .unwrap();
    let mut config = base_config(vault);
    config.synthesis.weekly.include_sources = vec!["test-source".into()];
    let week = jiff::civil::date(2026, 5, 23);
    let queue_dir = vault.join(".lorekeeper").join("queue");
    let themes_heading = config.vault.locale().strings().key_themes_this_week;

    let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
    let synth1 = Synthesizer::new(
        vault,
        build_ctx(&config, llm1.clone()),
        &config,
        far_future(),
    );
    let out1 = synth1
        .try_weekly_synthesis(week)
        .await
        .unwrap()
        .expect("themes page produced");
    let page_path = vault.join(out1.path.as_ref());
    std::fs::create_dir_all(page_path.parent().unwrap()).unwrap();
    std::fs::write(&page_path, &out1.content).unwrap();
    llm1.flush().await.unwrap();

    // Simulate the skill finding NO theme: leave the section empty, stamp themes_done.
    let themes_hash = out1
        .content
        .lines()
        .find_map(|l| l.trim().strip_prefix("themes: "))
        .map(|v| v.trim().trim_matches('"').to_string())
        .expect("pipeline pre-stamps themes hash");
    let stamped = out1.content.replace(
        &format!("themes: \"{themes_hash}\""),
        &format!("themes: \"{themes_hash}\"\n  themes_done: \"{themes_hash}\""),
    );
    std::fs::write(&page_path, &stamped).unwrap();
    for entry in std::fs::read_dir(&queue_dir).unwrap().flatten() {
        if entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl") {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }

    let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
    let synth2 = Synthesizer::new(
        vault,
        build_ctx(&config, llm2.clone()),
        &config,
        far_future(),
    );
    let out2 = synth2
        .try_weekly_synthesis(week)
        .await
        .unwrap()
        .expect("themes page still produced");
    llm2.flush().await.unwrap();

    assert_eq!(
        std::fs::read_dir(&queue_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .count(),
        0,
        "an empty-but-done themes section must stay cached, not re-enqueue",
    );
    assert!(
        out2.content.contains("themes_done"),
        "the re-rendered themes page must carry themes_done through the template:\n{}",
        out2.content
    );
    let _ = themes_heading;
}

#[tokio::test]
async fn personal_module_gates_review_narratives() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();

    // A work-log page exists in the target ISO week.
    let work_log = vault.join("me").join(lk_core::vault_path::WORK_LOG_SUBDIR);
    std::fs::create_dir_all(&work_log).unwrap();
    std::fs::write(
        work_log.join("2026-05-20.md"),
        "---\nid: work-log-2026-05-20\ncategories: [project-delivery]\n---\n\n# Work\n\nbody\n",
    )
    .unwrap();

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);

    // personal: configured → the personal weekly review is produced.
    let config = base_config(vault);
    let synth = Synthesizer::new(
        vault,
        build_ctx(&config, llm.clone()),
        &config,
        far_future(),
    );
    assert!(
        synth
            .try_weekly_review(jiff::civil::date(2026, 5, 23))
            .await
            .unwrap()
            .is_some(),
        "personal review should be produced when the personal module is configured"
    );

    // config.personal = None → no review, even though the work-log page exists.
    let mut config = base_config(vault);
    config.personal = None;
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    assert!(
        synth
            .try_weekly_review(jiff::civil::date(2026, 5, 23))
            .await
            .unwrap()
            .is_none(),
        "dropping the personal module must suppress personal reviews"
    );
}

#[tokio::test]
async fn synthesis_excludes_pages_dated_after_today() {
    // Defense at the read boundary: a performance review must reflect only realized days,
    // so a work-log page dated after `today` (a forecast day that hasn't happened) is never
    // summed into a review — even if it somehow exists on disk.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();

    // The ONLY work-log page in the target ISO week (Mon 2026-05-18 .. Sun 2026-05-24) is
    // dated Sunday 2026-05-24.
    let work_log = vault.join("me").join(lk_core::vault_path::WORK_LOG_SUBDIR);
    std::fs::create_dir_all(&work_log).unwrap();
    std::fs::write(
        work_log.join("2026-05-24.md"),
        "---\nid: work-log-2026-05-24\ncategories: [project-delivery]\n---\n\n# Work\n\nbody\n",
    )
    .unwrap();

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let config = base_config(vault);

    // today = 2026-05-20: the 05-24 page is a forecast day, so the week has no realized
    // work-log and the review produces nothing.
    let synth = Synthesizer::new(
        vault,
        build_ctx(&config, llm.clone()),
        &config,
        jiff::civil::date(2026, 5, 20),
    );
    assert!(
        synth
            .try_weekly_review(jiff::civil::date(2026, 5, 23))
            .await
            .unwrap()
            .is_none(),
        "a work-log page dated after today must not feed a performance review"
    );

    // Once today has moved past that date the same page is realized and the review appears.
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    assert!(
        synth
            .try_weekly_review(jiff::civil::date(2026, 5, 23))
            .await
            .unwrap()
            .is_some(),
        "once realized, the same work-log page feeds the review"
    );
}

#[tokio::test]
async fn personal_rollup_category_cells_remain_literal() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.vault.locale = Some("en".into());
    let categories = [
        "project-delivery",
        "Delivery | Ops",
        r"Drive C:\Reports",
        "First\nSecond",
        "[Topic](../../wiki/concepts/topic.md)",
        "**성과**",
    ];
    config.personal.as_mut().unwrap().performance_categories = categories
        .iter()
        .map(|category| (*category).into())
        .collect();
    let work_log = vault.join("me/work-log/2026-05-23.md");
    std::fs::create_dir_all(work_log.parent().unwrap()).unwrap();
    let original = format!(
        "---\ntype: work-log\ncreated: 2026-05-23\ncategories: {}\n---\n\nCompleted work.\n",
        serde_json::to_string(&categories).unwrap()
    );
    std::fs::write(&work_log, &original).unwrap();
    let llm: Arc<dyn LlmClient> = Arc::new(MockLlmClient {
        summary: "Narrative.".into(),
        ..Default::default()
    });
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    let weekly = synth
        .try_weekly_review(jiff::civil::date(2026, 5, 23))
        .await
        .unwrap()
        .unwrap();
    let monthly = synth.try_monthly_review(2026, 5).await.unwrap().unwrap();
    std::fs::create_dir_all(vault.join(monthly.path.as_ref().parent().unwrap())).unwrap();
    std::fs::write(vault.join(monthly.path.as_ref()), &monthly.content).unwrap();
    let quarterly = synth.try_quarterly_review(2026, 2).await.unwrap().unwrap();
    std::fs::create_dir_all(vault.join(quarterly.path.as_ref().parent().unwrap())).unwrap();
    std::fs::write(vault.join(quarterly.path.as_ref()), &quarterly.content).unwrap();
    let annual = synth.try_annual_review(2026).await.unwrap().unwrap();

    let expected_rows = [
        "| project-delivery | 1 | 17% |",
        r"| Delivery \| Ops | 1 | 17% |",
        r"| Drive C:\\Reports | 1 | 17% |",
        "| First Second | 1 | 17% |",
        r"| \[Topic\](../../wiki/concepts/topic.md) | 1 | 17% |",
        r"| \*\*성과\*\* | 1 | 17% |",
    ];
    for output in [weekly, monthly, quarterly, annual] {
        let page = lk_vault::parse_page(&output.content).unwrap();
        let table =
            lk_vault::resolve_section(&page.body, |strings| strings.category_distribution).unwrap();
        let rows = table
            .body
            .lines()
            .filter(|line| line.starts_with('|'))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), expected_rows.len() + 2, "{}", output.content);
        assert_eq!(&rows[2..], expected_rows.as_slice(), "{}", output.content);
        assert!(lk_core::link::extract_page_links(&page.body).is_empty());
    }
    assert_eq!(std::fs::read_to_string(work_log).unwrap(), original);
}

#[tokio::test]
async fn synthesis_page_is_a_materialized_view() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();

    let work_log = vault.join("me").join(lk_core::vault_path::WORK_LOG_SUBDIR);
    std::fs::create_dir_all(&work_log).unwrap();
    std::fs::write(
        work_log.join("2026-05-20.md"),
        "---\nid: work-log-2026-05-20\ncategories: [project-delivery]\n---\n\n# Work\n\nbody\n",
    )
    .unwrap();

    let queue_dir = vault.join(".lorekeeper").join("queue");
    let config = base_config(vault);
    let strings = lk_core::i18n::Locale::Ko.strings();
    let week_date = jiff::civil::date(2026, 5, 23);

    // First run: empty narrative + a queued task + llm_inputs.narrative hash stamped.
    let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
    let synth1 = Synthesizer::new(
        vault,
        build_ctx(&config, llm1.clone()),
        &config,
        far_future(),
    );
    let out1 = synth1
        .try_weekly_review(week_date)
        .await
        .unwrap()
        .expect("weekly review produced");
    let page_path = vault.join(out1.path.as_ref());
    std::fs::create_dir_all(page_path.parent().unwrap()).unwrap();
    std::fs::write(&page_path, &out1.content).unwrap();
    llm1.flush().await.unwrap();
    assert!(
        out1.content.contains("llm_inputs:"),
        "synthesis page must carry an llm_inputs hash:\n{}",
        out1.content
    );
    let queued_first = std::fs::read_dir(&queue_dir).unwrap().count();
    assert!(queued_first > 0, "first run must enqueue a synthesis task");

    // Simulate /lore-process filling the narrative section and stamping its
    // completion marker (narratives are marker-signalled like every LLM section).
    // The pipeline already pre-stamped `narrative: "<hash>"`; stamp `narrative_done`
    // equal to it so the next ingest is a cache hit.
    let narrative_hash = out1
        .content
        .lines()
        .find_map(|l| l.trim().strip_prefix("narrative: "))
        .map(|v| v.trim().trim_matches('"').to_string())
        .expect("pipeline pre-stamps narrative hash");
    let narrative_filled = lk_vault::replace_section(
        &out1.content,
        strings.key_summary,
        "REAL-SYNTHESIS-NARRATIVE",
    );
    let filled = narrative_filled.replace(
        &format!("narrative: \"{narrative_hash}\""),
        &format!("narrative: \"{narrative_hash}\"\n  narrative_done: \"{narrative_hash}\""),
    );
    std::fs::write(&page_path, &filled).unwrap();
    for entry in std::fs::read_dir(&queue_dir).unwrap().flatten() {
        if entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl") {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }

    // Second run, identical input: cache hit → no new task, narrative preserved.
    let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
    let synth2 = Synthesizer::new(
        vault,
        build_ctx(&config, llm2.clone()),
        &config,
        far_future(),
    );
    let out2 = synth2
        .try_weekly_review(week_date)
        .await
        .unwrap()
        .expect("weekly review produced on re-run");
    llm2.flush().await.unwrap();
    assert!(
        out2.content.contains("REAL-SYNTHESIS-NARRATIVE"),
        "cached synthesis narrative must be preserved across re-render:\n{}",
        out2.content
    );
    let queued_second = std::fs::read_dir(&queue_dir)
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        queued_second, 0,
        "unchanged synthesis input must not re-enqueue any task",
    );
}

#[tokio::test]
async fn quarterly_review_includes_latest_unsummarized_month_via_weekly_fallback() {
    use lk_queue::QueueLlmClient;

    // Q2 2026 = Apr/May/Jun. Apr and May have monthly reviews; Jun does NOT (it's the
    // current month, not yet summarized) but has a weekly review. The per-month
    // fallback must pull June from its weekly review — a whole-quarter fallback would
    // silently omit June because monthly reviews already exist for the other two months.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let summary = lk_core::i18n::Locale::Ko.strings().key_summary;

    let monthly = vault.join("me").join("monthly");
    std::fs::create_dir_all(&monthly).unwrap();
    for (m, marker) in [("04", "APR-MONTHLY"), ("05", "MAY-MONTHLY")] {
        std::fs::write(
            monthly.join(format!("2026-{m}.md")),
            format!("---\nid: m-2026-{m}\n---\n\n## {summary}\n\n{marker}\n"),
        )
        .unwrap();
    }

    // A weekly review inside June (ISO week of Jun 15, 2026).
    let jun = jiff::civil::date(2026, 6, 15).iso_week_date();
    let weekly = vault.join("me").join("weekly");
    std::fs::create_dir_all(&weekly).unwrap();
    std::fs::write(
        weekly.join(format!("{}-W{:02}.md", jun.year(), jun.week())),
        format!("---\nid: w\n---\n\n## {summary}\n\nJUNE-WEEKLY-MARKER\n"),
    )
    .unwrap();

    let llm: Arc<dyn LlmClient> =
        Arc::new(QueueLlmClient::new(vault.join(".lorekeeper").join("queue")));
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    let out = synth
        .try_quarterly_review(2026, 2)
        .await
        .unwrap()
        .expect("quarterly review produced");

    assert!(
        out.content.contains("### 2026-06"),
        "June must appear in the quarterly breakdown via weekly fallback:\n{}",
        out.content
    );
    assert!(
        out.content.contains("JUNE-WEEKLY-MARKER"),
        "June's weekly narrative must be the fallback content:\n{}",
        out.content
    );
}

#[tokio::test]
async fn annual_review_keeps_boundary_week_in_both_fallback_quarters() {
    use lk_queue::QueueLlmClient;

    // 2026: neither Q1 nor Q2 has a quarterly OR monthly review, so both fall back through
    // months to weeks. The ISO week of 2026-03-31 straddles the Q1/Q2 boundary (Mon Mar 30 –
    // Sun Apr 5), so it belongs to both March's and April's week range. With no per-period
    // week dedup, that boundary week's narrative must appear in BOTH quarters' fallback — not
    // be claimed by whichever quarter is summarized first and silently dropped from the other.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let summary = lk_core::i18n::Locale::Ko.strings().key_summary;

    let weekly = vault.join("me").join("weekly");
    std::fs::create_dir_all(&weekly).unwrap();
    let write_week = |date: jiff::civil::Date, marker: &str| {
        let w = date.iso_week_date();
        std::fs::write(
            weekly.join(format!("{}-W{:02}.md", w.year(), w.week())),
            format!("---\nid: w\n---\n\n## {summary}\n\n{marker}\n"),
        )
        .unwrap();
    };
    write_week(jiff::civil::date(2026, 2, 9), "Q1-ONLY-WK"); // wholly in Q1
    write_week(jiff::civil::date(2026, 3, 31), "BOUNDARY-WK"); // ISO week spans Q1/Q2
    write_week(jiff::civil::date(2026, 5, 11), "Q2-ONLY-WK"); // wholly in Q2

    let llm: Arc<dyn LlmClient> =
        Arc::new(QueueLlmClient::new(vault.join(".lorekeeper").join("queue")));
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    let out = synth
        .try_annual_review(2026)
        .await
        .unwrap()
        .expect("annual review produced");

    assert!(
        out.content.contains("Q1-ONLY-WK") && out.content.contains("Q2-ONLY-WK"),
        "each quarter's own-week narrative must appear:\n{}",
        out.content
    );
    assert_eq!(
        out.content.matches("BOUNDARY-WK").count(),
        2,
        "the boundary ISO week must survive in BOTH fallback quarters, not be deduped away:\n{}",
        out.content
    );
}

#[tokio::test]
async fn rollup_drops_queue_pending_child_without_leaking_its_table() {
    use lk_queue::QueueLlmClient;

    // A child monthly whose `## 핵심 요약` EXISTS but is empty — the normal queue-pending
    // state after `synthesis monthly` runs before `/lore-process` fills it — plus a
    // `## 카테고리 분포` table. The quarterly rollup must DROP it (empty narrative), never
    // fall back to the child's whole body and leak its table/period into the parent.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let summary = lk_core::i18n::Locale::Ko.strings().key_summary;

    let monthly = vault.join("me").join("monthly");
    std::fs::create_dir_all(&monthly).unwrap();
    // April filled; May queue-pending (empty narrative) with a table that must NOT leak.
    std::fs::write(
        monthly.join("2026-04.md"),
        format!("---\nid: m-04\n---\n\n## {summary}\n\nAPR-FILLED\n"),
    )
    .unwrap();
    std::fs::write(
        monthly.join("2026-05.md"),
        format!("---\nid: m-05\n---\n\n## 기간\n\n2026-05\n\n## {summary}\n\n## 카테고리 분포\n\n| LEAK-ROW | 9 |\n"),
    )
    .unwrap();

    let llm: Arc<dyn LlmClient> =
        Arc::new(QueueLlmClient::new(vault.join(".lorekeeper").join("queue")));
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    let out = synth
        .try_quarterly_review(2026, 2)
        .await
        .unwrap()
        .expect("quarterly review produced");

    assert!(
        out.content.contains("APR-FILLED"),
        "the filled month's narrative must appear:\n{}",
        out.content
    );
    assert!(
        !out.content.contains("LEAK-ROW"),
        "a queue-pending child's distribution table must NEVER leak into the parent:\n{}",
        out.content
    );
}

#[tokio::test]
async fn child_narrative_found_across_locale_switch() {
    use lk_queue::QueueLlmClient;

    // Vault locale is EN now, but a child monthly was authored under KO (`## 핵심 요약`).
    // child_narrative searches every locale's heading, so it still extracts ONLY that
    // narrative — not a whole-body fallback that would leak the KO page's period/table.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.vault.locale = Some("en".into());
    let ko_summary = lk_core::i18n::Locale::Ko.strings().key_summary;

    let monthly = vault.join("me").join("monthly");
    std::fs::create_dir_all(&monthly).unwrap();
    std::fs::write(
        monthly.join("2026-04.md"),
        format!("---\nid: m-04\n---\n\n## 기간\n\n2026-04\n\n## {ko_summary}\n\nKO-NARRATIVE\n\n## 카테고리 분포\n\n| LEAK | 1 |\n"),
    )
    .unwrap();

    let llm: Arc<dyn LlmClient> =
        Arc::new(QueueLlmClient::new(vault.join(".lorekeeper").join("queue")));
    let synth = Synthesizer::new(vault, build_ctx(&config, llm), &config, far_future());
    let out = synth
        .try_quarterly_review(2026, 2)
        .await
        .unwrap()
        .expect("quarterly review produced");

    assert!(
        out.content.contains("KO-NARRATIVE"),
        "a KO-heading child must still be found after a locale switch:\n{}",
        out.content
    );
    assert!(
        !out.content.contains("LEAK"),
        "only the narrative section is extracted, never the whole body (period/table):\n{}",
        out.content
    );
}

#[tokio::test]
async fn work_log_generation_is_gated_by_personal_module() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();

    let event = lk_core::event::Event {
        id: lk_core::event::EventId::new("test-source", jiff::civil::date(2026, 5, 20), "x"),
        source_id: "test-source".into(),
        source_type: SourceType::Gmail,
        timestamp: jiff::Timestamp::UNIX_EPOCH,
        date: jiff::civil::date(2026, 5, 20),
        title: "did a thing".into(),
        body: "details".into(),
        url: None,
        author: None,
        labels: vec!["personal".into()],
        category: None,
        performance_category: None,
        is_self: true,
        is_personal: true,
        metadata: serde_json::Value::Null,
    };

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);

    // Enabled → the personal event yields a work-log page.
    let config = base_config(vault);
    let pipeline = Pipeline::new(vault, build_ctx(&config, llm.clone()));
    assert!(
        !pipeline
            .render_work_log(std::slice::from_ref(&event), jiff::civil::date(2026, 6, 4))
            .await
            .unwrap()
            .is_empty(),
        "work-log should be produced when the personal module is configured"
    );
    drop(pipeline); // one Pipeline owns one ingest run; finish it before reopening

    // Disabled → no work-log at the mechanism boundary, regardless of caller.
    let mut config = base_config(vault);
    config.personal = None;
    let pipeline = Pipeline::new(vault, build_ctx(&config, llm));
    assert!(
        pipeline
            .render_work_log(std::slice::from_ref(&event), jiff::civil::date(2026, 6, 4))
            .await
            .unwrap()
            .is_empty(),
        "dropping the personal module must suppress work-log generation"
    );
}

#[tokio::test]
async fn work_log_excludes_future_dated_contribution() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let today = jiff::civil::date(2026, 6, 4);

    let build_event = |date: jiff::civil::Date, title: &str| lk_core::event::Event {
        id: lk_core::event::EventId::new("my-schedule", date, title),
        source_id: "my-schedule".into(),
        source_type: SourceType::GoogleCalendar,
        timestamp: jiff::Timestamp::UNIX_EPOCH,
        date,
        title: title.into(),
        body: "details".into(),
        url: None,
        author: None,
        labels: vec!["personal".into()],
        category: None,
        performance_category: None,
        is_self: true,
        is_personal: true,
        metadata: serde_json::Value::Null,
    };

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let config = base_config(vault);
    let pipeline = Pipeline::new(vault, build_ctx(&config, llm));

    // A future-dated personal event (a calendar look-ahead meeting) is a commitment, not
    // work performed — it must never produce a work-log page.
    let future = build_event(jiff::civil::date(2026, 6, 5), "tomorrow's meeting");
    assert!(
        pipeline
            .render_work_log(std::slice::from_ref(&future), today)
            .await
            .unwrap()
            .is_empty(),
        "a future-dated event must not produce a work-log page"
    );

    // Mixed batch: only the date <= today entry yields a page; the future one is dropped.
    let past = build_event(today, "today's standup");
    let pages = pipeline
        .render_work_log(&[past, future], today)
        .await
        .unwrap();
    assert_eq!(
        pages.len(),
        1,
        "only the non-future date produces a work-log"
    );
    assert!(
        pages[0].path.to_string().contains("2026-06-04"),
        "the produced page is for today, not the future date: {}",
        pages[0].path
    );
}

#[tokio::test]
async fn daily_page_renders_configured_category_highlights() {
    // A source's configured `highlights` surface matching events ABOVE the full event list.
    // A `classify` rule routes a matching event into a `category`; the source's `highlights`
    // config gives that category a heading label. The bucket entry is a POINTER (subject +
    // sender, one bullet line) — the event's body renders ONLY in the full Key Events list,
    // where the LLM later refines it. Buckets are an additive highlight, never a replacement,
    // so an event is never hidden by its category; and they are structural (re-rendered raw
    // every ingest, never LLM-refined), so any body text here would pin the raw source —
    // quoted thread, signature PII — into the page permanently.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    {
        let source = config.sources.get_mut("test-source").unwrap();
        source.classify = vec![lk_core::config::ClassifyRule {
            category: "action_required".into(),
            keywords: vec!["deadline".into()],
            performance_category: None,
        }];
        source.highlights = vec![lk_core::config::HighlightSection {
            category: "action_required".into(),
            label: "Action Required".into(),
        }];
    }

    let key_events_heading = config.vault.locale().strings().key_events;

    let llm: Arc<dyn LlmClient> = Arc::new(NoopLlmClient);
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));

    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let body = "Ship by Friday.\n\nQuoted thread with a phone number and a signature.";
    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            vec![raw_item("Project deadline moved", body, "MSG-1", ts)],
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .unwrap();

    let content = result
        .daily_pages
        .first()
        .map(|p| p.content.as_str())
        .expect("gmail daily page rendered");

    assert!(
        content.contains("## Action Required"),
        "the configured highlight section must render under its config label:\n{content}"
    );
    assert!(
        content.contains("- **Project deadline moved** — alice@example.com"),
        "the bucket entry is a subject+sender pointer bullet:\n{content}"
    );
    assert!(
        content.contains(&format!("## {key_events_heading}")),
        "the full Key Events list must always render regardless of category:\n{content}"
    );
    assert_eq!(
        content.matches("Ship by Friday.").count(),
        1,
        "the body renders ONLY in Key Events — a bucket must never carry it:\n{content}"
    );
}

#[tokio::test]
async fn forecast_date_is_not_materialized() {
    // The vault is realized-only: an event dated after `today` is a calendar look-ahead
    // FORECAST — not knowledge yet — so the pipeline materializes NO page, no concepts, and
    // no citations for it. It becomes a page only once its date arrives. A realized event in
    // the same batch is unaffected, so a forecast can never suppress real work.
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault); // test-source: Gmail, concept_policy: supported-new

    // The mock WOULD return a concept for any extraction — proving the date skip, not the
    // LLM, is what suppresses the forecast date.
    let llm: Arc<dyn LlmClient> =
        Arc::new(MockLlmClient::build_with_concepts(vec![ExtractedConcept {
            name: "Future Topic".into(),
            category: None,
            aliases: Vec::new(),
        }]));
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));

    let today = jiff::civil::date(2026, 6, 4);
    let realized_ts: jiff::Timestamp = "2026-06-04T09:00:00Z".parse().unwrap();
    let forecast_ts: jiff::Timestamp = "2026-06-06T10:00:00Z".parse().unwrap(); // two days ahead
    let result = pipeline
        .plan(
            "test-source",
            config.sources.get("test-source").unwrap(),
            vec![
                raw_item("Today standup", "notes", "MSG-NOW", realized_ts),
                raw_item(
                    "Upcoming planning meeting",
                    "agenda",
                    "MSG-FUT",
                    forecast_ts,
                ),
            ],
            &IngestOptions {
                target_date: None,
                today,
                dry_run: false,
            },
        )
        .await
        .unwrap();

    // Exactly one daily page — today's. The forecast date is never materialized.
    assert_eq!(
        result.daily_pages.len(),
        1,
        "only the realized date produces a page; the forecast date is skipped"
    );
    assert!(
        result.daily_pages[0]
            .path
            .to_string()
            .contains("2026-06-04"),
        "the produced page is today's, not the forecast date: {}",
        result.daily_pages[0].path
    );
}

mod materialized_view {
    //! Daily pages are materialized views: structural fields (frontmatter, raw events,
    //! headings) come from the deterministic render; semantic fields (summary, refined
    //! events, concept wiki-links) are filled by `/lore-process` and preserved across
    //! re-renders via the `llm_inputs` BLAKE3-128 hash recorded in frontmatter.
    //!
    //! These tests exercise the three observable behaviors:
    //! 1. Re-ingesting unchanged input does not re-enqueue LLM tasks (token-cache hit).
    //! 2. Re-ingesting with a real LLM-filled section preserves the body across renders.
    //! 3. Mutating the input invalidates the cache and the tasks fire again.
    use super::*;
    use lk_queue::QueueLlmClient;

    fn first_daily_page(result: &lk_pipeline::IngestResult) -> &str {
        result
            .daily_pages
            .first()
            .map(|p| p.content.as_str())
            .expect("daily page rendered")
    }

    async fn write_to_vault(vault: &std::path::Path, result: &lk_pipeline::IngestResult) {
        for page in &result.daily_pages {
            let abs = vault.join(page.path.as_ref());
            tokio::fs::create_dir_all(abs.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(&abs, &page.content).await.unwrap();
        }
    }

    fn queue_task_kinds_for_source(
        queue_dir: &std::path::Path,
    ) -> std::collections::HashSet<String> {
        let mut kinds = std::collections::HashSet::new();
        let Ok(entries) = std::fs::read_dir(queue_dir) else {
            return kinds;
        };
        for entry in entries.flatten() {
            if entry.path().extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let content = std::fs::read_to_string(entry.path()).unwrap();
            for line in content.lines() {
                let task: serde_json::Value = serde_json::from_str(line).unwrap();
                kinds.insert(task["kind"].as_str().unwrap().to_string());
            }
        }
        kinds
    }

    #[tokio::test]
    async fn unchanged_input_skips_llm_enqueue() {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        // First ingest: empty vault, queue receives the full task set.
        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };

        let kinds_first = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds_first.contains("summarize"),
            "first run enqueues summary"
        );
        assert!(
            kinds_first.contains("refine-events"),
            "first run enqueues refine"
        );
        assert!(
            kinds_first.contains("extract-concepts"),
            "first run enqueues concepts"
        );

        // Simulate the skill filling each section so the cache is hot.
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;

        // Clear the queue archive so the second flush is observed in isolation.
        clear_queue_dir(&queue_dir).await;

        // Second ingest: same input, page exists with filled sections + matching hashes.
        // No tasks should be enqueued.
        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let result2 = pipeline2
            .plan(
                "test-source",
                sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();
        let kinds_second = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds_second.is_empty(),
            "cached re-ingest must not enqueue any task; got {kinds_second:?}",
        );

        // The freshly-rendered page must preserve the previously-filled bodies.
        let page = first_daily_page(&result2);
        assert!(
            page.contains("REAL-SUMMARY-BODY"),
            "summary body preserved across re-render"
        );
        assert!(
            page.contains("REAL-REFINED-EVENT-BODY"),
            "refined events preserved"
        );
        assert!(
            page.contains("- [Real Concept](../../wiki/concepts/real-concept.md)"),
            "concepts preserved"
        );
    }

    #[tokio::test]
    async fn work_log_topic_synthesis_is_a_materialized_view() {
        // The work-log's topic section follows the same cache discipline as a daily
        // page: an unchanged personal-event set re-renders the page WITHOUT enqueueing
        // a new synthesis task, and the skill-authored topic body survives the
        // re-render. Daily and synthesis pages already pin this; the work-log is the
        // third page family with an LLM-owned section.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let today = jiff::civil::date(2026, 6, 4);
        let topic_heading = config.vault.locale().strings().topic_summary;

        let event = lk_core::event::Event {
            id: lk_core::event::EventId::new("test-source", jiff::civil::date(2026, 5, 20), "x"),
            source_id: "test-source".into(),
            source_type: SourceType::Gmail,
            timestamp: jiff::Timestamp::UNIX_EPOCH,
            date: jiff::civil::date(2026, 5, 20),
            title: "did a thing".into(),
            body: "details".into(),
            url: None,
            author: None,
            labels: vec!["personal".into()],
            category: None,
            performance_category: None,
            is_self: true,
            is_personal: true,
            metadata: serde_json::Value::Null,
        };

        let queue_dir = vault.join(".lorekeeper").join("queue");

        // First run: the topic-synthesis task is enqueued and the rendered page
        // pre-stamps the current input hash.
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let pages1 = {
            let pipeline = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            pipeline
                .render_work_log(std::slice::from_ref(&event), today)
                .await
                .unwrap()
        };
        assert_eq!(pages1.len(), 1, "one work-log page for the event's date");
        llm1.flush().await.unwrap();
        assert!(
            queue_task_kinds_for_source(&queue_dir).contains("summarize"),
            "first run enqueues the topic synthesis"
        );

        // Persist the page and simulate `/lore-process` filling the topic section and
        // stamping its completion marker (topic synthesis is marker-signalled).
        let abs = vault.join(pages1[0].path.as_ref());
        tokio::fs::create_dir_all(abs.parent().unwrap())
            .await
            .unwrap();
        let mut filled =
            lk_vault::replace_section(&pages1[0].content, topic_heading, "REAL-TOPIC-BODY");
        if let Some(h) = task_hash_for_page(&queue_dir, &pages1[0].path.to_string(), "summarize") {
            filled = stamp_completion(&filled, "topic_summary", &h);
        }
        tokio::fs::write(&abs, filled).await.unwrap();
        clear_queue_dir(&queue_dir).await;

        // Second run, same events: cache hit — nothing enqueued, body preserved.
        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let pages2 = {
            let pipeline = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
            pipeline
                .render_work_log(std::slice::from_ref(&event), today)
                .await
                .unwrap()
        };
        llm2.flush().await.unwrap();
        let kinds = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds.is_empty(),
            "an unchanged event set must not re-enqueue the topic synthesis; got {kinds:?}"
        );
        assert!(
            pages2[0].content.contains("REAL-TOPIC-BODY"),
            "the skill-authored topic body must survive the re-render:\n{}",
            pages2[0].content
        );
        // The marker must round-trip through the work-log template, or an empty-but-done
        // topic summary (a day of only trivial events) would re-enqueue forever.
        assert!(
            pages2[0].content.contains("topic_summary_done"),
            "the re-rendered work-log must carry topic_summary_done through:\n{}",
            pages2[0].content
        );
    }

    #[tokio::test]
    async fn empty_work_log_topic_summary_is_cached_not_re_enqueued() {
        // A day of only trivial events (calendar accepts, approvals) groups into
        // categories — so the page exists — but the skill skips them all, leaving an
        // empty topic summary. A stamped `topic_summary_done` marks it done; a re-render
        // must NOT re-enqueue. Were completion inferred from a non-empty body, the empty section would
        // re-enqueue every ingest forever.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let today = jiff::civil::date(2026, 6, 4);

        let event = lk_core::event::Event {
            id: lk_core::event::EventId::new("test-source", jiff::civil::date(2026, 5, 20), "x"),
            source_id: "test-source".into(),
            source_type: SourceType::Gmail,
            timestamp: jiff::Timestamp::UNIX_EPOCH,
            date: jiff::civil::date(2026, 5, 20),
            title: "calendar accept".into(),
            body: "trivial".into(),
            url: None,
            author: None,
            labels: vec!["personal".into()],
            category: None,
            performance_category: None,
            is_self: true,
            is_personal: true,
            metadata: serde_json::Value::Null,
        };

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let pages1 = {
            let pipeline = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            pipeline
                .render_work_log(std::slice::from_ref(&event), today)
                .await
                .unwrap()
        };
        llm1.flush().await.unwrap();

        // Simulate the skill skipping every event as trivial: leave the topic section
        // EMPTY but stamp topic_summary_done.
        let abs = vault.join(pages1[0].path.as_ref());
        tokio::fs::create_dir_all(abs.parent().unwrap())
            .await
            .unwrap();
        let mut content = pages1[0].content.clone();
        if let Some(h) = task_hash_for_page(&queue_dir, &pages1[0].path.to_string(), "summarize") {
            content = stamp_completion(&content, "topic_summary", &h);
        }
        tokio::fs::write(&abs, content).await.unwrap();
        clear_queue_dir(&queue_dir).await;

        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let _pages2 = {
            let pipeline = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
            pipeline
                .render_work_log(std::slice::from_ref(&event), today)
                .await
                .unwrap()
        };
        llm2.flush().await.unwrap();
        assert!(
            !queue_task_kinds_for_source(&queue_dir).contains("summarize"),
            "an empty-but-done work-log topic summary must stay cached, not re-enqueue",
        );
    }

    #[tokio::test]
    async fn changed_input_invalidates_cache_and_re_enqueues() {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let initial = vec![raw_item("Event A", "Body A", "E1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    initial,
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;
        clear_queue_dir(&queue_dir).await;

        // Re-ingest with a NEW event body — the LLM input changes, so its hash changes,
        // and every task that takes that text in its prompt must fire again.
        let changed = vec![
            raw_item("Event A", "Body A", "E1", ts),
            raw_item("Event B", "Body B (new!)", "E2", ts),
        ];
        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let _ = pipeline2
            .plan(
                "test-source",
                sc,
                changed,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();
        let kinds = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds.contains("summarize"),
            "new event invalidates summary cache"
        );
        assert!(
            kinds.contains("refine-events"),
            "new event invalidates refine cache"
        );
        assert!(
            kinds.contains("extract-concepts"),
            "new event invalidates concepts cache"
        );
    }

    #[tokio::test]
    async fn refined_then_changed_input_keeps_page_hash_aligned_with_new_task() {
        // Regression for the in-place refine completion contract: after a page is
        // refined and its completion stamped, changing the events must
        //   (a) re-enqueue refine, and
        //   (b) leave page.refine_events == the NEW refine task's cache_hash, so the
        //       skill PROCESSES it (stale-guard matches) instead of dropping it as
        //       stale, and the stale `refine_events_done` must NOT equal the new
        //       refine_events (else the skill would wrongly skip).
        // Without the pre-stamped current-input hash this strands refinement forever.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();
        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let queue_dir = vault.join(".lorekeeper").join("queue");

        // Ingest 1 + simulate /lore-process (fill bodies + stamp refine_events_done).
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    vec![raw_item("Event A", "Body A", "E1", ts)],
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;
        clear_queue_dir(&queue_dir).await;

        // Ingest 2: add an event → the refine input changes.
        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result2 = {
            let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
            let r = pipeline2
                .plan(
                    "test-source",
                    sc,
                    vec![
                        raw_item("Event A", "Body A", "E1", ts),
                        raw_item("Event B", "Body B (new!)", "E2", ts),
                    ],
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm2.flush().await.unwrap();
            r
        };

        let kinds = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds.contains("refine-events"),
            "changed input must re-enqueue refine"
        );

        let page_path = result2.daily_pages.first().unwrap().path.to_string();
        let new_refine_hash =
            refine_hash_for_page(&queue_dir, &page_path).expect("a refine task targets the page");
        let raw = tokio::fs::read_to_string(vault.join(&page_path))
            .await
            .unwrap();
        let page = lk_vault::parse_page(&raw).unwrap();
        let llm_inputs = page.frontmatter.get("llm_inputs");
        let page_refine = llm_inputs
            .and_then(|v| v.get("refine_events"))
            .and_then(|v| v.as_str());
        let page_done = llm_inputs
            .and_then(|v| v.get("refine_events_done"))
            .and_then(|v| v.as_str());

        assert_eq!(
            page_refine,
            Some(new_refine_hash.as_str()),
            "page.refine_events must equal the NEW task hash so the skill processes it"
        );
        assert_ne!(
            page_done, page_refine,
            "stale completion stamp must not equal the new refine_events (would wrongly skip)"
        );
        assert!(
            !raw.contains("REAL-REFINED-EVENT-BODY"),
            "stale refined body must not be preserved across an input change"
        );
    }

    #[tokio::test]
    async fn deleting_completion_marker_forces_re_enqueue() {
        // Mechanism-free override path: deleting a section's `*_done` completion marker
        // re-queues on the next ingest, no flag needed. (Wiping the body alone does NOT,
        // by design — completion is the marker, never the body; see
        // `wiping_section_body_does_not_re_enqueue`.)
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;

        // Delete the summary completion marker line (body and input hash stay).
        let page_path = vault.join(result1.daily_pages[0].path.as_ref());
        let body = tokio::fs::read_to_string(&page_path).await.unwrap();
        let edited: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("summary_done:"))
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(&page_path, edited).await.unwrap();

        clear_queue_dir(&queue_dir).await;

        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let _ = pipeline2
            .plan(
                "test-source",
                sc,
                items.clone(),
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();
        assert!(
            queue_task_kinds_for_source(&queue_dir).contains("summarize"),
            "deleting the completion marker must trigger re-enqueue",
        );
    }

    #[tokio::test]
    async fn wiping_section_body_does_not_re_enqueue() {
        // Counterpart to the marker-deletion test: completion is tracked by the marker,
        // not the body, so blanking the body (an empty result is valid for many kinds)
        // leaves the section DONE — no re-enqueue. The user must delete the marker.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;

        let strings = lk_core::i18n::Locale::Ko.strings();
        let page_path = vault.join(result1.daily_pages[0].path.as_ref());
        let body = tokio::fs::read_to_string(&page_path).await.unwrap();
        let cleared = lk_vault::replace_section(&body, strings.summary, "");
        tokio::fs::write(&page_path, cleared).await.unwrap();

        clear_queue_dir(&queue_dir).await;

        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        pipeline2
            .plan(
                "test-source",
                sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();
        assert!(
            !queue_task_kinds_for_source(&queue_dir).contains("summarize"),
            "an emptied body with its marker intact stays done; only marker deletion re-enqueues",
        );
    }

    /// Simulate `/lore-process`: fill each LLM-owned section AND stamp its
    /// `<key>_done` completion marker (the skill owns the markers; the pipeline only
    /// pre-stamps the input keys). Each stamp must equal the enqueued task's
    /// `cache_hash` so the next ingest is a cache hit.
    async fn fill_llm_sections_with_dummy_bodies(
        vault: &std::path::Path,
        result: &lk_pipeline::IngestResult,
    ) {
        // Default locale is Ko, so the section anchors the pipeline emits are Korean.
        // Gmail-typed source uses 주요 이벤트 (not 주요 메시지).
        let strings = lk_core::i18n::Locale::Ko.strings();
        let queue_dir = vault.join(".lorekeeper").join("queue");
        for page in &result.daily_pages {
            let abs = vault.join(page.path.as_ref());
            let mut content = tokio::fs::read_to_string(&abs).await.unwrap();
            content = lk_vault::replace_section(&content, strings.summary, "REAL-SUMMARY-BODY");
            content =
                lk_vault::replace_section(&content, strings.key_events, "REAL-REFINED-EVENT-BODY");
            content = lk_vault::replace_section(
                &content,
                strings.related_concepts,
                "- [Real Concept](../../wiki/concepts/real-concept.md)",
            );
            // The pipeline pre-stamped the input keys; the skill owns the completion
            // markers. Stamp each equal to its input hash so the next ingest is a cache
            // hit (completion is uniformly marker-signalled).
            let page_path = page.path.to_string();
            if let Some(hash) = task_hash_for_page(&queue_dir, &page_path, "summarize") {
                content = stamp_completion(&content, "summary", &hash);
            }
            if let Some(hash) = task_hash_for_page(&queue_dir, &page_path, "refine-events") {
                content = stamp_completion(&content, "refine_events", &hash);
            }
            if let Some(hash) = task_hash_for_page(&queue_dir, &page_path, "extract-concepts") {
                content = stamp_completion(&content, "concepts", &hash);
            }
            tokio::fs::write(&abs, content).await.unwrap();
        }
    }

    /// The `cache_hash` of the enqueued `refine-events` task targeting `page_path`.
    fn refine_hash_for_page(queue_dir: &std::path::Path, page_path: &str) -> Option<String> {
        task_hash_for_page(queue_dir, page_path, "refine-events")
    }

    /// The `cache_hash` of the enqueued task of `kind` targeting `page_path`.
    fn task_hash_for_page(
        queue_dir: &std::path::Path,
        page_path: &str,
        kind: &str,
    ) -> Option<String> {
        let entries = std::fs::read_dir(queue_dir).ok()?;
        for entry in entries.flatten() {
            if entry.path().extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let content = std::fs::read_to_string(entry.path()).ok()?;
            for line in content.lines() {
                let task: serde_json::Value = serde_json::from_str(line).ok()?;
                if task["kind"] == kind && task["target"]["vault_path"].as_str() == Some(page_path)
                {
                    return task["cache_hash"].as_str().map(str::to_string);
                }
            }
        }
        None
    }

    /// Simulate `/lore-process` stamping a marker-signalled task's completion field:
    /// `concepts`/`refine_events` are pre-stamped by the pipeline, and the skill sets
    /// `<key>_done` equal to that hash once it has filled the section (even when the
    /// result is empty). Without this stamp the task re-enqueues on every ingest.
    fn stamp_completion(content: &str, input_key: &str, hash: &str) -> String {
        let done_key = format!("{input_key}_done");
        content.replace(
            &format!("{input_key}: \"{hash}\""),
            &format!("{input_key}: \"{hash}\"\n  {done_key}: \"{hash}\""),
        )
    }

    async fn clear_queue_dir(queue_dir: &std::path::Path) {
        if let Ok(mut entries) = tokio::fs::read_dir(queue_dir).await {
            while let Some(entry) = entries.next_entry().await.unwrap_or(None) {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                    tokio::fs::remove_file(&path).await.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn deleting_one_completion_marker_re_enqueues_only_that_section() {
        // Marker deletion is per-section: dropping `summary_done` re-enqueues the
        // summary alone, while sections whose markers are untouched stay cached.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;

        // Strip only the `summary_done` marker from `llm_inputs:`. The body and the
        // refine/concepts markers stay intact — the lookup should re-enqueue summary
        // alone.
        let page_path = vault.join(result1.daily_pages[0].path.as_ref());
        let body = tokio::fs::read_to_string(&page_path).await.unwrap();
        let edited: String = body
            .lines()
            .filter(|line| !line.trim_start().starts_with("summary_done:"))
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(&page_path, edited).await.unwrap();

        clear_queue_dir(&queue_dir).await;

        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let _ = pipeline2
            .plan(
                "test-source",
                sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();
        let kinds = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds.contains("summarize"),
            "removing summary_done must trigger re-enqueue: got {kinds:?}",
        );
        // The OTHER markers are still present, so their tasks should NOT re-enqueue.
        assert!(
            !kinds.contains("refine-events"),
            "refine_events_done was untouched; must remain cached: got {kinds:?}",
        );
        assert!(
            !kinds.contains("extract-concepts"),
            "concepts_done was untouched; must remain cached: got {kinds:?}",
        );
    }

    #[tokio::test]
    async fn empty_concept_result_is_cached_not_re_enqueued() {
        // Regression guard: concept extraction can legitimately find NOTHING (a
        // low-signal page). The concepts section then stays empty — but a stamped
        // `concepts_done` marks it done, so a re-ingest of identical input must NOT
        // re-enqueue. Were completion inferred from a non-empty body, the empty section would
        // re-enqueue forever, burning LLM work every ingest for every concept-less page.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };

        // Simulate `/lore-process` finding NO concepts: stamp `concepts_done` but
        // leave the `## Related Concepts` body empty. (Summary + refine are stamped so
        // they don't muddy the assertion.)
        let page_path_rel = result1.daily_pages[0].path.to_string();
        let abs = vault.join(&page_path_rel);
        let strings = lk_core::i18n::Locale::Ko.strings();
        let mut content = tokio::fs::read_to_string(&abs).await.unwrap();
        // Fill + complete summary and refine to isolate the concepts assertion.
        content = lk_vault::replace_section(&content, strings.summary, "REAL-SUMMARY");
        content = lk_vault::replace_section(&content, strings.key_events, "REAL-REFINED");
        if let Some(h) = task_hash_for_page(&queue_dir, &page_path_rel, "summarize") {
            content = stamp_completion(&content, "summary", &h);
        }
        if let Some(h) = task_hash_for_page(&queue_dir, &page_path_rel, "refine-events") {
            content = stamp_completion(&content, "refine_events", &h);
        }
        if let Some(h) = task_hash_for_page(&queue_dir, &page_path_rel, "extract-concepts") {
            content = stamp_completion(&content, "concepts", &h);
        }
        tokio::fs::write(&abs, content).await.unwrap();

        clear_queue_dir(&queue_dir).await;

        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let result2 = pipeline2
            .plan(
                "test-source",
                sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();

        let kinds = queue_task_kinds_for_source(&queue_dir);
        assert!(
            !kinds.contains("extract-concepts"),
            "an empty-but-done concepts section must stay cached, not re-enqueue: got {kinds:?}",
        );
        // The materialized view re-renders every ingest, so the marker only survives if
        // the TEMPLATE emits it. Assert it round-trips through the render — a template
        // that dropped `concepts_done` would re-enqueue on the next ingest forever.
        assert!(
            result2.daily_pages[0].content.contains("concepts_done"),
            "the re-rendered page must carry concepts_done through; the daily template \
             dropped the marker:\n{}",
            result2.daily_pages[0].content
        );
    }

    #[tokio::test]
    async fn changed_input_drops_the_stale_completion_marker() {
        // A completion marker is valid only for the input it was stamped against. When
        // the input changes (concept extraction misses), the OLD `concepts_done` must
        // NOT ride the re-render forward — otherwise a later revert to the original input
        // would false-hit the stale marker against a body left empty by the interim
        // render. The render emits the marker only on a cache hit, so a miss drops it.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let queue_dir = vault.join(".lorekeeper").join("queue");

        // Ingest A, simulate the skill stamping concepts_done for input A.
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut p = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = p
                .plan(
                    "test-source",
                    sc,
                    vec![raw_item("Event A", "Body A", "E1", ts)],
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        let page_rel = result1.daily_pages[0].path.to_string();
        let abs = vault.join(&page_rel);
        let mut content = tokio::fs::read_to_string(&abs).await.unwrap();
        if let Some(h) = task_hash_for_page(&queue_dir, &page_rel, "summarize") {
            content = stamp_completion(&content, "summary", &h);
        }
        if let Some(h) = task_hash_for_page(&queue_dir, &page_rel, "extract-concepts") {
            content = stamp_completion(&content, "concepts", &h);
        }
        tokio::fs::write(&abs, content).await.unwrap();
        clear_queue_dir(&queue_dir).await;

        // Ingest B with DIFFERENT content → concepts input hash changes → miss.
        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut p2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let result2 = p2
            .plan(
                "test-source",
                sc,
                vec![raw_item("Event B", "Totally different body", "E2", ts)],
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();

        assert!(
            queue_task_kinds_for_source(&queue_dir).contains("extract-concepts"),
            "changed input must re-enqueue concept extraction",
        );
        assert!(
            !result2.daily_pages[0].content.contains("concepts_done"),
            "a stale completion marker must be dropped on a miss, not ride the \
             re-render forward:\n{}",
            result2.daily_pages[0].content
        );
    }

    #[tokio::test]
    async fn growing_concept_registry_does_not_invalidate_other_caches() {
        // The first run populates the vault with a concept page; the second run with
        // identical input must still hit the cache. The concept registry never enters
        // the task (dedup is skill-side), so a growing vault can't perturb cache hits.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        // Bootstrap the daily page through the QueueLlmClient (so the queue carries the
        // refine-events task whose cache_hash `/lore-process` would stamp), then seed a
        // concept page on disk directly so the on-disk registry is non-empty on run 2.
        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline1 = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline1
                .plan(
                    "test-source",
                    sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
            llm1.flush().await.unwrap();
            r
        };
        let concept_abs = vault.join("wiki/concepts/concept-a.md");
        tokio::fs::create_dir_all(concept_abs.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &concept_abs,
            "---\nid: concept-a\ntitle: \"Concept A\"\naliases: [\"Concept A\", \"CA\"]\ncreated: 2026-05-23\n---\n\n# Concept A\n",
        )
        .await
        .unwrap();
        fill_llm_sections_with_dummy_bodies(vault, &result1).await;
        clear_queue_dir(&queue_dir).await;

        // Second run with QueueLlmClient and IDENTICAL input. Vault now has one
        // concept on disk — the cache identity is the input text/source/date/categories
        // only, so nothing fires.
        let llm_queue: Arc<dyn LlmClient> =
            Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm_queue.clone()));
        let _ = pipeline2
            .plan(
                "test-source",
                sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm_queue.flush().await.unwrap();

        let kinds = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds.is_empty(),
            "growing concept registry must not invalidate cached tasks; got {kinds:?}",
        );
    }

    #[tokio::test]
    async fn queue_task_cache_hash_equals_page_frontmatter_hash() {
        // The stale-task guard's entire correctness rests on the queue task's
        // cache_hash matching the page's llm_inputs.<key> frontmatter. This test
        // closes that link end to end: for every enqueued task, parse the target
        // page's frontmatter and assert llm_inputs[<key>] == task.cache_hash.
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let sc = config.sources.get("test-source").unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("Event A", "Body A", "E1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        {
            let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm.clone()));
            let r = pipeline
                .plan(
                    "test-source",
                    sc,
                    items,
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            write_to_vault(vault, &r).await;
        }
        llm.flush().await.unwrap();

        // The frontmatter key per target.kind — must mirror TargetKind::llm_inputs_key.
        let key_for = |kind: &str| -> &'static str {
            match kind {
                "daily-summary" | "document-summary" => "summary",
                "daily-refine-events" => "refine_events",
                "daily-concepts" | "document-concepts" => "concepts",
                "work-log-synthesis" => "topic_summary",
                "weekly-synthesis-themes" => "themes",
                "weekly-review-narrative"
                | "monthly-review-narrative"
                | "quarterly-review-narrative"
                | "annual-review-narrative" => "narrative",
                other => panic!("unmapped target.kind in test: {other}"),
            }
        };

        let content = tokio::fs::read_to_string(llm.queue_path()).await.unwrap();
        let mut checked = 0;
        for line in content.lines() {
            let task: serde_json::Value = serde_json::from_str(line).unwrap();
            let cache_hash = task["cache_hash"].as_str().expect("cache_hash present");
            assert_eq!(
                cache_hash.len(),
                32,
                "cache_hash must be 32 hex (BLAKE3-128)"
            );
            assert!(cache_hash.chars().all(|c| c.is_ascii_hexdigit()));

            let page_path = vault.join(task["target"]["vault_path"].as_str().unwrap());
            let raw = tokio::fs::read_to_string(&page_path).await.unwrap();
            let page = lk_vault::parse_page(&raw).unwrap();
            let kind = task["target"]["kind"].as_str().unwrap();
            let key = key_for(kind);
            let frontmatter_hash = page
                .frontmatter
                .get("llm_inputs")
                .and_then(|v| v.get(key))
                .and_then(|v| v.as_str());

            // Uniform invariant for EVERY kind (including the in-place refine, whose
            // `refine_events` is pre-stamped with the current-input hash): the page's
            // stale reference key equals the task's cache_hash at enqueue time. For
            // refine, completion is tracked separately by `refine_events_done`, which
            // is correctly absent here (the skill hasn't run yet).
            assert_eq!(
                frontmatter_hash,
                Some(cache_hash),
                "stale-guard invariant: page llm_inputs.{key} must equal task.cache_hash",
            );
            if kind == "daily-refine-events" {
                assert!(
                    page.frontmatter
                        .get("llm_inputs")
                        .and_then(|v| v.get("refine_events_done"))
                        .and_then(|v| v.as_str())
                        .is_none(),
                    "refine_events_done must be unset before /lore-process runs",
                );
            }
            checked += 1;
        }
        assert!(checked >= 3, "expected several tasks, checked {checked}");
    }

    /// Two documents that share a title must not collide onto one slug-derived page — the
    /// second would silently overwrite the first. The first keeps the clean slug; the
    /// collision is disambiguated by the document's own stable id, so both survive.
    #[tokio::test]
    async fn same_titled_documents_get_distinct_pages() {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let mut config = base_config(vault);
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        let sc = config.sources.get("test-source").unwrap().clone();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        // Three documents share a title but are distinct files (distinct external ids) —
        // the 3+ case the disambiguation must keep collision-free, not merely improbable.
        let items = vec![
            raw_item("Meeting Notes", "First file body", "DOC-A", ts),
            raw_item("Meeting Notes", "Second file body", "DOC-B", ts),
            raw_item("Meeting Notes", "Third file body", "DOC-C", ts),
        ];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm: Arc<dyn LlmClient> = Arc::new(QueueLlmClient::new(queue_dir));
        let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm.clone()));
        let r = pipeline
            .plan(
                "test-source",
                &sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();

        assert_eq!(
            r.document_pages.len(),
            3,
            "same-titled documents must not collide into a single page"
        );
        let paths: std::collections::HashSet<std::path::PathBuf> = r
            .document_pages
            .iter()
            .map(|p| p.path.as_ref().to_path_buf())
            .collect();
        assert_eq!(
            paths.len(),
            3,
            "all same-titled documents must occupy distinct page paths"
        );
    }

    /// A later, DIFFERENT document that happens to share a title with one already in the
    /// vault (e.g. a prior run's archived manual note) must not claim the existing page's
    /// slug and overwrite it — the cross-run collision a batch-only check would miss. The
    /// existing page's identity (`source_file`/`source_url`) is compared, and a mismatch
    /// forces disambiguation.
    #[tokio::test]
    async fn document_does_not_overwrite_a_different_existing_doc_with_same_title() {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let mut config = base_config(vault);
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        let sc = config.sources.get("test-source").unwrap().clone();

        // Pre-seed an existing document page owned by a DIFFERENT document.
        let docs_dir = vault.join("wiki").join("documents");
        tokio::fs::create_dir_all(&docs_dir).await.unwrap();
        let existing_path = docs_dir.join("meeting-notes.md");
        tokio::fs::write(
            &existing_path,
            "---\nid: meeting-notes\ntitle: \"Meeting Notes\"\nsource_file: \"old-file.md\"\n---\n\n# Meeting Notes\n\nOld content.\n",
        )
        .await
        .unwrap();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        // A new, distinct document (its own external id → distinct identity) sharing the title.
        let items = vec![raw_item("Meeting Notes", "New content", "NEW-DOC", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let llm: Arc<dyn LlmClient> = Arc::new(QueueLlmClient::new(queue_dir));
        let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm.clone()));
        let r = pipeline
            .plan(
                "test-source",
                &sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();

        assert_eq!(r.document_pages.len(), 1);
        let new_path = r.document_pages[0].path.as_ref().to_path_buf();
        assert_ne!(
            new_path,
            std::path::Path::new("wiki/documents/meeting-notes.md"),
            "a different same-titled document must not claim the existing page's slug"
        );
        // The pre-existing page is left untouched.
        let old = tokio::fs::read_to_string(&existing_path).await.unwrap();
        assert!(
            old.contains("source_file: \"old-file.md\"") && old.contains("Old content."),
            "the existing different document must be preserved, not overwritten:\n{old}"
        );
    }

    /// The document/manual path (`plan_documents`) is a materialized view exactly like
    /// the daily path, but every other test exercises only `SourceType::Gmail`. This
    /// guards the document preservation contract directly: re-ingesting an unchanged
    /// manual document is a cache hit (zero re-enqueue) and the skill-filled
    /// `## Summary` / `## Related Concepts` survive the re-render.
    #[tokio::test]
    async fn manual_document_is_a_materialized_view() {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let mut config = base_config(vault);
        // Reuse the single configured source but flip it to the document path.
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        let sc = config.sources.get("test-source").unwrap().clone();

        let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
        let items = vec![raw_item("My Research Note", "Body of the note", "DOC1", ts)];

        let queue_dir = vault.join(".lorekeeper").join("queue");
        let strings = lk_core::i18n::Locale::Ko.strings();

        // First ingest: empty document page + queued summary/concepts tasks.
        let llm1: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let result1 = {
            let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm1.clone()));
            let r = pipeline
                .plan(
                    "test-source",
                    &sc,
                    items.clone(),
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            for page in &r.document_pages {
                let abs = vault.join(page.path.as_ref());
                tokio::fs::create_dir_all(abs.parent().unwrap())
                    .await
                    .unwrap();
                tokio::fs::write(&abs, &page.content).await.unwrap();
            }
            llm1.flush().await.unwrap();
            r
        };
        assert_eq!(
            result1.document_pages.len(),
            1,
            "manual source yields a document page"
        );
        let kinds_first = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds_first.contains("summarize"),
            "first run enqueues document summary"
        );
        assert!(
            kinds_first.contains("extract-concepts"),
            "first run enqueues document concepts"
        );

        // Simulate /lore-process filling the document's LLM sections.
        let doc_path = vault.join(result1.document_pages[0].path.as_ref());
        let mut content = tokio::fs::read_to_string(&doc_path).await.unwrap();
        content = lk_vault::replace_section(&content, strings.summary, "REAL-DOC-SUMMARY");
        content = lk_vault::replace_section(
            &content,
            strings.related_concepts,
            "- [Doc Concept](../concepts/doc-concept.md)",
        );
        // Completion is uniformly marker-signalled; stamp each marker like the skill does.
        let doc_page_path = result1.document_pages[0].path.to_string();
        if let Some(hash) = task_hash_for_page(&queue_dir, &doc_page_path, "summarize") {
            content = stamp_completion(&content, "summary", &hash);
        }
        if let Some(hash) = task_hash_for_page(&queue_dir, &doc_page_path, "extract-concepts") {
            content = stamp_completion(&content, "concepts", &hash);
        }
        tokio::fs::write(&doc_path, content).await.unwrap();
        clear_queue_dir(&queue_dir).await;

        // Re-ingest identical input → cache hit: zero re-enqueue, bodies preserved.
        let llm2: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline2 = Pipeline::new(vault, build_ctx(&config, llm2.clone()));
        let result2 = pipeline2
            .plan(
                "test-source",
                &sc,
                items,
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        llm2.flush().await.unwrap();
        let kinds_second = queue_task_kinds_for_source(&queue_dir);
        assert!(
            kinds_second.is_empty(),
            "cached document re-ingest must not re-enqueue any task; got {kinds_second:?}",
        );
        let page = result2.document_pages[0].content.as_str();
        assert!(
            page.contains("REAL-DOC-SUMMARY"),
            "document summary preserved across re-render"
        );
        assert!(
            page.contains("- [Doc Concept](../concepts/doc-concept.md)"),
            "document concepts preserved across re-render"
        );
    }
}

/// The queue's half of concept handling: the drain reports names, this crate decides where
/// they land. Exercises the same merge path the synchronous LLM route uses, so the two can
/// never drift into separate behaviours.
#[tokio::test]
async fn queue_results_materialize_through_the_same_merge_path() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Summary\n\nbody\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![
            lk_queue::ReportedConcept {
                admission: lk_queue::ConceptAdmission::New,
                rss_evidence: Vec::new(),
                concept: ExtractedConcept {
                    name: "Retrieval Augmented Generation".into(),
                    category: None,
                    aliases: Vec::new(),
                },
                synthesis: Some("Grounding a generation step in retrieved documents.".into()),
            },
            // An unknown category is dropped by the same filter the synchronous path uses,
            // rather than reaching a page and surfacing later as a lint finding.
            lk_queue::ReportedConcept {
                admission: lk_queue::ConceptAdmission::New,
                rss_evidence: Vec::new(),
                concept: ExtractedConcept {
                    name: "Vector Database".into(),
                    category: Some("not-a-real-category".into()),
                    aliases: Vec::new(),
                },
                synthesis: Some(
                    "A vector database stores and queries vector representations.".into(),
                ),
            },
        ],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();

    // Links are built by the same helper the synchronous render uses, so the slug in the
    // page and the concept page's filename cannot disagree — and the helper emits the
    // FINISHED line, bullet included, since the template writer emits no prefix of its own.
    // Asserting the link alone would pass either way and leave the two writers free to
    // diverge on markup here, which is the one place this path can be caught end to end.
    assert!(rewritten.contains(
        "- [Retrieval Augmented Generation](../../wiki/concepts/retrieval-augmented-generation.md)"
    ));
    assert!(rewritten.contains("- [Vector Database](../../wiki/concepts/vector-database.md)"));
    // Sections other than the anchor are untouched.
    assert!(rewritten.contains("## Summary\n\nbody"));
    assert!(rewritten.contains("- a\n"));
    // The completion marker rides the same edit — without it the next render erases these
    // links and re-enqueues the task forever.
    assert!(
        rewritten.contains(r#"concepts_done: "h""#),
        "completion marker must be stamped: {rewritten}"
    );

    let pages = pipeline.render_concept_pages().await.unwrap();
    let mut slugs: Vec<String> = pages
        .iter()
        .map(|p| p.path.to_string().rsplit('/').next().unwrap().to_string())
        .collect();
    slugs.sort();
    assert_eq!(
        slugs,
        vec![
            "retrieval-augmented-generation.md".to_string(),
            "vector-database.md".to_string()
        ]
    );
    let rag_page = pages
        .iter()
        .find(|p| {
            p.path
                .to_string()
                .ends_with("retrieval-augmented-generation.md")
        })
        .unwrap();
    assert!(
        rag_page.content.contains("Grounding a generation step"),
        "a newly created concept page must carry its grounding, not an empty heading: {}",
        rag_page.content
    );

    let vector_page = pages
        .iter()
        .find(|p| p.path.to_string().ends_with("vector-database.md"))
        .unwrap();
    assert!(
        !vector_page.content.contains("not-a-real-category"),
        "an unlisted category must not reach the page: {}",
        vector_page.content
    );
}

/// A missing anchor must fail loudly. `replace_section` returns the page unchanged when the
/// heading is absent, so a silent pass here would write the page untouched, delete the
/// queue result, and lose the extraction with a success report.
#[tokio::test]
async fn a_page_without_the_concepts_section_is_an_error_not_a_silent_no_op() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\n---\n\n## Summary\n\nbody\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Retrieval Augmented Generation".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: None,
        }],
    };

    let err = pipeline
        .apply_concept_result(&result, page)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Related Concepts"),
        "error must name the missing section: {err}"
    );
}

/// The completion marker is the other half of the same edit: `llm_cache` decides a
/// section's fate on the marker alone, so links written to a page that cannot record one
/// are erased by the next render and the task re-enqueued — forever, growing the page each
/// round. A page with nowhere to stamp it fails here instead of being half-applied.
#[tokio::test]
async fn a_page_that_cannot_record_completion_is_an_error() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page =
        "---\nid: daily-1\ntype: daily\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Retrieval Augmented Generation".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: None,
        }],
    };

    let err = pipeline
        .apply_concept_result(&result, page)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("llm_inputs"),
        "error must name what is missing: {err}"
    );
    // Nothing was folded into the run's drafts, so the retry this result is kept for is
    // not preceded by concept pages that nothing cites.
    assert!(
        pipeline.render_concept_pages().await.unwrap().is_empty(),
        "a failed result must leave no concept pages behind"
    );
}

/// A result names several concepts, and reading the vault for one of them fails. The
/// earlier concepts must not survive in the run's drafts: `render_concept_pages` emits that
/// accumulator whatever this returns, so a half-folded result would write concept pages
/// while the origin page — which was supposed to cite them — is discarded with the error.
#[tokio::test]
async fn a_concept_that_fails_to_stage_takes_its_whole_result_with_it() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts).unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let named = |name: &str| lk_queue::ReportedConcept {
        admission: lk_queue::ConceptAdmission::New,
        rss_evidence: Vec::new(),
        concept: ExtractedConcept {
            name: name.into(),
            category: None,
            aliases: Vec::new(),
        },
        synthesis: Some(format!(
            "The source establishes {name} as its reusable subject."
        )),
    };
    let result = |names: &[&str]| lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: names.iter().map(|n| named(n)).collect(),
    };

    // Build the alias index while the vault is readable, so the failure below lands in the
    // per-concept read and not in the one-time index scan (which fails before anything is
    // staged, and would make this test pass for the wrong reason).
    pipeline
        .apply_concept_result(&result(&["Established Concept"]), page)
        .await
        .unwrap();

    // Only now does a page the next result names become unreadable.
    std::fs::write(
        concepts.join("vector-database.md"),
        "---\nid: vector-database\ntype: concept\nno closing delimiter\n",
    )
    .unwrap();

    assert!(
        pipeline
            .apply_concept_result(
                &result(&["Retrieval Augmented Generation", "Vector Database"]),
                page
            )
            .await
            .is_err(),
        "an unreadable concept page must fail the result"
    );

    let rendered: Vec<String> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .iter()
        .map(|p| p.path.to_string())
        .collect();
    assert!(
        !rendered
            .iter()
            .any(|p| p.contains("retrieval-augmented-generation")),
        "the concept that staged cleanly must not be written while its origin page was \
         discarded with the error: {rendered:?}"
    );
    assert!(
        rendered.iter().any(|p| p.contains("established-concept")),
        "the earlier result's concept must still be emitted: {rendered:?}"
    );
}

#[tokio::test]
async fn new_concept_grounding_is_required_before_staging_and_can_be_retried() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = |vault_path: &str, synthesis: Option<&str>| lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: vault_path.into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Retrieval Augmented Generation".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: synthesis.map(str::to_string),
        }],
    };

    for grounding in [None, Some(" \n ")] {
        let error = pipeline
            .apply_concept_result(&result("daily/a/2026-05-23.md", grounding), page)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, lk_pipeline::PipelineError::RejectedResult(message) if message.contains("source-grounded synthesis"))
        );
        assert!(pipeline.render_concept_pages().await.unwrap().is_empty());
    }
    for grounding in ["<!--", "Injected\n---\n", "```text\nunclosed"] {
        let error = pipeline
            .apply_concept_result(&result("daily/a/2026-05-23.md", Some(grounding)), page)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, lk_pipeline::PipelineError::RejectedResult(message) if message.contains("section content"))
        );
        assert!(pipeline.render_concept_pages().await.unwrap().is_empty());
    }
    pipeline
        .apply_concept_result(
            &result(
                "daily/b/2026-05-23.md",
                Some("Grounding a generation step."),
            ),
            page,
        )
        .await
        .unwrap();

    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 1, "one concept, one page");
    assert!(
        pages[0].content.contains("Grounding a generation step."),
        "the grounding must survive the order it arrived in: {}",
        pages[0].content
    );
}

#[tokio::test]
async fn ambiguous_names_refuse_writes_without_touching_either_page() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    // `-` sorts before `3`, so `claude-35.md` is read first and holds the key.
    for slug in ["claude-35", "claude35"] {
        std::fs::write(
            concepts.join(format!("{slug}.md")),
            format!(
                "---\nid: {slug}\ntype: concept\ntitle: \"Claude 35\"\naliases: [\"Claude 35\"]\n\
                 created: 2026-06-06\nupdated: 2026-06-06\nsource_count: 1\n---\n\n\
                 ## Synthesis\n\nBody of {slug}.\n\n## Sources\n\n- x\n"
            ),
        )
        .unwrap();
    }

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Claude 35".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: None,
        }],
    };

    assert!(pipeline.apply_concept_result(&result, page).await.is_err());
    assert!(pipeline.render_concept_pages().await.unwrap().is_empty());
}

#[tokio::test]
async fn one_new_concept_declares_alternative_spellings_without_duplicate_owners() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    std::fs::create_dir_all(vault.join("wiki").join("concepts")).unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let reported = |name: &str| lk_queue::ReportedConcept {
        admission: lk_queue::ConceptAdmission::New,
        rss_evidence: Vec::new(),
        concept: ExtractedConcept {
            name: name.into(),
            category: None,
            aliases: vec!["VectorDB".into()],
        },
        synthesis: Some("Seeded on creation.".into()),
    };
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![reported("Vector DB")],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();
    assert!(
        !rewritten.contains("vectordb.md"),
        "one name spelled twice in one extraction must not mint a rival page: {rewritten}"
    );
    let pages = pipeline.render_concept_pages().await.unwrap();
    let paths: Vec<String> = pages.iter().map(|p| p.path.to_string()).collect();
    assert_eq!(pages.len(), 1, "one concept, one page: {paths:?}");
    assert!(paths[0].ends_with("vector-db.md"), "{paths:?}");
}

#[tokio::test]
async fn a_published_new_concept_is_explicitly_reused_by_a_later_spelling() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    std::fs::create_dir_all(vault.join("wiki").join("concepts")).unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = |task: &str, name: &str| lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: task.into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: name.into(),
                category: None,
                aliases: vec!["VectorDB".into()],
            },
            synthesis: Some("Seeded on creation.".into()),
        }],
    };

    pipeline
        .apply_concept_result(&result("ext-1", "Vector DB"), page)
        .await
        .unwrap();
    for rendered in pipeline.render_concept_pages().await.unwrap() {
        std::fs::write(vault.join(rendered.path.as_ref()), &rendered.content).unwrap();
    }
    let mut second_result = result("ext-2", "VectorDB");
    second_result.concepts[0].admission = reuse_concept(vault, "vector-db");
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    let second = pipeline
        .apply_concept_result(&second_result, page)
        .await
        .unwrap();

    assert!(
        second.contains("../../wiki/concepts/vector-db.md"),
        "the second spelling must resolve to the page this run already created: {second}"
    );
    let pages = pipeline.render_concept_pages().await.unwrap();
    let paths: Vec<String> = pages.iter().map(|p| p.path.to_string()).collect();
    assert_eq!(pages.len(), 1, "one concept, one page: {paths:?}");
    assert!(paths[0].ends_with("vector-db.md"), "{paths:?}");
}

/// A break BETWEEN DIGITS is the name, not typography: `3-5` is two numerals and `35` is
/// one. The router acts on identity — it folds an extraction into an established page —
/// so folding these together loses the second concept in a way nothing can report: only
/// one page ever exists, so the duplicate lint has no pair to compare, and the extraction's
/// synthesis is dropped because the established page already has one.
#[tokio::test]
async fn a_break_between_digits_does_not_fold_one_version_onto_another() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    std::fs::write(
        concepts.join("claude-35.md"),
        "---\nid: claude-35\ntype: concept\ntitle: \"Claude 35\"\naliases: [\"Claude 35\"]\n\
         created: 2026-06-06\nupdated: 2026-06-06\nsource_count: 1\n---\n\n\
         ## Synthesis\n\nAn unrelated internal codename.\n\n## Sources\n\n- x\n",
    )
    .unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Claude 3.5".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: Some("Anthropic's model release.".into()),
        }],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();
    assert!(
        rewritten.contains("../../wiki/concepts/claude-3-5.md"),
        "a version must get its own page, not be folded onto a different number: {rewritten}"
    );
    assert!(
        !rewritten.contains("claude-35.md"),
        "the unrelated page must not capture the citation: {rewritten}"
    );

    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 1);
    assert!(pages[0].path.to_string().ends_with("claude-3-5.md"));
    assert!(
        pages[0].content.contains("Anthropic's model release."),
        "the extraction's synthesis must reach its own page: {}",
        pages[0].content
    );
}

/// An LLM whose extraction differs per call, so one `Pipeline` can plan twice with
/// different concepts — which `MockLlmClient`'s fixed list cannot express.
struct ConceptsPerCall(std::sync::Mutex<std::collections::VecDeque<Vec<ExtractedConcept>>>);

impl ConceptsPerCall {
    fn with_concepts(batches: Vec<Vec<ExtractedConcept>>) -> Arc<dyn LlmClient> {
        Arc::new(Self(std::sync::Mutex::new(batches.into_iter().collect())))
    }

    fn build(batches: Vec<Vec<&str>>) -> Arc<dyn LlmClient> {
        Arc::new(Self(std::sync::Mutex::new(
            batches
                .into_iter()
                .map(|names| {
                    names
                        .into_iter()
                        .map(|name| ExtractedConcept {
                            name: name.into(),
                            category: None,
                            aliases: Vec::new(),
                        })
                        .collect()
                })
                .collect(),
        )))
    }
}

#[async_trait::async_trait]
impl LlmClient for ConceptsPerCall {
    async fn summarize(
        &self,
        _req: lk_queue::SummarizeRequest,
    ) -> Result<String, lk_queue::QueueError> {
        Ok("summary".into())
    }

    async fn extract_concepts(
        &self,
        _req: lk_queue::ExtractConceptsRequest,
    ) -> Result<Vec<ExtractedConcept>, lk_queue::QueueError> {
        Ok(self.0.lock().unwrap().pop_front().unwrap_or_default())
    }
}

/// `lore ingest` extracts concepts through the same `stage`/`commit` path `lore queue apply`
/// does, so it mints the same rival page when an extraction claims a name an established page
/// already answers to — and it has to carry the same record, or the one moment the rival was
/// knowable passes in silence on this path. The CLI's write loop reports what the page
/// carries; what this pins is that the page carries it.
#[tokio::test]
async fn a_plan_that_mints_a_rival_carries_the_refusal_on_the_page_it_wrote() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let source = config.sources.get("test-source").unwrap();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();

    let concepts_dir = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts_dir).unwrap();
    std::fs::write(
        concepts_dir.join("agent-capability.md"),
        "---\nid: agent-capability\ntype: concept\ntitle: Agent Capability\n---\n",
    )
    .unwrap();

    let llm = ConceptsPerCall::with_concepts(vec![vec![ExtractedConcept {
        name: "Tool Exposure".into(),
        category: None,
        aliases: vec!["Agent Capability".into()],
    }]]);
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));
    pipeline
        .plan(
            "test-source",
            source,
            vec![raw_item("first", "...", "MSG-1", ts)],
            &options,
        )
        .await
        .unwrap();

    let pages = pipeline.render_concept_pages().await.unwrap();
    let carrying: Vec<(String, Vec<String>)> = pages
        .iter()
        .filter(|page| !page.refused.is_empty())
        .map(|page| {
            (
                page.path.to_string(),
                page.refused.iter().map(|r| r.owner.clone()).collect(),
            )
        })
        .collect();
    assert_eq!(
        carrying,
        [(
            "wiki/concepts/tool-exposure.md".to_string(),
            vec!["agent-capability".to_string()]
        )],
        "the page this plan minted beside an established one carries the record of it"
    );
}

/// A document title is a sentence in the repositories a document source reads, and a path
/// component holds 255 bytes. Past that the page cannot be written at all, and the write loop
/// stops on it — one over-long title costing every document behind it in the batch.
#[tokio::test]
async fn a_document_titled_past_the_filename_limit_still_gets_a_page() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
    let source = config.sources.get("test-source").unwrap().clone();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();

    let title = "그림 안의 글자는 그림과 함께 확대된다 ".repeat(20);
    let llm = ConceptsPerCall::build(vec![vec![]]);
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));
    let result = pipeline
        .plan(
            "test-source",
            &source,
            vec![raw_item(&title, "body", "DOC-LONG", ts)],
            &options,
        )
        .await
        .expect("a long title is not a reason to refuse the document");

    let page = result
        .document_pages
        .first()
        .expect("the document is planned");
    let name = std::path::Path::new(page.path.as_ref())
        .file_name()
        .and_then(|n| n.to_str())
        .expect("the page has a filename");
    assert!(
        name.len() <= 255,
        "a {}-byte filename cannot be written on any filesystem this runs on: {name}",
        name.len()
    );
    std::fs::create_dir_all(vault.join("wiki").join("documents")).unwrap();
    std::fs::write(vault.join(page.path.as_ref()), &page.content)
        .expect("the address the pipeline chose is one the filesystem accepts");
}

/// A source plan that FAILS must leave nothing of its concepts behind.
/// `render_concept_pages` emits the run-level accumulator unconditionally, so a plan that
/// folded concepts one at a time would write pages for a daily page it never wrote —
/// orphans produced by a run that reported failure. Both plan paths read every concept
/// before folding any; this pins the daily one, `plan_documents` has its own.
#[tokio::test]
async fn a_failed_daily_plan_leaves_none_of_its_concepts_behind() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let source = config.sources.get("test-source").unwrap();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();

    // The first plan builds the alias index while every page still parses; corrupting a
    // page before that would fail the index build instead, never reaching `stage`.
    let llm = ConceptsPerCall::build(vec![vec!["Kept Concept"], vec!["New A", "New B", "Broken"]]);
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));
    pipeline
        .plan(
            "test-source",
            source,
            vec![raw_item("first", "...", "MSG-1", ts)],
            &options,
        )
        .await
        .unwrap();

    // Unparseable frontmatter: staging the concept addressed here fails, and it is the
    // LAST of the three, so two are already staged when it does.
    let concepts_dir = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts_dir).unwrap();
    std::fs::write(
        concepts_dir.join("broken.md"),
        "---\nid: broken\nno close\n",
    )
    .unwrap();

    let failed = pipeline
        .plan(
            "test-source",
            source,
            vec![raw_item("second", "...", "MSG-2", ts)],
            &options,
        )
        .await;
    assert!(
        failed.is_err(),
        "a concept whose page cannot be read fails the plan"
    );

    let slugs: Vec<String> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .iter()
        .map(|p| p.path.to_string())
        .collect();
    assert!(
        slugs
            .iter()
            .all(|s| !s.contains("new-a") && !s.contains("new-b")),
        "a failed plan must leave none of its concepts in the accumulator: {slugs:?}"
    );
    assert!(
        slugs.iter().any(|s| s.contains("kept-concept")),
        "the earlier successful plan's concept must survive: {slugs:?}"
    );
}

/// The same guarantee on the document path. `plan_documents` is a separate function with
/// its own concept loop, and it kept folding one at a time for a commit after the daily
/// loop stopped — a sibling that has to be pinned separately, not assumed.
#[tokio::test]
async fn a_failed_document_plan_leaves_none_of_its_concepts_behind() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
    let source = config.sources.get("test-source").unwrap().clone();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();

    let llm = ConceptsPerCall::build(vec![vec!["Kept Concept"], vec!["New A", "New B", "Broken"]]);
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));
    pipeline
        .plan(
            "test-source",
            &source,
            vec![raw_item("First Note", "body", "DOC-A", ts)],
            &options,
        )
        .await
        .unwrap();

    let concepts_dir = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts_dir).unwrap();
    std::fs::write(
        concepts_dir.join("broken.md"),
        "---\nid: broken\nno close\n",
    )
    .unwrap();

    let failed = pipeline
        .plan(
            "test-source",
            &source,
            vec![raw_item("Second Note", "body", "DOC-B", ts)],
            &options,
        )
        .await;
    assert!(
        failed.is_err(),
        "a concept whose page cannot be read fails the document plan"
    );

    let slugs: Vec<String> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .iter()
        .map(|p| p.path.to_string())
        .collect();
    assert!(
        slugs
            .iter()
            .all(|s| !s.contains("new-a") && !s.contains("new-b")),
        "a failed document plan must leave none of its concepts behind: {slugs:?}"
    );
    assert!(
        slugs.iter().any(|s| s.contains("kept-concept")),
        "the earlier successful plan's concept must survive: {slugs:?}"
    );
}

/// A break that is not between two numerals is typography, so an extraction that spells an
/// established name without them must land on that page rather than mint a second one at
/// its own spelling. The alias index and `graph lint` share `identity_key` precisely so
/// the page pair the lint calls a duplicate is the one the index refuses to create.
#[tokio::test]
async fn a_name_spelled_without_separators_lands_on_the_established_page() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    std::fs::write(
        concepts.join("vector-db.md"),
        "---\nid: vector-db\ntype: concept\ntitle: \"Vector DB\"\naliases: [\"Vector DB\", \"VectorDB\"]\n\
         created: 2026-06-06\nupdated: 2026-06-06\nsource_count: 3\n---\n\n\
         ## Synthesis\n\nEstablished body.\n\n## Sources\n\n- x\n",
    )
    .unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: reuse_concept(vault, "vector-db"),
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "VectorDB".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: Some("A later mention must not overwrite the established body.".into()),
        }],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();
    assert!(
        rewritten.contains("../../wiki/concepts/vector-db.md"),
        "citation must point at the established page: {rewritten}"
    );
    assert!(
        !rewritten.contains("vectordb.md"),
        "a separator-free spelling must not mint a second page: {rewritten}"
    );

    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 1);
    assert!(pages[0].path.to_string().ends_with("vector-db.md"));
    assert!(
        pages[0].content.contains("Established body."),
        "the established synthesis must survive: {}",
        pages[0].content
    );
}

/// A page owns its own address even when NONE of its names reproduces it — a long
/// descriptive title over a short slug is the common case, and such a page has no name
/// that slugifies to its own stem. A stale alias elsewhere must not be able to take that
/// address. Run in BOTH read orders: the concepts dir is walked in sorted path order, so
/// a guarantee that held only when the owner is read last would be an accident of naming.
#[tokio::test]
async fn a_stale_alias_cannot_capture_another_pages_address_in_either_read_order() {
    for claimant in ["aaa-stale-notes", "zzz-stale-notes"] {
        stale_alias_loses_to_the_address_owner(claimant).await;
    }
}

async fn stale_alias_loses_to_the_address_owner(claimant: &str) {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    // Claims the other page's address as an alias; sorts before or after it by name.
    std::fs::write(
        concepts.join(format!("{claimant}.md")),
        format!(
            "---\nid: {claimant}\ntype: concept\ntitle: \"Stale Notes\"\n\
             aliases: [\"Stale Notes\", \"access-ingress-2axis-model\"]\n\
             created: 2026-06-06\nupdated: 2026-06-06\nsource_count: 1\n---\n\n\
             ## Synthesis\n\nUnrelated.\n\n## Sources\n\n- x\n"
        ),
    )
    .unwrap();
    // No name here slugifies to the stem: the title yields `access-ingress-2-axis-...`.
    std::fs::write(
        concepts.join("access-ingress-2axis-model.md"),
        "---\nid: access-ingress-2axis-model\ntype: concept\n\
         title: \"Access x Ingress 2-Axis Deployment Model\"\n\
         aliases: [\"Access x Ingress 2-Axis Deployment Model\"]\n\
         created: 2026-06-06\nupdated: 2026-06-06\nsource_count: 4\n---\n\n\
         ## Synthesis\n\nEstablished body.\n\n## Sources\n\n- x\n",
    )
    .unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: reuse_concept(vault, "access-ingress-2axis-model"),
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Access x Ingress 2-Axis Deployment Model".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: Some("A later mention must not overwrite the established body.".into()),
        }],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();
    assert!(
        rewritten.contains("../../wiki/concepts/access-ingress-2axis-model.md"),
        "a name must resolve to the page that lives at it, not to a stale claimant \
         (claimant {claimant}): {rewritten}"
    );
    assert!(
        !rewritten.contains(&format!("{claimant}.md")),
        "the stale alias must not capture the address: {rewritten}"
    );

    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 1);
    assert!(
        pages[0]
            .path
            .to_string()
            .ends_with("access-ingress-2axis-model.md")
    );
    assert!(
        pages[0].content.contains("Established body."),
        "the established synthesis must survive: {}",
        pages[0].content
    );
}

/// A concept page's id is not always `slugify(title)` — a renamed or merged page keeps its
/// original id and records the other names as aliases, which is what keeps existing
/// citations resolving. An extraction naming an alias must land on that page, not mint a
/// second page beside it (which would split the concept's citations and strand its
/// synthesis on the old page).
#[tokio::test]
async fn an_extraction_naming_an_alias_lands_on_the_established_page() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);

    let concepts = vault.join("wiki").join("concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    std::fs::write(
        concepts.join("adversarial-design-review.md"),
        "---\nid: adversarial-design-review\ntype: concept\n\
         title: \"Adversarial Design Review (pre-build refutation)\"\n\
         aliases: [\"Adversarial Design Review (pre-build refutation)\", \"Pre-Build Design Refutation\"]\n\
         created: 2026-06-06\nupdated: 2026-06-06\nsource_count: 9\n---\n\n\
         ## Synthesis\n\nEstablished body.\n\n## Sources\n\n- x\n",
    )
    .unwrap();

    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: reuse_concept(vault, "adversarial-design-review"),
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                // An alias, not the title — its slugify differs from the page's id.
                name: "Pre-Build Design Refutation".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: Some("A later mention must not overwrite the established body.".into()),
        }],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();
    assert!(
        rewritten.contains("../../wiki/concepts/adversarial-design-review.md"),
        "citation must point at the established page: {rewritten}"
    );
    assert!(
        !rewritten.contains("pre-build-design-refutation.md"),
        "an alias must not mint a second page: {rewritten}"
    );

    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 1);
    let page = &pages[0];
    assert!(
        page.path
            .to_string()
            .ends_with("adversarial-design-review.md")
    );
    assert!(
        page.content.contains("Established body."),
        "the established synthesis must survive the merge: {}",
        page.content
    );
    assert!(
        !page.content.contains("must not overwrite"),
        "a single mention must not replace an established synthesis: {}",
        page.content
    );
}

/// A concept extraction is the one LLM section whose result creates durable pages OUTSIDE
/// the page it writes, and `backlinks-sync` derives every one of those pages' sources from
/// exactly these forward links. So an extraction that merely restated the section would
/// strip each page the previous extraction created of its evidence — permanently, since
/// nothing else records what it had cited. That is not hypothetical: it is how a live vault
/// reached 256 of 1598 concept pages citing nothing.
#[tokio::test]
async fn a_re_extraction_keeps_the_citations_the_one_before_it_created() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let source = config.sources.get("test-source").unwrap().clone();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();

    let llm = ConceptsPerCall::build(vec![vec!["First Concept"], vec!["Second Concept"]]);
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm));

    let first = pipeline
        .plan(
            "test-source",
            &source,
            vec![raw_item("first", "...", "MSG-1", ts)],
            &options,
        )
        .await
        .unwrap();
    let page = &first.daily_pages[0];
    assert!(page.content.contains("first-concept.md"));

    // The next run reads the page the last one wrote, so persist it the way the CLI does.
    let path = vault.join(page.path.to_string());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &page.content).unwrap();

    // A second item on the same date changes the extraction input, so the section is a
    // cache miss and runs again — the ordinary case for a feed that grows through the day.
    let second = pipeline
        .plan(
            "test-source",
            &source,
            vec![raw_item("second", "...", "MSG-2", ts)],
            &options,
        )
        .await
        .unwrap();
    let rendered = &second.daily_pages[0].content;
    assert!(
        rendered.contains("second-concept.md"),
        "the newest extraction must be cited: {rendered}"
    );
    assert!(
        rendered.contains("first-concept.md"),
        "the earlier extraction's concept page still exists — dropping its citation leaves \
         it asserting knowledge with no evidence: {rendered}"
    );
}

/// The same guarantee on the queue path, which is the one production runs: `plan` leaves the
/// section for the drain, and `queue apply` is what writes the links. Both must accumulate,
/// or the half that doesn't reintroduces the leak on its own.
#[tokio::test]
async fn applying_a_result_adds_to_a_pages_citations_rather_than_replacing_them() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(vault, ctx);

    let page = "---\nid: daily-1\ntype: daily\nllm_inputs:\n  concepts: \"h\"\n---\n\n## Related Concepts\n\n- [Cited Earlier](../../wiki/concepts/cited-earlier.md)\n\n## Key Events\n\n- a\n";
    let result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "ext-1".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/test-source/2026-05-23.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, 23),
        concepts: vec![lk_queue::ReportedConcept {
            admission: lk_queue::ConceptAdmission::New,
            rss_evidence: Vec::new(),
            concept: ExtractedConcept {
                name: "Reported Now".into(),
                category: None,
                aliases: Vec::new(),
            },
            synthesis: Some(
                "The current event introduces Reported Now alongside the earlier citation.".into(),
            ),
        }],
    };

    let rewritten = pipeline.apply_concept_result(&result, page).await.unwrap();
    assert!(
        rewritten.contains("[Cited Earlier](../../wiki/concepts/cited-earlier.md)"),
        "applying a result must not un-cite what the page already cites: {rewritten}"
    );
    assert!(
        rewritten.contains("[Reported Now](../../wiki/concepts/reported-now.md)"),
        "the reported concept must be cited: {rewritten}"
    );
    // Only the concept this result reported is folded into the run's drafts — a carried
    // citation names a page that already exists and must not be re-rendered from a name.
    let written: Vec<String> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .iter()
        .map(|p| p.path.to_string())
        .collect();
    assert!(
        written.iter().any(|p| p.contains("reported-now")),
        "the reported concept's page must be written: {written:?}"
    );
    assert!(
        !written.iter().any(|p| p.contains("cited-earlier")),
        "a carried citation must not resurrect a page from its link text: {written:?}"
    );
}

/// The document path has its own concept loop, and a fix applied to the daily one has
/// silently skipped it before. A document page is a citation source to the graph exactly
/// like a daily page, and the manual source re-renders it whenever the note is re-dropped
/// with an edit — so the same loss is live here and needs its own guard.
#[tokio::test]
async fn a_re_extracted_document_keeps_the_citations_the_one_before_it_created() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
    let source = config.sources.get("test-source").unwrap().clone();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let ts: jiff::Timestamp = "2026-05-23T10:00:00Z".parse().unwrap();
    let llm = ConceptsPerCall::build(vec![vec!["First Concept"], vec!["Second Concept"]]);

    let first = Pipeline::new(vault, build_ctx(&config, llm.clone()))
        .plan(
            "test-source",
            &source,
            vec![raw_item("A Note", "original body", "DOC-A", ts)],
            &options,
        )
        .await
        .unwrap();
    let page = &first.document_pages[0];
    assert!(
        page.content.contains("first-concept.md"),
        "the first extraction must be cited: {}",
        page.content
    );

    let path = vault.join(page.path.to_string());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &page.content).unwrap();

    // A separate run, as every `lore ingest` is: the same note re-dropped with edited
    // content, which is a new extraction input for a document that already has a page.
    let second = Pipeline::new(vault, build_ctx(&config, llm))
        .plan(
            "test-source",
            &source,
            vec![raw_item("A renamed Note", "edited body", "DOC-A", ts)],
            &options,
        )
        .await
        .unwrap();
    let rendered = &second.document_pages[0].content;
    assert_eq!(
        second.document_pages[0].path.to_string(),
        page.path.to_string(),
        "the edited note must re-render the same document page, not a disambiguated one"
    );
    assert!(
        rendered.contains("second-concept.md"),
        "the newest extraction must be cited: {rendered}"
    );
    assert!(
        rendered.contains("first-concept.md"),
        "the earlier extraction's concept page still exists — dropping its citation \
         leaves it asserting knowledge with no evidence: {rendered}"
    );
}

/// A relation can change through another document or the repository's configuration. The page
/// follows it, but its source revision and semantic inputs stay, or every concept and review
/// citing the document would be judged again. A page from before the observation had its own
/// field keeps that form until its document changes.
#[tokio::test]
async fn a_changed_observation_alone_leaves_what_a_document_page_states() {
    let relations = |target: &str| {
        serde_json::json!({
            "observation_revision": {"scheme": "s", "value": target},
            "relations": [{"relation": "references", "target": target}],
        })
    };
    let record = serde_json::json!({"id": "adr-slot", "status": "active"});
    let mut combined = record.clone();
    combined
        .as_object_mut()
        .unwrap()
        .extend(relations("before").as_object().unwrap().clone());
    for (stored, held) in [
        (
            serde_json::json!({"source_record": record, "source_observation": relations("before")}),
            &record,
        ),
        (serde_json::json!({"source_record": combined}), &combined),
    ] {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let mut config = base_config(vault);
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Nodex;
        let llm: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(vault.join("queue")));
        let mut pages = Vec::new();
        for (body, metadata) in [
            ("body", stored),
            (
                "body",
                serde_json::json!({"source_record": record, "source_observation": relations("before")}),
            ),
            (
                "body",
                serde_json::json!({"source_record": record, "source_observation": relations("after")}),
            ),
            (
                "edited",
                serde_json::json!({"source_record": record, "source_observation": relations("after")}),
            ),
        ] {
            let mut item = raw_item(
                "Slot bindings",
                body,
                "adr-slot",
                "2026-06-14T00:00:00Z".parse().unwrap(),
            );
            item.metadata = metadata;
            item.metadata["source_file"] = "/repo/docs/decisions/slot.md".into();
            let plan = Pipeline::new(vault, build_ctx(&config, llm.clone()))
                .plan(
                    "test-source",
                    &config.sources["test-source"],
                    vec![item],
                    &IngestOptions {
                        target_date: None,
                        today: far_future(),
                        dry_run: false,
                    },
                )
                .await
                .unwrap();
            let page = &plan.document_pages[0];
            lk_vault::VaultWriter::new(vault)
                .write_page(page.path.as_ref(), &page.content)
                .await
                .unwrap();
            pages.push(page.content.clone());
        }
        let parsed = pages
            .iter()
            .map(|page| lk_core::frontmatter::parse_page(page).unwrap())
            .collect::<Vec<_>>();
        let [first, _, observed, edited] = &parsed[..] else {
            unreachable!()
        };
        assert_eq!(
            pages[0], pages[1],
            "an unchanged observation rewrites nothing"
        );
        assert_eq!(
            lk_core::concept::source_revision(observed),
            lk_core::concept::source_revision(first)
        );
        assert_eq!(
            observed.frontmatter.get("llm_inputs"),
            first.frontmatter.get("llm_inputs")
        );
        assert_eq!(observed.frontmatter.get("source_record"), Some(held));
        for page in [observed, edited] {
            assert_eq!(
                page.frontmatter.get("source_observation"),
                Some(&relations("after"))
            );
        }
        assert_eq!(edited.frontmatter.get("source_record"), Some(&record));
    }
}

/// The day a run collected such a document is part of its extraction's input, so taking it anew
/// would extract every one of them again each day.
#[tokio::test]
async fn an_unchanged_document_that_states_no_date_keeps_the_one_its_page_carries() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    let source = config.sources.get_mut("test-source").unwrap();
    source.source_type = SourceType::Nodex;
    source.concept_policy = lk_core::config::ConceptPolicy::SupportedNew;
    let llm: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(vault.join("queue")));
    let mut pages = Vec::new();
    for (day, body) in [("14", "body"), ("15", "body"), ("16", "edited")] {
        let mut item = raw_item(
            "Slot bindings",
            body,
            "learning-slot",
            format!("2026-06-{day}T00:00:00Z").parse().unwrap(),
        );
        item.metadata = serde_json::json!({
            "source_record": {"id": "learning-slot", "timestamp_basis": "observed"},
            "source_file": "/repo/docs/learnings/slot.md",
        });
        let plan = Pipeline::new(vault, build_ctx(&config, llm.clone()))
            .plan(
                "test-source",
                &config.sources["test-source"],
                vec![item],
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        let page = &plan.document_pages[0];
        lk_vault::VaultWriter::new(vault)
            .write_page(page.path.as_ref(), &page.content)
            .await
            .unwrap();
        pages.push(page.content.clone());
    }
    assert!(pages[0].contains("  concepts: "), "{}", pages[0]);
    assert_eq!(pages[0], pages[1]);
    assert!(pages[0].contains("updated: 2026-06-14"), "{}", pages[0]);
    assert!(pages[2].contains("updated: 2026-06-16"), "{}", pages[2]);
}

/// A document source RE-OBSERVES: a repository document edited later is the same document, so
/// the same page. Two things made that fail. A document's cross-run identity is read from
/// `source_file`/`source_url`, and a nodex source without `base_url` set neither — so every run
/// found a page it could not prove was its own and disambiguated around it, minting the whole
/// corpus again daily (measured: three runs, three pages per document). And the render wrote
/// `created` from the observation's own date, so an edited document left the brief of the day
/// it was learned and reappeared on the edit day as newly learned.
#[tokio::test]
async fn a_re_observed_document_keeps_its_page_and_its_created_date() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Nodex;
    let sc = config.sources.get("test-source").unwrap().clone();

    let mut first = raw_item(
        "Slot bindings",
        "body",
        "adr-slot",
        "2026-06-14T00:00:00Z".parse().unwrap(),
    );
    first.url = None;
    first.metadata = serde_json::json!({ "source_file": "/repo/docs/decisions/slot.md", "source_record": {"id": "adr-slot", "status": "active", "revision": "first"} });
    let mut second = raw_item(
        "Renamed slot bindings",
        "edited",
        "adr-slot",
        "2026-06-20T00:00:00Z".parse().unwrap(),
    );
    second.url = None;
    second.metadata = first.metadata.clone();

    let mut archived = second.clone();
    archived.timestamp = "2026-06-21T00:00:00Z".parse().unwrap();
    archived.metadata["source_record"]["status"] = "archived".into();
    archived.metadata["source_record"]["revision"] = "archived-revision".into();
    let mut hashes = Vec::new();

    let queue_dir = vault.join(".lorekeeper").join("queue");
    let llm: Arc<dyn LlmClient> = Arc::new(lk_queue::QueueLlmClient::new(queue_dir));
    let opts = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };

    for item in [first, second, archived] {
        // A fresh pipeline per run: each `lore ingest` is its own process, and the slug claims
        // one holds are for the sources of that run alone.
        let mut pipeline = Pipeline::new(vault, build_ctx(&config, llm.clone()));
        let r = pipeline
            .plan("test-source", &sc, vec![item], &opts)
            .await
            .unwrap();
        assert_eq!(r.document_pages.len(), 1);
        let parsed = lk_core::frontmatter::parse_page(&r.document_pages[0].content).unwrap();
        hashes.push(parsed.frontmatter.get("llm_inputs").unwrap()["summary"].clone());
        let writer = lk_vault::VaultWriter::new(vault);
        for out in &r.document_pages {
            writer
                .write_page(out.path.as_ref(), &out.content)
                .await
                .unwrap();
        }
    }

    assert_ne!(
        hashes[1], hashes[2],
        "a state-only change must invalidate semantic inputs"
    );
    let pages: Vec<_> = std::fs::read_dir(vault.join("wiki").join("documents"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        pages,
        ["slot-bindings.md"],
        "a re-observed document is the same page"
    );

    let page = std::fs::read_to_string(vault.join("wiki/documents/slot-bindings.md")).unwrap();
    assert!(
        page.contains("created: 2026-06-14"),
        "created is when the vault first held it"
    );
    assert!(
        page.contains("updated: 2026-06-21"),
        "updated is what moves"
    );
    let parsed = lk_core::frontmatter::parse_page(&page).unwrap();
    assert_eq!(
        parsed.frontmatter.get("source_record").unwrap()["status"],
        "archived"
    );
    assert_eq!(
        parsed.frontmatter.get("title").unwrap(),
        "Renamed slot bindings"
    );
}

#[tokio::test]
async fn document_identity_ambiguity_refuses_to_choose_a_page() {
    for identity_field in ["source_file", "source_url"] {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let mut config = base_config(vault);
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        let source = config.sources.get("test-source").unwrap().clone();
        let mut item = raw_item(
            "A third title",
            "changed body",
            "DOC-A",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        let identity = "https://example.com/document";
        item.metadata = if identity_field == "source_file" {
            serde_json::json!({"source_file": identity})
        } else {
            serde_json::json!({})
        };
        item.url = Some(identity.into());
        let docs = vault.join("wiki/documents");
        std::fs::create_dir_all(&docs).unwrap();
        for name in ["first", "second"] {
            std::fs::write(
                docs.join(format!("{name}.md")),
                format!("---\ntitle: {name}\n{identity_field}: {identity}\n---\nOriginal {name}\n"),
            )
            .unwrap();
        }
        let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
        let result = pipeline
            .plan(
                "test-source",
                &source,
                vec![item],
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await;
        assert!(
            matches!(result, Err(lk_pipeline::PipelineError::Render(message)) if message.contains("claimed by multiple pages") && message.contains("first") && message.contains("second"))
        );
        assert_eq!(std::fs::read_dir(docs).unwrap().count(), 2);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn manual_inbox_alias_reuses_the_existing_nested_document_after_retirement() {
    for archived in [false, true] {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let inbox = vault.join("inbox");
        let alias = vault.join("inbox-alias");
        std::fs::create_dir(&inbox).unwrap();
        std::os::unix::fs::symlink(&inbox, &alias).unwrap();
        let entry = inbox.join("report.md");
        std::fs::write(&entry, "observed report").unwrap();
        let old_location = alias.join("report.md");
        let existing = vault.join("wiki/documents/nested/kept.md");
        std::fs::create_dir_all(existing.parent().unwrap()).unwrap();
        std::fs::write(
            &existing,
            format!(
                "---\ntype: document\ntitle: Original report\ncreated: 2026-05-20\nsource_file: {}\n---\nOriginal content\n",
                serde_json::to_string(old_location.to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();
        // Retirement removes the leaf, not the inbox that verifies its prior location.
        if archived {
            std::fs::remove_file(&entry).unwrap();
        }
        let mut config = base_config(vault);
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        let source = config.sources.get("test-source").unwrap().clone();
        let mut item = raw_item(
            "Renamed report",
            "observed report",
            "manual:report.md:revision",
            "2026-05-24T12:00:00Z".parse().unwrap(),
        );
        item.url = None;
        item.metadata = serde_json::json!({"source_file": entry});
        let result = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)))
            .plan(
                "test-source",
                &source,
                vec![item],
                &IngestOptions {
                    target_date: Some(jiff::civil::date(2026, 5, 24)),
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            result.events.len(),
            1,
            "the observation must pass the date window"
        );
        assert_eq!(result.document_pages.len(), 1);
        let page = &result.document_pages[0];
        assert_eq!(page.path.as_ref(), "wiki/documents/nested/kept.md");
        let parsed = lk_core::frontmatter::parse_page(&page.content).unwrap();
        assert_eq!(parsed.frontmatter.get("created").unwrap(), "2026-05-20");
        assert_eq!(parsed.frontmatter.get("title").unwrap(), "Renamed report");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn manual_inbox_alias_duplicate_owners_refuse_to_choose_a_document() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let inbox = vault.join("inbox");
    let alias = vault.join("inbox-alias");
    std::fs::create_dir(&inbox).unwrap();
    std::os::unix::fs::symlink(&inbox, &alias).unwrap();
    std::fs::write(inbox.join("report.md"), "report").unwrap();
    let docs = vault.join("wiki/documents");
    std::fs::create_dir_all(&docs).unwrap();
    for (name, root) in [("first", &inbox), ("second", &alias)] {
        std::fs::write(
            docs.join(format!("{name}.md")),
            format!(
                "---\ntitle: {name}\nsource_file: {}\n---\nOriginal\n",
                serde_json::to_string(root.join("report.md").to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();
    }
    let mut config = base_config(vault);
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
    let source = config.sources.get("test-source").unwrap().clone();
    let mut item = raw_item(
        "Report",
        "report",
        "report",
        "2026-05-24T12:00:00Z".parse().unwrap(),
    );
    item.url = None;
    item.metadata = serde_json::json!({"source_file": inbox.join("report.md")});
    let result = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)))
        .plan(
            "test-source",
            &source,
            vec![item],
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await;
    assert!(
        matches!(result, Err(lk_pipeline::PipelineError::Render(message)) if message.contains("claimed by multiple pages") && message.contains("first") && message.contains("second"))
    );
    assert_eq!(std::fs::read_dir(docs).unwrap().count(), 2);
}

#[tokio::test]
async fn symbol_distinct_names_keep_separate_pages_and_resolve_after_reload() {
    let dir = TempDir::new().unwrap();
    let config = base_config(dir.path());
    let ctx = build_ctx(&config, Arc::new(NoopLlmClient));
    let mut pipeline = Pipeline::new(dir.path(), ctx.clone());
    let page = "---\ntype: daily\nllm_inputs:\n  concepts: h\n---\n## Related Concepts\n";
    let long_name = "지식".repeat(100);
    let mut result = lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: "languages".into(),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: "daily/source/2026-10-16.md".into(),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 10, 16),
        concepts: ["C++", "C#", "C", "CO", "Co", "x²", "x2", long_name.as_str()]
            .into_iter()
            .map(|name| lk_queue::ReportedConcept {
                admission: lk_queue::ConceptAdmission::New,
                rss_evidence: Vec::new(),
                concept: ExtractedConcept {
                    name: name.into(),
                    category: None,
                    aliases: vec![],
                },
                synthesis: Some(format!("Knowledge about {name}.")),
            })
            .collect(),
    };
    let linked = pipeline.apply_concept_result(&result, page).await.unwrap();
    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 8);
    let paths: std::collections::BTreeSet<_> = pages.iter().map(|p| p.path.to_string()).collect();
    assert_eq!(paths.len(), 8);
    for p in &pages {
        assert!(
            std::path::Path::new(p.path.as_ref())
                .file_name()
                .unwrap()
                .len()
                <= 255
        );
        let path = dir.path().join(p.path.as_ref());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &p.content).unwrap();
    }
    for reported in &mut result.concepts {
        let published = pages
            .iter()
            .find(|published| {
                lk_core::frontmatter::parse_page(&published.content)
                    .unwrap()
                    .frontmatter
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    == Some(reported.concept.name.as_str())
            })
            .unwrap();
        reported.admission = lk_queue::ConceptAdmission::Reuse {
            owner: lk_queue::ConceptOwner {
                path: published.path.to_string(),
                revision: lk_core::concept::file_revision(&published.content),
            },
        };
    }
    let mut reloaded = Pipeline::new(dir.path(), ctx);
    let after = reloaded.apply_concept_result(&result, page).await.unwrap();
    assert_eq!(after, linked);
}

#[tokio::test]
async fn repeated_document_origins_refuse_forks_without_reserving_failed_plans() {
    for source_file in [false, true] {
        let dir = TempDir::new().unwrap();
        let mut config = base_config(dir.path());
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
        let source = config.sources.get("test-source").unwrap();
        let queue_dir = dir.path().join(".lorekeeper/queue");
        let llm = Arc::new(lk_queue::QueueLlmClient::new(queue_dir.clone()));
        let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, llm.clone()));
        let options = IngestOptions {
            target_date: None,
            today: far_future(),
            dry_run: false,
        };
        let mut first = raw_item(
            "First title",
            "First revision",
            "A",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        if source_file {
            first.metadata = serde_json::json!({"source_file": "/repo/shared.md"});
        }
        let mut second = first.clone();
        second.external_id = Some("B".into());
        second.title = "Changed title".into();
        second.body = "Second revision".into();
        let error = pipeline
            .plan(
                "test-source",
                source,
                vec![first.clone(), second.clone()],
                &options,
            )
            .await
            .err()
            .expect("ambiguous input must fail");
        assert!(
            error.to_string().contains("repeated document source"),
            "{error}"
        );
        llm.flush().await.unwrap();
        assert!(!queue_dir.exists() || std::fs::read_dir(&queue_dir).unwrap().next().is_none());
        let result = pipeline
            .plan(
                "test-source",
                source,
                vec![first.clone(), first.clone()],
                &options,
            )
            .await
            .unwrap();
        assert_eq!(result.document_pages.len(), 1);
        let error = pipeline
            .plan("other-source", source, vec![second], &options)
            .await
            .err()
            .expect("ambiguous input must fail");
        assert!(error.to_string().contains("already planned"), "{error}");
        let mut distinct = first;
        distinct.url = Some("https://example.com/distinct".into());
        if source_file {
            distinct.metadata["source_file"] = "/repo/distinct.md".into();
        }
        let other = pipeline
            .plan("other-source", source, vec![distinct], &options)
            .await
            .unwrap();
        assert_ne!(other.document_pages[0].path, result.document_pages[0].path);
    }
}

#[tokio::test]
async fn conflicting_document_event_versions_are_not_silently_deduplicated() {
    let dir = TempDir::new().unwrap();
    let mut config = base_config(dir.path());
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Manual;
    let source = config.sources.get("test-source").unwrap();
    let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let first = raw_item(
        "Same document",
        "First revision",
        "A",
        "2026-05-23T10:00:00Z".parse().unwrap(),
    );
    let mut second = first.clone();
    second.body = "Conflicting revision".into();
    let error = pipeline
        .plan(
            "test-source",
            source,
            vec![first, second],
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: false,
            },
        )
        .await
        .err()
        .expect("ambiguous input must fail");
    assert!(
        error.to_string().contains("conflicting document event"),
        "{error}"
    );
}

#[tokio::test]
async fn repository_identity_survives_relocation_and_preserves_distinct_namespaces() {
    let dir = TempDir::new().unwrap();
    let mut config = base_config(dir.path());
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Nodex;
    let source = config.sources["test-source"].clone();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let mut item = raw_item(
        "Same title",
        "original",
        "id",
        "2026-06-14T00:00:00Z".parse().unwrap(),
    );
    item.url = None;
    item.metadata = serde_json::json!({
        "source_file": "/old/checkout/docs/item.md",
        "source_identity": {"repository": "org/repo", "document": "id"},
        "source_record": {"id": "id", "status": "active", "revision": "one"}
    });
    let mut paths = Vec::new();
    for step in 0..3 {
        if step == 1 {
            item.title = "Renamed title".into();
            item.body = "same-date changed body".into();
            item.metadata["source_file"] = "/new/checkout/moved.md".into();
            item.metadata["source_record"]["revision"] = "two".into();
        }
        if step == 2 {
            item.metadata["source_identity"]["repository"] = "org/another-repo".into();
        }
        let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
        let result = pipeline
            .plan("test-source", &source, vec![item.clone()], &options)
            .await
            .unwrap();
        let page = &result.document_pages[0];
        paths.push(page.path.to_string());
        lk_vault::VaultWriter::new(dir.path())
            .write_page(page.path.as_ref(), &page.content)
            .await
            .unwrap();
    }
    assert_eq!(paths[0], paths[1]);
    assert_ne!(paths[1], paths[2]);
    let text = std::fs::read_to_string(dir.path().join(&paths[0])).unwrap();
    assert!(text.contains("same-date changed body"));
    assert!(text.contains("/new/checkout/moved.md"));
}

#[tokio::test]
async fn repository_identity_adopts_only_exact_unambiguous_legacy_provenance() {
    for (legacy_id, duplicate, should_adopt) in [
        ("id", false, true),
        ("another-id", false, false),
        ("id", true, false),
    ] {
        let dir = TempDir::new().unwrap();
        let mut config = base_config(dir.path());
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::Nodex;
        let source = config.sources["test-source"].clone();
        let writer = lk_vault::VaultWriter::new(dir.path());
        let legacy = format!(
            "---\ntitle: Old title\nsource_file: /repo/item.md\nsource_record: {{id: {legacy_id}}}\n---\nold body\n"
        );
        writer
            .write_page(std::path::Path::new("wiki/documents/old-title.md"), &legacy)
            .await
            .unwrap();
        if duplicate {
            writer
                .write_page(std::path::Path::new("wiki/documents/duplicate.md"), &legacy)
                .await
                .unwrap();
        }
        let mut item = raw_item(
            "New title",
            "new body",
            "id",
            "2026-06-14T00:00:00Z".parse().unwrap(),
        );
        item.url = None;
        item.metadata = serde_json::json!({"source_file":"/repo/item.md", "source_identity":{"repository":"org/repo","document":"id"},"source_record":{"id":"id"}});
        let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
        let result = pipeline
            .plan(
                "test-source",
                &source,
                vec![item],
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await;
        if duplicate {
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("ambiguous legacy")
            );
        } else {
            assert_eq!(
                result.unwrap().document_pages[0].path.to_string() == "wiki/documents/old-title.md",
                should_adopt
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("wiki/documents/old-title.md")).unwrap(),
            legacy
        );
    }
}

#[tokio::test]
async fn location_only_imports_work_but_cannot_be_silently_adopted() {
    let dir = TempDir::new().unwrap();
    let mut config = base_config(dir.path());
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Nodex;
    let source = config.sources["test-source"].clone();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let mut item = raw_item(
        "Legacy",
        "body",
        "id",
        "2026-06-14T00:00:00Z".parse().unwrap(),
    );
    item.url = None;
    item.metadata = serde_json::json!({"source_file":"/repo/item.md","source_identity":null});
    let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let result = pipeline
        .plan("test-source", &source, vec![item.clone()], &options)
        .await
        .unwrap();
    let page = &result.document_pages[0];
    lk_vault::VaultWriter::new(dir.path())
        .write_page(page.path.as_ref(), &page.content)
        .await
        .unwrap();
    item.metadata["source_identity"] = serde_json::json!({"repository":"org/repo","document":"id"});
    let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let error = pipeline
        .plan("test-source", &source, vec![item], &options)
        .await
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("migration requires verified source identity")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(page.path.as_ref())).unwrap(),
        page.content
    );
}

#[tokio::test]
async fn symbol_only_document_titles_keep_stable_addresses_and_current_content() {
    for (established, structured) in [(false, true), (true, true), (true, false)] {
        let dir = TempDir::new().unwrap();
        let mut config = base_config(dir.path());
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::GoogleDrive;
        let source = &config.sources["test-source"];
        let identity = serde_json::json!({
            "provider": "google-drive", "namespace": "files", "document": "drive-document"
        });
        let owner = "wiki/documents/nested/policy.md";
        let identity_field = if structured {
            format!("source_identity: {identity}")
        } else {
            "source_url: https://example.com/drive-document".into()
        };
        let original = format!(
            "---\ntype: document\ntitle: Policy\ncreated: 2026-05-01\n{identity_field}\nsource_record: {{version: 1}}\n---\nOriginal body\n"
        );
        let writer = lk_vault::VaultWriter::new(dir.path());
        if established {
            writer
                .write_page(std::path::Path::new(owner), &original)
                .await
                .unwrap();
        }
        let options = IngestOptions {
            target_date: None,
            today: far_future(),
            dry_run: false,
        };
        let mut item = raw_item(
            "✅",
            "Current body",
            "drive-document",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        item.metadata = serde_json::json!({"source_record": {"version": 2}});
        if structured {
            item.metadata["source_identity"] = identity;
        }
        let result = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
            .plan("test-source", source, vec![item.clone()], &options)
            .await
            .unwrap();
        assert_eq!(result.document_pages.len(), 1, "established={established}");
        let page = &result.document_pages[0];
        if established {
            assert_eq!(page.path.to_string(), owner);
            assert_eq!(page.expected_original, Some(Some(original.clone())));
        } else {
            assert!(
                page.path
                    .to_string()
                    .starts_with("wiki/documents/document-")
            );
            assert_eq!(page.expected_original, Some(None));
        }
        let parsed = lk_core::frontmatter::parse_page(&page.content).unwrap();
        assert_eq!(parsed.frontmatter.get("title").unwrap(), "✅");
        assert_eq!(
            parsed.frontmatter.get("source_record").unwrap()["version"],
            2
        );
        assert!(parsed.body.contains("Current body"));
        writer
            .write_page(page.path.as_ref(), &page.content)
            .await
            .unwrap();

        item.title = "---".into();
        item.body = "Revised body".into();
        item.timestamp = "2026-05-24T10:00:00Z".parse().unwrap();
        item.metadata["source_record"]["version"] = 3.into();
        let repeated = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
            .plan("test-source", source, vec![item], &options)
            .await
            .unwrap();
        assert_eq!(repeated.document_pages.len(), 1);
        let repeated = &repeated.document_pages[0];
        assert_eq!(repeated.path, page.path);
        assert_eq!(repeated.expected_original, Some(Some(page.content.clone())));
        let parsed = lk_core::frontmatter::parse_page(&repeated.content).unwrap();
        assert_eq!(parsed.frontmatter.get("title").unwrap(), "---");
        assert_eq!(
            parsed.frontmatter.get("source_record").unwrap()["version"],
            3
        );
        assert!(parsed.body.contains("Revised body"));
    }
}

#[tokio::test]
async fn symbol_only_document_titles_preserve_namespace_identity_and_collision_guards() {
    let dir = TempDir::new().unwrap();
    let config = base_config(dir.path());
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let identities = [
        serde_json::json!({"provider":"google-drive", "namespace":"files", "document":"shared-id"}),
        serde_json::json!({"repository":"org/one", "document":"shared-id"}),
        serde_json::json!({"repository":"org/two", "document":"shared-id"}),
    ];
    let mut pipeline = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let writer = lk_vault::VaultWriter::new(dir.path());
    let mut pages = Vec::new();
    let mut inputs = Vec::new();
    for identity in identities {
        let mut source = config.sources["test-source"].clone();
        source.source_type = if identity.get("provider").is_some() {
            SourceType::GoogleDrive
        } else {
            SourceType::Nodex
        };
        let mut item = raw_item(
            "✅",
            "Current body",
            "shared-id",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        item.metadata = serde_json::json!({"source_identity": identity});
        let result = pipeline
            .plan("test-source", &source, vec![item.clone()], &options)
            .await
            .unwrap();
        assert_eq!(result.document_pages.len(), 1);
        let page = result.document_pages.into_iter().next().unwrap();
        writer
            .write_page(page.path.as_ref(), &page.content)
            .await
            .unwrap();
        let error = pipeline
            .plan("other-source", &source, vec![item.clone()], &options)
            .await
            .err()
            .expect("the same structured identity cannot publish twice in one run");
        assert!(error.to_string().contains("already planned"), "{error}");
        pages.push(page);
        inputs.push((source, item));
    }
    assert_eq!(
        pages
            .iter()
            .map(|page| page.path.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );

    let mut reloaded = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    for ((source, item), page) in inputs.iter().zip(&pages).rev() {
        let mut item = item.clone();
        item.title = "---".into();
        let result = reloaded
            .plan("test-source", source, vec![item], &options)
            .await
            .unwrap();
        assert_eq!(result.document_pages[0].path, page.path);
    }

    let fresh = TempDir::new().unwrap();
    let fresh_config = base_config(fresh.path());
    let mut fresh_pipeline = Pipeline::new(
        fresh.path(),
        build_ctx(&fresh_config, Arc::new(NoopLlmClient)),
    );
    for ((source, item), page) in inputs.iter().zip(&pages).rev() {
        let mut item = item.clone();
        item.title = "---".into();
        item.body = "Different content".into();
        item.timestamp = "2026-05-24T10:00:00Z".parse().unwrap();
        let result = fresh_pipeline
            .plan("different-source", source, vec![item], &options)
            .await
            .unwrap();
        assert_eq!(result.document_pages[0].path, page.path);
    }

    let collision = TempDir::new().unwrap();
    let collision_config = base_config(collision.path());
    let occupied = "---\ntype: document\ntitle: Unrelated\n---\nKeep this authored page\n";
    lk_vault::VaultWriter::new(collision.path())
        .write_page(pages[0].path.as_ref(), occupied)
        .await
        .unwrap();
    let (source, item) = &inputs[0];
    let result = Pipeline::new(
        collision.path(),
        build_ctx(&collision_config, Arc::new(NoopLlmClient)),
    )
    .plan("test-source", source, vec![item.clone()], &options)
    .await
    .unwrap();
    assert_eq!(result.document_pages.len(), 1);
    assert_ne!(result.document_pages[0].path, pages[0].path);
    assert_eq!(
        std::fs::read_to_string(collision.path().join(pages[0].path.as_ref())).unwrap(),
        occupied
    );
}

#[tokio::test]
async fn symbol_only_document_titles_refuse_ambiguous_or_unaddressable_inputs() {
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    for identity in [
        None,
        Some(serde_json::json!({
            "provider":"google-drive", "namespace":"files", "document":"shared-id"
        })),
    ] {
        let dir = TempDir::new().unwrap();
        let mut config = base_config(dir.path());
        config.sources.get_mut("test-source").unwrap().source_type = SourceType::GoogleDrive;
        let source = &config.sources["test-source"];
        let mut item = raw_item(
            "✅",
            "Current body",
            "shared-id",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        let expected = if let Some(identity) = identity {
            item.metadata = serde_json::json!({"source_identity": identity});
            let original = format!(
                "---\ntype: document\ntitle: Policy\nsource_identity: {identity}\n---\nOriginal body\n"
            );
            for path in ["wiki/documents/first.md", "wiki/documents/nested/second.md"] {
                lk_vault::VaultWriter::new(dir.path())
                    .write_page(std::path::Path::new(path), &original)
                    .await
                    .unwrap();
            }
            "claimed by multiple pages"
        } else {
            "no usable address"
        };
        let error = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
            .plan("test-source", source, vec![item.clone()], &options)
            .await
            .err()
            .expect("unaddressable or ambiguous documents must fail instead of disappearing");
        assert!(error.to_string().contains(expected), "{error}");
        if item.metadata.is_null() {
            item.url = None;
            let error = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
                .plan("test-source", source, vec![item.clone()], &options)
                .await
                .err()
                .expect("an external ID alone cannot supply structured document ownership");
            assert!(error.to_string().contains(expected), "{error}");
            item.metadata = serde_json::json!({"source_file":"/repo/source.md"});
            let result = Pipeline::new(dir.path(), build_ctx(&config, Arc::new(NoopLlmClient)))
                .plan("test-source", source, vec![item], &options)
                .await
                .unwrap();
            assert_eq!(
                result.document_pages[0].path.to_string(),
                "wiki/documents/repo-source-md.md"
            );
        }
    }
}

#[tokio::test]
async fn nested_document_ownership_is_reused_and_duplicates_across_levels_are_refused() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let mut config = base_config(vault);
    config.sources.get_mut("test-source").unwrap().source_type = SourceType::Nodex;
    let source = config.sources.get("test-source").unwrap().clone();
    let identity = serde_json::json!({"repository":"org/repo", "document":"doc"});
    let mut item = raw_item(
        "Renamed document",
        "Current body",
        "doc",
        "2026-05-23T10:00:00Z".parse().unwrap(),
    );
    item.url = None;
    item.metadata = serde_json::json!({"source_identity":identity});
    let nested = vault.join("wiki/documents/sub/original.md");
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    let original = format!(
        "---\ntype: document\ntitle: Original\ncreated: 2026-05-01\nsource_identity: {identity}\n---\nOriginal body\n"
    );
    std::fs::write(&nested, &original).unwrap();
    let options = IngestOptions {
        target_date: None,
        today: far_future(),
        dry_run: false,
    };
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    let result = pipeline
        .plan("test-source", &source, vec![item.clone()], &options)
        .await
        .unwrap();
    assert_eq!(result.document_pages.len(), 1);
    assert_eq!(
        result.document_pages[0].path.to_string(),
        "wiki/documents/sub/original.md"
    );
    assert!(
        result.document_pages[0]
            .content
            .contains("created: 2026-05-01")
    );
    assert!(!vault.join("wiki/documents/renamed-document.md").exists());

    std::fs::write(vault.join("wiki/documents/duplicate.md"), &original).unwrap();
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    let result = pipeline
        .plan("test-source", &source, vec![item], &options)
        .await;
    assert!(
        matches!(result, Err(lk_pipeline::PipelineError::Render(message)) if message.contains("claimed by multiple pages") && message.contains("sub/original") && message.contains("duplicate"))
    );
    assert_eq!(std::fs::read_to_string(nested).unwrap(), original);
}

#[tokio::test]
async fn extraction_publication_preserves_concepts_edited_after_staging() {
    for preexisting in [false, true] {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let config = base_config(vault);
        let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
        let concept_path = vault.join("wiki/concepts/guarded.md");
        std::fs::create_dir_all(concept_path.parent().unwrap()).unwrap();
        // BOM and CRLF prove the guard carries actual input bytes, not a reserialization.
        let original = "\u{feff}---\r\ntype: concept\r\ntitle: Guarded\r\n---\r\n## Synthesis\r\nOriginal authored prose\r\n";
        if preexisting {
            std::fs::write(&concept_path, original).unwrap();
        }
        let origin = "---\ntype: daily\nllm_inputs:\n  concepts: h\n---\n## Related Concepts\n\n";
        let origin_path = vault.join("daily/test-source/2026-05-23.md");
        std::fs::create_dir_all(origin_path.parent().unwrap()).unwrap();
        std::fs::write(&origin_path, origin).unwrap();
        let result = lk_queue::TaskResult {
            selection: None,
            context_revision: String::new(),
            discovery: Vec::new(),
            concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
            target_revision: lk_core::concept::file_revision(origin),
            task_id: "guarded-extraction".into(),
            cache_hash: "h".into(),
            target: lk_queue::TaskTarget {
                vault_path: "daily/test-source/2026-05-23.md".into(),
                kind: lk_queue::TargetKind::DailyConcepts,
                anchor: "## Related Concepts".into(),
            },
            date: jiff::civil::date(2026, 5, 23),
            concepts: vec![lk_queue::ReportedConcept {
                admission: if preexisting {
                    reuse_concept(vault, "guarded")
                } else {
                    lk_queue::ConceptAdmission::New
                },
                rss_evidence: Vec::new(),
                concept: ExtractedConcept {
                    name: "Guarded".into(),
                    category: None,
                    aliases: vec![],
                },
                synthesis: Some("Guarded is grounded in the current source event.".into()),
            }],
        };
        let rewritten = pipeline
            .apply_concept_result(&result, origin)
            .await
            .unwrap();
        // Simulate an editor changing or creating the concept after extraction reads it,
        // before the publication plan is assembled (the old fresh-read guard missed this).
        let edited = "---\ntype: concept\ntitle: Guarded\n---\nUser's newer prose\n";
        std::fs::write(&concept_path, edited).unwrap();
        let pages = pipeline.render_concept_pages().await.unwrap();
        let session = lk_vault::MutationSession::acquire(vault).unwrap();
        let mut plan = lk_vault::MutationPlan::default();
        for page in &pages {
            page.plan_publication(&mut plan, vault).unwrap();
        }
        plan.edit(result.target.vault_path, origin.into(), rewritten);
        assert!(session.apply(plan).is_err());
        assert_eq!(std::fs::read_to_string(&concept_path).unwrap(), edited);
        assert_eq!(std::fs::read_to_string(&origin_path).unwrap(), origin);
        assert!(!vault.join(".lorekeeper/mutation/pending.json").exists());
    }
}

#[tokio::test]
async fn materialized_source_pages_refuse_edits_after_their_input_snapshot() {
    for source_type in [SourceType::Gmail, SourceType::Manual] {
        let dir = TempDir::new().unwrap();
        let vault = dir.path();
        let mut config = base_config(vault);
        config.sources.get_mut("test-source").unwrap().source_type = source_type;
        let source = config.sources.get("test-source").unwrap();
        let item = raw_item(
            "Source document",
            "Source content",
            "doc",
            "2026-05-23T10:00:00Z".parse().unwrap(),
        );
        let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
        let result = pipeline
            .plan(
                "test-source",
                source,
                vec![item],
                &IngestOptions {
                    target_date: None,
                    today: far_future(),
                    dry_run: false,
                },
            )
            .await
            .unwrap();
        let document = source_type == SourceType::Manual;
        let page = if document {
            &result.document_pages[0]
        } else {
            &result.daily_pages[0]
        };
        let path = vault.join(page.path.as_ref());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let edited = page.content.clone() + "\nNew authored content\n";
        std::fs::write(&path, &edited).unwrap();
        let session = lk_vault::MutationSession::acquire(vault).unwrap();
        if document {
            assert!(
                lk_vault::publish_document_expected(
                    &session,
                    page.path.as_ref(),
                    &page.content,
                    page.expected_original.as_ref()
                )
                .is_err()
            );
        } else {
            let mut plan = lk_vault::MutationPlan::default();
            page.plan_publication(&mut plan, vault).unwrap();
            assert!(session.apply(plan).is_err());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    }
}

#[tokio::test]
async fn rss_original_reaches_daily_provenance_without_losing_pre_refinement_body() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    let config = base_config(vault);
    let mut sc = config.sources["test-source"].clone();
    sc.source_type = SourceType::Rss;
    let mut pipeline = Pipeline::new(vault, build_ctx(&config, Arc::new(NoopLlmClient)));
    let result = pipeline
        .plan(
            "test-source",
            &sc,
            vec![raw_item(
                "Original title",
                "mechanism omitted by an abridged summary",
                "item",
                "2026-05-23T10:00:00Z".parse().unwrap(),
            )],
            &IngestOptions {
                target_date: None,
                today: far_future(),
                dry_run: true,
            },
        )
        .await
        .unwrap();
    assert!(
        !vault.join(".lorekeeper").exists(),
        "dry-run must retain capture only in memory"
    );
    let output = &result.daily_pages[0];
    let capture = output.rss_original.as_ref().unwrap();
    let parsed = lk_core::frontmatter::parse_page(&output.content).unwrap();
    let reference = serde_json::to_value(capture.manifest.reference().unwrap()).unwrap();
    assert_eq!(
        parsed.frontmatter.get("source_record").unwrap()["rss_original"],
        reference
    );
    let payload = lk_core::rss_original::verify_payload(
        &capture.manifest,
        &capture.manifest.events[0],
        &capture.payloads[0],
    )
    .unwrap();
    assert_eq!(payload.body, "mechanism omitted by an abridged summary");
    assert!(payload.captured_at.is_none());
    assert!(
        !String::from_utf8(capture.payloads[0].clone())
            .unwrap()
            .contains("\"labels\"")
    );
    let session = lk_vault::MutationSession::acquire(vault).unwrap();
    lk_vault::publish_rss_original(&session, capture).unwrap();
    let mut plan = lk_vault::MutationPlan::default();
    output.plan_publication(&mut plan, vault).unwrap();
    session.apply(plan).unwrap();
    let page = output.path.as_ref();
    let original = lk_vault::inspect_rss_original(vault, page, &Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(original.authority, "page_bound_collection");
    assert_eq!(original.total_events, 1);
}

#[tokio::test]
async fn closed_parent_requires_each_captured_child_marker_even_with_filled_prose() {
    let temp = TempDir::new().unwrap();
    let config = base_config(temp.path());
    let child = std::path::PathBuf::from("personal/monthly/2026-04.md");
    std::fs::create_dir_all(temp.path().join(child.parent().unwrap())).unwrap();
    let kind = lk_queue::TargetKind::MonthlyReviewNarrative;
    let key = kind.llm_inputs_key();
    let heading = lk_core::i18n::Locale::default().strings().key_summary;
    std::fs::write(
        temp.path().join(&child),
        format!(
            "---\ntype: monthly-review\nllm_inputs:\n  {key}: captured\n---\n## {heading}\n\nOld filled narrative.\n"
        ),
    )
    .unwrap();
    let ctx = build_ctx(&config, Arc::new(MockLlmClient::default()));
    let synth = Synthesizer::new(temp.path(), ctx, &config, far_future());
    let error = synth
        .try_closed_review_from_children(2026, Some(2), &[(child, kind)])
        .await
        .err()
        .expect("pending child must fail");
    assert!(error.to_string().contains("semantic input pending"));
}

#[tokio::test]
async fn closed_parent_accepts_empty_but_completed_child_without_dropping_it() {
    let temp = TempDir::new().unwrap();
    let config = base_config(temp.path());
    let child = std::path::PathBuf::from("personal/monthly/2026-04.md");
    std::fs::create_dir_all(temp.path().join(child.parent().unwrap())).unwrap();
    let kind = lk_queue::TargetKind::MonthlyReviewNarrative;
    let key = kind.llm_inputs_key();
    let done = kind.completion_key();
    let heading = lk_core::i18n::Locale::default().strings().key_summary;
    std::fs::write(temp.path().join(&child), format!("---\ntype: monthly-review\ntitle: April\nllm_inputs:\n  {key}: captured\n  {done}: captured\n---\n## {heading}\n")).unwrap();
    let ctx = build_ctx(&config, Arc::new(MockLlmClient::default()));
    let synth = Synthesizer::new(temp.path(), ctx, &config, far_future());
    assert!(
        synth
            .try_closed_review_from_children(2026, Some(2), &[(child, kind)])
            .await
            .unwrap()
            .is_some()
    );
}

fn admission_test_concept(name: &str, aliases: &[&str]) -> lk_queue::ReportedConcept {
    lk_queue::ReportedConcept {
        admission: lk_queue::ConceptAdmission::New,
        rss_evidence: Vec::new(),
        concept: ExtractedConcept {
            name: name.into(),
            category: None,
            aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
        },
        synthesis: Some(format!("The source explains the reusable subject {name}.")),
    }
}

fn admission_test_result(
    day: i8,
    concepts: Vec<lk_queue::ReportedConcept>,
) -> lk_queue::TaskResult {
    lk_queue::TaskResult {
        selection: None,
        context_revision: String::new(),
        discovery: Vec::new(),
        concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
        target_revision: String::new(),
        task_id: format!("admission-{day}"),
        cache_hash: "h".into(),
        target: lk_queue::TaskTarget {
            vault_path: format!("daily/test-source/2026-05-{day:02}.md"),
            kind: lk_queue::TargetKind::DailyConcepts,
            anchor: "## Related Concepts".into(),
        },
        date: jiff::civil::date(2026, 5, day),
        concepts,
    }
}

#[tokio::test]
async fn new_admission_cannot_reuse_an_unpublished_alias_owner() {
    let temp = TempDir::new().unwrap();
    let config = base_config(temp.path());
    let mut pipeline = Pipeline::new(temp.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let origin = "---\ntype: daily\nllm_inputs:\n  concepts: h\n---\n\n## Related Concepts\n";
    let first = admission_test_result(
        23,
        vec![admission_test_concept(
            "Primary Subject",
            &["Alternate Subject"],
        )],
    );
    let rewritten = pipeline.apply_concept_result(&first, origin).await.unwrap();
    assert!(rewritten.contains("[Primary Subject]"));
    let before: Vec<_> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .into_iter()
        .map(|page| (page.path.to_string(), page.content))
        .collect();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].0, "wiki/concepts/primary-subject.md");

    let alias = admission_test_result(24, vec![admission_test_concept("Alternate Subject", &[])]);
    let error = pipeline
        .apply_concept_result(&alias, origin)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, lk_pipeline::PipelineError::RejectedResult(message) if message.contains("unowned name"))
    );
    let after: Vec<_> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .into_iter()
        .map(|page| (page.path.to_string(), page.content))
        .collect();
    assert_eq!(after, before);

    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 1);
    assert!(pages[0].content.contains("Alternate Subject"));
}

#[tokio::test]
async fn failed_concept_staging_does_not_reserve_names_for_a_later_result() {
    let temp = TempDir::new().unwrap();
    let config = base_config(temp.path());
    let mut pipeline = Pipeline::new(temp.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let origin = "---\ntype: daily\nllm_inputs:\n  concepts: h\n---\n\n## Related Concepts\n";
    let established = admission_test_result(
        23,
        vec![admission_test_concept(
            "Committed Subject",
            &["Committed Alias"],
        )],
    );
    pipeline
        .apply_concept_result(&established, origin)
        .await
        .unwrap();

    let mut missing_owner = admission_test_concept("Missing Owner", &[]);
    missing_owner.admission = lk_queue::ConceptAdmission::Reuse {
        owner: lk_queue::ConceptOwner {
            path: "wiki/concepts/missing-owner.md".into(),
            revision: "missing".into(),
        },
    };
    let failed = admission_test_result(
        24,
        vec![
            admission_test_concept("Abandoned Subject", &["Independent Subject"]),
            missing_owner,
        ],
    );
    let error = pipeline
        .apply_concept_result(&failed, origin)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("owner is absent"));

    let independent =
        admission_test_result(25, vec![admission_test_concept("Independent Subject", &[])]);
    let rewritten = pipeline
        .apply_concept_result(&independent, origin)
        .await
        .unwrap();
    assert!(rewritten.contains("[Independent Subject]"));
    assert!(rewritten.contains("independent-subject.md"));
    assert!(!rewritten.contains("abandoned-subject.md"));

    let alias = admission_test_result(26, vec![admission_test_concept("Committed Alias", &[])]);
    assert!(pipeline.apply_concept_result(&alias, origin).await.is_err());
    let pages = pipeline.render_concept_pages().await.unwrap();
    let paths: Vec<_> = pages.iter().map(|page| page.path.to_string()).collect();
    assert_eq!(
        paths,
        [
            "wiki/concepts/committed-subject.md",
            "wiki/concepts/independent-subject.md"
        ]
    );
    let independent = pages
        .iter()
        .find(|page| page.path.to_string().ends_with("independent-subject.md"))
        .unwrap();
    let parsed = lk_core::frontmatter::parse_page(&independent.content).unwrap();
    assert_eq!(
        parsed.frontmatter.get("title").unwrap(),
        "Independent Subject"
    );
    assert!(!independent.content.contains("Abandoned Subject"));
    let committed = pages
        .iter()
        .find(|page| page.path.to_string().ends_with("committed-subject.md"))
        .unwrap();
    assert!(committed.content.contains("Committed Alias"));
}

#[tokio::test]
async fn new_admission_does_not_merge_equal_titles_with_different_grounding() {
    let temp = TempDir::new().unwrap();
    let config = base_config(temp.path());
    let mut pipeline = Pipeline::new(temp.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let origin = "---\ntype: daily\nllm_inputs:\n  concepts: h\n---\n\n## Related Concepts\n";
    let mut first = admission_test_concept("Lease", &[]);
    first.synthesis =
        Some("A lease grants a worker exclusive coordination rights until a deadline.".into());
    pipeline
        .apply_concept_result(&admission_test_result(23, vec![first]), origin)
        .await
        .unwrap();
    let before: Vec<_> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .into_iter()
        .map(|page| (page.path.to_string(), page.content))
        .collect();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].0, "wiki/concepts/lease.md");
    assert!(before[0].1.contains("exclusive coordination rights"));

    let mut second = admission_test_concept("Lease", &[]);
    second.synthesis =
        Some("A lease grants a tenant the contractual right to occupy a property.".into());
    assert!(
        pipeline
            .apply_concept_result(&admission_test_result(24, vec![second]), origin)
            .await
            .is_err()
    );
    let after: Vec<_> = pipeline
        .render_concept_pages()
        .await
        .unwrap()
        .into_iter()
        .map(|page| (page.path.to_string(), page.content))
        .collect();
    assert_eq!(after, before);

    let mut qualified = admission_test_concept("Lease — property contracts", &[]);
    qualified.synthesis =
        Some("A lease grants a tenant the contractual right to occupy a property.".into());
    let linked = pipeline
        .apply_concept_result(&admission_test_result(24, vec![qualified]), origin)
        .await
        .unwrap();
    assert!(linked.contains("lease-property-contracts.md"));
    let pages = pipeline.render_concept_pages().await.unwrap();
    assert_eq!(pages.len(), 2);
    let coordination = pages
        .iter()
        .find(|page| page.path.to_string() == before[0].0)
        .unwrap();
    assert_eq!(coordination.content, before[0].1);
}

#[tokio::test]
async fn invalid_concept_names_refuse_the_whole_result_without_orphan_drafts() {
    let temp = TempDir::new().unwrap();
    let config = base_config(temp.path());
    let mut pipeline = Pipeline::new(temp.path(), build_ctx(&config, Arc::new(NoopLlmClient)));
    let origin = "---\ntype: daily\nllm_inputs:\n  concepts: h\n---\n\n## Related Concepts\n";
    let result = admission_test_result(
        23,
        vec![
            admission_test_concept("Valid Subject", &[]),
            admission_test_concept("---", &[]),
        ],
    );
    assert!(
        pipeline
            .apply_concept_result(&result, origin)
            .await
            .unwrap_err()
            .to_string()
            .contains("valid name")
    );
    assert!(pipeline.render_concept_pages().await.unwrap().is_empty());
    let corrected = admission_test_result(23, vec![admission_test_concept("Valid Subject", &[])]);
    let linked = pipeline
        .apply_concept_result(&corrected, origin)
        .await
        .unwrap();
    assert!(linked.contains("[Valid Subject]"));
    assert_eq!(pipeline.render_concept_pages().await.unwrap().len(), 1);
}
