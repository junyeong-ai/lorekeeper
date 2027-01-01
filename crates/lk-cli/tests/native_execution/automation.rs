use super::*;

#[test]
fn scheduled_period_child_reports_input_drift_without_pausing() {
    use std::io::Write;

    use lk_core::{config::VaultDirs, vault_path::VaultPath};
    use rustix::fs::{Mode, OFlags};

    let fixture = Fixture::with_whole_sections("codex", 30, "exit 91");
    configure(&fixture, Some(8), 60);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config
            .replace(
                "sources:\n  notes:\n    type: manual\n    params: {inbox_dir: inbox}\n    labels: [knowledge]\n    concept_policy: supported-new\n",
                "sources:\n  completed:\n    type: tasks\n    concept_policy: disabled\npersonal:\n  tasks: {}\n  tracked_sources: [completed]\n",
            )
            .replace("  root: vault\n", "  root: vault\n  timezone: UTC\n"),
    )
    .unwrap();
    let day = "2020-01-05";
    let vault = fixture.root().join("vault");
    task_history::record(
        &lk_task::TransitionLog::new(&vault),
        &[lk_task::Transition::new(
            "7k2p".parse().unwrap(),
            lk_task::TransitionKind::Done,
            "Review evidence",
            "2020-01-05T12:00:00Z".parse().unwrap(),
        )
        .with_note(Some("Checked retained source evidence.".into()))],
        &jiff::tz::TimeZone::UTC,
    )
    .unwrap();
    for args in [
        &["ingest", "--date", day][..],
        &["run", "process"],
        &["synthesis", "weekly", "--date", day, "--defer"],
    ] {
        let output = fixture.command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let input = VaultPath::work_log(&VaultDirs::default(), day.parse().unwrap());
    let before = std::fs::read_to_string(vault.join(&input)).unwrap();
    let templates = fixture.root().join("templates");
    std::fs::create_dir(&templates).unwrap();
    let template = templates.join("weekly-review.md.jinja");
    let source = include_str!("../../../../templates/weekly-review.md.jinja");
    let replacement = fixture.root().join("weekly-review.md.jinja");
    std::fs::write(&replacement, source).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&template)
            .status()
            .unwrap()
            .success()
    );

    let output = fixture.root().join("scheduled-period.json");
    let diagnostics = fixture.root().join("scheduled-period.stderr");
    let mut child = fixture
        .command()
        .arg("--template-dir")
        .arg(&templates)
        .args(["run", "daily", "--scheduled", "--json"])
        .stdout(std::fs::File::create(&output).unwrap())
        .stderr(std::fs::File::create(&diagnostics).unwrap())
        .spawn()
        .unwrap();
    // The weekly render reads its template after the period child captures its inputs.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut writer = loop {
        match rustix::fs::open(&template, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
            Ok(fd) => break std::fs::File::from(fd),
            Err(rustix::io::Errno::NXIO) => {}
            Err(error) => panic!("open period template pipe: {error}"),
        }
        if child.try_wait().unwrap().is_some() {
            panic!(
                "the scheduled period child exited before rendering: {}",
                std::fs::read_to_string(&diagnostics).unwrap()
            );
        }
        if Instant::now() >= deadline {
            stop_period_controller(&mut child);
            panic!("the scheduled period child did not open the template");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    std::fs::write(
        vault.join(&input),
        format!("{before}\nEdited the work log.\n"),
    )
    .unwrap();
    std::fs::rename(replacement, template).unwrap();
    writer.write_all(source.as_bytes()).unwrap();
    drop(writer);

    let Some(status) = wait_for_period_controller(&mut child, Duration::from_secs(15)) else {
        stop_period_controller(&mut child);
        panic!("the scheduled period run did not exit after rendering");
    };
    assert!(!status.success());
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(output).unwrap())
        .unwrap_or_else(|error| {
            panic!("{error}: {}", std::fs::read_to_string(diagnostics).unwrap())
        });
    assert_eq!(report["halt_kind"], "inputs-changed", "{report}");
    let stage = report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["name"] == "period resume base")
        .expect("period resume stage");
    assert_eq!(stage["state"], "failed", "{stage}");
    assert!(
        stage["detail"]
            .as_str()
            .unwrap()
            .contains(&input.to_string()),
        "{stage}"
    );
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
}

fn wait_for_period_controller(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn stop_period_controller(child: &mut std::process::Child) {
    use rustix::process::{Pid, Signal, kill_process};

    // The controller forwards cancellation to the supervised stage's process group.
    let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    match kill_process(pid, Signal::TERM) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        Err(error) => panic!("terminate scheduled period controller: {error}"),
    }
    assert!(
        wait_for_period_controller(child, Duration::from_secs(12)).is_some(),
        "the scheduled period controller did not stop its supervised child"
    );
}

#[test]
fn daily_review_reassessment_defers_without_pausing_and_invalid_reviews_remain_fatal() {
    for invalid in [false, true] {
        let fixture = Fixture::new("codex", 30, "exit 91");
        configure(&fixture, Some(20), 60);
        write_review_attention(&fixture, "wiki/documents/reviewed.md", invalid);
        let review = fixture.root().join("vault/wiki/explorations/review.md");
        let original_review = std::fs::read(&review).unwrap();
        let original_config = std::fs::read(&fixture.config).unwrap();
        let output = fixture
            .command()
            .args(["run", "daily", "--scheduled", "--json"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], false, "{report}");
        assert_eq!(report["halted"], invalid, "{report}");
        assert_eq!(report["semantic_calls"], 0, "{report}");
        assert_eq!(
            report["review_health"][if invalid {
                "invalid"
            } else {
                "needs_reassessment"
            }],
            1,
            "{report}"
        );
        assert_eq!(report["automation"]["reserved_calls"], 0);
        let usage_path = fixture
            .root()
            .join("vault/.lorekeeper/automation-usage.json");
        let before = if invalid {
            Some(std::fs::read(&usage_path).unwrap())
        } else {
            assert!(!usage_path.try_exists().unwrap());
            None
        };
        let repeated = run(&fixture, "daily", false);
        assert_eq!(repeated["ok"], false, "{repeated}");
        assert_eq!(repeated["semantic_calls"], 0, "{repeated}");
        assert_eq!(repeated["automation"]["reserved_calls"], 0);
        if let Some(before) = before {
            let state: serde_json::Value = serde_json::from_slice(&before).unwrap();
            assert_eq!(state["reserved_calls"], 0);
            assert!(state["paused"]["daily"]["at"].is_string());
            assert!(state["paused"]["daily"]["cause"]["stage"].is_string());
            assert_eq!(std::fs::read(usage_path).unwrap(), before);
        } else {
            assert!(!usage_path.try_exists().unwrap());
        }
        assert_eq!(std::fs::read(review).unwrap(), original_review);
        assert_eq!(std::fs::read(&fixture.config).unwrap(), original_config);
        assert!(!fixture.root().join("arguments").exists());
    }
}

