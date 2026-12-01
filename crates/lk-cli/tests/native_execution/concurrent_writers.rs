//! An ordinary command that writes between a request's preparation and its recording: the run
//! adopts what it finds or prepares the Work again, and never halts over it.

use super::*;

/// Records one observation of a Work through the CLI, once: of the Work and node given, named in
/// `writer-target`, or else of the first ready node of the only Work.
const WRITER: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
marker=root/'writer-ran'
# Parallel calls reach this together; one of them writes.
try: (root/'writer-claim').open('x').close()
except FileExistsError: raise SystemExit(0)
def cli(*args):
    done=subprocess.run([LORE, '--config', str(root/'config.yaml'), *args], capture_output=True, text=True)
    if done.returncode:
        (root/'writer-error').write_text(done.stdout+done.stderr)
        raise SystemExit(done.returncode)
    return json.loads(done.stdout)
target=root/'writer-target'
if target.exists(): sys.argv[1:]=json.loads(target.read_text())
works=sorted(path.parent.name for path in (root/'vault/.lorekeeper/work').glob('*/plan.json'))
work=sys.argv[1] if len(sys.argv)>1 else works[0]
node=sys.argv[2] if len(sys.argv)>2 else cli('work','status',work)['ready'][0]
request=cli('work','read',work,node)
output={'work_id':work,'node_id':node,'input_revision':request['input_revision'],'summary':'Recorded by another writer.',
        'findings':[],'source_questions':[],'unresolved':[],'resolutions':[]}
(root/'writer-output.json').write_text(json.dumps(output))
cli('work','record','--file',str(root/'writer-output.json'))
marker.write_text(json.dumps([work,node]))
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

fn install(fixture: &Fixture, name: &str) {
    let path = fixture.root().join(name);
    let lore = format!("{:?}", env!("CARGO_BIN_EXE_lore"));
    std::fs::write(&path, WRITER.replace("LORE", &lore)).unwrap();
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
        install(&fixture, "on-version");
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
        install(&fixture, "writer");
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
        install(&fixture, "writer");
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
    install(&fixture, "writer");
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
    install(&fixture, "writer");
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
    install(&fixture, "on-version");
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
    let path = fixture.root().join("on-version");
    let lore = format!("{:?}", env!("CARGO_BIN_EXE_lore"));
    let holds = WRITER
        .replace(
            "cli('work','record','--file',str(root/'writer-output.json'))",
            "cli('work','hold',work,node,'--reason','Held by an operator.')",
        )
        .replace("LORE", &lore);
    std::fs::write(&path, holds).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
