use super::*;

/// Waits until every peer of the wave is in flight, so a serial run times out instead of passing.
const PEERS_IN_FLIGHT: &str = r#"
import time
markers=root/'in-flight'
markers.mkdir(exist_ok=True)
(markers/str(os.getpid())).touch()
deadline=time.monotonic()+20
while len(list(markers.iterdir()))<int((root/'wave-size').read_text()):
    if time.monotonic()>deadline: raise SystemExit('finalizer peers did not overlap')
    time.sleep(0.02)
"#;

fn stages(report: &serde_json::Value, name: &str) -> usize {
    report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|stage| stage["name"] == name)
        .count()
}

#[test]
fn a_wave_sends_ready_sections_together_and_publishes_them_once() {
    let behavior = WHOLE_SECTION.replace(
        "with (root/'whole-section-calls.jsonl')",
        &format!("{PEERS_IN_FLIGHT}with (root/'whole-section-calls.jsonl')"),
    );
    assert_ne!(behavior, WHOLE_SECTION);
    for engine in ["codex", "claude-code"] {
        let fixture = Fixture::new(engine, 30, &behavior);
        std::fs::write(fixture.root().join("wave-size"), "3").unwrap();
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("concept_policy: supported-new", "concept_policy: disabled")
            .replace(
                "  default_profile: primary\n",
                "  default_profile: primary\n  work: {max_parallel: 3}\n",
            );
        std::fs::write(&fixture.config, config).unwrap();
        for index in 0..3 {
            std::fs::write(
                fixture.root().join(format!("vault/inbox/{index}.md")),
                format!("# Source {index}\n\nOne retained fact.\n"),
            )
            .unwrap();
        }
        let ingested = fixture.command().arg("ingest").output().unwrap();
        assert!(ingested.status.success(), "{ingested:?}");
        let (output, report) = fixture.run("process");
        assert!(output.status.success(), "{engine}: {report}");
        assert_eq!(report["semantic_calls"], 3, "{engine}: {report}");
        assert_eq!(report["queue_application"]["applied"], 3, "{report}");
        assert_eq!(stages(&report, "selected queue apply"), 1, "{report}");
        assert_eq!(
            stages(&report, "queue publication reconciliation"),
            1,
            "{report}"
        );
    }
}

#[test]
fn audit_subjects_read_in_full_are_assessed_together() {
    let barrier = PEERS_IN_FLIGHT
        .lines()
        .map(|line| format!("    {line}\n"))
        .collect::<String>();
    let behavior = RECORD_BOUNDED_AUDIT.replacen(
        "if audit_final:\n",
        &format!("if audit_final:\n{barrier}"),
        1,
    );
    assert_ne!(behavior, RECORD_BOUNDED_AUDIT);
    let fixture = bounded_audit_fixture("codex", 64, &behavior);
    std::fs::write(fixture.root().join("wave-size"), "2").unwrap();
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 64}", "max_calls: 64, max_parallel: 2}")
        .replace("batch_size: 1", "batch_size: 2");
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "small");
    record_discovery(&fixture, "wiki/concepts/large.md");
    let (_, report) = fixture.run("knowledge");
    let mut assessed = report["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|audit| audit["assessed_path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assessed.sort_unstable();
    assert_eq!(
        assessed,
        ["wiki/concepts/large.md", "wiki/concepts/small.md"],
        "{report}"
    );
}
