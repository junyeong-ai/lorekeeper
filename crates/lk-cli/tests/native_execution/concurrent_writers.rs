//! An ordinary command that writes between a request's preparation and its recording: the run
//! adopts what it finds or prepares the Work again, and never halts over it.

use super::*;

/// Runs `body` once, whichever of the calls that reach it together is first.
fn writer(body: &str) -> String {
    format!("{WRITER}{body}").replace("LORE", &format!("{:?}", env!("CARGO_BIN_EXE_lore")))
}

const WRITER: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
store=root/'vault/.lorekeeper/work'
try: (root/'writer-claim').open('x').close()
except FileExistsError: raise SystemExit(0)
def cli(*args):
    done=subprocess.run([LORE, '--config', str(root/'config.yaml'), *args], capture_output=True, text=True)
    if done.returncode:
        (root/'writer-error').write_text(done.stdout+done.stderr)
        raise SystemExit(done.returncode)
    return json.loads(done.stdout)
def saved(value):
    path=root/'writer-output.json'
    path.write_text(json.dumps(value))
    return str(path)
def works():
    return sorted(path.parent.name for path in store.glob('*/plan.json'))
def wrote(value):
    (root/'writer-ran').write_text(json.dumps(value))
def observe(work, node):
    request=cli('work','read',work,node)
    cli('work','record','--file',saved({'work_id':work,'node_id':node,'input_revision':request['input_revision'],
        'summary':'Recorded by another writer.','findings':[],'source_questions':[],'unresolved':[],'resolutions':[]}))
    wrote([work,node])
"#;

/// Records one observation of a Work: of the Work and node given, named in `writer-target`, or
/// else of the first ready node of the only Work.
const OBSERVE: &str = r#"
target=root/'writer-target'
if target.exists(): sys.argv[1:]=json.loads(target.read_text())
work=sys.argv[1] if len(sys.argv)>1 else works()[0]
observe(work, sys.argv[2] if len(sys.argv)>2 else cli('work','status',work)['ready'][0])
"#;

/// A bounded host whose first call `when` selects runs `WRITER` for `node` and then `ending`.
fn during_call(when: &str, node: &str, ending: &str) -> String {
    let hook = format!(
        "    if native and {when} and not (root/'writer-ran').exists():\n        subprocess.run([str(root/'writer'), work_id, {node}], check=True)\n        {ending}\n    if native:\n        for key in"
    );
    let behavior = RECORD_BOUNDED_AUDIT.replace("    if native:\n        for key in", &hook);
    assert_ne!(behavior, RECORD_BOUNDED_AUDIT);
    behavior
}

const INSPECT: &str = "request['kind']=='inspect'";
const REDUCE: &str = "request['kind']=='reduce'";

fn install(fixture: &Fixture, name: &str, body: &str) {
    let path = fixture.root().join(name);
    std::fs::write(&path, writer(body)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn parallel(fixture: &Fixture, limit: usize) {
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let config = if config.contains("max_parallel: ") {
        config.replace("max_parallel: 1", &format!("max_parallel: {limit}"))
    } else {
        config.replacen(
            "max_calls: ",
            &format!("max_parallel: {limit}, max_calls: "),
            1,
        )
    };
    std::fs::write(&fixture.config, config).unwrap();
}

/// The node the writer recorded and the summary its Work keeps for it.
fn written(fixture: &Fixture, case: &str) -> (String, String) {
    let error = std::fs::read_to_string(fixture.root().join("writer-error")).unwrap_or_default();
    let marker = std::fs::read(fixture.root().join("writer-ran"));
    let [work, node]: [String; 2] = serde_json::from_slice(
        &marker.unwrap_or_else(|_| panic!("{case}: the writer recorded nothing: {error}")),
    )
    .unwrap();
    let path = format!("vault/.lorekeeper/work/{work}/nodes/{node}.json");
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join(path)).unwrap()).unwrap();
    let summary = stored["output"]["summary"].as_str().unwrap().to_owned();
    (node, summary)
}

