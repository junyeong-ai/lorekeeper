use super::*;

fn fixture(engine: &str) -> Fixture {
    let behavior = RECORD_AUDIT.replace(
        "if '--output-last-message' in sys.argv:",
        "for reply, subject in zip(value['results'], request['subjects']):\n    if subject['context']['subject']['path']=='wiki/concepts/a-held.md':\n        reply_ref=reply['subject_ref']; reply.clear(); reply.update(subject_ref=reply_ref,status='needs-action',reason='The selected source requires an explicit decision.')\nif '--output-last-message' in sys.argv:",
    );
    let fixture = Fixture::new(engine, 30, &behavior);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["a-held", "b-ready"] {
        write_audit_concept(&fixture, name);
    }
    fixture
}

fn action(fixture: &Fixture) -> PathBuf {
    fixture
        .root()
        .join("vault/.lorekeeper/audit-actions")
        .join(format!(
            "{}.json",
            lk_core::concept::file_revision("wiki/concepts/a-held.md")
        ))
}

#[test]
fn whole_actions_preserve_independent_progress_and_ignore_batch_peers_on_both_hosts() {
    for engine in ["codex", "claude-code"] {
        let fixture = fixture(engine);
        let (output, report) = fixture.run("knowledge");
        assert!(!output.status.success(), "{report}");
        assert_eq!(report["halted"], false, "{report}");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert_eq!(
            report["audit"][0]["assessed_path"], "wiki/concepts/b-ready.md",
            "{report}"
        );
        let before = std::fs::read(action(&fixture)).unwrap();
        write_audit_concept(&fixture, "c-later");
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert_eq!(
            report["audit"][0]["assessed_path"], "wiki/concepts/c-later.md",
            "{report}"
        );
        assert_eq!(std::fs::read(action(&fixture)).unwrap(), before);
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["semantic_calls"], 0, "{report}");
        assert_eq!(std::fs::read(action(&fixture)).unwrap(), before);

        let output = fixture
            .command()
            .args(["wiki", "audit-plan", "--path", "wiki/concepts/a-held.md"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let candidate = &plan["candidates"][0];
        let file = fixture.root().join("manual-assessment.json");
        std::fs::write(&file, serde_json::to_vec(&serde_json::json!({"assessments":[{
            "path":candidate["path"], "file_revision":candidate["file_revision"], "input_revision":candidate["input_revision"],
            "disposition":"reviewed", "reason":"Explicit fixture assessment of the complete current input.", "reviews":[],
        }]})).unwrap()).unwrap();
        let output = fixture
            .command()
            .args(["wiki", "audit-record", "--file"])
            .arg(file)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!action(&fixture).exists());
        let (output, report) = fixture.run("knowledge");
        assert!(output.status.success(), "{report}");
        assert_eq!(report["semantic_calls"], 0, "{report}");
    }
}