#[test]
fn an_unrecordable_concept_defers_graph_stages_and_unreadable_pages_remain_fatal() {
    for unreadable in [None, Some("backlinks-sync"), Some("graph lint")] {
        let fixture = Fixture::new("codex", 30, "exit 91");
        configure(&fixture, Some(20), 60);
        let wiki = fixture.root().join("vault/wiki");
        std::fs::create_dir_all(wiki.join("concepts")).unwrap();
        std::fs::create_dir_all(wiki.join("documents")).unwrap();
        std::fs::write(
            wiki.join("concepts/owed.md"),
            "---\ntype: concept\ntitle: Owed\n---\n# Owed\n\n## Synthesis\n\n## Sources\n\n## Related\n",
        )
        .unwrap();
        std::fs::write(
            wiki.join("concepts/legacy.md"),
            "---\ntitle: Legacy\n---\n# Legacy\n\n## Synthesis\n",
        )
        .unwrap();
        let mut source = b"---\ntype: document\ntitle: Source\n---\nSee [Owed](../concepts/owed.md) and [Legacy](../concepts/legacy.md).\n".to_vec();
        match unreadable {
            Some("backlinks-sync") => source.push(0xff),
            Some(_) => {
                let notes = fixture.root().join("vault/notes");
                std::fs::create_dir_all(&notes).unwrap();
                std::fs::write(notes.join("private.md"), b"Personal note\n\xff").unwrap();
            }
            None => {}
        }
        std::fs::write(wiki.join("documents/source.md"), source).unwrap();

        let report = run(&fixture, "process", false);
        assert_eq!(report["ok"], false, "{report}");
        assert_eq!(
            report["runs"][0]["halted"],
            unreadable.is_some(),
            "{report}"
        );
        if let Some(stage) = unreadable {
            assert_eq!(report["runs"][0]["halt_kind"], "fault", "{report}");
            assert_eq!(
                usage(&fixture)["paused"]["process"]["cause"]["stage"],
                stage,
                "{report}"
            );
            let repeated = run(&fixture, "process", false);
            assert_eq!(
                repeated["runs"][0]["automation"]["stop"], "paused",
                "{repeated}"
            );
            continue;
        }
        assert_eq!(
            calls(&report),
            1,
            "independent synthesis must proceed: {report}"
        );
        let stages = report["runs"][0]["stages"].as_array().unwrap();
        for name in ["backlinks-sync", "graph lint"] {
            assert!(
                stages
                    .iter()
                    .any(|stage| stage["name"] == name && stage["state"] == "failed"),
                "{name} must defer: {report}"
            );
        }
        assert!(stages.iter().any(|stage| {
            stage["name"] == "backlinks-sync"
                && stage["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("wiki/concepts/legacy.md"))
        }));
        let owed = std::fs::read_to_string(wiki.join("concepts/owed.md")).unwrap();
        assert!(owed.contains("source_count: 1"), "{owed}");
        assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
        let repeated = run(&fixture, "process", false);
        assert_eq!(repeated["runs"][0]["halted"], false, "{repeated}");
        assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
    }
}

/// A lost RSS original holds only the concepts its page binds: the scheduled run reports them,
/// independent synthesis proceeds and no run pauses, while the held concept keeps what it recorded.
#[test]
fn a_lost_rss_original_holds_its_concepts_without_pausing_independent_work() {
    let fixture = Fixture::new("codex", 30, "exit 91");
    configure(&fixture, Some(20), 60);
    let vault = fixture.root().join("vault");
    let wiki = vault.join("wiki");
    std::fs::create_dir_all(wiki.join("concepts")).unwrap();
    std::fs::create_dir_all(wiki.join("documents")).unwrap();
    std::fs::create_dir_all(vault.join("daily")).unwrap();
    for stem in ["owed", "held"] {
        std::fs::write(
            wiki.join(format!("concepts/{stem}.md")),
            format!("---\ntype: concept\ntitle: {stem}\n---\n# {stem}\n\n## Synthesis\n\n## Sources\n\n## Related\n"),
        )
        .unwrap();
    }
    std::fs::write(
        wiki.join("documents/source.md"),
        "---\ntype: document\ntitle: Source\n---\nSee [Owed](../concepts/owed.md).\n",
    )
    .unwrap();
    let event: lk_core::event::Event = serde_json::from_value(serde_json::json!({
        "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
        "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Report",
        "body":"Original report.", "url":"https://example.test/report", "author":null,
        "labels":[], "category":null, "performance_category":null, "is_self":false,
        "is_personal":false, "metadata":{}
    }))
    .unwrap();
    let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
    let session = lk_vault::MutationSession::acquire(&vault).unwrap();
    let reference = lk_vault::publish_rss_original(&session, &capture).unwrap();
    drop(session);
    let selected = &capture.manifest.events[0];
    let binding = serde_json::json!([{
        "schema": lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA,
        "concept": "wiki/concepts/held.md", "manifest": reference,
        "events": [{"event_id": selected.event_id, "revision": selected.revision}]
    }]);
    std::fs::write(
        vault.join("daily/2026-10-18-rss.md"),
        format!(
            "---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {}\nconcept_evidence: {binding}\n---\n## Related Concepts\n- [held](../wiki/concepts/held.md)\n",
            serde_json::json!({"rss_original": reference})
        ),
    )
    .unwrap();
    let citation = lk_core::concept::Citation {
        path: "daily/2026-10-18-rss.md".into(),
        revision: selected.revision.clone(),
        rss_event: Some(lk_core::rss_evidence::RssEventSelector {
            schema: lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA.into(),
            event_id: selected.event_id.clone(),
        }),
    };
    let review = serde_json::json!({"status":"open","subjects":["wiki/concepts/held.md"],
        "evidence":[citation],"resolution":null});
    std::fs::create_dir_all(wiki.join("explorations")).unwrap();
    std::fs::write(
        wiki.join("explorations/finding.md"),
        format!(
            "---\ntype: exploration\ntitle: Finding\nreview: {review}\n---\nThe report disagrees.\n"
        ),
    )
    .unwrap();
    std::fs::write(
        vault.join(lk_core::rss_original::event_payload_path(
            &selected.revision,
        )),
        "corrupt",
    )
    .unwrap();
    let held = std::fs::read(wiki.join("concepts/held.md")).unwrap();

    let report = run(&fixture, "process", false);
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["runs"][0]["halted"], false, "{report}");
    assert_eq!(
        calls(&report),
        1,
        "independent synthesis must proceed: {report}"
    );
    let stages = report["runs"][0]["stages"].as_array().unwrap();
    assert!(
        stages.iter().any(|stage| stage["name"] == "backlinks-sync"
            && stage["state"] == "failed"
            && stage["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("wiki/concepts/held.md"))),
        "{report}"
    );
    assert!(
        stages
            .iter()
            .any(|stage| stage["name"] == "wiki refresh" && stage["state"] == "completed"),
        "{report}"
    );
    let owed = std::fs::read_to_string(wiki.join("concepts/owed.md")).unwrap();
    assert!(owed.contains("source_count: 1"), "{owed}");
    assert_eq!(std::fs::read(wiki.join("concepts/held.md")).unwrap(), held);
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
    let repeated = run(&fixture, "process", false);
    assert_eq!(repeated["runs"][0]["halted"], false, "{repeated}");
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());

    let knowledge = run(&fixture, "knowledge", false);
    let run = &knowledge["runs"][0];
    assert_eq!(run["halted"], false, "{knowledge}");
    assert_eq!(run["review_health"]["held"], 1, "{knowledge}");
    assert_eq!(run["audit_progress"]["before"]["held"], 1, "{knowledge}");
    let stages = run["stages"].as_array().unwrap();
    let held = stages.iter().position(|stage| {
        stage["name"] == "audit evidence holds"
            && stage["state"] == "failed"
            && stage["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("wiki/concepts/held.md"))
    });
    let refreshed = stages
        .iter()
        .position(|stage| stage["name"] == "wiki refresh" && stage["state"] == "completed");
    assert!(
        refreshed
            .zip(held)
            .is_some_and(|(refreshed, held)| refreshed < held),
        "navigation refreshes before audit planning reports the hold: {knowledge}"
    );
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
}

/// A task whose target is known keeps back only itself, whatever its repair: a marker of its
/// page, or its own retained request. The rest of the queue is published without a pause, and
/// the repair alone releases it.
#[test]
fn a_task_with_a_known_target_keeps_back_only_itself_until_its_repair() {
    for (corruption, held) in [
        ("page marker", "1 unreadable"),
        ("request policy", "1 invalid request"),
    ] {
        let behavior = format!("{WHOLE_SECTION}\n{RECORD_BOUNDED_AUDIT}");
        let fixture = queue_quantum_fixture(&behavior, 8, 1, None, 2, 3);
        configure(&fixture, Some(20), 60);
        let page = fixture.root().join("vault/wiki/documents/source-1.md");
        let original_page = std::fs::read_to_string(&page).unwrap();
        let queue = std::fs::read_dir(fixture.root().join("vault/.lorekeeper/queue"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
                    && std::fs::read_to_string(path)
                        .unwrap()
                        .contains("wiki/documents/source-1.md")
            })
            .unwrap();
        let original_queue = std::fs::read_to_string(&queue).unwrap();
        if corruption == "page marker" {
            let marker = original_page
                .lines()
                .find(|line| line.starts_with("  summary: "))
                .unwrap();
            let malformed = format!("  summary: [{}]", &marker["  summary: ".len()..]);
            std::fs::write(&page, original_page.replace(marker, &malformed)).unwrap();
        } else {
            let lines = original_queue
                .lines()
                .map(|line| {
                    let mut task: serde_json::Value = serde_json::from_str(line).unwrap();
                    if task["target"]["vault_path"] == "wiki/documents/source-1.md" {
                        task["input"]["generation_policy"] = "unsupported-v0".into();
                    }
                    task.to_string() + "\n"
                })
                .collect::<String>();
            std::fs::write(&queue, lines).unwrap();
        }
        let summarized = |name: &str| {
            let raw =
                std::fs::read_to_string(fixture.root().join("vault/wiki/documents").join(name));
            raw.unwrap().contains("summary_done")
        };

        let report = run(&fixture, "process", false);
        let run_report = &report["runs"][0];
        assert_eq!(run_report["halted"], false, "{corruption}: {report}");
        assert!(
            run_report["automation"]["stop"].is_null(),
            "{corruption}: {report}"
        );
        let completion = run_report["stages"].as_array().unwrap().iter();
        let mut completion = completion.filter(|stage| stage["name"] == "queue completion");
        assert!(
            completion
                .next_back()
                .is_some_and(|stage| stage["state"] == "failed"
                    && stage["detail"].as_str().unwrap().contains(held)),
            "{corruption}: {report}"
        );
        assert!(
            summarized("source-0.md") && !summarized("source-1.md"),
            "{corruption}"
        );

        std::fs::write(&page, original_page).unwrap();
        std::fs::write(&queue, original_queue).unwrap();
        let repaired = run(&fixture, "process", false);
        assert_eq!(
            repaired["runs"][0]["halted"], false,
            "{corruption}: {repaired}"
        );
        assert!(summarized("source-1.md"), "{corruption}: {repaired}");
    }
}

#[test]
fn inspection_timeouts_hold_until_the_host_answers_and_an_exact_explicit_retry_clears_them() {
    let fixture = bounded_audit_fixture("codex", 1, "exec sleep 30");
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "timeout_seconds: 30",
        &format!("timeout_seconds: {INVOCATION_TIMEOUT_SECONDS}"),
    );
    std::fs::write(&fixture.config, config).unwrap();
    configure(&fixture, Some(20), 60);
    let report = run(&fixture, "knowledge", false);
    assert_eq!(calls(&report), 1, "{report}");
    assert_eq!(report["runs"][0]["halted"], false, "{report}");
    assert_eq!(
        report["runs"][0]["work_steps"][0]["host_failure"]["phase"], "invocation",
        "{report}"
    );
    assert_eq!(
        report["runs"][0]["work_steps"][0]["host_failure"]["termination"], "timed-out",
        "{report}"
    );
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
    for (resume, sent) in [(false, 1), (true, 0)] {
        let probed = run(&fixture, "knowledge", resume);
        assert_eq!(
            calls(&probed),
            sent,
            "a run with nothing admissible probes the held node once, and its failure spaces the next probe: {probed}"
        );
        assert_eq!(usage(&fixture)["reserved_calls"], 2);
    }
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let before = std::fs::read(&path).unwrap();
    let held: serde_json::Value = serde_json::from_slice(&before).unwrap();
    let work = held["work_id"].as_str().unwrap();
    let node = held["entries"].as_object().unwrap().keys().next().unwrap();
    assert!(
        held["entries"][node.as_str()].get("exhausted").is_none(),
        "a probe that times out again renews the hold: {held}"
    );
    let plan = std::fs::read(path.parent().unwrap().join("plan.json")).unwrap();
    for dry in [true, false] {
        let mut command = fixture.command();
        command.args(["work", "retry", work, node]);
        if dry {
            command.arg("--dry-run");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if dry {
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }
    assert_eq!(
        std::fs::read(path.parent().unwrap().join("plan.json")).unwrap(),
        plan
    );
    assert_eq!(usage(&fixture)["reserved_calls"], 2);
    let agent = fixture.root().join("agent executable");
    let behavior = std::fs::read_to_string(&agent)
        .unwrap()
        .replace("exec sleep 30", RECORD_BOUNDED_AUDIT);
    std::fs::write(agent, behavior).unwrap();
    let report = run(&fixture, "knowledge", false);
    assert_eq!(calls(&report), 1, "{report}");
    assert_eq!(
        report["runs"][0]["retained_progress"]["evidence_nodes"], 1,
        "{report}"
    );
    assert_eq!(usage(&fixture)["reserved_calls"], 3);
    assert_eq!(
        std::fs::read(path.parent().unwrap().join("plan.json")).unwrap(),
        plan
    );
}

#[test]
fn a_probe_wave_sends_one_call_until_its_host_gives_an_outcome() {
    // Each call leaves a marker named by its pid, which stays the host's pid after `exec`; a
    // call counts the markers whose process is still alive, so a finished call never counts.
    let tracked = r#"if [ -f "$TEST_EXECUTION_ROOT/fail" ]; then exit 7; fi
mkdir -p "$TEST_EXECUTION_ROOT/inflight"
touch "$TEST_EXECUTION_ROOT/inflight/$$"
sleep 1
alive=0
for marker in "$TEST_EXECUTION_ROOT"/inflight/*; do
  if kill -0 "${marker##*/}" 2>/dev/null; then alive=$((alive + 1)); fi
done
echo "$alive" >> "$TEST_EXECUTION_ROOT/concurrency"
"#;
    for (engine, inherited) in [("codex", false), ("claude-code", false), ("codex", true)] {
        let behavior = format!("{tracked}{RECORD_BOUNDED_AUDIT}");
        let fixture = bounded_audit_fixture(engine, 64, &behavior);
        let subject = fixture.root().join("vault/wiki/concepts/large.md");
        let body = std::fs::read_to_string(&subject).unwrap()
            + &"\nFurther evidence clause that widens the partitioned Work.\n".repeat(540);
        std::fs::write(subject, body).unwrap();
        record_discovery(&fixture, "wiki/concepts/large.md");
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("max_calls: 64}", "max_calls: 64, max_parallel: 4}");
        std::fs::write(&fixture.config, config).unwrap();
        configure(&fixture, Some(1), 60);
        std::fs::write(fixture.root().join("fail"), "").unwrap();
        let held = run(&fixture, "knowledge", false);
        assert_eq!(calls(&held), 1, "{held}");
        std::fs::remove_file(fixture.root().join("fail")).unwrap();
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("max_calls_per_day: 1,", "max_calls_per_day: 20,");
        std::fs::write(&fixture.config, config).unwrap();
        if inherited {
            release_held_node_as_probe(&fixture);
        }

        let probed = run(&fixture, "knowledge", false);
        assert_eq!(
            probed["runs"][0]["stages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|stage| stage["name"] == "host probe"),
            !inherited,
            "a probe an earlier run released needs no new one: {probed}"
        );
        let concurrency = std::fs::read_to_string(fixture.root().join("concurrency"))
            .unwrap()
            .lines()
            .map(|line| line.parse::<usize>().unwrap())
            .collect::<Vec<_>>();
        assert!(concurrency.len() >= 3, "{concurrency:?}: {probed}");
        assert_eq!(
            concurrency[0], 1,
            "the probe is sent alone until its host gives an outcome (inherited: {inherited}): {probed}"
        );
        assert!(
            concurrency[1..].iter().any(|count| *count > 1),
            "the host's answer restores parallel waves: {concurrency:?}"
        );
    }
}

/// Leaves the held inspection node released as the vault's probe, as a run stopped between
/// releasing it and sending it does.
fn release_held_node_as_probe(fixture: &Fixture) {
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let held: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let (node, entry) = held["entries"].as_object().unwrap().iter().next().unwrap();
    let failure = &entry["failure"];
    let ledger = fixture
        .root()
        .join("vault/.lorekeeper/queue/host-answers.json");
    let mut answers: serde_json::Value = std::fs::read(&ledger)
        .map(|raw| serde_json::from_slice(&raw).unwrap())
        .unwrap_or_else(|_| serde_json::json!({"schema":"host-answers-v1","answers":{}}));
    answers["probe"] = serde_json::json!({
        "identity": {"store": "inspection", "work_id": held["work_id"], "node_id": node},
        "engine": failure["engine"],
        "host": {
            "profile": lk_core::rss_original::digest(
                failure["host"]["profile"].as_str().unwrap().as_bytes()
            ),
            "at": failure["host"]["at"],
        },
    });
    std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    std::fs::write(ledger, serde_json::to_vec(&answers).unwrap()).unwrap();
}

#[test]
fn a_parallel_inspection_timeout_does_not_pause_or_discard_independent_audits() {
    let behavior = RECORD_BOUNDED_AUDIT.replacen("if action=='inspect':", r#"if action=='inspect':
    subject=json.loads((root/'vault/.lorekeeper/work'/work_id/'plan.json').read_text())['context']['subject']['path']
    if subject=='wiki/concepts/large.md':
        import time
        time.sleep(30)
"#, 1);
    let fixture = bounded_audit_fixture("codex", 64, &behavior);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace(
            "timeout_seconds: 30",
            &format!("timeout_seconds: {INVOCATION_TIMEOUT_SECONDS}"),
        )
        .replace("max_calls: 64}", "max_calls: 64, max_parallel: 2}")
        .replace("batch_size: 1", "batch_size: 2");
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "healthy");
    record_discovery(&fixture, "wiki/concepts/healthy.md");
    configure(&fixture, Some(20), 60);
    let report = run(&fixture, "knowledge", false);
    let runs = report["runs"].as_array().unwrap();
    assert!(runs.iter().all(|run| run["halted"] == false), "{report}");
    assert!(
        runs.iter()
            .filter_map(|run| run["audit"].as_array())
            .flatten()
            .any(|audit| audit["assessed_path"] == "wiki/concepts/healthy.md"),
        "{report}"
    );
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
    // With nothing else admissible, the next run sends only the timed-out node released
    // as a probe, although its sibling node of the same subject is still held.
    let reserved = usage(&fixture)["reserved_calls"].as_u64().unwrap();
    let held = run(&fixture, "knowledge", false);
    assert_eq!(calls(&held), 1, "{held}");
    assert!(
        held["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "host probe"),
        "{held}"
    );
    assert_eq!(usage(&fixture)["reserved_calls"], reserved + 1);
}

#[test]
fn a_scheduled_run_checks_only_the_hosts_its_stages_use() {
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    super::stage_profiles::route_profiles(
        &fixture,
        "codex",
        &[("audit", "auditor")],
        &[("auditor", "codex")],
    );
    configure(&fixture, Some(20), 60);
    std::fs::remove_file(fixture.root().join("auditor executable")).unwrap();
    let host_environment = |report: &serde_json::Value| {
        report["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stage| stage["name"] == "host environment")
            .map(|stage| stage["detail"].as_str().unwrap().to_owned())
    };
    let process = run(&fixture, "process", false);
    assert_eq!(
        host_environment(&process),
        None,
        "process never audits: {process}"
    );
    let knowledge = run(&fixture, "knowledge", false);
    assert!(
        host_environment(&knowledge).is_some_and(|detail| detail.contains("profile auditor")),
        "{knowledge}"
    );
}

fn usage_paused_is_empty(raw: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(raw).unwrap()["paused"]
        .as_object()
        .is_none_or(serde_json::Map::is_empty)
}

#[test]
fn a_scheduled_daily_run_without_semantic_hosts_checks_no_host() {
    let fixture = Fixture::new("codex", 30, "exit 91");
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "execution:\n  default_profile: primary\n",
        "llm: {provider: noop}\nexecution:\n  operations: {process: primary}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    configure(&fixture, Some(20), 60);
    let report = run(&fixture, "daily", false);
    assert!(
        !report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "host environment"),
        "{report}"
    );
    let usage = fixture
        .root()
        .join("vault/.lorekeeper/automation-usage.json");
    assert!(
        !usage.exists() || usage_paused_is_empty(&std::fs::read(&usage).unwrap()),
        "{report}"
    );
}

#[test]
fn a_scheduled_knowledge_run_without_semantic_hosts_skips_its_audit_without_pausing() {
    let fixture = Fixture::new("codex", 30, "exit 91");
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "execution:\n  default_profile: primary\n",
        "llm: {provider: noop}\nexecution:\n  operations: {process: primary}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    configure(&fixture, Some(20), 60);
    let directory = fixture.root().join("vault/wiki/concepts");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("undiscovered.md"),
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md"),
    )
    .unwrap();
    let report = run(&fixture, "knowledge", false);
    assert_eq!(calls(&report), 0, "{report}");
    assert_eq!(report["stop_reason"], "no-progress", "{report}");
    let run = &report["runs"][0];
    assert_eq!(run["halted"], false, "{report}");
    let audit = run["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["name"] == "audit")
        .unwrap_or_else(|| panic!("{report}"));
    assert_eq!(audit["state"], "skipped", "{report}");
    let usage = fixture
        .root()
        .join("vault/.lorekeeper/automation-usage.json");
    assert!(
        !usage.exists() || usage_paused_is_empty(&std::fs::read(&usage).unwrap()),
        "{report}"
    );
}

#[test]
fn a_scheduled_run_whose_host_account_directory_is_gone_defers_its_work_without_a_pause() {
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    configure(&fixture, Some(20), 60);
    let missing = fixture.root().join("deleted-account");
    let output = fixture
        .command()
        .env("CODEX_HOME", &missing)
        .args(["run", "knowledge", "--scheduled", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!output.status.success(), "the job is incomplete: {report}");
    assert_eq!(calls(&report), 0, "{report}");
    let first = &report["runs"][0];
    assert_eq!(first["halted"], false, "{report}");
    let stage = first["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["name"] == "host environment")
        .unwrap_or_else(|| panic!("{report}"));
    assert_eq!(stage["state"], "failed", "{report}");
    let detail = stage["detail"].as_str().unwrap();
    assert!(
        detail.contains("CODEX_HOME") && detail.contains("deleted-account"),
        "{detail}"
    );
    let usage_file = fixture
        .root()
        .join("vault/.lorekeeper/automation-usage.json");
    assert!(
        !usage_file.exists() || usage_paused_is_empty(&std::fs::read(&usage_file).unwrap()),
        "a host environment is a current condition, not a pause: {report}"
    );
    for store in [
        "vault/.lorekeeper/audit-preparation-attempts",
        "vault/.lorekeeper/queue/generation-rejections",
    ] {
        assert!(!fixture.root().join(store).exists(), "{store}: {report}");
    }
    assert!(
        walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper"))
            .into_iter()
            .map(Result::unwrap)
            .all(|entry| entry.file_name() != "inspection-timeouts.json"),
        "no item is held"
    );
    // The next scheduled run checks again and, with the directory back, proceeds.
    let recovered = run(&fixture, "knowledge", false);
    assert!(calls(&recovered) > 0, "{recovered}");
    assert!(
        recovered["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|stage| stage["name"] != "host environment"),
        "{recovered}"
    );
}

#[test]
fn a_scheduled_run_defers_only_the_work_of_a_profile_that_cannot_start() {
    let fixture = reducing_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    super::stage_profiles::route_profiles(
        &fixture,
        "codex",
        &[("reduce", "reducer")],
        &[("reducer", "codex")],
    );
    configure(&fixture, Some(64), 120);
    let reducer = fixture.root().join("reducer executable");
    let saved = std::fs::read(&reducer).unwrap();
    std::fs::remove_file(&reducer).unwrap();
    let report = run(&fixture, "knowledge", false);
    let runs = report["runs"].as_array().unwrap();
    assert!(runs.iter().all(|run| run["halted"] == false), "{report}");
    assert!(
        runs.iter().any(|run| run["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "host environment"
                && stage["state"] == "failed"
                && stage["detail"]
                    .as_str()
                    .unwrap()
                    .contains("profile reducer"))),
        "{report}"
    );
    let inspected = calls(&report);
    assert!(inspected > 0, "the healthy profile keeps working: {report}");
    assert!(
        super::stage_profiles::routed_calls(&fixture)
            .iter()
            .all(|call| call["profile"] == "primary"),
        "{report}"
    );
    assert!(
        runs.iter()
            .all(|run| run["audit"].as_array().is_none_or(Vec::is_empty)),
        "the deferred reduction finishes no audit: {report}"
    );
    assert!(
        usage_paused_is_empty(
            &std::fs::read(
                fixture
                    .root()
                    .join("vault/.lorekeeper/automation-usage.json")
            )
            .unwrap()
        ),
        "{report}"
    );
    // Restored, the profile is checked again by the next run and its work completes.
    std::fs::write(&reducer, saved).unwrap();
    std::fs::set_permissions(&reducer, std::fs::Permissions::from_mode(0o755)).unwrap();
    let recovered = run(&fixture, "knowledge", false);
    assert!(
        recovered["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|run| run["audit"].as_array())
            .flatten()
            .any(|audit| audit["assessed_path"] == "wiki/concepts/large.md"),
        "{recovered}"
    );
}

/// A released probe whose host cannot start is never sent. It is withdrawn within its run, so
/// neither that run nor the ones after it keep every other subject out of the audit.
#[test]
fn a_probe_whose_host_cannot_start_leaves_the_audit_to_other_subjects() {
    let behavior = format!(
        "case \"$0\" in *reducer*) if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi;; esac\n{RECORD_BOUNDED_AUDIT}"
    );
    let fixture = reducing_audit_fixture("codex", 64, &behavior);
    super::stage_profiles::route_profiles(
        &fixture,
        "codex",
        &[("reduce", "reducer")],
        &[("reducer", "codex")],
    );
    configure(&fixture, Some(200), 120);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    run(&fixture, "knowledge", false);
    assert!(
        super::stage_profiles::routed_calls(&fixture)
            .iter()
            .any(|call| call["profile"] == "reducer"),
        "the reduction is held on its own profile"
    );
    std::fs::remove_file(fixture.root().join("reducer executable")).unwrap();
    // The held reduction is a probe candidate again: its failure is old and no failed probe's.
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let mut held: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for entry in held["entries"].as_object_mut().unwrap().values_mut() {
        let host = entry["failure"]["host"].as_object_mut().unwrap();
        host.insert("at".into(), "2026-01-01T00:00:00Z".into());
        host.remove("probe_failures");
    }
    std::fs::write(&path, serde_json::to_vec(&held).unwrap()).unwrap();
    let mut released = 0;
    for name in ["first", "second", "third"] {
        write_audit_concept(&fixture, name);
        let subject = format!("wiki/concepts/{name}.md");
        let page = fixture.root().join("vault").join(&subject);
        let body = std::fs::read_to_string(&page).unwrap()
            + &"\nEvidence clause with Unicode 한🙂 remains source scoped.\n".repeat(180);
        std::fs::write(page, body).unwrap();
        record_discovery(&fixture, &subject);
        let report = run(&fixture, "knowledge", false);
        released += report["runs"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|run| run["stages"].as_array().unwrap())
            .filter(|stage| stage["name"] == "host probe")
            .count();
        assert!(calls(&report) > 0, "{name} keeps its turn: {report}");
    }
    assert!(released > 0, "the held reduction was released as a probe");
}

#[test]
fn an_assessment_whose_host_cannot_start_is_recorded_as_unsent() {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 1\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "a-held");
    super::stage_profiles::route_profiles(
        &fixture,
        "codex",
        &[("audit", "auditor")],
        &[("auditor", "codex")],
    );
    configure(&fixture, Some(64), 120);
    std::fs::remove_file(fixture.root().join("auditor executable")).unwrap();
    let report = run(&fixture, "knowledge", false);
    let runs = report["runs"].as_array().unwrap();
    assert!(runs.iter().all(|run| run["halted"] == false), "{report}");
    assert!(
        runs.iter()
            .flat_map(|run| run["work_steps"].as_array().unwrap())
            .any(|step| step["role"] == "finalizer" && step["outcome"] == "unsent"),
        "the assessment that was never sent is in the report: {report}"
    );
}

#[test]
fn discovery_and_selected_requests_whose_host_cannot_start_are_recorded_as_unsent() {
    let unsent = |report: &serde_json::Value, role: &str| {
        report["runs"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|run| run["work_steps"].as_array().unwrap())
            .any(|step| step["role"] == role && step["outcome"] == "unsent")
    };
    // An audit subject without discovery.
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 1\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    let concepts = fixture.root().join("vault/wiki/concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    std::fs::write(
        concepts.join("undiscovered.md"),
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md"),
    )
    .unwrap();
    // An oversized extraction, which records discovery before planning its Work.
    let (extraction, _) = progressive_extraction_fixture("codex", RECORD_AUDIT, 2, 65536, 16384);
    let config = std::fs::read_to_string(&extraction.config)
        .unwrap()
        .replace(
            "max_input_bytes: 65536, max_result_bytes: 16384",
            "max_input_bytes: 65536, max_result_bytes: 1024",
        );
    std::fs::write(&extraction.config, config).unwrap();
    let source = "Transactional outbox commits an event with its state change.\n\n".repeat(2000);
    let vault = extraction.root().join("vault");
    let queue = vault.join(".lorekeeper/queue");
    let task = lk_queue::QueueLlmClient::new(queue.clone()).build_task(
        "ext",
        lk_queue::TaskKind::ExtractConcepts,
        lk_queue::ExtractConceptsRequest {
            concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
            rss_original: None,
            text: source.clone(),
            source_id: "notes".into(),
            source_type: lk_core::config::SourceType::Manual,
            date: jiff::civil::date(2026, 10, 20),
            focus: None,
            locale: lk_core::i18n::Locale::En,
            categories: Vec::new(),
            target: lk_queue::TaskTarget {
                vault_path: "wiki/documents/source.md".into(),
                kind: lk_queue::TargetKind::DocumentConcepts,
                anchor: "## Related Concepts".into(),
            },
        },
    );
    std::fs::write(vault.join("wiki/documents/source.md"), format!("---\ntype: document\ntitle: Source\nllm_inputs:\n  concepts: {}\n---\n## Summary\nSource observation.\n\n## Content\n{source}\n\n## Related Concepts\n", task.cache_hash)).unwrap();
    std::fs::write(
        queue.join("fixture.jsonl"),
        serde_json::to_string(&task).unwrap() + "\n",
    )
    .unwrap();
    // A full-context extraction sent whole.
    let (selected, _) = progressive_extraction_fixture("codex", RECORD_AUDIT, 0, 65536, 16384);
    let config = std::fs::read_to_string(&selected.config).unwrap().replace(
        "work: {extraction_context: progressive}",
        "work: {extraction_context: full-context}",
    );
    std::fs::write(&selected.config, config).unwrap();
    for (fixture, operation, stage, role) in [
        (&fixture, "knowledge", "discovery", "discovery"),
        (&extraction, "process", "discovery", "discovery"),
        (&selected, "process", "extraction", "finalizer"),
    ] {
        super::stage_profiles::route_profiles(
            fixture,
            "codex",
            &[(stage, "routed")],
            &[("routed", "codex")],
        );
        configure(fixture, Some(64), 120);
        std::fs::remove_file(fixture.root().join("routed executable")).unwrap();
        let report = run(fixture, operation, false);
        assert!(
            report["runs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|run| run["halted"] == false),
            "{operation} {stage}: {report}"
        );
        assert!(
            unsent(&report, role),
            "{operation} {stage}: the request that was never sent is in the report: {report}"
        );
    }
}

#[test]
fn a_scheduled_run_defers_a_profile_whose_host_cannot_start_at_its_first_call() {
    // Each passes the preflight's metadata check, which only finds the executable; the last
    // also answers the whole preflight, then cannot start for its first semantic call.
    for (form, broken) in [
        (
            "unsupported version",
            "#!/bin/sh\necho 'codex-cli 0.0.1'\n".to_owned(),
        ),
        (
            "missing interpreter",
            "#!/nonexistent/lorekeeper-test-interpreter\n".to_owned(),
        ),
        ("lost after its preflight", String::new()),
    ] {
        let fixture = reducing_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
        super::stage_profiles::route_profiles(
            &fixture,
            "codex",
            &[("reduce", "reducer")],
            &[("reducer", "codex")],
        );
        configure(&fixture, Some(64), 120);
        let reducer = fixture.root().join("reducer executable");
        let saved = std::fs::read(&reducer).unwrap();
        let broken = if broken.is_empty() {
            let script = String::from_utf8(saved.clone()).unwrap();
            let (shebang, rest) = script.split_once('\n').unwrap();
            // The second of the two server listings, which run at once, takes it away. The shell
            // itself decides which is second: uutils `mkdir` can succeed for both.
            format!(
                "{shebang}\ncase \"$*\" in *'mcp list --json') (set -C; : > \"$0.listed\") 2>/dev/null || chmod -x \"$0\" ;; esac\n{rest}"
            )
        } else {
            broken
        };
        std::fs::write(&reducer, broken).unwrap();
        let report = run(&fixture, "knowledge", false);
        let runs = report["runs"].as_array().unwrap();
        assert!(
            runs.iter().all(|run| run["halted"] == false),
            "{form}: {report}"
        );
        assert!(
            runs.iter()
                .any(|run| run["stages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|stage| stage["name"] == "host environment"
                        && stage["state"] == "failed"
                        && stage["detail"]
                            .as_str()
                            .unwrap()
                            .contains("profile reducer"))),
            "{form}: {report}"
        );
        assert!(
            calls(&report) > 0,
            "{form}: the healthy profile keeps working: {report}"
        );
        assert!(
            usage_paused_is_empty(
                &std::fs::read(
                    fixture
                        .root()
                        .join("vault/.lorekeeper/automation-usage.json")
                )
                .unwrap()
            ),
            "{form}: {report}"
        );
        // Replaced by a supported host, the profile is checked again and its work completes.
        std::fs::write(&reducer, saved).unwrap();
        let mut permissions = std::fs::metadata(&reducer).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&reducer, permissions).unwrap();
        let recovered = run(&fixture, "knowledge", false);
        assert!(
            recovered["runs"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|run| run["audit"].as_array())
                .flatten()
                .any(|audit| audit["assessed_path"] == "wiki/concepts/large.md"),
            "{form}: {recovered}"
        );
    }
}

#[test]
fn a_knowledge_hold_of_a_profile_no_longer_used_gets_a_turn_beside_new_subjects() {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_BOUNDED_AUDIT}");
    let fixture = bounded_audit_fixture("codex", 1, &behavior);
    configure(&fixture, Some(20), 60);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    let first = run(&fixture, "knowledge", false);
    assert_eq!(calls(&first), 1, "{first}");
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    // The held request's host is a profile ordinary work no longer uses, so no answer of
    // ordinary work releases it: only a probe can.
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let mut held: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let node = held["entries"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    held["entries"][&node]["failure"]["host"]["profile"] = "retired".into();
    std::fs::write(&path, serde_json::to_vec(&held).unwrap()).unwrap();
    let work = held["work_id"].as_str().unwrap().to_owned();
    let probed = || {
        bounded_calls(&fixture)
            .iter()
            .any(|row| row["work_id"] == work.as_str() && row["node_id"] == node.as_str())
    };
    let mut runs = 0;
    while !probed() {
        runs += 1;
        assert!(
            runs <= 2,
            "the held request waits at most one run for its turn"
        );
        write_audit_concept(&fixture, &format!("fresh-{runs}"));
        let report = run(&fixture, "knowledge", false);
        assert_eq!(calls(&report), 1, "{report}");
    }
    // The probe answered through the current profile while the retired one never did: the
    // settled request is not inherited as a probe again.
    let ledger = fixture
        .root()
        .join("vault/.lorekeeper/queue/host-answers.json");
    write_audit_concept(&fixture, "after");
    run(&fixture, "knowledge", false);
    let answers: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    assert!(answers.get("probe").is_none(), "{answers}");
    assert!(
        bounded_calls(&fixture)
            .iter()
            .any(|row| row["node_id"] != node.as_str()),
        "recovery does not take every turn from new subjects"
    );
}

/// Amending an observation beneath a held reduction leaves the hold and its Work standing while
/// another reduction of that Work becomes the ready one. A recovery turn released for the held
/// reduction is not spent on that other node: it passes to the next held request.
#[test]
fn a_recovery_turn_passes_over_a_held_reduction_its_work_no_longer_readies() {
    let behavior = format!(
        "if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{}",
        RECORD_BOUNDED_AUDIT.replace(
            "        row['child_count']=len(request['children'])\n",
            "        row['child_count']=len(request['children'])\n        if (root/'fail-root').exists() and node_id==cli('work','status',work_id)['root_node']: raise SystemExit(7)\n",
        )
    );
    let fixture = reducing_audit_fixture("codex", 64, &behavior);
    bound_below_inspection_frontier(&fixture);
    configure(&fixture, Some(200), 120);
    let json = |args: &[&str]| -> serde_json::Value {
        let output = fixture.command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let recovery_due = |drains: &[&str]| {
        let ledger = fixture
            .root()
            .join("vault/.lorekeeper/queue/host-answers.json");
        let mut answers: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
        answers["recovery_due"] = serde_json::json!(drains);
        answers.as_object_mut().unwrap().remove("probe");
        std::fs::write(&ledger, serde_json::to_vec(&answers).unwrap()).unwrap();
    };
    std::fs::write(fixture.root().join("fail-root"), "").unwrap();
    // The assessment of the frontier its first reduction leaves fails too, so the root is sent.
    std::fs::write(fixture.root().join("audit-response-mode"), "exit").unwrap();
    run(&fixture, "knowledge", false);
    std::fs::remove_file(fixture.root().join("audit-response-mode")).unwrap();
    std::fs::remove_file(fixture.root().join("fail-root")).unwrap();
    let held = || {
        walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_name() == "inspection-timeouts.json")
            .map(|entry| entry.into_path())
            .collect::<Vec<_>>()
    };
    let large = held().remove(0);
    let work = large
        .parent()
        .and_then(|path| path.file_name())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let root = json(&["work", "status", &work])["root_node"]
        .as_str()
        .unwrap()
        .to_owned();
    // Another subject's inspection is held by the same host.
    write_audit_concept(&fixture, "other");
    let page = fixture.root().join("vault/wiki/concepts/other.md");
    let body = std::fs::read_to_string(&page).unwrap()
        + &"\nEvidence clause with Unicode 한🙂 remains source scoped.\n".repeat(180);
    std::fs::write(page, body).unwrap();
    record_discovery(&fixture, "wiki/concepts/other.md");
    recovery_due(&[]);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    run(&fixture, "knowledge", false);
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    // Only a probe retries either, and the reduction's is the older one.
    let mut other = None;
    for path in held() {
        let mut attempts: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let reduction = attempts["work_id"] == work.as_str();
        let entries = attempts["entries"].as_object_mut().unwrap();
        for (node, entry) in entries.iter_mut() {
            let host = entry["failure"]["host"].as_object_mut().unwrap();
            host.insert("profile".into(), "retired".into());
            let at = if reduction {
                "2026-01-01T00:00:00Z"
            } else {
                other.get_or_insert_with(|| node.clone());
                "2026-01-02T00:00:00Z"
            };
            host.insert("at".into(), at.into());
            host.remove("probe_failures");
        }
        if reduction {
            assert!(entries.contains_key(&root), "{entries:?}");
        }
        std::fs::write(&path, serde_json::to_vec(&attempts).unwrap()).unwrap();
    }
    let other = other.expect("the other subject's inspection is held");
    // Amend an observation beneath a completed child reduction of the held root.
    let rows = bounded_calls(&fixture);
    let leaf = rows
        .iter()
        .find(|row| row["work_id"] == work.as_str() && row["kind"] == "inspect")
        .unwrap()["node_id"]
        .as_str()
        .unwrap();
    let request = json(&["work", "read", &work, leaf]);
    let observation = fixture.root().join("amended.json");
    std::fs::write(
        &observation,
        serde_json::to_vec(&serde_json::json!({
            "work_id": work, "node_id": leaf, "input_revision": request["input_revision"],
            "summary": format!("An amended observation of this exact request. {}", "q".repeat(550)),
            "findings": [], "source_questions": [], "unresolved": [], "resolutions": [],
        }))
        .unwrap(),
    )
    .unwrap();
    json(&["work", "record", "--file", observation.to_str().unwrap()]);
    let ready = json(&["work", "status", &work, "--limit", "100"])["ready"].clone();
    assert!(
        ready.as_array().is_some_and(|ready| !ready.is_empty())
            && !ready.as_array().unwrap().contains(&root.clone().into()),
        "another reduction is ready in place of the held one: {ready}"
    );
    recovery_due(&["audit"]);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 64", "max_calls: 1"),
    )
    .unwrap();
    let sent = bounded_calls(&fixture).len();
    let report = run(&fixture, "knowledge", false);
    let sent = bounded_calls(&fixture).split_off(sent);
    assert_eq!(calls(&report), 1, "{report}");
    assert!(
        sent.len() == 1 && sent[0]["node_id"] == other.as_str(),
        "the turn retries the next held request, not {ready}: {sent:?}"
    );
}

/// A released probe whose hold settles without its call still owes the recovery turn: here its
/// subject publishes the assessment its Work already sealed, and the next held request takes the
/// turn in the same run, ahead of ordinary work.
#[test]
fn a_probe_settled_without_its_call_passes_the_turn_to_the_next_hold() {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_AUDIT}");
    let fixture = Fixture::new("codex", 30, &behavior);
    configure(&fixture, Some(64), 120);
    let json = |args: &[&str]| -> serde_json::Value {
        let output = fixture.command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let write = |name: &str, value: serde_json::Value| {
        let path = fixture.root().join(name);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (sealed, held) = ("wiki/concepts/sealed.md", "wiki/concepts/held.md");
    write_audit_concept(&fixture, "sealed");
    write_audit_concept(&fixture, "held");
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    run(&fixture, "knowledge", false);
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    // Both assessments are held for a profile ordinary work no longer uses, the sealed
    // subject's the later.
    let attempts = fixture
        .root()
        .join("vault/.lorekeeper/audit-preparation-attempts");
    let mut subjects = Vec::new();
    for entry in std::fs::read_dir(&attempts).unwrap() {
        let path = entry.unwrap().path();
        let mut attempt: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(attempt["key"]["stage"], "audit-assessment", "{attempt}");
        let subject = attempt["subject"].as_str().unwrap().to_owned();
        let host = attempt["disposition"]["failure"]["host"]
            .as_object_mut()
            .unwrap();
        host.insert("profile".into(), "retired".into());
        let at = if subject == sealed {
            "2026-01-02T00:00:00Z"
        } else {
            "2026-01-01T00:00:00Z"
        };
        host.insert("at".into(), at.into());
        host.remove("probe_failures");
        std::fs::write(&path, serde_json::to_vec(&attempt).unwrap()).unwrap();
        subjects.push(subject);
    }
    subjects.sort();
    assert_eq!(subjects, [held, sealed]);
    // The later hold's subject is completed by hand through its Work, sealed but unpublished.
    let work = &observe_audit_work(&fixture, sealed);
    let candidate = json(&["wiki", "audit-plan", "--path", sealed])["candidates"][0].clone();
    let assessment = write(
        "assessment.json",
        serde_json::json!({"assessments": [{
            "path": sealed, "file_revision": candidate["file_revision"],
            "input_revision": candidate["input_revision"], "disposition": "reviewed",
            "reason": "The Work's exact reads were completed by hand.", "reviews": [],
        }]}),
    );
    json(&["work", "finish", work, "--file", &assessment]);
    write_audit_concept(&fixture, "ordinary");
    // No host has answered, so recovery is owed through a ledger written for that.
    std::fs::write(
        fixture
            .root()
            .join("vault/.lorekeeper/queue/host-answers.json"),
        serde_json::to_vec(&serde_json::json!({
            "schema": "host-answers-v1", "answers": {}, "recovery_due": ["audit"],
        }))
        .unwrap(),
    )
    .unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        "  default_profile: primary\n  work: {max_calls: 1}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let report = run(&fixture, "knowledge", false);
    let first = &report["runs"][0];
    assert_eq!(first["semantic_calls"], 1, "{report}");
    assert!(
        first["stages"].as_array().unwrap().iter().any(|stage| {
            stage["name"] == "host probe"
                && stage["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("settled without its call"))
        }),
        "the settled probe is replaced in the run that published its subject: {report}"
    );
    let assessed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join("maintain-command")).unwrap())
            .unwrap();
    assert_eq!(
        assessed,
        serde_json::json!([held]),
        "the turn the settled probe owed retries the next hold: {report}"
    );
    assert_eq!(std::fs::read_dir(&attempts).unwrap().count(), 0, "{report}");
}

/// A serial turn sends a released probe's node alone wherever it stands among the ready nodes,
/// and records the reply under that node rather than the first ready one.
#[test]
fn a_serial_probe_of_a_later_ready_node_records_its_observation() {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_BOUNDED_AUDIT}");
    let fixture = bounded_audit_fixture("codex", 64, &behavior);
    let serial = std::fs::read_to_string(&fixture.config).unwrap();
    // One wave fails every ready node, so each holds its own request.
    std::fs::write(
        &fixture.config,
        serial.replace("max_calls: 64}", "max_calls: 64, max_parallel: 2}"),
    )
    .unwrap();
    configure(&fixture, Some(20), 60);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    run(&fixture, "knowledge", false);
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 64, max_parallel: 2}", "max_calls: 64}"),
    )
    .unwrap();
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let mut held: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let work = held["work_id"].as_str().unwrap().to_owned();
    let status = fixture
        .command()
        .args(["work", "status", &work, "--limit", "100"])
        .output()
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let ready = status["ready"].as_array().unwrap();
    assert!(ready.len() >= 2, "{status}");
    // The latest hold is released first; make it a node that does not lead the ready list.
    let probe = ready[1].as_str().unwrap().to_owned();
    let nodes = held["entries"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    assert!(nodes.contains(&probe), "{held}");
    for node in &nodes {
        let host = &mut held["entries"][node]["failure"]["host"];
        host["profile"] = "retired".into();
        if *node != probe {
            host["at"] = "2026-01-01T00:00:00Z".into();
        }
    }
    std::fs::write(&path, serde_json::to_vec(&held).unwrap()).unwrap();
    run(&fixture, "knowledge", false);
    assert!(
        path.with_file_name("nodes")
            .join(format!("{probe}.json"))
            .exists(),
        "the probe's reply is recorded under its own node"
    );
}

#[test]
fn a_probe_reaches_its_node_while_a_sibling_of_the_same_subject_is_held() {
    for legacy in [false, true] {
        a_probe_reaches_its_node_while_a_sibling_of_the_same_subject_is_held_for(legacy);
    }
}

fn a_probe_reaches_its_node_while_a_sibling_of_the_same_subject_is_held_for(legacy: bool) {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_BOUNDED_AUDIT}");
    let fixture = bounded_audit_fixture("codex", 64, &behavior);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 64}", "max_calls: 64, max_parallel: 2}");
    std::fs::write(&fixture.config, config).unwrap();
    configure(&fixture, Some(20), 60);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    run(&fixture, "knowledge", false);
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    // Both nodes of one subject failed in one wave. Their host is a profile ordinary work no
    // longer uses, so only a probe releases either.
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let mut held: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let nodes = held["entries"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    assert!(nodes.len() >= 2, "{held}");
    for node in &nodes {
        if legacy {
            // A timeout counted before timeouts became unanswered failures kept neither its
            // engine nor its time.
            let request_revision = held["entries"][node]["request_revision"].clone();
            held["entries"][node] = serde_json::json!({"kind": "timeout", "request_revision": request_revision, "count": 1});
        } else {
            held["entries"][node]["failure"]["host"]["profile"] = "retired".into();
        }
    }
    std::fs::write(&path, serde_json::to_vec(&held).unwrap()).unwrap();
    let work = held["work_id"].as_str().unwrap().to_owned();
    let before = bounded_calls(&fixture).len();
    for _ in 0..2 {
        run(&fixture, "knowledge", false);
    }
    assert!(
        bounded_calls(&fixture)[before..].iter().any(|row| {
            row["work_id"] == work.as_str()
                && nodes.iter().any(|node| row["node_id"] == node.as_str())
        }),
        "the released node is sent although its sibling is still held"
    );
}

#[test]
fn a_ledger_probe_whose_hold_was_renewed_is_retired() {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_BOUNDED_AUDIT}");
    let fixture = bounded_audit_fixture("codex", 1, &behavior);
    configure(&fixture, Some(20), 60);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    run(&fixture, "knowledge", false);
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let held: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let (node, entry) = held["entries"].as_object().unwrap().iter().next().unwrap();
    let failed_at: jiff::Timestamp = entry["failure"]["host"]["at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // The ledger still names the hold as released at an earlier failure, which the hold has
    // since renewed: it releases no current request.
    let ledger = fixture
        .root()
        .join("vault/.lorekeeper/queue/host-answers.json");
    let mut answers: serde_json::Value = std::fs::read(&ledger).map_or_else(
        |_| serde_json::json!({"schema": "host-answers-v1", "answers": {}}),
        |raw| serde_json::from_slice(&raw).unwrap(),
    );
    answers["probe"] = serde_json::json!({
        "identity": {"store": "inspection", "work_id": held["work_id"], "node_id": node},
        "engine": "codex",
        "host": {"profile": "0".repeat(64), "at": (failed_at - jiff::SignedDuration::from_hours(1)).to_string()},
    });
    std::fs::write(&ledger, serde_json::to_vec(&answers).unwrap()).unwrap();
    write_audit_concept(&fixture, "fresh");
    let report = run(&fixture, "knowledge", false);
    let probe = serde_json::from_slice::<serde_json::Value>(&std::fs::read(&ledger).unwrap())
        .unwrap()
        .get("probe")
        .cloned();
    assert_ne!(
        probe.as_ref(),
        Some(&answers["probe"]),
        "a probe whose hold was renewed does not outlive it: {report}"
    );
}

#[test]
fn an_audit_probe_outside_the_current_audit_scope_is_withdrawn() {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_BOUNDED_AUDIT}");
    let fixture = bounded_audit_fixture("codex", 1, &behavior);
    configure(&fixture, Some(20), 60);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    let first = run(&fixture, "knowledge", false);
    assert_eq!(calls(&first), 1, "{first}");
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "inspection-timeouts.json")
        .unwrap()
        .into_path();
    let mut held: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let node = held["entries"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    held["entries"][&node]["failure"]["host"]["profile"] = "retired".into();
    std::fs::write(&path, serde_json::to_vec(&held).unwrap()).unwrap();
    // The held concept subject is still current, but the audit no longer admits concepts.
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let scoped = config.replace("subjects: [concept, document]", "subjects: [document]");
    assert_ne!(scoped, config, "the fixture configures graph settings");
    std::fs::write(&fixture.config, scoped).unwrap();
    let ledger = fixture
        .root()
        .join("vault/.lorekeeper/queue/host-answers.json");
    let probe = || {
        std::fs::read(&ledger)
            .ok()
            .map(|raw| serde_json::from_slice::<serde_json::Value>(&raw).unwrap())
            .and_then(|ledger| ledger.get("probe").cloned())
    };
    let mut released = false;
    for _ in 0..2 {
        let report = run(&fixture, "knowledge", false);
        released |= report["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "host probe");
        assert_eq!(
            probe(),
            None,
            "a probe the audit cannot admit does not stay released: {report}"
        );
    }
    assert!(released, "the recovery turn released the hold");
}

fn configure(fixture: &Fixture, calls: Option<usize>, seconds: u64) {
    let calls = calls.map_or_else(|| "null".to_owned(), |calls| calls.to_string());
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "execution:\n",
        &format!("execution:\n  automation: {{process_schedule: '0,15,30,45 * * * *', max_calls_per_day: {calls}, max_run_seconds: {seconds}}}\n"),
    );
    std::fs::write(&fixture.config, config).unwrap();
}