fn assert_unhalted(report: &serde_json::Value, case: &str) {
    assert_eq!(report["halted"], false, "{case}: {report}");
    assert!(report["halt_kind"].is_null(), "{case}: {report}");
}

fn queue_fixture(behavior: &str) -> Fixture {
    queue_quantum_fixture(&format!("{WHOLE_SECTION}\n{behavior}"), 8, 1, None, 1, 3000)
}

#[test]
fn an_observation_recorded_while_its_host_is_checked_is_not_requested_again() {
    for case in ["audit", "audit wave", "queue"] {
        let fixture = if case == "queue" {
            queue_fixture(RECORD_BOUNDED_AUDIT)
        } else {
            bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT)
        };
        if case == "audit wave" {
            parallel(&fixture, 2);
        }
        install(&fixture, "on-version", OBSERVE);
        let operation = if case == "queue" {
            "process"
        } else {
            "knowledge"
        };
        let (_, report) = fixture.run(operation);
        let (node, summary) = written(&fixture, case);
        assert_unhalted(&report, case);
        assert_eq!(summary, "Recorded by another writer.", "{case}");
        let calls = bounded_calls(&fixture);
        assert!(
            !calls.is_empty() && calls.iter().all(|call| call["node_id"] != node.as_str()),
            "{case}: the settled node is not sent: {report}"
        );
    }
}

#[test]
fn an_observation_recorded_during_its_call_is_kept_whatever_the_host_answers() {
    for (when, answer, ending) in [
        (INSPECT, "completes", "pass"),
        (
            INSPECT,
            "needs action",
            "print(json.dumps({'status':'needs-action','observation':None,'action':'An operator decision is needed.'})); raise SystemExit(0)",
        ),
        (INSPECT, "exits", "raise SystemExit(7)"),
        (REDUCE, "completes", "pass"),
    ] {
        let case = format!("{when} {answer}");
        let fixture = reducing_audit_fixture("codex", 64, &during_call(when, "node_id", ending));
        install(&fixture, "writer", OBSERVE);
        let (_, report) = fixture.run("knowledge");
        assert_eq!(
            written(&fixture, &case).1,
            "Recorded by another writer.",
            "{case}"
        );
        assert_unhalted(&report, &case);
        assert_eq!(
            report["audit"][0]["assessed_path"], "wiki/concepts/large.md",
            "{case}: {report}"
        );
    }
    for (case, limit) in [("queue", 1), ("queue wave", 2)] {
        let fixture = queue_fixture(&during_call(INSPECT, "node_id", "pass"));
        parallel(&fixture, limit);
        install(&fixture, "writer", OBSERVE);
        let (_, report) = fixture.run("process");
        assert_eq!(
            written(&fixture, case).1,
            "Recorded by another writer.",
            "{case}"
        );
        assert_unhalted(&report, case);
    }
}

/// The writer amends an observation beneath the reduction the call makes, whose input moved on.
#[test]
fn a_reduction_whose_child_is_amended_during_its_call_is_prepared_again() {
    let child = "request['children'][0]['node_id']";
    let fixture = reducing_audit_fixture("codex", 64, &during_call(REDUCE, child, "pass"));
    install(&fixture, "writer", OBSERVE);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(written(&fixture, "child").1, "Recorded by another writer.");
    assert_unhalted(&report, "child");
    assert_eq!(
        report["audit"][0]["assessed_path"], "wiki/concepts/large.md",
        "{report}"
    );
}