#[test]
fn a_damaged_hold_record_holds_only_its_subject_without_pausing_scheduled_audits() {
    let fixture = fixture("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "execution:\n",
        "execution:\n  automation: {process_schedule: '0,15,30,45 * * * *', max_calls_per_day: null, max_run_seconds: 60}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(action(&fixture)).unwrap()).unwrap();
    record["judged"]["at"] = "not a time".into();
    let damaged = serde_json::to_vec(&record).unwrap();
    std::fs::write(action(&fixture), &damaged).unwrap();
    write_audit_concept(&fixture, "c-later");
    let scheduled = || {
        let output = fixture
            .command()
            .args(["run", "knowledge", "--scheduled", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let report = scheduled();
    let runs = report["runs"].as_array().unwrap();
    assert!(runs.iter().all(|run| run["halted"] == false), "{report}");
    assert_eq!(
        runs[0]["audit"][0]["assessed_path"], "wiki/concepts/c-later.md",
        "{report}"
    );
    assert!(
        runs.iter()
            .flat_map(|run| run["audit_deferred"].as_array().unwrap())
            .any(|deferred| deferred["path"] == "wiki/concepts/a-held.md"
                && deferred["reasons"][0]
                    .as_str()
                    .unwrap()
                    .contains("hold record .lorekeeper/audit-actions/")),
        "the damaged record holds its subject and is named: {report}"
    );
    assert_eq!(std::fs::read(action(&fixture)).unwrap(), damaged);
    std::fs::remove_file(action(&fixture)).unwrap();
    std::fs::create_dir(action(&fixture)).unwrap();
    write_audit_concept(&fixture, "d-later");
    let report = scheduled();
    let runs = report["runs"].as_array().unwrap();
    assert!(runs.iter().all(|run| run["halted"] == false), "{report}");
    assert_eq!(
        runs[0]["audit"][0]["assessed_path"], "wiki/concepts/d-later.md",
        "{report}"
    );
    assert!(
        runs.iter()
            .flat_map(|run| run["audit_deferred"].as_array().unwrap())
            .any(|deferred| deferred["path"] == "wiki/concepts/a-held.md"
                && deferred["reasons"][0]
                    .as_str()
                    .unwrap()
                    .contains("not a regular file")),
        "an entry that is no record holds its subject and is named: {report}"
    );
    assert!(action(&fixture).is_dir());
    let usage: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            fixture
                .root()
                .join("vault/.lorekeeper/automation-usage.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(usage["paused"].as_object().unwrap().is_empty(), "{usage}");
}

#[test]
fn a_reply_breaking_its_contract_holds_only_its_subject_until_an_explicit_retry() {
    let behavior = RECORD_AUDIT.replace(
            "if '--output-last-message' in sys.argv:",
            "for reply, subject in zip(value.get('results', []), request.get('subjects', [])):\n    if subject['context']['subject']['path']=='wiki/concepts/a-held.md' and not (root/'answer-held').exists():\n        reply['reason']=' '\nif '--output-last-message' in sys.argv:",
        );
    let fixture = Fixture::new("codex", 30, &behavior);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["a-held", "b-ready"] {
        write_audit_concept(&fixture, name);
    }
    let (output, report) = fixture.run("knowledge");
    assert!(!output.status.success(), "{report}");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(report["audit"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(
        report["audit"][0]["assessed_path"], "wiki/concepts/b-ready.md",
        "{report}"
    );
    assert!(
        report["stages"].as_array().unwrap().iter().any(|stage| {
            stage["name"] == "whole audit reply rejected"
                && stage["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("nonblank reason"))
        }),
        "{report}"
    );
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "audit completion" && stage["state"] == "failed"),
        "the held subject is not reported complete: {report}"
    );
    let attempts = fixture
        .root()
        .join("vault/.lorekeeper/audit-preparation-attempts");
    let path = std::fs::read_dir(attempts)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        receipt["key"],
        serde_json::json!({"stage":"audit-assessment","path":"wiki/concepts/a-held.md"})
    );
    assert_eq!(
        receipt["disposition"]["failure"]["kind"], "invalid-response",
        "{receipt}"
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(
        report["semantic_calls"], 0,
        "an unusable reply waits for its explicit retry: {report}"
    );
    std::fs::write(fixture.root().join("answer-held"), "").unwrap();
    execution_json(
        &fixture,
        &[
            "work",
            "retry-preparation",
            "--stage",
            "audit-assessment",
            "--path",
            "wiki/concepts/a-held.md",
            "--input-revision",
            receipt["input_revision"].as_str().unwrap(),
        ],
    );
    assert!(!path.exists());
    let (output, report) = fixture.run("knowledge");
    assert!(output.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(
        report["audit"][0]["assessed_path"], "wiki/concepts/a-held.md",
        "{report}"
    );
}

#[test]
fn a_whole_assessment_hold_does_not_hold_the_bounded_route_a_recorded_work_takes() {
    let behavior = RECORD_AUDIT
        .replace(
            "    assert all('resources' in subject and 'work' not in subject for subject in request['subjects'])\n",
            "",
        )
        .replace(
            "    (root/'maintain-command').write_text(json.dumps([subject['context']['subject']['path'] for subject in request['subjects']],separators=(',',':')))\n",
            "",
        )
        .replace(
            "if '--output-last-message' in sys.argv:",
            "for reply, subject in zip(value.get('results', []), request.get('subjects', [])):\n    if 'work' not in subject and subject['context']['subject']['path']=='wiki/concepts/a-held.md':\n        reply['reason']=' '\nif '--output-last-message' in sys.argv:",
        );
    let fixture = Fixture::new("codex", 30, &behavior);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["a-held", "b-ready"] {
        write_audit_concept(&fixture, name);
    }
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    let (_, report) = fixture.run("knowledge");
    assert_eq!(
        report["semantic_calls"], 0,
        "the whole hold stands: {report}"
    );
    // A writer records the subject's Work, so it now takes the bounded route.
    let mut status = execution_json(
        &fixture,
        &["work", "plan", "--path", "wiki/concepts/a-held.md"],
    );
    let work = status["work_id"].as_str().unwrap().to_owned();
    while status["complete"] != true {
        let ready = status["ready"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        for node in &ready {
            let request = execution_json(&fixture, &["work", "read", &work, node]);
            let output = serde_json::json!({"work_id":work, "node_id":node,
                "input_revision":request["input_revision"],
                "summary":"A writer observed the subject's assigned evidence.",
                "findings":[], "source_questions":[], "unresolved":[], "resolutions":[]});
            let file = fixture.root().join("observation.json");
            std::fs::write(&file, output.to_string()).unwrap();
            status = execution_json(
                &fixture,
                &["work", "record", "--file", file.to_str().unwrap()],
            );
        }
    }
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(
        report["audit"][0]["assessed_path"], "wiki/concepts/a-held.md",
        "{report}"
    );
}

#[test]
fn a_recipe_stored_without_screening_state_holds_its_action_without_another_call() {
    let fixture = fixture("codex");
    let subject = "wiki/concepts/a-held.md";
    let ledger = fixture
        .root()
        .join("vault/.lorekeeper/knowledge-audit.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    state["discovery"][subject]
        .as_object_mut()
        .unwrap()
        .remove("selection");
    std::fs::write(&ledger, serde_json::to_vec(&state).unwrap()).unwrap();
    // The subject screens like any recipe before its assessment states an action.
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    let action_before = std::fs::read(action(&fixture)).unwrap();
    let output = fixture
        .command()
        .args(["wiki", "audit-plan", "--path", subject])
        .output()
        .unwrap();
    assert!(output.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let candidate = &plan["candidates"][0];
    assert!(!candidate["discovery"]["selection"].is_null(), "{plan}");
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(std::fs::read(action(&fixture)).unwrap(), action_before);
}

#[test]
fn a_plan_holding_no_observations_leaves_its_subject_to_the_whole_route() {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["planned", "unplanned"] {
        write_audit_concept(&fixture, name);
    }
    let planned = fixture
        .command()
        .args(["work", "plan", "--path", "wiki/concepts/planned.md"])
        .output()
        .unwrap();
    assert!(
        planned.status.success(),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    let (output, report) = fixture.run("knowledge");
    assert!(output.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    let mut assessed = report["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|assessment| assessment["assessed_path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assessed.sort();
    assert_eq!(
        assessed,
        ["wiki/concepts/planned.md", "wiki/concepts/unplanned.md"],
        "one whole request answers both subjects and both record: {report}"
    );
}

#[test]
fn a_subject_outgrowing_its_bounds_during_a_whole_assessment_leaves_its_peer_recorded() {
    let grow = r#"    grow=root/'grow-during-assessment'
    if grow.exists():
        page=root/'vault'/grow.read_text()
        page.write_text(page.read_text().replace('\ntitle: ', '\ntitle: '+'Grown '*20000, 1))
        grow.unlink()
"#;
    let host = RECORD_AUDIT.replacen(
        "    (root/'maintain-command').write_text(",
        &format!("{grow}    (root/'maintain-command').write_text("),
        1,
    );
    assert_ne!(host, RECORD_AUDIT);
    let fixture = Fixture::new("codex", 30, &host);
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        "  default_profile: primary\n  work: {max_input_bytes: 65536, max_result_bytes: 16384}\n",
    ) + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["grown", "steady"] {
        write_audit_concept(&fixture, name);
    }
    std::fs::write(
        fixture.root().join("grow-during-assessment"),
        "wiki/concepts/grown.md",
    )
    .unwrap();
    let (_, report) = fixture.run("knowledge");
    assert!(
        !fixture.root().join("grow-during-assessment").exists(),
        "the assessment ran: {report}"
    );
    assert_eq!(report["halted"], false, "{report}");
    let assessed = report["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|assessment| assessment["assessed_path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(assessed, ["wiki/concepts/steady.md"], "{report}");
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
}

#[test]
fn a_subject_outgrowing_its_bounds_while_its_assessment_fails_is_counted_in_that_run() {
    let host = r#"python3 - <<'GROW'
import os
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
grow=root/'grow-during-assessment'
if grow.exists():
    page=root/'vault'/grow.read_text()
    page.write_text(page.read_text().replace('\ntitle: ', '\ntitle: '+'Grown '*20000, 1))
    grow.unlink()
GROW
exit 1
"#;
    let fixture = Fixture::new("codex", 30, host);
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        "  default_profile: primary\n  work: {max_input_bytes: 65536, max_result_bytes: 16384}\n",
    ) + "graph:\n  audit:\n    batch_size: 1\n";
    std::fs::write(&fixture.config, config).unwrap();
    write_audit_concept(&fixture, "grown");
    std::fs::write(
        fixture.root().join("grow-during-assessment"),
        "wiki/concepts/grown.md",
    )
    .unwrap();
    let (_, report) = fixture.run("knowledge");
    assert!(
        !fixture.root().join("grow-during-assessment").exists(),
        "the assessment ran: {report}"
    );
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
    assert_eq!(
        report["audit_deferred"][0]["path"], "wiki/concepts/grown.md",
        "{report}"
    );
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "audit input capacity"),
        "{report}"
    );
}

#[test]
fn explicit_unfinished_plans_never_bypass_whole_holds_and_damaged_holds_hold_their_subject() {
    let fixture = fixture("codex");
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    let before = std::fs::read(action(&fixture)).unwrap();
    let planned = fixture
        .command()
        .args(["work", "plan", "--path", "wiki/concepts/a-held.md"])
        .output()
        .unwrap();
    assert!(
        planned.status.success(),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert_eq!(std::fs::read(action(&fixture)).unwrap(), before);
    std::fs::write(action(&fixture), b"{}").unwrap();
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert_eq!(report["halted"], false, "{report}");
    assert!(report.to_string().contains("hold record"), "{report}");
    assert_eq!(std::fs::read(action(&fixture)).unwrap(), b"{}");
}

#[test]
fn fixed_assessment_capacity_defers_before_discovery_and_after_scope_expansion() {
    let behavior = r#"python3 - "$@" <<'DISCOVER'
import json, os, shutil, subprocess, sys
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
prompt=Path(os.environ['TEST_INTERACTIVE_INPUT']).read_text()
prompt=prompt or '\n'.join(sys.argv[1:])
request=json.loads(prompt.split('\nNative request:\n',1)[1])
assert request['kind']=='audit-discovery', 'fixed output identity must not launch an inspector or finalizer'
with (root/'discovery-calls').open('a') as stream: stream.write('discovery\n')
for path in (root/'reviews').glob('*.md'):
    shutil.copyfile(path,root/'vault/wiki/explorations'/path.name)
value={'subjects':[{'subject_ref':subject['subject_ref'],'status':'complete','queries':[{'query':'private absent capacity fixture','phrase':True,'spacing':False}]} for subject in request['subjects']]}
if '--output-last-message' in sys.argv:
    Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(json.dumps(value))
if '--json-schema' in sys.argv:
    value={'type':'result','subtype':'success','is_error':False,'structured_output':value}
print(json.dumps(value))
DISCOVER
"#;
    for during_discovery in [false, true] {
        let fixture = Fixture::new("codex", 30, behavior);
        let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
            "  default_profile: primary\n",
            "  default_profile: primary\n  work: {max_input_bytes: 8192, max_result_bytes: 1024, max_calls: 4}\n",
        ) + "graph:\n  audit:\n    batch_size: 1\n    subjects: [concept, document]\n    max_input_bytes: 4096\n";
        std::fs::write(&fixture.config, config).unwrap();
        let subject = "wiki/concepts/capacity.md";
        std::fs::create_dir_all(fixture.root().join("vault/wiki/concepts")).unwrap();
        std::fs::create_dir_all(fixture.root().join("vault/wiki/explorations")).unwrap();
        std::fs::write(
            fixture.root().join("vault").join(subject),
            include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
                .replace("Unlinked note", "Capacity")
                .replace("unlinked-note", "capacity"),
        )
        .unwrap();
        let output = fixture
            .command()
            .args(["graph", "backlinks-sync"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = fixture
            .command()
            .args(["wiki", "fingerprint", "--file"])
            .arg(fixture.root().join("vault").join(subject))
            .output()
            .unwrap();
        assert!(output.status.success());
        let fingerprint: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let reviews = fixture.root().join("reviews");
        std::fs::create_dir(&reviews).unwrap();
        let mut paths = Vec::new();
        for index in 0..10 {
            let name = format!("review-{index}-{}.md", "x".repeat(120));
            let path = format!("wiki/explorations/{name}");
            let metadata = serde_json::json!({"status":"open","subjects":[subject],"evidence":[{"path":subject,"revision":fingerprint["source_revision"]}]});
            let content = format!(
                "---\ntype: exploration\ntitle: Capacity review {index}\nreview: {metadata}\n---\n## Question\nThe fixture source leaves this question open.\n"
            );
            std::fs::write(reviews.join(&name), &content).unwrap();
            if !during_discovery {
                std::fs::write(fixture.root().join("vault").join(&path), content).unwrap();
            }
            paths.push(path);
        }
        let minimum = serde_json::json!({"assessments":[{"path":subject,"file_revision":"f".repeat(64),"input_revision":"a".repeat(64),"disposition":"reviewed","reason":"x","reviews":paths}]});
        assert!(serde_json::to_vec(&minimum).unwrap().len() > 1024);
        let (output, report) = fixture.run("knowledge");
        assert!(!output.status.success(), "{report}");
        assert_eq!(
            report["halted"],
            false,
            "{report}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            report["semantic_calls"],
            usize::from(during_discovery),
            "{report}"
        );
        assert!(!fixture.root().join("vault/.lorekeeper/work").exists());
        if during_discovery {
            assert_eq!(
                std::fs::read_to_string(fixture.root().join("discovery-calls")).unwrap(),
                "discovery\n"
            );
        }
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["semantic_calls"], 0, "{report}");
        assert_eq!(report["halted"], false, "{report}");
        if during_discovery {
            let ledger = fixture
                .root()
                .join("vault/.lorekeeper/knowledge-audit.json");
            let mut state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
            state["discovery"][subject]
                .as_object_mut()
                .unwrap()
                .remove("selection");
            std::fs::write(&ledger, serde_json::to_vec(&state).unwrap()).unwrap();
            let (_, report) = fixture.run("knowledge");
            assert_eq!(report["semantic_calls"], 0, "{report}");
            assert_eq!(report["halted"], false, "{report}");
            assert!(!fixture.root().join("vault/.lorekeeper/work").exists());
        }
    }
}

#[test]
fn a_subject_whose_work_cannot_fit_its_input_bound_is_deferred_before_discovery() {
    let fixture = Fixture::new(
        "codex",
        30,
        "touch \"$TEST_EXECUTION_ROOT/host-called\"\nexit 1\n",
    );
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        "  default_profile: primary\n  work: {max_input_bytes: 8192, max_result_bytes: 1024}\n",
    ) + "graph:\n  audit:\n    batch_size: 1\n";
    std::fs::write(&fixture.config, config).unwrap();
    let subject = "wiki/concepts/long-title.md";
    std::fs::create_dir_all(fixture.root().join("vault/wiki/concepts")).unwrap();
    // The title is in every node input of its Work, and not in its discovery request.
    std::fs::write(
        fixture.root().join("vault").join(subject),
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
            .replace(
                "title: \"Unlinked note\"",
                &format!("title: \"{}\"", "Long ".repeat(1800)),
            )
            .replace("unlinked-note", "long-title"),
    )
    .unwrap();
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert!(!fixture.root().join("host-called").exists(), "{report}");
    assert!(!fixture.root().join("vault/.lorekeeper/work").exists());
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
    assert_eq!(report["audit_deferred"][0]["path"], subject, "{report}");
    assert!(
        report["audit_deferred"][0]["reasons"][0]
            .as_str()
            .unwrap()
            .starts_with("work planning requires at least"),
        "{report}"
    );
}

/// A subject only its Work's bounded route can assess, its Work needing several parts, whose
/// smallest assessment request reaches the bound is deferred at admission, so neither its
/// inspections nor its reductions are spent on a Work that cannot complete.
#[test]
fn a_subject_whose_smallest_assessment_request_reaches_the_bound_spends_no_call() {
    let fixture = Fixture::new(
        "codex",
        30,
        "touch \"$TEST_EXECUTION_ROOT/host-called\"\nexit 1\n",
    );
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        "  default_profile: primary\n  work: {max_input_bytes: 4096, max_result_bytes: 1024}\n",
    ) + "graph:\n  audit:\n    batch_size: 1\n";
    std::fs::write(&fixture.config, config).unwrap();
    let subject = "wiki/concepts/long-body.md";
    let path = fixture.root().join("vault").join(subject);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        include_str!("../behaviour/corpus/small/vault/wiki/concepts/unlinked-note.md")
            .replace("unlinked-note", "long-body")
            + &"A bounded audit body sentence. ".repeat(400),
    )
    .unwrap();
    // The recipe binds the revision reconciliation leaves, as a run reconciles first.
    let synced = fixture
        .command()
        .args(["graph", "backlinks-sync"])
        .output()
        .unwrap();
    assert!(
        synced.status.success(),
        "{}",
        String::from_utf8_lossy(&synced.stderr)
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    let file = fixture.root().join("discovery.json");
    std::fs::write(
        &file,
        serde_json::to_vec(&serde_json::json!({
            "path":subject,"file_revision":lk_core::concept::file_revision(&raw),
            "queries":[{"query":"unmatched fixture phrase","phrase":true,"spacing":false}],
        }))
        .unwrap(),
    )
    .unwrap();
    let output = fixture
        .command()
        .args(["wiki", "audit-discover", "--file"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert!(!fixture.root().join("host-called").exists(), "{report}");
    assert_eq!(report["audit_deferred"][0]["path"], subject, "{report}");
    assert!(
        report["audit_deferred"][0]["reasons"][0]
            .as_str()
            .unwrap()
            .starts_with("the smallest finalizer request"),
        "{report}"
    );
    assert!(
        !fixture.root().join("vault/.lorekeeper/work").exists(),
        "{report}"
    );
}

/// Two concepts whose pages hold `bodies` and whose whole requests fit the native bound while
/// their smallest bounded requests do not, under an audit input bound of `audit(page bytes)`.
fn whole_only_fixture(bodies: [&str; 2], audit: impl Fn([u64; 2]) -> u64) -> Fixture {
    let fixture = Fixture::new("codex", 30, RECORD_AUDIT);
    let base = std::fs::read_to_string(&fixture.config).unwrap();
    let configure = |max_input_bytes: u64, audit: u64| {
        std::fs::write(
            &fixture.config,
            base.replace(
                "  default_profile: primary\n",
                &format!("  default_profile: primary\n  work: {{max_input_bytes: {max_input_bytes}, max_result_bytes: 1024}}\n"),
            ) + &format!("graph:\n  audit:\n    batch_size: 2\n    max_input_bytes: {audit}\n"),
        )
        .unwrap();
    };
    let page = |name| {
        fixture
            .root()
            .join(format!("vault/wiki/concepts/{name}.md"))
    };
    for (name, body) in ["a-whole", "b-whole"].into_iter().zip(bodies) {
        let path = page(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("---\ntype: concept\ntitle: {name}\n---\n## Synthesis\n{body}\n"),
        )
        .unwrap();
        record_discovery(&fixture, &format!("wiki/concepts/{name}.md"));
    }
    // Under a bound neither route fits, the deferral names the bounded floor.
    configure(4096, 262_144);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    let floor = report["audit_deferred"][0]["reasons"][0]
        .as_str()
        .unwrap()
        .split_once(" takes ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .unwrap()
        .parse()
        .unwrap();
    let bytes = ["a-whole", "b-whole"].map(|name| std::fs::metadata(page(name)).unwrap().len());
    configure(floor, audit(bytes));
    fixture
}

/// Two subjects whose combined input exceeds the audit's bound, each of which fits a whole
/// request while its smallest bounded request does not, are assessed whole, one per batch: the
/// bounded route their combination would take can assess neither.
#[test]
fn subjects_only_a_whole_request_fits_are_assessed_alone_rather_than_deferred_together() {
    let fixture = whole_only_fixture(["Brief.", "Brief."], |bytes| bytes[0] + bytes[1] - 1);
    let mut assessed = Vec::new();
    for _ in 0..2 {
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert_eq!(report["audit_deferred_count"], 0, "{report}");
        assessed.push(std::fs::read_to_string(fixture.root().join("maintain-command")).unwrap());
    }
    assessed.sort();
    assert_eq!(
        assessed,
        [
            r#"["wiki/concepts/a-whole.md"]"#,
            r#"["wiki/concepts/b-whole.md"]"#
        ]
    );
}

/// A subject its peers were set aside for that its host cannot assess ends only its own turn:
/// the peers are planned again in the same run.
#[test]
fn a_whole_only_subject_whose_host_cannot_start_leaves_its_peers_their_turn() {
    let fixture = whole_only_fixture(["Brief.", "Brief."], |bytes| bytes[0] + bytes[1] - 1);
    super::stage_profiles::route_profiles(
        &fixture,
        "codex",
        &[("audit", "auditor")],
        &[("auditor", "codex")],
    );
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "execution:\n",
        "execution:\n  automation: {process_schedule: '0,15,30,45 * * * *', max_calls_per_day: 20, max_run_seconds: 120}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    std::fs::remove_file(fixture.root().join("auditor executable")).unwrap();
    let output = fixture
        .command()
        .args(["run", "knowledge", "--scheduled", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["runs"][0]["audit_deferred_count"], 2, "{report}");
}

/// A subject neither route can assess, its input alone above the audit's bound and its smallest
/// bounded request above the native one, is refused at admission and never keeps a ready peer
/// waiting.
#[test]
fn a_subject_neither_route_fits_leaves_its_ready_peer_assessed() {
    let fixture = whole_only_fixture(["Longer than its peer.", "Brief."], |bytes| bytes[0] - 1);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("maintain-command")).unwrap(),
        r#"["wiki/concepts/b-whole.md"]"#
    );
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
    assert_eq!(
        report["audit_deferred"][0]["path"], "wiki/concepts/a-whole.md",
        "{report}"
    );
}