fn run(fixture: &Fixture, operation: &str, resume: bool) -> serde_json::Value {
    let mut command = fixture.command();
    command.args(["run", operation, "--scheduled", "--json"]);
    if resume {
        command.arg("--resume");
    }
    let output = command.output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn calls(report: &serde_json::Value) -> u64 {
    report["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["semantic_calls"].as_u64().unwrap())
        .sum()
}

fn usage(fixture: &Fixture) -> serde_json::Value {
    serde_json::from_slice(
        &std::fs::read(
            fixture
                .root()
                .join("vault/.lorekeeper/automation-usage.json"),
        )
        .unwrap(),
    )
    .unwrap()
}

fn status(fixture: &Fixture) -> serde_json::Value {
    let path = fixture
        .root()
        .join("vault/.lorekeeper/automation-usage.json");
    let before = std::fs::read(&path).unwrap();
    let output = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["data"]["automation"]
        .clone()
}

#[test]
fn a_scheduled_audit_outside_its_hours_ends_before_the_vault_and_a_resume_runs() {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 1\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "first");
    record_discovery(&fixture, "wiki/concepts/first.md");
    configure(&fixture, Some(256), 60);
    let later = |hours: i64| {
        (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(hours))
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%H:%M")
            .to_string()
    };
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace(
            "automation: {",
            &format!(
                "automation: {{knowledge_hours: '{}-{}', ",
                later(2),
                later(3)
            ),
        )
        .replace("vault:\n", "vault:\n  timezone: UTC\n");
    std::fs::write(&fixture.config, config).unwrap();
    let closed = run(&fixture, "knowledge", false);
    assert_eq!(closed["stop_reason"], "outside-hours", "{closed}");
    assert_eq!(closed["ok"], true, "{closed}");
    assert_eq!(closed["runs"], serde_json::json!([]));
    assert_eq!(calls(&run(&fixture, "knowledge", true)), 1);
}

#[test]
fn scheduled_invocation_limit_survives_completed_audit_batch_boundaries() {
    for daily_limit in [Some(256), None] {
        let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
        let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
            "  default_profile: primary\n",
            "  default_profile: primary\n  work: {max_calls: 1}\n",
        ) + "graph:\n  audit:\n    batch_size: 1\n    subjects: [concept, document]\n";
        std::fs::write(&fixture.config, config).unwrap();
        for name in ["first", "second"] {
            write_audit_concept(&fixture, name);
            record_discovery(&fixture, &format!("wiki/concepts/{name}.md"));
        }
        configure(&fixture, daily_limit, 60);
        let report = run(&fixture, "knowledge", false);
        assert_eq!(calls(&report), 1, "{report}");
        assert_eq!(report["stop_reason"], "automation-limit", "{report}");
        let runs = report["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "{report}");
        assert_eq!(runs[0]["audit"].as_array().unwrap().len(), 1);
        assert_eq!(runs[1]["automation"]["stop"], "run-limit");
        assert_eq!(runs[1]["halted"], false);
        assert_eq!(usage(&fixture)["reserved_calls"], 1);
        assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
        let snapshot = status(&fixture);
        assert_eq!(
            snapshot["usage"]["max_calls_per_day"],
            serde_json::json!(daily_limit)
        );
        assert_eq!(
            snapshot["usage"]["remaining_calls"],
            serde_json::json!(daily_limit.map(|limit| limit - 1))
        );
        assert_eq!(
            runs[0]["automation"]["max_calls_per_day"],
            serde_json::json!(daily_limit)
        );
    }
}

#[test]
fn scheduled_jobs_share_allowance_across_restarts_and_operations() {
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    configure(&fixture, Some(2), 60);
    let first = run(&fixture, "knowledge", false);
    assert_eq!(calls(&first), 2, "{first}");
    assert_eq!(usage(&fixture)["reserved_calls"], 2);
    let snapshot = status(&fixture);
    assert_eq!(snapshot["state"], "available");
    assert_eq!(snapshot["usage"]["reserved_calls"], 2);
    assert_eq!(snapshot["usage"]["remaining_calls"], 0);
    fixture.ingest();
    let second = run(&fixture, "process", false);
    assert_eq!(calls(&second), 0, "{second}");
    assert_eq!(second["stop_reason"], "automation-limit", "{second}");
    assert_eq!(second["runs"][0]["automation"]["stop"], "day-limit");
    assert_eq!(second["runs"][0]["queue_planning"]["attempts"], 0);
    assert!(
        second["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| {
                stage["name"] == "queue planning"
                    && stage["state"] == "skipped"
                    && stage["skip_reason"] == "call-allowance-spent"
            })
    );
    assert_eq!(usage(&fixture)["reserved_calls"], 2);
}