/// The writer amends an observation beneath a reduction already made, which is stale again when
/// the call's own reduction is recorded: the Work completes no more nodes than before the call.
#[test]
fn an_observation_is_recorded_though_another_writer_left_as_few_nodes_complete() {
    let calls =
        "[json.loads(line) for line in (root/'bounded-calls.jsonl').read_text().splitlines()]";
    let behavior = during_call(
        &format!(
            "{REDUCE} and any(call['kind']=='reduce' for call in {calls} if call['action']=='inspect')"
        ),
        &format!("next(call['node_id'] for call in {calls} if call.get('kind')=='inspect')"),
        "pass",
    );
    let fixture = reducing_audit_fixture("codex", 64, &behavior);
    let page = fixture.root().join("vault/wiki/concepts/large.md");
    let body = std::fs::read_to_string(&page).unwrap()
        + &"\nEvidence clause with Unicode 한🙂 remains source scoped.\n".repeat(700);
    std::fs::write(page, body).unwrap();
    record_discovery(&fixture, "wiki/concepts/large.md");
    // Every frontier's assessment fails, so the Work goes on reducing.
    std::fs::write(fixture.root().join("audit-response-mode"), "exit").unwrap();
    install(&fixture, "writer", OBSERVE);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(
        written(&fixture, "earlier reduction").1,
        "Recorded by another writer."
    );
    assert_unhalted(&report, "earlier reduction");
}

/// The recorded observation is the one a released probe holds: its turn passes on, as for any
/// hold that settled without its call.
#[test]
fn a_probe_recorded_while_its_host_is_checked_spends_no_call_on_its_node() {
    let behavior =
        format!("if [ -f \"$TEST_EXECUTION_ROOT/fail\" ]; then exit 7; fi\n{RECORD_BOUNDED_AUDIT}");
    let fixture = bounded_audit_fixture("codex", 64, &behavior);
    std::fs::write(fixture.root().join("fail"), "").unwrap();
    fixture.run("knowledge");
    std::fs::remove_file(fixture.root().join("fail")).unwrap();
    let path = walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/work"))
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .find(|path| path.ends_with("inspection-timeouts.json"))
        .expect("the failed inspection is held");
    let mut attempts: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let work = attempts["work_id"].as_str().unwrap().to_owned();
    let entries = attempts["entries"].as_object_mut().unwrap();
    let node = entries.keys().next().unwrap().clone();
    for entry in entries.values_mut() {
        let host = entry["failure"]["host"].as_object_mut().unwrap();
        host.insert("profile".into(), "retired".into());
        host.insert("at".into(), "2026-01-01T00:00:00Z".into());
        host.remove("probe_failures");
    }
    std::fs::write(&path, serde_json::to_vec(&attempts).unwrap()).unwrap();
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
    std::fs::write(
        fixture.root().join("writer-target"),
        serde_json::to_vec(&[&work, &node]).unwrap(),
    )
    .unwrap();
    install(&fixture, "on-version", OBSERVE);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(written(&fixture, "probe").1, "Recorded by another writer.");
    assert_unhalted(&report, "probe");
    assert!(
        bounded_calls(&fixture)
            .iter()
            .all(|call| call["node_id"] != node.as_str()),
        "{report}"
    );
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|stage| { stage["name"] != "bounded work receipt" || stage["state"] != "failed" }),
        "{report}"
    );
}

#[test]
fn a_node_held_while_its_host_is_checked_is_not_requested() {
    let fixture = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    install(
        &fixture,
        "on-version",
        r#"
work=works()[0]
node=cli('work','status',work)['ready'][0]
cli('work','hold',work,node,'--reason','Held by an operator.')
wrote([work,node])
"#,
    );
    let (_, report) = fixture.run("knowledge");
    let [_, node]: [String; 2] =
        serde_json::from_slice(&std::fs::read(fixture.root().join("writer-ran")).unwrap()).unwrap();
    assert_unhalted(&report, "held");
    assert!(
        bounded_calls(&fixture)
            .iter()
            .all(|call| call["node_id"] != node.as_str()),
        "{report}"
    );
}