#[test]
fn a_spent_run_reconciles_again_only_for_a_changed_page_or_a_staged_result() {
    fn state<'a>(report: &'a serde_json::Value, name: &str) -> Option<&'a str> {
        report["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .rfind(|stage| stage["name"] == name)
            .map(|stage| stage["state"].as_str().unwrap())
    }
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    configure(&fixture, Some(1), 60);
    write_audit_concept(&fixture, "first");
    let vault = fixture.root().join("vault");
    let citing = vault.join("wiki/documents/citing.md");
    std::fs::create_dir_all(citing.parent().unwrap()).unwrap();
    std::fs::write(
        &citing,
        "---\ntype: document\ntitle: Citing\n---\n# Citing\n\n[first](../concepts/first.md)\n",
    )
    .unwrap();
    fixture.ingest();
    assert_eq!(calls(&run(&fixture, "knowledge", false)), 1);
    let assert_cited = |count: usize| {
        let concept = std::fs::read_to_string(vault.join("wiki/concepts/first.md")).unwrap();
        assert!(
            concept.contains(&format!("source_count: {count}")),
            "{concept}"
        );
    };
    assert_cited(1);

    // A page written moments ago cannot be told from a later write, so the first runs reconcile.
    let assert_settles = |operation: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let report = run(&fixture, operation, false);
            if state(&report, "reconciliation") == Some("skipped") {
                assert_eq!(state(&report, "backlinks-sync"), None, "{report}");
                assert_eq!(state(&report, "queue completion"), Some("failed"));
                assert_eq!(report["stop_reason"], "automation-limit", "{report}");
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{report}");
        }
    };
    assert_settles("process");
    assert_settles("knowledge");

    std::fs::remove_file(citing).unwrap();
    run(&fixture, "process", false);
    assert_cited(0);
    assert_settles("process");

    fixture.stage_summaries();
    let report = run(&fixture, "process", false);
    assert_ne!(
        report["runs"][0]["queue_application"]["applied"], 0,
        "{report}"
    );
}

#[test]
fn a_run_left_with_only_held_work_reads_an_unchanged_vault_no_further() {
    let fixture = Fixture::new("codex", 30, "exit 97");
    configure(&fixture, Some(50), 60);
    fixture.ingest();
    let has = |report: &serde_json::Value, name: &str| {
        report["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == name)
    };
    // A page written moments ago cannot be told from a later write, so the first runs reconcile.
    let deadline = Instant::now() + Duration::from_secs(30);
    let settled = loop {
        let report = run(&fixture, "process", false);
        if has(&report, "reconciliation") {
            break report;
        }
        assert!(Instant::now() < deadline, "{report}");
    };
    for stage in ["schema", "backlinks-sync", "wiki refresh", "graph lint"] {
        assert!(!has(&settled, stage), "{stage}: {settled}");
    }
    assert_eq!(settled["stop_reason"], "deferred", "{settled}");
    assert!(
        has(&settled, "queue dependencies"),
        "the held work is still planned, so one that came due is sent: {settled}"
    );

    std::fs::write(
        fixture.root().join("vault/wiki/documents/written.md"),
        "---\ntype: document\ntitle: Written\n---\nAn authored page.\n",
    )
    .unwrap();
    assert!(has(&run(&fixture, "process", false), "backlinks-sync"));
}

#[test]
fn a_single_knowledge_batch_with_an_unreviewed_subject_exits_incomplete() {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 1\n    subjects: [concept]\n";
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["first", "second"] {
        write_audit_concept(&fixture, name);
    }

    let (output, report) = fixture.run("knowledge");
    assert_eq!(report["audit_progress"]["after"]["reviewed_current"], 1);
    assert_eq!(report["audit_progress"]["after"]["unreviewed"], 1);
    assert_eq!(
        (output.status.success(), report["ok"].as_bool()),
        (false, Some(false)),
        "one assessed subject does not settle the invocation: {report}"
    );

    let (output, report) = fixture.run("knowledge");
    assert_eq!(report["audit_progress"]["after"]["unreviewed"], 0);
    assert!(output.status.success(), "{report}");
    assert_eq!(report["ok"], true);
}

#[test]
fn spent_audit_coverage_distinguishes_unreadable_from_readable_backlog() {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    configure(&fixture, Some(1), 60);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "first");
    assert_eq!(calls(&run(&fixture, "knowledge", false)), 1);

    let subject = "wiki/documents/due.md";
    let document = fixture.root().join("vault").join(subject);
    std::fs::create_dir_all(document.parent().unwrap()).unwrap();
    for (markers, reason, unreadable) in [
        ("{summary: pending}", "unfinished summary", false),
        ("[invalid]", "llm_inputs markers cannot be read", true),
    ] {
        std::fs::write(
            &document,
            format!(
                "---\ntype: document\ntitle: Due\nllm_inputs: {markers}\n---\n# Due\n\n## Summary\n"
            ),
        )
        .unwrap();
        let preview = execution_json(
            &fixture,
            &["wiki", "audit-plan", "--ready", "--path", subject],
        );
        let expected = &preview["readiness"]["deferred"][0]["reasons"];
        assert_eq!(
            *expected,
            serde_json::json!([format!("{subject}: {reason}")])
        );
        let report = run(&fixture, "knowledge", false);
        let batch = &report["runs"][0];
        assert_eq!(calls(&report), 0, "{report}");
        assert_eq!(report["ok"], false, "{report}");
        assert_eq!(batch["audit_progress"]["after"]["unreviewed"], 1);
        assert_eq!(batch["audit_deferred"][0]["reasons"], *expected);
        assert_eq!(
            batch["stages"].as_array().unwrap().iter().any(|stage| {
                stage["name"] == "audit final dependencies" && stage["state"] == "failed"
            }),
            unreadable,
            "only unreadable inputs fail the spent coverage check: {report}"
        );
    }
}