/// An operator holds the node while its host runs and the host then fails: the hold stands.
#[test]
fn a_node_held_during_its_failed_call_stays_held_without_halting_the_run() {
    let behavior = RECORD_BOUNDED_AUDIT.replace(
        "    if native:\n        for key in",
        &format!(
            "    if native and not (root/'held').exists():\n        (root/'held').write_text('')\n        subprocess.run([{:?}, '--config', str(root/'config.yaml'), 'work', 'hold', work_id, node_id, '--reason', 'Held by an operator.'], check=True, stdout=subprocess.DEVNULL)\n        raise SystemExit(7)\n    if native:\n        for key in",
            env!("CARGO_BIN_EXE_lore")
        ),
    );
    assert_ne!(behavior, RECORD_BOUNDED_AUDIT);
    let fixture = bounded_audit_fixture("codex", 64, &behavior);
    let (_, report) = fixture.run("knowledge");
    assert!(fixture.root().join("held").exists(), "{report}");
    assert_unhalted(&report, "held");
    assert!(
        report["stages"].as_array().unwrap().iter().any(|stage| {
            stage["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("Held by an operator."))
        }),
        "{report}"
    );
}

/// Amends the first observation a host made.
const AMEND: &str = r#"
calls=[json.loads(line) for line in (root/'bounded-calls.jsonl').read_text().splitlines()]
observe(works()[0], next(call['node_id'] for call in calls if call.get('kind')=='inspect'))
"#;

/// Finishes the only Work, a section's.
const FINISH_SECTION: &str = r#"
work=works()[0]
subject=cli('work','result',work)['context']['subject']
result={key:subject[key] for key in ['task_id','cache_hash','target_revision']}
wrote(cli('work','finish',work,'--file',saved({**result,'body':'Written by another writer.'})))
"#;

const APPLY: &str = "\ncli('queue','apply','--json')\n";

/// Plans the Work of the only queue task.
const PLAN: &str = r#"
task=cli('queue','status','--json')['data']['tasks'][0]['task_id']
wrote(cli('work','plan','--task-id',task)['work_id'])
"#;

/// Finishes the only Work, an audit subject's.
const FINISH_AUDIT: &str = r#"
work=works()[0]
subject=cli('work','result',work)['context']['subject']
assessment={key:subject[key] for key in ['path','file_revision','input_revision']}
assessment.update(disposition='reviewed', reason='Written by another writer.', reviews=[])
results=saved({'assessments':[assessment]})
wrote(cli('work','finish',work,'--file',results))
"#;

const PUBLISH_AUDIT: &str = "\ncli('wiki','audit-record','--file',results)\n";

/// Assesses the subject `a` without a Work.
const ASSESS: &str = r#"
candidate=cli('wiki','audit-plan','--path','wiki/concepts/a.md')['candidates'][0]
assessment={key:candidate[key] for key in ['path','file_revision','input_revision']}
assessment.update(disposition='reviewed', reason='Written by another writer.', reviews=[])
cli('wiki','audit-record','--file',saved({'assessments':[assessment]}))
wrote(None)
"#;

/// Decides the packet being screened, or every task's while none is.
const DECIDE: &str = r#"
started=[json.loads(path.read_text())['request']['request_revision'] for path in root.glob('screening-start-*.json')]
decided=[]
for task in [row['task_id'] for row in cli('queue','status','--json')['data']['tasks']]:
    request=cli('work','select','--task-id',task)['request']
    if started and request['request_revision'] not in started: continue
    cli('work','select-record','--task-id',task,'--file',saved({'task_id':task,'request_revision':request['request_revision'],
        'decisions':[{'candidate_key':row['candidate_key'],'decision':'not-selected','reason':'Written by another writer.'}
                     for row in request['candidates']]}))
    decided.append(request['request_revision'])
wrote(decided)
"#;

/// `behavior` with the writer run where `anchor` starts; the call that ran it goes on to `ending`.
fn interrupted(behavior: &str, anchor: &str, ending: &str) -> String {
    let indent = &anchor[..anchor.len() - anchor.trim_start().len()];
    let hook = format!(
        "{indent}first=not (root/'writer-claim').exists()\n{indent}__import__('subprocess').run([str(root/'writer')], check=True)\n{indent}if first:\n{indent}    {ending}\n{anchor}"
    );
    let interrupted = behavior.replace(anchor, &hook);
    assert_ne!(interrupted, behavior, "{anchor}");
    interrupted
}

const EXITS: &str = "raise SystemExit(7)";

fn assert_wrote(fixture: &Fixture, case: &str) {
    let error = std::fs::read_to_string(fixture.root().join("writer-error")).unwrap_or_default();
    assert!(
        fixture.root().join("writer-ran").exists(),
        "{case}: the writer recorded nothing: {error}"
    );
}

fn stored(fixture: &Fixture, path: &str) -> String {
    std::fs::read_to_string(fixture.root().join("vault").join(path)).unwrap()
}

#[test]
fn a_section_whose_work_moves_during_its_call_neither_replaces_it_nor_halts() {
    // (writer, whether the source's Work is bounded, whether its body is the writer's)
    for (case, writer, bounded, wrote) in [
        ("amended", AMEND.to_owned(), true, false),
        ("finished", FINISH_SECTION.to_owned(), true, true),
        ("applied", format!("{FINISH_SECTION}{APPLY}"), true, true),
        ("planned", PLAN.to_owned(), false, false),
    ] {
        for ending in ["pass", EXITS] {
            let case = format!("{case} {ending}");
            let behavior = interrupted(WHOLE_SECTION, "work=request['work']", ending);
            let fixture = queue_quantum_fixture(
                &format!("{behavior}\n{RECORD_BOUNDED_AUDIT}"),
                8,
                1,
                None,
                1,
                if bounded { 3000 } else { 20 },
            );
            install(&fixture, "writer", &writer);
            let (_, report) = fixture.run("process");
            assert_wrote(&fixture, &case);
            assert_unhalted(&report, &case);
            let body = stored(&fixture, "wiki/documents/source-0.md");
            assert_eq!(
                body.contains("Written by another writer."),
                wrote,
                "{case}: {report}\n{body}"
            );
            assert!(
                wrote || body.contains("Completed the evidence review task"),
                "{case}: {report}\n{body}"
            );
        }
    }
}

#[test]
fn an_audit_work_finished_during_its_call_keeps_that_assessment() {
    for (case, writer, ending) in [
        ("finished", FINISH_AUDIT.to_owned(), "pass"),
        ("finished", FINISH_AUDIT.to_owned(), EXITS),
        (
            "published",
            format!("{FINISH_AUDIT}{PUBLISH_AUDIT}"),
            "pass",
        ),
    ] {
        let case = format!("{case} {ending}");
        let subject = "    subject=request['context']['subject']\n";
        let behavior = interrupted(
            RECORD_BOUNDED_AUDIT,
            "    assessment={key:subject[key]",
            ending,
        )
        .replace(
            subject,
            &format!("{subject}    if request['kind']=='finalize-frontier': raise SystemExit(7)\n"),
        );
        let fixture = bounded_audit_fixture("codex", 64, &behavior);
        install(&fixture, "writer", &writer);
        // The frontier's assessment is held, so the next run reduces to the root it finishes.
        fixture.run("knowledge");
        let (output, report) = fixture.run("knowledge");
        assert_wrote(&fixture, &case);
        assert_unhalted(&report, &case);
        let assessed = stored(&fixture, ".lorekeeper/knowledge-audit.json");
        assert!(
            assessed.contains("Written by another writer.")
                && !assessed.contains("Fixture completes guarded"),
            "{case}: {assessed}"
        );
        assert!(
            output.status.success() || ending == EXITS,
            "{case}: {report}"
        );
    }
}

#[test]
fn a_subject_assessed_during_its_whole_call_keeps_that_assessment_and_holds_nothing() {
    for (case, ending) in [
        ("completes", "pass"),
        ("exits", EXITS),
        (
            "needs action",
            "value['results'][0].update(status='needs-action',disposition=None)",
        ),
        ("unusable", "value['results'][0].update(reason=' ')"),
    ] {
        let behavior = interrupted(
            RECORD_AUDIT,
            "if '--output-last-message' in sys.argv:",
            ending,
        );
        let fixture = Fixture::new("codex", 30, &behavior);
        let config = std::fs::read_to_string(&fixture.config).unwrap()
            + "graph:\n  audit:\n    batch_size: 2\n    subjects: [concept, document]\n";
        std::fs::write(&fixture.config, config).unwrap();
        for name in ["a", "b"] {
            write_audit_concept(&fixture, name);
        }
        install(&fixture, "writer", ASSESS);
        let (_, report) = fixture.run("knowledge");
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        let assessed: serde_json::Value =
            serde_json::from_str(&stored(&fixture, ".lorekeeper/knowledge-audit.json")).unwrap();
        assert_eq!(
            assessed["entries"]["wiki/concepts/a.md"]["reason"], "Written by another writer.",
            "{case}: {assessed}"
        );
        assert_eq!(
            assessed["entries"]["wiki/concepts/b.md"].is_null(),
            ending == EXITS,
            "{case}: the peer's own judgment is recorded: {assessed}"
        );
        for store in ["audit-actions", "audit-preparation-attempts"] {
            let held = std::fs::read_dir(fixture.root().join("vault/.lorekeeper").join(store))
                .into_iter()
                .flatten()
                .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
                .any(|held| held.contains("wiki/concepts/a.md"));
            assert!(!held, "{case}: {store}");
        }
    }
}

#[test]
fn candidate_decisions_recorded_during_their_packets_call_are_kept_whatever_the_host_answers() {
    for (case, ending) in [
        ("completes", "pass"),
        ("exits", EXITS),
        (
            "unusable",
            "mode='missing-reference'; leader=True; (root/'screening-mode').write_text('good')",
        ),
        ("is checked", ""),
    ] {
        let fixture = parallel_screening_fixture("codex", "good", 2);
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("max_parallel: 2", "max_parallel: 1");
        std::fs::write(&fixture.config, config).unwrap();
        std::fs::write(fixture.root().join("screening-expected"), "1").unwrap();
        if ending.is_empty() {
            install(&fixture, "on-version", DECIDE);
        } else {
            let agent = fixture.root().join("agent executable");
            let script = std::fs::read_to_string(&agent).unwrap();
            let script = interrupted(&script, "output={'decisions':", ending);
            std::fs::write(&agent, script).unwrap();
            install(&fixture, "writer", DECIDE);
        }
        let (_, report) = fixture.run("process");
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        let decided: Vec<String> = serde_json::from_str(
            &std::fs::read_to_string(fixture.root().join("writer-ran")).unwrap(),
        )
        .unwrap();
        assert_eq!(decided.len(), if ending.is_empty() { 2 } else { 1 });
        for revision in &decided {
            let call = format!("screening-start-{revision}.json");
            let sent = fixture.root().join(call).exists();
            assert_eq!(sent, !ending.is_empty(), "{case}: {report}");
        }
        let packets =
            walkdir::WalkDir::new(fixture.root().join("vault/.lorekeeper/queue/screening"))
                .into_iter()
                .map(|entry| entry.unwrap().into_path())
                .filter(|path| {
                    path.parent()
                        .is_some_and(|parent| parent.ends_with("packets"))
                })
                .map(|path| std::fs::read_to_string(path).unwrap())
                .filter(|packet| {
                    let packet: serde_json::Value = serde_json::from_str(packet).unwrap();
                    decided.contains(
                        &packet["request"]["request_revision"]
                            .as_str()
                            .unwrap()
                            .into(),
                    )
                })
                .collect::<Vec<_>>();
        assert_eq!(packets.len(), decided.len(), "{case}: {report}");
        assert!(
            packets
                .iter()
                .all(|packet| packet.contains("Written by another writer.")),
            "{case}: {report}"
        );
    }
}

#[test]
fn a_task_retired_during_its_screening_call_is_planned_away_without_halting() {
    let fixture = parallel_screening_fixture("codex", "good", 2);
    let agent = fixture.root().join("agent executable");
    let script = std::fs::read_to_string(&agent).unwrap();
    let anchor = "output={'decisions':";
    let retires = format!(
        "for queued in (root/'vault/.lorekeeper/queue').glob('*.jsonl'): queued.unlink()\n{anchor}"
    );
    std::fs::write(&agent, script.replace(anchor, &retires)).unwrap();
    let (_, report) = fixture.run("process");
    assert_unhalted(&report, "retired");
    assert!(
        report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|step| step["outcome"] == "inputs-changed"),
        "{report}"
    );
}