#[test]
fn spent_knowledge_allowance_reports_fresh_completion_without_a_failed_stage() {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    configure(&fixture, Some(1), 60);
    write_audit_concept(&fixture, "first");
    assert_eq!(calls(&run(&fixture, "knowledge", false)), 1);

    for outstanding in [false, true] {
        if outstanding {
            write_audit_concept(&fixture, "second");
        }
        let report = run(&fixture, "knowledge", false);
        let batch = &report["runs"][0];
        assert_eq!(calls(&report), 0, "{report}");
        assert_eq!(batch["ok"], !outstanding, "{report}");
        assert_eq!(
            batch["audit_progress"]["after"]["unreviewed"],
            usize::from(outstanding)
        );
        assert_eq!(
            batch["automation"]["stop"],
            if outstanding {
                serde_json::json!("day-limit")
            } else {
                serde_json::Value::Null
            }
        );
        assert!(
            batch["stages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|stage| stage["state"] != "failed"),
            "{report}"
        );
    }
    assert_eq!(usage(&fixture)["reserved_calls"], 1);
}

#[test]
fn duration_spent_during_host_preflight_skips_native_invocation_preparation() {
    for wave in [false, true] {
        let fixture = if wave {
            queue_quantum_fixture(RECORD_BOUNDED_AUDIT, 4, 2, None, 2, 3000)
        } else {
            let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
            write_audit_concept(&fixture, "due");
            fixture
        };
        configure(&fixture, Some(8), 3);
        let hook = fixture.root().join("on-version");
        std::fs::write(
            &hook,
            "#!/bin/sh\ntouch \"$TEST_EXECUTION_ROOT/version-checked\"\nsleep 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let report = run(&fixture, if wave { "process" } else { "knowledge" }, false);
        let batch = &report["runs"][0];
        assert!(fixture.root().join("version-checked").is_file(), "{report}");
        assert_eq!(calls(&report), 0, "{report}");
        assert_eq!(batch["automation"]["stop"], "run-duration", "{report}");
        assert!(
            batch["stages"].as_array().unwrap().iter().any(|stage| {
                stage["name"] == "native invocation preparation"
                    && stage["skip_reason"] == "call-allowance-spent"
            }),
            "{report}"
        );
        assert_eq!(batch["automation"]["reserved_calls"], 0);
        assert!(!fixture.root().join("arguments").exists());
    }
}

#[test]
fn scheduled_tool_enabled_failure_holds_its_request_without_pausing_or_refunding_calls() {
    for bounded in [false, true] {
        let (fixture, subject) = if bounded {
            let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
            std::fs::write(fixture.root().join("audit-response-mode"), "exit").unwrap();
            (fixture, "wiki/concepts/large.md")
        } else {
            let fixture = Fixture::new("codex", 30, "exit 7");
            write_audit_concept(&fixture, "stable");
            (fixture, "wiki/concepts/stable.md")
        };
        assert_tool_enabled_failure_hold(&fixture, subject);
    }
}

#[test]
fn a_subject_settled_during_another_subjects_discovery_is_not_assessed_again() {
    let settle = r#"if request.get('kind')=='audit-discovery':
    settle=root/'settle-during-discovery'
    if settle.exists():
        path=settle.read_text()
        settle.unlink()
        lore=os.environ['LORE_BIN']
        candidate=json.loads(subprocess.check_output([lore,'wiki','audit-plan','--path',path]))['candidates'][0]
        assessment=root/'settled.json'
        assessment.write_text(json.dumps({'assessments':[{'path':path,'file_revision':candidate['file_revision'],
            'input_revision':candidate['input_revision'],'disposition':'reviewed',
            'reason':'Settled by hand during discovery.','reviews':[]}]}))
        subprocess.check_call([lore,'wiki','audit-record','--file',str(assessment)])
"#;
    let host = RECORD_AUDIT.replacen(
        "if request.get('kind')=='audit-discovery':\n",
        &format!("{settle}if request.get('kind')=='audit-discovery':\n"),
        1,
    );
    assert_ne!(host, RECORD_AUDIT);
    let fixture = Fixture::new("codex", 30, &host);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "settled");
    let concepts = fixture.root().join("vault/wiki/concepts");
    std::fs::write(
        concepts.join("undiscovered.md"),
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
            .replace("Unlinked note", "undiscovered")
            .replace("unlinked-note", "undiscovered"),
    )
    .unwrap();
    let settled = "wiki/concepts/settled.md";
    std::fs::write(fixture.root().join("settle-during-discovery"), settled).unwrap();

    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(
        !fixture.root().join("settle-during-discovery").exists(),
        "the discovery ran: {report}"
    );
    let assessed: Vec<String> =
        serde_json::from_slice(&std::fs::read(fixture.root().join("maintain-command")).unwrap())
            .unwrap();
    assert!(
        !assessed.iter().any(|path| path == settled),
        "a subject a writer settled is not sent again: {assessed:?} {report}"
    );
    let receipts: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            fixture
                .root()
                .join("vault/.lorekeeper/knowledge-audit.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        receipts["entries"][settled]["reason"], "Settled by hand during discovery.",
        "{receipts}"
    );
}

#[test]
fn a_subject_removed_during_another_subjects_discovery_leaves_the_batch() {
    let remove = r#"if request.get('kind')=='audit-discovery':
    remove=root/'remove-during-discovery'
    if remove.exists():
        (root/'vault'/remove.read_text()).unlink()
        remove.unlink()
"#;
    let host = RECORD_AUDIT.replacen(
        "if request.get('kind')=='audit-discovery':\n",
        &format!("{remove}if request.get('kind')=='audit-discovery':\n"),
        1,
    );
    assert_ne!(host, RECORD_AUDIT);
    let fixture = Fixture::new("codex", 30, &host);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "removed");
    let concepts = fixture.root().join("vault/wiki/concepts");
    std::fs::write(
        concepts.join("undiscovered.md"),
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
            .replace("Unlinked note", "undiscovered")
            .replace("unlinked-note", "undiscovered"),
    )
    .unwrap();
    let removed = "wiki/concepts/removed.md";
    std::fs::write(fixture.root().join("remove-during-discovery"), removed).unwrap();

    let (_, report) = fixture.run("knowledge");
    assert!(
        !fixture.root().join("remove-during-discovery").exists(),
        "the discovery ran: {report}"
    );
    assert_eq!(report["halted"], false, "{report}");
    let assessed: Vec<String> =
        serde_json::from_slice(&std::fs::read(fixture.root().join("maintain-command")).unwrap())
            .unwrap();
    assert_eq!(
        assessed,
        ["wiki/concepts/undiscovered.md"],
        "the removed subject leaves the batch and its peer is assessed: {report}"
    );
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
}

#[test]
fn a_subject_removed_during_its_own_discovery_leaves_the_batch_and_its_peer_records() {
    let remove = r#"    value={'subjects':rows}
    remove=root/'remove-during-discovery'
    if remove.exists():
        (root/'vault'/remove.read_text()).unlink()
        remove.unlink()
"#;
    let host = RECORD_AUDIT.replacen("    value={'subjects':rows}\n", remove, 1);
    assert_ne!(host, RECORD_AUDIT);
    let fixture = Fixture::new("codex", 30, &host);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    let concepts = fixture.root().join("vault/wiki/concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    for name in ["removed", "undiscovered"] {
        std::fs::write(
            concepts.join(format!("{name}.md")),
            include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
                .replace("Unlinked note", name)
                .replace("unlinked-note", name),
        )
        .unwrap();
    }
    std::fs::write(
        fixture.root().join("remove-during-discovery"),
        "wiki/concepts/removed.md",
    )
    .unwrap();

    let (_, report) = fixture.run("knowledge");
    assert!(
        !fixture.root().join("remove-during-discovery").exists(),
        "the discovery ran: {report}"
    );
    assert_eq!(report["halted"], false, "{report}");
    let assessed: Vec<String> =
        serde_json::from_slice(&std::fs::read(fixture.root().join("maintain-command")).unwrap())
            .unwrap();
    assert_eq!(
        assessed,
        ["wiki/concepts/undiscovered.md"],
        "the removed subject leaves the batch and its peer's recipe records: {report}"
    );
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
}

#[test]
fn a_subject_removed_during_its_whole_assessment_leaves_it_and_records_its_peer() {
    let remove = r#"if request.get('schema')=='native-audit-results-v1':
    remove=root/'remove-during-assessment'
    if remove.exists():
        (root/'vault'/remove.read_text()).unlink()
        remove.unlink()
"#;
    let host = RECORD_AUDIT.replacen(
        "if request.get('kind')=='audit-discovery':\n",
        &format!("{remove}if request.get('kind')=='audit-discovery':\n"),
        1,
    );
    assert_ne!(host, RECORD_AUDIT);
    let fixture = Fixture::new("codex", 30, &host);
    configure(&fixture, Some(20), 60);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "kept");
    write_audit_concept(&fixture, "removed");
    std::fs::write(
        fixture.root().join("remove-during-assessment"),
        "wiki/concepts/removed.md",
    )
    .unwrap();

    let report = run(&fixture, "knowledge", false);
    assert!(
        !fixture.root().join("remove-during-assessment").exists(),
        "the assessment ran: {report}"
    );
    let batch = &report["runs"][0];
    assert_eq!(batch["halted"], false, "{report}");
    assert_eq!(batch["audit_deferred_count"], 1, "{report}");
    assert!(
        usage(&fixture)["paused"].as_object().unwrap().is_empty(),
        "{report}"
    );
    let receipts: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            fixture
                .root()
                .join("vault/.lorekeeper/knowledge-audit.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        receipts["entries"]["wiki/concepts/kept.md"].is_object(),
        "the peer's judgment is recorded in the same call: {receipts}"
    );
    assert!(
        receipts["entries"]["wiki/concepts/removed.md"].is_null(),
        "{receipts}"
    );
}

#[test]
fn a_manual_audit_record_settles_the_attempts_a_native_failure_left() {
    let attempts = |fixture: &Fixture| -> Vec<serde_json::Value> {
        let directory = fixture
            .root()
            .join("vault/.lorekeeper/audit-preparation-attempts");
        std::fs::read_dir(directory)
            .map(|entries| {
                entries
                    .map(|entry| {
                        serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap())
                            .unwrap()
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let stages = |fixture: &Fixture| {
        attempts(fixture)
            .iter()
            .map(|attempt| attempt["key"]["stage"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let fixture = Fixture::new("codex", 30, "exit 7");
    configure(&fixture, Some(64), 60);
    let subject = "wiki/concepts/stable.md";
    let concepts = fixture.root().join("vault/wiki/concepts");
    std::fs::create_dir_all(&concepts).unwrap();
    std::fs::write(
        concepts.join("stable.md"),
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
            .replace("Unlinked note", "stable")
            .replace("unlinked-note", "stable"),
    )
    .unwrap();

    // The native discovery fails and holds the subject; recording its discovery by hand
    // settles that stage.
    run(&fixture, "knowledge", false);
    assert_eq!(stages(&fixture), ["audit-discovery"]);
    record_discovery(&fixture, subject);
    assert!(stages(&fixture).is_empty(), "{:?}", attempts(&fixture));

    // The native assessment fails and holds the subject; recording its assessment by hand
    // settles that stage, so the next run has no probe to release or withdraw.
    run(&fixture, "knowledge", false);
    assert_eq!(stages(&fixture), ["audit-assessment"]);
    let plan = fixture
        .command()
        .args(["wiki", "audit-plan", "--path", subject])
        .output()
        .unwrap();
    let candidate =
        serde_json::from_slice::<serde_json::Value>(&plan.stdout).unwrap()["candidates"][0].clone();
    let assessment = fixture.root().join("manual-assessment.json");
    std::fs::write(&assessment, serde_json::to_vec(&serde_json::json!({"assessments":[{
        "path":subject, "file_revision":candidate["file_revision"], "input_revision":candidate["input_revision"],
        "disposition":"reviewed", "reason":"The subject was read in full by hand.", "reviews":[]
    }]})).unwrap()).unwrap();
    let recorded = fixture
        .command()
        .args(["wiki", "audit-record", "--file"])
        .arg(&assessment)
        .output()
        .unwrap();
    assert!(
        recorded.status.success(),
        "{}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    assert!(stages(&fixture).is_empty(), "{:?}", attempts(&fixture));
    let settled = run(&fixture, "knowledge", false);
    assert_eq!(calls(&settled), 0, "{settled}");
    assert!(
        settled["runs"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|run| run["stages"].as_array().unwrap())
            .all(|stage| stage["name"] != "host probe"),
        "{settled}"
    );
}

fn assert_tool_enabled_failure_hold(fixture: &Fixture, subject: &str) {
    configure(fixture, Some(64), 60);
    let first = run(fixture, "knowledge", false);
    assert!(calls(&first) >= 1, "{first}");
    assert_eq!(first["stop_reason"], "deferred", "{first}");
    assert_eq!(first["runs"][0]["halted"], false, "{first}");
    assert!(
        first["runs"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "native result invocation held"),
        "the held request is reported as a deferred stage, not a halt: {first}"
    );
    assert!(usage(fixture)["paused"].as_object().unwrap().is_empty());
    let attempts = fixture
        .root()
        .join("vault/.lorekeeper/audit-preparation-attempts");
    let path = std::fs::read_dir(attempts)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let raw = std::fs::read(&path).unwrap();
    let attempt: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(attempt["key"]["stage"], "audit-assessment", "{attempt}");
    assert_eq!(attempt["subject"], subject);
    assert_eq!(attempt["disposition"]["failure"]["code"], 7);
    let before = usage(fixture);
    // A campaign's later batch may already have probed the hold; a failed probe spaces the
    // next, so only a hold no probe has failed yet is probed now, once.
    let already_probed = attempt["disposition"]["failure"]["host"]["probe_failures"]
        .as_u64()
        .is_some_and(|failures| failures > 0);
    let mut probes = 0;
    for (resume, sent) in [(false, u64::from(!already_probed)), (true, 0)] {
        probes += sent;
        let probed = run(fixture, "knowledge", resume);
        assert_eq!(
            calls(&probed),
            sent,
            "a run with nothing admissible probes the held request once, and its failure spaces the next probe: {probed}"
        );
        assert_eq!(probed["stop_reason"], "deferred", "{probed}");
        let renewed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(renewed["input_revision"], attempt["input_revision"]);
        assert!(
            renewed["disposition"].get("exhausted").is_none(),
            "{renewed}"
        );
    }
    let mode = fixture.root().join("audit-response-mode");
    if mode.exists() {
        std::fs::remove_file(mode).unwrap();
    }
    for dry_run in [true, false] {
        let mut command = fixture.command();
        command.args([
            "work",
            "retry-preparation",
            "--stage",
            "audit-assessment",
            "--path",
            subject,
            "--input-revision",
            attempt["input_revision"].as_str().unwrap(),
        ]);
        if dry_run {
            command.arg("--dry-run");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(path.exists(), dry_run);
    }
    let retried = run(fixture, "knowledge", false);
    assert_eq!(calls(&retried), 1, "{retried}");
    assert_eq!(
        usage(fixture)["reserved_calls"],
        before["reserved_calls"].as_u64().unwrap() + probes + 1,
        "the probes sent, then the retried request"
    );
}

#[test]
fn scheduled_job_output_keeps_lore_stages_and_omits_host_transcripts() {
    // A scheduled job, a generated job without an automation budget (--unattended), and an
    // attended run.
    for (scheduled, unattended) in [(true, false), (false, true), (false, false)] {
        let token = ["ghp", "_0123456789abcdefghij", "klmnopqrstuvwxyz"].concat();
        let fixture = Fixture::new(
            "codex",
            30,
            &format!(
                "printf 'host-stderr-marker {token}\\n' >&2\nprintf 'host-stdout-marker\\n'\nexit 7"
            ),
        );
        write_audit_concept(&fixture, "stable");
        configure(&fixture, Some(4), 60);
        let mut command = fixture.command();
        command.args(["run", "knowledge", "--json"]);
        if scheduled {
            command.arg("--scheduled");
        }
        if unattended {
            command.arg("--unattended");
        }
        let output = command.output().unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let invoked = if scheduled {
            calls(&report)
        } else {
            report["semantic_calls"].as_u64().unwrap()
        };
        assert!(invoked >= 1, "{report}");
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            diagnostics.contains("host-stdout-marker"),
            !scheduled && !unattended,
            "{diagnostics}"
        );
        if scheduled || unattended {
            // Only the bounded, sanitized stderr tail an answerless failure reports reaches
            // the job's log, with credentials masked; the host's streams are not forwarded.
            let marked = diagnostics
                .lines()
                .filter(|line| line.contains("host-stderr-marker"))
                .collect::<Vec<_>>();
            assert!(
                marked
                    .iter()
                    .any(|line| line.contains("host failure output")),
                "{diagnostics}"
            );
            assert!(
                marked
                    .iter()
                    .all(|line| line.contains("host failure output")
                        || line.contains(
                            r#""stderr_tail":"host-stderr-marker [GitHub access token]""#
                        )),
                "{diagnostics}"
            );
            assert!(!diagnostics.contains(&token), "{diagnostics}");
            assert!(
                diagnostics.contains("[GitHub access token]"),
                "{diagnostics}"
            );
        } else {
            assert!(diagnostics.contains("host-stderr-marker"), "{diagnostics}");
        }
        for stage_output in ["Prepared navigation snapshot", "graph lint: completed"] {
            assert!(diagnostics.contains(stage_output), "{diagnostics}");
        }
    }
}

#[test]
fn an_answerless_host_that_exits_zero_still_reports_its_stderr() {
    let engine = "codex";
    let fixture = Fixture::new(
        engine,
        30,
        "printf 'host-stderr-marker no session\\n' >&2\nexit 0",
    );
    write_audit_concept(&fixture, "stable");
    configure(&fixture, Some(4), 60);
    let report = run(&fixture, "knowledge", false);
    assert!(calls(&report) >= 1, "{report}");
    let stage = report["runs"][0]["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["name"] == "host failure output")
        .unwrap_or_else(|| panic!("{engine}: {report}"));
    assert!(
        stage["detail"]
            .as_str()
            .unwrap()
            .ends_with("stderr: host-stderr-marker no session"),
        "{engine}: {stage}"
    );
}

#[test]
fn scheduled_tool_free_failure_holds_its_input_without_pausing_or_refunding_calls() {
    let fixture = bounded_audit_fixture("codex", 64, "exit 7");
    configure(&fixture, Some(4), 60);
    let first = run(&fixture, "knowledge", false);
    assert_eq!(calls(&first), 1, "{first}");
    assert_eq!(first["stop_reason"], "deferred");
    assert_eq!(usage(&fixture)["reserved_calls"], 1);
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
    for (resume, sent) in [(false, 1), (true, 0)] {
        let probed = run(&fixture, "knowledge", resume);
        assert_eq!(
            calls(&probed),
            sent,
            "a run with nothing admissible probes the held input once, and its failure spaces the next probe: {probed}"
        );
        assert_eq!(probed["stop_reason"], "deferred");
        assert_eq!(usage(&fixture)["reserved_calls"], 2);
        assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
    }
}

#[test]
fn scheduled_parallel_observers_reserve_only_the_available_allowance() {
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 64}", "max_calls: 64, max_parallel: 6}");
    std::fs::write(&fixture.config, config).unwrap();
    configure(&fixture, Some(3), 60);
    let report = run(&fixture, "knowledge", false);
    assert_eq!(calls(&report), 3, "{report}");
    assert_eq!(usage(&fixture)["reserved_calls"], 3);
    assert_eq!(bounded_calls(&fixture).len(), 3);
}

#[test]
fn corrupt_automation_usage_stops_without_model_calls_or_replacement() {
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    configure(&fixture, Some(4), 60);
    let path = fixture
        .root()
        .join("vault/.lorekeeper/automation-usage.json");
    let bytes = br#"{"schema":"unknown"}"#;
    std::fs::write(&path, bytes).unwrap();
    let report = run(&fixture, "knowledge", false);
    assert_eq!(calls(&report), 0, "{report}");
    assert_eq!(report["stop_reason"], "failed");
    assert!(report["runs"][0]["automation"]["reserved_calls"].is_null());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    let snapshot = status(&fixture);
    assert_eq!(snapshot["state"], "unavailable");
    assert!(snapshot["usage"].is_null());
}

#[test]
fn a_paused_scheduled_operation_reports_without_waiting_for_an_owned_workflow() {
    use std::io::{BufRead, Write};
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    configure(&fixture, Some(4), 1);
    let path = fixture
        .root()
        .join("vault/.lorekeeper/automation-usage.json");
    let raw = serde_json::to_vec(&serde_json::json!({
        "schema":"automation-usage-v2",
        "utc_date":jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        "reserved_calls":3,
        "paused":{"knowledge":{
            "at":"2026-11-16T23:28:26Z",
            "cause":{"stage":"native result host","detail":null}
        }}
    }))
    .unwrap();
    std::fs::write(&path, &raw).unwrap();
    let mut holder = fixture
        .command()
        .args([
            "workflow",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ready\\n'; read task_release",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    let output = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--wait", "--json"])
        .output()
        .unwrap();
    holder
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    assert!(holder.wait().unwrap().success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["stop_reason"], "blocked", "{report}");
    assert_eq!(
        report["runs"][0]["automation"]["stop"], "paused",
        "{report}"
    );
    assert_eq!(report["runs"][0]["automation"]["workflow_wait_ms"], 0);
    assert!(report["runs"][0]["workflow_id"].is_null());
    assert_eq!(calls(&report), 0);
    assert_eq!(std::fs::read(path).unwrap(), raw);
    assert!(!fixture.root().join("bounded-calls.jsonl").exists());
}

#[test]
fn a_waiting_workflow_gets_a_settled_audit_screening_wave() {
    use std::io::Write;
    // The first paid call outlasts the contender's arrival, so the checkpoint falls after the
    // wave of two packets and before the third subject's.
    let fixture =
        audit_screening::wave_fixture("codex", &[3, 3, 3], 2, 8, serde_json::json!({"hold": true}));
    configure(&fixture, None, 60);
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "max_run_seconds: 60}",
        "max_run_seconds: 60, yield_after_seconds: 0}",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let owner = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--wait", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_for = |path: &Path| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !path.exists() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    };
    let started = wait_for(&fixture.root().join("first-paid"));
    let mut contender = fixture
        .command()
        .args([
            "workflow",
            "--wait",
            "--",
            "/bin/sh",
            "-c",
            "printf entered > \"$TEST_EXECUTION_ROOT/contender-entered\"; read task_release",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let admission = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            fixture
                .root()
                .join("vault/.lorekeeper/workflow-admission.lock"),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let queued = loop {
        match admission.try_lock() {
            Ok(()) => admission.unlock().unwrap(),
            Err(std::fs::TryLockError::WouldBlock) => break true,
            Err(error) => panic!("{error}"),
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    std::fs::write(fixture.root().join("contender-queued"), "ready").unwrap();
    let entered = wait_for(&fixture.root().join("contender-entered"));
    let at_checkpoint = usage(&fixture);
    let paid = audit_screening::recorded_packets(&fixture);
    contender
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    let contender = contender.wait_with_output().unwrap();
    let output = owner.wait_with_output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(started && queued && entered, "{report}");
    assert!(
        contender.status.success(),
        "{}",
        String::from_utf8_lossy(&contender.stderr)
    );
    // Both packets of the wave were recorded before the yield, and none was lost to it.
    assert_eq!(at_checkpoint["reserved_calls"], 2, "{report}");
    assert_eq!(paid.len(), 2, "{report}");
    let runs = report["runs"].as_array().unwrap();
    assert_eq!(runs[0]["yield_reason"], "workflow-contention", "{report}");
    assert_eq!(runs[0]["halted"], false);
    assert_eq!(runs[0]["semantic_calls"], 2, "{report}");
    assert_eq!(runs[0]["retained_progress"]["screening_packets"], 2);
    let finished = audit_screening::recorded_packets(&fixture);
    for (subject, packets) in &paid {
        assert_eq!(finished[subject], *packets, "{subject}");
    }
    assert_eq!(finished.len(), 3, "{report}");
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
}

#[test]
fn a_waiting_collection_publishes_at_the_next_checkpoint_of_a_turn_too_young_to_yield() {
    let fixture =
        audit_screening::wave_fixture("codex", &[3, 3, 3], 2, 8, serde_json::json!({"hold": true}));
    configure(&fixture, None, 60);
    let owner = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--wait", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_until = |reached: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !reached() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    };
    let started = wait_until(&|| fixture.root().join("first-paid").exists());
    let collection = fixture
        .command()
        .args(["ingest", "--publication-workflow", "wait"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let publication = std::fs::File::open(
        fixture
            .root()
            .join("vault/.lorekeeper/workflow-publication.lock"),
    )
    .unwrap();
    let queued = wait_until(&|| match publication.try_lock_shared() {
        Ok(()) => {
            publication.unlock().unwrap();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(error) => panic!("{error}"),
    });
    std::fs::write(fixture.root().join("contender-queued"), "ready").unwrap();
    let collection = collection.wait_with_output().unwrap();
    let output = owner.wait_with_output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(started && queued, "{report}");
    assert!(
        collection.status.success(),
        "{}",
        String::from_utf8_lossy(&collection.stderr)
    );
    let runs = report["runs"].as_array().unwrap();
    assert_eq!(runs[0]["yield_reason"], "workflow-contention", "{report}");
    assert_eq!(runs[0]["semantic_calls"], 2, "{report}");
    assert_eq!(audit_screening::recorded_packets(&fixture).len(), 3);
}

#[test]
fn the_daily_run_goes_ahead_of_a_turn_already_next_in_line() {
    let fixture = Fixture::new("codex", 30, "exit 91");
    configure(&fixture, Some(20), 60);
    let state = fixture.root().join("vault/.lorekeeper");
    std::fs::create_dir_all(&state).unwrap();
    let next = std::fs::File::create(state.join("workflow-admission.lock")).unwrap();
    next.lock().unwrap();
    // Without waiting, a run that must stand behind that turn is refused.
    let process = &run(&fixture, "process", false)["runs"][0];
    assert_eq!(process["operation"], "process", "{process}");
    assert!(process["workflow_id"].is_null(), "{process}");
    let daily = run(&fixture, "daily", false);
    assert!(daily["workflow_id"].is_string(), "{daily}");
}

#[test]
fn a_waiting_workflow_gets_a_settled_parallel_wave_without_renewing_the_run_budget() {
    use std::io::Write;
    let behavior = RECORD_BOUNDED_AUDIT.replacen(
        "if action=='inspect':",
        r#"if action=='inspect':
    import time
    try:
        (root/'first-paid').open('x').close()
        first=True
    except FileExistsError:
        first=False
    if first:
        deadline=time.monotonic()+20
        while not (root/'contender-queued').exists():
            assert time.monotonic()<deadline, 'contender did not queue'
            time.sleep(.005)
"#,
        1,
    );
    let fixture = bounded_audit_fixture("codex", 4, &behavior);
    configure(&fixture, None, 60);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 4}", "max_calls: 4, max_parallel: 2}")
        .replace(
            "max_run_seconds: 60}",
            "max_run_seconds: 60, yield_after_seconds: 0}",
        );
    std::fs::write(&fixture.config, config).unwrap();
    let owner = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--wait", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_for = |path: &Path| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !path.exists() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    };
    let started = wait_for(&fixture.root().join("first-paid"));
    let mut contender = fixture
        .command()
        .args([
            "workflow",
            "--wait",
            "--",
            "/bin/sh",
            "-c",
            "printf entered > \"$TEST_EXECUTION_ROOT/contender-entered\"; read task_release",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let admission = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            fixture
                .root()
                .join("vault/.lorekeeper/workflow-admission.lock"),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let queued = loop {
        match admission.try_lock() {
            Ok(()) => admission.unlock().unwrap(),
            Err(std::fs::TryLockError::WouldBlock) => break true,
            Err(error) => panic!("{error}"),
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    std::fs::write(fixture.root().join("contender-queued"), "ready").unwrap();
    let entered = wait_for(&fixture.root().join("contender-entered"));
    let at_checkpoint = usage(&fixture);
    let rows = bounded_calls(&fixture);
    let paid: Result<Vec<_>, std::io::Error> = rows
        .iter()
        .filter(|row| row["action"] == "inspect")
        .map(|row| {
            let path = fixture
                .root()
                .join("vault/.lorekeeper/work")
                .join(row["work_id"].as_str().unwrap())
                .join("nodes")
                .join(format!("{}.json", row["node_id"].as_str().unwrap()));
            std::fs::read(&path).map(|raw| (path, raw))
        })
        .collect();
    contender
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    let contender = contender.wait_with_output().unwrap();
    let output = owner.wait_with_output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(started && queued && entered, "{report}");
    assert!(
        contender.status.success(),
        "{}",
        String::from_utf8_lossy(&contender.stderr)
    );
    assert_eq!(at_checkpoint["reserved_calls"], 2, "{report}");
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (path, raw) in paid.unwrap() {
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }
    let runs = report["runs"].as_array().unwrap();
    assert_eq!(runs[0]["yield_reason"], "workflow-contention", "{report}");
    assert_eq!(runs[0]["ok"], false);
    assert_eq!(runs[0]["halted"], false);
    assert_eq!(runs[0]["retained_progress"]["evidence_nodes"], 2);
    assert!(
        !runs[0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "queue completion")
    );
    // The two inspections, then their frontier's one assessment.
    assert_eq!(calls(&report), 3, "{report}");
    assert_eq!(usage(&fixture)["reserved_calls"], 3);
    assert_eq!(report["stop_reason"], "settled", "{report}");
    assert_eq!(
        runs.last().unwrap()["audit_progress"]["after"]["reviewed_current"],
        1
    );
    assert_eq!(
        runs.last().unwrap()["audit_progress"]["after"]["unreviewed"],
        0
    );
    assert!(
        runs.iter()
            .all(|run| run["automation"]["max_calls_per_run"] == 4)
    );
    assert!(usage(&fixture)["paused"].as_object().unwrap().is_empty());
}

#[test]
fn scheduled_workflow_wait_is_bounded_without_starting_a_model() {
    use std::io::{BufRead, Write};
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    configure(&fixture, Some(4), 1);
    let mut holder = fixture
        .command()
        .args([
            "workflow",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ready\\n'; read task_release",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    let busy = run(&fixture, "knowledge", false);
    assert_eq!(calls(&busy), 0, "{busy}");
    assert_eq!(busy["stop_reason"], "deferred", "{busy}");
    assert!(
        !fixture
            .root()
            .join("vault/.lorekeeper/automation-usage.json")
            .exists()
    );
    let output = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--wait", "--json"])
        .output()
        .unwrap();
    holder
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    assert!(holder.wait().unwrap().success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(calls(&report), 0, "{report}");
    assert_eq!(report["stop_reason"], "automation-limit");
    assert_eq!(report["runs"][0]["automation"]["stop"], "wait-duration");
    assert!(report["runs"][0]["automation"]["reserved_calls"].is_null());
    assert!(!fixture.root().join("bounded-calls.jsonl").exists());
}

#[test]
fn scheduled_execution_accounts_for_workflow_wait_before_admitting_a_model() {
    use std::io::{BufRead, Write};
    use std::time::{Duration, Instant};

    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    write_audit_concept(&fixture, "waiting");
    record_discovery(&fixture, "wiki/concepts/waiting.md");
    configure(&fixture, None, 60);
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "max_run_seconds: 60",
        "max_run_seconds: 60, max_wait_seconds: 15",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let mut holder = fixture
        .command()
        .args([
            "workflow",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ready\\n'; read task_release",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    let waiter = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--wait", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let admission = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            fixture
                .root()
                .join("vault/.lorekeeper/workflow-admission.lock"),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let waiting = loop {
        match admission.try_lock() {
            Ok(()) => admission.unlock().unwrap(),
            Err(std::fs::TryLockError::WouldBlock) => break true,
            Err(error) => panic!("{error}"),
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    holder
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    assert!(holder.wait().unwrap().success());
    let output = waiter.wait_with_output().unwrap();
    assert!(waiting, "scheduled job did not reach workflow admission");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(calls(&report) > 0, "{report}");
    assert!(
        report["runs"][0]["automation"]["workflow_wait_ms"]
            .as_u64()
            .unwrap()
            > 0,
        "{report}"
    );
}
