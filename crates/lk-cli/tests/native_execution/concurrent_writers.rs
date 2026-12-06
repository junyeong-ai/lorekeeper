//! An ordinary command that writes between a request's preparation and its recording: the run
//! adopts what it finds or prepares the Work again, and never halts over it.

use super::*;

/// Runs `body` once, whichever of the calls that reach it together is first.
fn writer(body: &str) -> String {
    format!("{WRITER}{body}").replace("@lore@", &format!("{:?}", env!("CARGO_BIN_EXE_lore")))
}

const WRITER: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
store=root/'vault/.lorekeeper/work'
try: (root/'writer-claim').open('x').close()
except FileExistsError: raise SystemExit(0)
def cli(*args, config=root/'config.yaml'):
    # A child of the run is bound to its configuration; another writer is not.
    env={key:value for key,value in os.environ.items() if not key.startswith('LORE_')}
    done=subprocess.run([@lore@, '--config', str(config), *args], capture_output=True, text=True, env=env)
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
        let behavior = during_call(when, "node_id", ending);
        let fixture = if when == REDUCE {
            reducing_audit_fixture("codex", 64, &behavior)
        } else {
            bounded_audit_fixture("codex", 64, &behavior)
        };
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
    let fixture = queue_fixture(&during_call(INSPECT, "node_id", "pass"));
    parallel(&fixture, 2);
    install(&fixture, "writer", OBSERVE);
    let (_, report) = fixture.run("process");
    assert_eq!(
        written(&fixture, "queue wave").1,
        "Recorded by another writer."
    );
    assert_unhalted(&report, "queue wave");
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

/// Finishes the only Work, a section's, reducing it to the root `work finish` seals.
const FINISH_SECTION: &str = r#"
work=works()[0]
while cli('work','status',work)['ready']: observe(work, cli('work','status',work)['ready'][0])
subject=cli('work','result',work)['context']['subject']
result={key:subject[key] for key in ['task_id','cache_hash','target_revision']}
wrote(cli('work','finish',work,'--file',saved({**result,'body':'Written by another writer.'})))
"#;

/// Amends an observation beneath the completion the writer sealed.
const REOPEN: &str = "\nobserve(work, next(call['node_id'] for call in map(json.loads,(root/'bounded-calls.jsonl').read_text().splitlines()) if call.get('kind')=='inspect'))\n";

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

/// Assesses the subject `large` whole, under a configuration whose bounds hold it.
const ASSESS_ELSEWHERE: &str = r#"
config=root/'other.yaml'
config.write_text((root/'config.yaml').read_text().replace('max_input_bytes: 8192','max_input_bytes: 1048576').replace('max_input_bytes: 4096','max_input_bytes: 1048576'))
candidate=cli('wiki','audit-plan','--path','wiki/concepts/large.md',config=config)['candidates'][0]
assessment={key:candidate[key] for key in ['path','file_revision','input_revision']}
assessment.update(disposition='reviewed', reason='Written by another writer.', reviews=[])
cli('wiki','audit-record','--file',saved({'assessments':[assessment]}),config=config)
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
    // (writer, whether the source's Work is bounded, whether its body is the writer's, endings)
    let both = ["pass", EXITS];
    for (case, writer, bounded, wrote, endings) in [
        ("amended", AMEND.to_owned(), true, false, &both[..1]),
        ("finished", FINISH_SECTION.to_owned(), true, true, &both[..]),
        (
            "applied",
            format!("{FINISH_SECTION}{APPLY}"),
            true,
            true,
            &both[..1],
        ),
        (
            "reopened",
            format!("{FINISH_SECTION}{REOPEN}"),
            true,
            false,
            &both[1..],
        ),
        ("planned", PLAN.to_owned(), false, false, &both[..]),
    ] {
        for ending in endings {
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
            assert_eq!(
                report["queue_application"]["applied_syntheses"], 0,
                "{case}: a section is no synthesis: {report}"
            );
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
            if case == format!("finished {EXITS}") {
                // The failed call itself adopts the writer's completion, as no later step does.
                let steps = report["work_steps"].as_array().unwrap();
                let adopted = steps
                    .iter()
                    .filter(|step| step["outcome"] == "already-complete")
                    .collect::<Vec<_>>();
                assert_eq!(adopted.len(), 1, "{case}: {report}");
                assert!(!adopted[0]["host_failure"].is_null(), "{case}: {report}");
            }
        }
    }
}

#[test]
fn finishing_a_work_again_replaces_the_result_its_amended_evidence_refused() {
    let behavior = interrupted(WHOLE_SECTION, "work=request['work']", "pass");
    let behavior = format!("{behavior}\n{RECORD_BOUNDED_AUDIT}");
    // The run's calls end with the frontier call the writer interrupts, so the refusal stays.
    let fixture = queue_quantum_fixture(&behavior, 3, 1, None, 1, 3000);
    install(&fixture, "writer", &format!("{FINISH_SECTION}{REOPEN}"));
    let (_, report) = fixture.run("process");
    assert_wrote(&fixture, "reopened");
    let groups = &report["queue_application"]["latest"]["groups"];
    assert!(
        groups.to_string().contains("evidence-scope-changed"),
        "{report}"
    );
    std::fs::remove_file(fixture.root().join("writer-claim")).unwrap();
    let again = FINISH_SECTION.replace("Written by", "Finished again by");
    install(&fixture, "writer", &again);
    let wrote = std::process::Command::new(fixture.root().join("writer"))
        .env("TEST_EXECUTION_ROOT", fixture.root())
        .status()
        .unwrap();
    assert!(wrote.success());
    let (output, report) = fixture.run("process");
    assert!(output.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert!(
        stored(&fixture, "wiki/documents/source-0.md")
            .contains("Finished again by another writer."),
        "{report}"
    );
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
        assert!(output.status.success(), "{case}: {report}");
    }
}

#[test]
fn a_subject_assessed_elsewhere_during_a_bounded_call_leaves_the_run_with_that_assessment() {
    let finalizer = Some("    assessment={key:subject[key]");
    let inspection = Some("    unresolved=[] if native");
    // Without an anchor the writer runs while the host is checked, before any call.
    for (case, anchor, ending, limit, roles) in [
        ("finalizer completes", finalizer, "pass", 1, (2, 1)),
        ("finalizer exits", finalizer, EXITS, 1, (2, 1)),
        ("inspection", inspection, "pass", 1, (1, 0)),
        ("host check", None, "", 1, (0, 0)),
        ("host check of a wave", None, "", 2, (0, 0)),
    ] {
        let behavior = match anchor {
            Some(anchor) => interrupted(RECORD_BOUNDED_AUDIT, anchor, ending),
            None => RECORD_BOUNDED_AUDIT.to_owned(),
        };
        let fixture = bounded_audit_fixture("codex", 64, &behavior);
        parallel(&fixture, limit);
        let hook = anchor.map_or("on-version", |_| "writer");
        install(&fixture, hook, ASSESS_ELSEWHERE);
        let (_, report) = fixture.run("knowledge");
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        let sent = |role: &str| {
            let steps = report["work_steps"].as_array().unwrap();
            steps
                .iter()
                .filter(|step| step["role"] == role && !step["agent_duration_ms"].is_null())
                .count()
        };
        assert_eq!(
            (sent("evidence"), sent("finalizer")),
            roles,
            "{case}: no call follows the assessment: {report}"
        );
        assert!(
            report["stages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|stage| stage["name"] == "audit subject settled"),
            "{case}: {report}"
        );
        let assessed: serde_json::Value =
            serde_json::from_str(&stored(&fixture, ".lorekeeper/knowledge-audit.json")).unwrap();
        assert_eq!(
            assessed["entries"]["wiki/concepts/large.md"]["reason"], "Written by another writer.",
            "{case}: {assessed}"
        );
        let attempts = fixture
            .root()
            .join("vault/.lorekeeper/audit-preparation-attempts");
        assert!(
            std::fs::read_dir(attempts)
                .into_iter()
                .flatten()
                .next()
                .is_none(),
            "{case}: the failed call holds nothing"
        );
    }
}

fn serial_screening_fixture() -> Fixture {
    let fixture = parallel_screening_fixture("codex", "good", 2);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_parallel: 2", "max_parallel: 1");
    std::fs::write(&fixture.config, config).unwrap();
    std::fs::write(fixture.root().join("screening-expected"), "1").unwrap();
    fixture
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
        let fixture = serial_screening_fixture();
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
fn a_task_settled_during_its_screening_call_is_planned_away_without_halting() {
    let retire = "for queued in (root/'vault/.lorekeeper/queue').glob('*.jsonl'): queued.unlink()";
    // Every extraction is marked done, as applying its result does, and keeps its pending row.
    let complete = "for page in (root/'vault/wiki/documents').glob('source*.md'):\n    raw=page.read_text()\n    key=raw.split('  concepts: ',1)[1].splitlines()[0]\n    page.write_text(raw.replace('  concepts: '+key,'  concepts: '+key+'\\n  concepts_done: '+key))";
    for (case, settles) in [("retired", retire), ("done", complete)] {
        let fixture = serial_screening_fixture();
        let agent = fixture.root().join("agent executable");
        let script = std::fs::read_to_string(&agent).unwrap();
        let anchor = "output={'decisions':";
        std::fs::write(
            &agent,
            script.replace(anchor, &format!("{settles}\n{anchor}")),
        )
        .unwrap();
        let (_, report) = fixture.run("process");
        assert_unhalted(&report, case);
        let outcomes = report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["outcome"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(outcomes, ["inputs-changed"], "{case}: {report}");
        assert_eq!(screening_packets(&fixture), 0, "{case}: {report}");
    }
}

/// Records the discovery of the only queue task.
const DISCOVER: &str = r#"
row=cli('queue','status','--json')['data']['tasks'][0]
cli('work','discover','--task-id',row['task_id'],'--file',saved({'target_revision':row['target_revision'],
    'queries':[{'query':'transactional outbox','phrase':True,'spacing':False}]}))
wrote(None)
"#;

/// Records the discovery of the audit subject `a`.
const DISCOVER_AUDIT: &str = r#"
candidate=cli('wiki','audit-plan','--path','wiki/concepts/a.md')['candidates'][0]
cli('wiki','audit-discover','--file',saved({'path':candidate['path'],'file_revision':candidate['file_revision'],
    'queries':[{'query':'transactional outbox','phrase':True,'spacing':False}]}))
wrote(None)
"#;

const RETIRE: &str = r#"
for queued in (root/'vault/.lorekeeper/queue').glob('*.jsonl'): queued.unlink()
wrote(None)
"#;

fn one_call(fixture: &Fixture) {
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let limited = config.replace("max_calls: 64", "max_calls: 1").replace(
        "  default_profile: primary\n  profiles",
        "  default_profile: primary\n  work: {max_calls: 1}\n  profiles",
    );
    assert_ne!(limited, config);
    std::fs::write(&fixture.config, limited).unwrap();
}

#[test]
fn a_discovery_recorded_during_its_call_holds_nothing_and_a_retired_task_halts_nothing() {
    for (case, writer, ending, outcome) in [
        ("recorded", DISCOVER, "pass", "already-complete"),
        ("recorded", DISCOVER, EXITS, "already-complete"),
        ("retired", RETIRE, "pass", "inputs-changed"),
        ("retired", RETIRE, EXITS, "inputs-changed"),
    ] {
        let case = format!("{case} {ending}");
        let (fixture, _) = oversized_extraction_fixture(&["source"]);
        one_call(&fixture);
        let agent = fixture.root().join("agent executable");
        let script = std::fs::read_to_string(&agent).unwrap();
        let anchor = "        value={'subjects':[{'subject_ref'";
        std::fs::write(&agent, interrupted(&script, anchor, ending)).unwrap();
        install(&fixture, "writer", writer);
        let (_, report) = fixture.run("process");
        assert_wrote(&fixture, &case);
        assert_unhalted(&report, &case);
        assert_eq!(
            report["work_steps"][0]["outcome"], outcome,
            "{case}: {report}"
        );
    }
    let (fixture, _) = oversized_extraction_fixture(&["source"]);
    std::fs::write(
        fixture.root().join("fail-discovery"),
        "wiki/documents/source.md",
    )
    .unwrap();
    fixture.run("process");
    let attempts = fixture
        .root()
        .join("vault/.lorekeeper/queue/preparation-attempts");
    assert_eq!(std::fs::read_dir(&attempts).unwrap().count(), 1);
    install(&fixture, "writer", DISCOVER);
    let wrote = std::process::Command::new(fixture.root().join("writer"))
        .env("TEST_EXECUTION_ROOT", fixture.root())
        .status()
        .unwrap();
    assert!(wrote.success());
    assert_eq!(
        std::fs::read_dir(&attempts).unwrap().count(),
        0,
        "a recorded discovery leaves no attempt of it for a probe"
    );
    let behavior = interrupted(RECORD_AUDIT, "    value={'subjects':rows}", EXITS);
    let fixture = Fixture::new("codex", 30, &behavior);
    one_call(&fixture);
    write_audit_concept(&fixture, "a");
    let page = fixture.root().join("vault/wiki/concepts/a.md");
    let raw = std::fs::read_to_string(&page).unwrap();
    std::fs::write(&page, raw + "\nAn edit its discovery did not read.\n").unwrap();
    install(&fixture, "writer", DISCOVER_AUDIT);
    let (_, report) = fixture.run("knowledge");
    assert_wrote(&fixture, "audit");
    assert_unhalted(&report, "audit");
    assert_eq!(
        report["work_steps"][0]["outcome"], "already-complete",
        "{report}"
    );
    assert_eq!(report["audit_deferred_count"], 0, "{report}");
}

/// Two whole subjects `a` and `b`, audited `batch` at a time.
fn whole_audit_fixture(behavior: &str, batch: usize) -> Fixture {
    let fixture = Fixture::new("codex", 30, behavior);
    let config = std::fs::read_to_string(&fixture.config).unwrap()
        + &format!(
            "graph:\n  audit:\n    batch_size: {batch}\n    subjects: [concept, document]\n"
        );
    std::fs::write(&fixture.config, config).unwrap();
    for name in ["a", "b"] {
        write_audit_concept(&fixture, name);
    }
    fixture
}

/// The reason `name` was assessed with.
fn assessed(fixture: &Fixture, name: &str) -> String {
    let store: serde_json::Value =
        serde_json::from_str(&stored(fixture, ".lorekeeper/knowledge-audit.json")).unwrap();
    store["entries"][format!("wiki/concepts/{name}.md")]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The batches of one invocation.
fn batches(fixture: &Fixture, count: usize) -> Vec<serde_json::Value> {
    let output = fixture
        .command()
        .args([
            "run",
            "knowledge",
            "--batches",
            &count.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["runs"].as_array().unwrap().clone()
}

/// The outcome of every step, and the calls made, over `runs`.
fn steps(runs: &[serde_json::Value]) -> (Vec<&str>, u64) {
    let outcomes = runs
        .iter()
        .flat_map(|run| run["work_steps"].as_array().unwrap())
        .map(|step| step["outcome"].as_str().unwrap())
        .collect();
    let calls = runs
        .iter()
        .map(|run| run["semantic_calls"].as_u64().unwrap())
        .sum();
    (outcomes, calls)
}

#[test]
fn a_whole_subject_assessed_before_or_during_its_call_keeps_that_assessment() {
    let call = Some("if '--output-last-message' in sys.argv:");
    let mismatched = "value['results'][0]['subject_ref']='s9'";
    // Without an anchor the writer runs while the host is checked, before any call.
    // (batch size, anchor, ending, step outcomes, calls, whether the peer is assessed, halts)
    for (case, batch, anchor, ending, outcomes, calls, peer, halts) in [
        ("completes", 2, call, "pass", vec!["staged"], 1, true, false),
        (
            "exits",
            1,
            call,
            EXITS,
            vec!["already-complete", "staged"],
            2,
            true,
            false,
        ),
        (
            "batch exits",
            2,
            call,
            EXITS,
            vec!["failed"],
            1,
            false,
            false,
        ),
        (
            "mismatched",
            1,
            call,
            mismatched,
            vec!["already-complete", "staged"],
            2,
            true,
            false,
        ),
        (
            "batch mismatched",
            2,
            call,
            mismatched,
            vec!["unsettled"],
            1,
            false,
            true,
        ),
        (
            "is checked",
            1,
            None,
            "",
            vec!["already-complete", "staged"],
            1,
            true,
            false,
        ),
        (
            "batch is checked",
            2,
            None,
            "",
            vec!["unsent", "staged"],
            1,
            true,
            false,
        ),
    ] {
        let behavior = match anchor {
            Some(anchor) => interrupted(RECORD_AUDIT, anchor, ending),
            None => RECORD_AUDIT.to_owned(),
        };
        let fixture = whole_audit_fixture(&behavior, batch);
        install(&fixture, anchor.map_or("on-version", |_| "writer"), ASSESS);
        let runs = batches(&fixture, 2);
        assert_wrote(&fixture, case);
        assert_eq!(steps(&runs), (outcomes, calls), "{case}: {runs:?}");
        assert_eq!(
            assessed(&fixture, "a"),
            "Written by another writer.",
            "{case}"
        );
        let read = assessed(&fixture, "b").starts_with("Read the exact");
        assert_eq!(read, peer, "{case}: {runs:?}");
        let halted = runs.iter().any(|run| run["halted"] == true);
        assert_eq!(halted, halts, "{case}: {runs:?}");
        let deferred = &runs[0]["audit_deferred_count"];
        assert_eq!(
            *deferred,
            u64::from(case == "batch exits"),
            "{case}: {runs:?}"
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

/// A batch of `names`, whose request bound holds one subject.
fn split_audit_fixture(behavior: &str, names: &[&str]) -> Fixture {
    let fixture = whole_audit_fixture(behavior, names.len());
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        "  default_profile: primary\n  work: {max_input_bytes: 24000, max_result_bytes: 1024}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    for name in names {
        write_audit_concept(&fixture, name);
        let page = fixture
            .root()
            .join(format!("vault/wiki/concepts/{name}.md"));
        let raw = std::fs::read_to_string(&page).unwrap();
        std::fs::write(
            &page,
            raw + &"\nA scoped claim with its source.\n".repeat(400),
        )
        .unwrap();
        record_discovery(&fixture, &format!("wiki/concepts/{name}.md"));
    }
    fixture
}

/// The writer assesses the subject named by `'b.md'` or `'a.md'`, whichever the first request
/// reads.
#[test]
fn a_whole_subject_assessed_during_the_first_call_of_its_batch_is_not_sent_again() {
    let call = "if '--output-last-message' in sys.argv:";
    for (case, read, ending, calls) in [
        ("its peer", 'b', "pass", 1),
        ("itself, failed", 'a', EXITS, 2),
    ] {
        let behavior = interrupted(RECORD_AUDIT, call, ending);
        let fixture = split_audit_fixture(&behavior, &["a", "b"]);
        let chosen = ASSESS.replace(
            "wiki/concepts/a.md",
            &format!("wiki/concepts/'+('a' if '{read}.md' in (root/'maintain-command').read_text() else 'b')+'.md"),
        );
        install(&fixture, "writer", &chosen);
        let (_, report) = fixture.run("knowledge");
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        assert_eq!(sent(&report), vec!["finalizer"; calls], "{case}: {report}");
        let reasons = [assessed(&fixture, "a"), assessed(&fixture, "b")];
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "Written by another writer.")
                && reasons
                    .iter()
                    .any(|reason| reason.starts_with("Read the exact")),
            "{case}: {reasons:?}: {report}"
        );
    }
}

/// Removes the subject the first call assessed while the second call runs.
const REMOVE_ASSESSED: &str = r#"
store=json.loads((root/'vault/.lorekeeper/knowledge-audit.json').read_text())
assessed=[path for path in store['entries'] if (root/'vault'/path).exists()]
if not assessed:
    (root/'writer-claim').unlink()
    raise SystemExit(0)
(root/'vault'/assessed[0]).unlink()
wrote(assessed)
"#;

#[test]
fn a_subject_removed_after_its_assessment_leaves_its_peer_verified() {
    let call = "if '--output-last-message' in sys.argv:";
    let behavior = interrupted(RECORD_AUDIT, call, "pass");
    let fixture = split_audit_fixture(&behavior, &["a", "b"]);
    install(&fixture, "writer", REMOVE_ASSESSED);
    let (_, report) = fixture.run("knowledge");
    assert_wrote(&fixture, "removed");
    assert_unhalted(&report, "removed");
    let verified = report["audit"].as_array().unwrap();
    assert_eq!(verified.len(), 1, "{report}");
    let removed = std::fs::read_to_string(fixture.root().join("writer-ran")).unwrap();
    assert!(!removed.contains(verified[0]["assessed_path"].as_str().unwrap()));
    assert_eq!(report["audit_deferred_count"], 1, "{report}");
}

#[test]
fn a_host_that_stops_answering_leaves_every_subject_of_its_batch_counted() {
    let names = ["a", "b", "c", "d"];
    let fixture = split_audit_fixture("exit 7", &names);
    let (_, report) = fixture.run("knowledge");
    assert_unhalted(&report, "outage");
    assert_eq!(report["semantic_calls"], 2, "{report}");
    assert_eq!(report["audit_deferred_count"], names.len(), "{report}");
}

/// Turns the subject into a page no audit reads.
const RETYPE: &str = r#"
page=next(path for path in (root/'vault/wiki/concepts').glob('*.md') if path.stem in ('a','large','a-subject'))
page.write_text(page.read_text().replace('type: concept','type: note',1))
wrote(None)
"#;

#[test]
fn a_subject_retyped_or_respelled_before_or_during_its_call_leaves_its_batch() {
    let whole = |ending: Option<&str>| {
        let call = "if '--output-last-message' in sys.argv:";
        let behavior = ending.map_or(RECORD_AUDIT.to_owned(), |ending| {
            interrupted(RECORD_AUDIT, call, ending)
        });
        let fixture = whole_audit_fixture(&behavior, 1);
        one_call(&fixture);
        fixture
    };
    let mismatched = "value['results'][0]['subject_ref']='s9'";
    let screening = audit_screening::fixture("codex", 3, "forbid", false, RECORD_AUDIT);
    let bounded = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    // Where names fold, the old spelling still opens the page its discovery read.
    let respell = "(root/'vault/wiki/concepts/a.md').rename(root/'vault/wiki/concepts/A.md')";
    let discovered = interrupted(RECORD_AUDIT, "    value={'subjects':rows}", respell);
    let discovery = Fixture::new("codex", 30, &discovered);
    write_audit_concept(&discovery, "a");
    let page = discovery.root().join("vault/wiki/concepts/a.md");
    let raw = std::fs::read_to_string(&page).unwrap();
    std::fs::write(&page, raw + "\nAn edit its discovery did not read.\n").unwrap();
    for (case, fixture, hook, writer, calls) in [
        ("whole is checked", whole(None), "on-version", RETYPE, 0),
        ("whole exits", whole(Some(EXITS)), "writer", RETYPE, 1),
        (
            "whole mismatched",
            whole(Some(mismatched)),
            "writer",
            RETYPE,
            1,
        ),
        ("bounded is checked", bounded, "on-version", RETYPE, 0),
        ("screening is checked", screening, "on-version", RETYPE, 0),
        ("discovered", discovery, "writer", "wrote(None)\n", 1),
    ] {
        install(&fixture, hook, writer);
        let (_, report) = fixture.run("knowledge");
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        assert_eq!(
            (&report["semantic_calls"], &report["audit_deferred_count"]),
            (&calls.into(), &1.into()),
            "{case}: {report}"
        );
    }
}

#[test]
fn an_audit_packet_recorded_during_its_call_keeps_those_decisions() {
    let fixture = audit_screening::fixture("codex", 3, "not-selected", false, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 1", "max_calls: 4");
    std::fs::write(&fixture.config, config).unwrap();
    let agent = fixture.root().join("agent executable");
    let script = std::fs::read_to_string(&agent).unwrap();
    let anchor = "response={'status':'complete','reason':None,'decisions'";
    std::fs::write(&agent, interrupted(&script, anchor, "pass")).unwrap();
    install(&fixture, "writer", SCREEN_AUDIT);
    let (_, report) = fixture.run("knowledge");
    assert_wrote(&fixture, "screening");
    assert_unhalted(&report, "screening");
    assert_eq!(report["audit_deferred_count"], 0, "{report}");
    assert_eq!(
        steps(std::slice::from_ref(&report)),
        (vec!["already-complete", "staged"], 2),
        "{report}"
    );
}

/// The steps of `report` whose host was called.
fn sent(report: &serde_json::Value) -> Vec<&str> {
    let steps = report["work_steps"].as_array().unwrap();
    steps
        .iter()
        .filter(|step| !step["agent_duration_ms"].is_null())
        .map(|step| step["role"].as_str().unwrap())
        .collect()
}

/// One short extraction, whose selected request is answered with `results`.
fn selected_fixture(results: &str) -> Fixture {
    let behavior = build_extraction_behavior(&format!(
        "    if match is None:
        value={{'results':{results}}}
        Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(json.dumps(value))
        raise SystemExit(0)",
    ));
    let source = "Transactional outbox commits an event with its state change.";
    extraction_fixture(&["source"], source, &behavior).0
}

#[test]
fn a_page_a_synthesis_cites_removed_during_its_call_halts_nothing() {
    let reply = "        value={'results':[{'status':'complete','value':{'synthesis':'A claim.','related':None},'reason':None}]}";
    let whole = build_extraction_behavior(&format!(
        "    if match is None:
{reply}
        Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(json.dumps(value))
        raise SystemExit(0)",
    ));
    let bound = "  work: {max_input_bytes: 65536, max_result_bytes: 4096, max_calls: 4}\n";
    for (case, behavior, work, repetitions) in [
        ("whole", interrupted(&whole, reply, "pass"), "", 1),
        (
            "bounded",
            during_call(INSPECT, "request['node_id']", "pass"),
            bound,
            1500,
        ),
    ] {
        let fixture = Fixture::new("codex", 30, &behavior);
        let config = std::fs::read_to_string(&fixture.config).unwrap();
        let profile = "  default_profile: primary\n";
        let config = config.replace(profile, &format!("{profile}{work}"));
        std::fs::write(&fixture.config, config).unwrap();
        write_synthesis_pair(&fixture, "cited", None, repetitions);
        let remove = "(root/'vault/wiki/documents/cited-source.md').unlink()\nwrote(None)\n";
        install(&fixture, "writer", remove);
        let (_, report) = fixture.run("process");
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        assert_eq!(
            steps(std::slice::from_ref(&report)),
            (vec!["inputs-changed"], 1),
            "{case}: {report}"
        );
    }
}

/// Records every observation of the only Work, so that its finalizer is called next.
const COMPLETE: &str = "
work=works()[0]
while cli('work','status',work)['ready']: observe(work, cli('work','status',work)['ready'][0])
";

const PLAN_AUDIT: &str = "
wrote(cli('work','plan','--path','wiki/concepts/large.md')['work_id'])
";

/// Runs `body` as another writer before the run, which then starts with a fresh one.
fn written_before(fixture: &Fixture, body: &str) {
    install(fixture, "writer", body);
    let status = std::process::Command::new(fixture.root().join("writer"))
        .env("TEST_EXECUTION_ROOT", fixture.root())
        .status()
        .unwrap();
    let error = std::fs::read_to_string(fixture.root().join("writer-error")).unwrap_or_default();
    assert!(status.success(), "{error}");
    for marker in ["writer-claim", "writer-ran"] {
        std::fs::remove_file(fixture.root().join(marker)).unwrap();
    }
}

/// Decides every candidate of the audit subject being screened.
const SCREEN_AUDIT: &str = r#"
subject='wiki/concepts/a-subject.md'
while True:
    packet=cli('wiki','audit-candidates',subject)
    output=packet.get('refresh')
    if output is None:
        request=packet.get('request')
        if request is None: break
        output={'action':'record','path':subject,'purpose_revision':request['purpose_revision'],
                'packet_revision':packet['request_revision'],'reassess':False,
                'decisions':[{'candidate_key':card['candidate_key'],'decision':'not-selected',
                              'reason':'Written by another writer.'} for card in request['candidates']]}
    cli('wiki','audit-select','--file',saved(output))
wrote(None)
"#;

#[test]
fn a_request_settled_while_its_host_is_checked_is_not_sent() {
    let section = |reps| {
        queue_quantum_fixture(
            &format!("{WHOLE_SECTION}\n{RECORD_BOUNDED_AUDIT}"),
            8,
            1,
            None,
            1,
            reps,
        )
    };
    let completed = |fixture: &Fixture, plan: &str| {
        written_before(fixture, &format!("{plan}{COMPLETE}"));
    };
    // (request, operation, fixture, writer, the calls the run still makes)
    let bounded_section = section(3000);
    completed(&bounded_section, PLAN);
    let bounded_audit = bounded_audit_fixture("codex", 64, RECORD_BOUNDED_AUDIT);
    completed(&bounded_audit, PLAN_AUDIT);
    let (discovery, _) = oversized_extraction_fixture(&["source"]);
    let audit_discovery = Fixture::new("codex", 30, RECORD_AUDIT);
    write_audit_concept(&audit_discovery, "a");
    let page = audit_discovery.root().join("vault/wiki/concepts/a.md");
    let raw = std::fs::read_to_string(&page).unwrap();
    std::fs::write(&page, raw + "\nAn edit its discovery did not read.\n").unwrap();
    let screening = audit_screening::fixture("codex", 3, "forbid", false, RECORD_AUDIT);
    // A recorded recipe, even one that names no query, starts a progressive extraction's screening.
    let progressive =
        selected_fixture("[{'status':'complete','value':{'concepts':[]},'reason':None}]");
    let config = std::fs::read_to_string(&progressive.config)
        .unwrap()
        .replace("full-context", "progressive");
    std::fs::write(&progressive.config, config).unwrap();
    let screened = DISCOVER.replace(
        "[{'query':'transactional outbox','phrase':True,'spacing':False}]",
        "[]",
    );
    for (case, operation, fixture, writer, outcome, calls) in [
        (
            "whole section",
            "process",
            section(20),
            RETIRE,
            "unsent",
            vec![],
        ),
        (
            "selected",
            "process",
            selected_fixture("[]"),
            RETIRE,
            "unsent",
            vec![],
        ),
        (
            "unscreened selected",
            "process",
            progressive,
            &screened,
            "unsent",
            vec!["finalizer"],
        ),
        (
            "bounded section",
            "process",
            bounded_section,
            FINISH_SECTION,
            "already-complete",
            vec![],
        ),
        (
            "bounded assessment",
            "knowledge",
            bounded_audit,
            FINISH_AUDIT,
            "already-complete",
            vec![],
        ),
        (
            "extraction discovery",
            "process",
            discovery,
            DISCOVER,
            "already-complete",
            vec!["evidence", "evidence", "evidence", "finalizer"],
        ),
        (
            "audit discovery",
            "knowledge",
            audit_discovery,
            DISCOVER_AUDIT,
            "already-complete",
            vec!["finalizer"],
        ),
        (
            "audit screening",
            "knowledge",
            screening,
            SCREEN_AUDIT,
            "already-complete",
            vec!["finalizer"],
        ),
    ] {
        install(&fixture, "on-version", writer);
        let (_, report) = fixture.run(operation);
        assert_wrote(&fixture, case);
        assert_unhalted(&report, case);
        assert_eq!(
            (&report["work_steps"][0]["outcome"], sent(&report)),
            (&outcome.into(), calls),
            "{case}: {report}"
        );
    }
}

#[test]
fn an_unreadable_reply_halts_the_run_only_while_its_request_needs_it() {
    let keeps = "wrote(None)\n";
    let publish = format!("{FINISH_AUDIT}{PUBLISH_AUDIT}");
    let frontier_exits = "    subject=request['context']['subject']\n    if request['kind']=='finalize-frontier': raise SystemExit(7)\n";
    let section = |reps| {
        let behavior = interrupted(
            WHOLE_SECTION,
            "if '--output-last-message' in sys.argv:",
            "response=[]",
        );
        queue_quantum_fixture(
            &format!("{behavior}\n{RECORD_BOUNDED_AUDIT}"),
            8,
            1,
            None,
            1,
            reps,
        )
    };
    let audit = || {
        let behavior = interrupted(
            RECORD_BOUNDED_AUDIT,
            "    assessment={key:subject[key]",
            "respond({'results':[]}); raise SystemExit(0)",
        )
        .replace(
            "    subject=request['context']['subject']\n",
            frontier_exits,
        );
        let fixture = bounded_audit_fixture("codex", 64, &behavior);
        fixture.run("knowledge");
        fixture
    };
    let selected = || {
        let fixture = selected_fixture("[]");
        let agent = fixture.root().join("agent executable");
        let script = std::fs::read_to_string(&agent).unwrap();
        std::fs::write(
            &agent,
            interrupted(&script, "        value={'results':[]}", "pass"),
        )
        .unwrap();
        fixture
    };
    for (case, operation, fixture, writer, outcome) in [
        ("section kept", "process", section(3000), keeps, None),
        (
            "section finished",
            "process",
            section(3000),
            FINISH_SECTION,
            Some("already-complete"),
        ),
        ("assessment kept", "knowledge", audit(), keeps, None),
        (
            "assessment finished",
            "knowledge",
            audit(),
            FINISH_AUDIT,
            Some("already-complete"),
        ),
        (
            "assessment published",
            "knowledge",
            audit(),
            &publish,
            Some("already-complete"),
        ),
        ("selected kept", "process", selected(), keeps, None),
        (
            "selected retired",
            "process",
            selected(),
            RETIRE,
            Some("inputs-changed"),
        ),
    ] {
        install(&fixture, "writer", writer);
        let (_, report) = fixture.run(operation);
        assert_wrote(&fixture, case);
        assert_eq!(
            report["halt_kind"],
            if outcome.is_some() {
                serde_json::Value::Null
            } else {
                "fault".into()
            },
            "{case}: {report}"
        );
        let steps = report["work_steps"].as_array().unwrap();
        if let Some(outcome) = outcome {
            assert!(
                steps.iter().any(|step| step["outcome"] == outcome
                    && step["role"] == "finalizer"
                    && !step["agent_duration_ms"].is_null()),
                "{case}: {report}"
            );
        }
        // Only a Work's own publication, which the writer's made needless, records this stage.
        let published = report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "bounded audit publication");
        assert_eq!(published, case == "assessment finished", "{case}: {report}");
        let error = fixture.root().join("writer-error");
        assert!(
            !error.exists(),
            "{case}: every command of the writer succeeds"
        );
    }
}

/// The first subject of the request is answered with an action while the second, whatever its
/// answer, is edited beneath it.
#[test]
fn a_held_discovery_is_reported_though_its_peer_changed_meanwhile() {
    for rows in ["rows[:1]", "rows"] {
        let action = format!(
            "[row.update(status='needs-action',queries=None,reason='An operator decision is needed.') for row in {rows}]"
        );
        let behavior = interrupted(RECORD_AUDIT, "    value={'subjects':rows}", &action);
        let fixture = whole_audit_fixture(&behavior, 2);
        one_call(&fixture);
        for name in ["a", "b"] {
            let page = fixture
                .root()
                .join(format!("vault/wiki/concepts/{name}.md"));
            let raw = std::fs::read_to_string(&page).unwrap();
            std::fs::write(&page, raw + "\nAn edit its discovery did not read.\n").unwrap();
        }
        let edit = r#"
asked=json.loads((root/'interactive-request.txt').read_text().split('\nNative request:\n',1)[1])
page=root/'vault'/asked['subjects'][1]['path']
page.write_text(page.read_text()+'\nAn edit made during its discovery.\n')
wrote(None)
"#;
        install(&fixture, "writer", edit);
        let (_, report) = fixture.run("knowledge");
        assert_wrote(&fixture, "mixed");
        assert_unhalted(&report, "mixed");
        assert_eq!(
            report["work_steps"][0]["outcome"], "needs-action",
            "{report}"
        );
    }
}

/// Binds `name`'s concept page to one RSS event through a daily page, whose generated link makes
/// that event the concept's evidence.
fn bind_rss_event(fixture: &Fixture, name: &str) {
    let vault = fixture.root().join("vault");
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
        "concept": format!("wiki/concepts/{name}.md"), "manifest": reference,
        "events": [{"event_id": selected.event_id, "revision": selected.revision}]
    }]);
    std::fs::create_dir_all(vault.join("daily")).unwrap();
    std::fs::write(
        vault.join("daily/2026-10-18-rss.md"),
        format!(
            "---\ntype: daily\ntitle: Report\nsource: rss\ncreated: 2026-10-18\nsource_record: {}\nconcept_evidence: {binding}\n---\n## Related Concepts\n- [{name}](../wiki/concepts/{name}.md)\n",
            serde_json::json!({"rss_original": reference})
        ),
    )
    .unwrap();
}

/// Corrupts every retained RSS event payload.
const LOSE_ORIGINALS: &str = r#"
for payload in (root/'vault/.lorekeeper/evidence/rss/events').glob('*.json'):
    payload.write_text('corrupt')
wrote(None)
"#;

/// One subject of a whole-input batch loses its RSS original while the batch's call runs: the
/// reply still records its peers, and only that subject waits for the original.
#[test]
fn a_subject_whose_original_is_lost_during_its_batch_call_leaves_its_peers_recorded() {
    let call = "if '--output-last-message' in sys.argv:";
    let fixture = whole_audit_fixture(&interrupted(RECORD_AUDIT, call, "pass"), 3);
    bind_rss_event(&fixture, "b");
    write_audit_concept(&fixture, "c");
    record_discovery(&fixture, "wiki/concepts/b.md");
    let b = std::fs::read_to_string(fixture.root().join("vault/wiki/concepts/b.md")).unwrap();
    assert!(b.contains("source_count: 1"), "{b}");
    install(&fixture, "writer", LOSE_ORIGINALS);
    let (_, report) = fixture.run("knowledge");
    assert_wrote(&fixture, "lost");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_unhalted(&report, "lost");
    for peer in ["a", "c"] {
        assert!(
            assessed(&fixture, peer).starts_with("Read the exact"),
            "{peer}: {report}"
        );
    }
    assert_eq!(assessed(&fixture, "b"), "", "{report}");
    let deferred = report["audit_deferred"].as_array().unwrap();
    assert!(
        deferred
            .iter()
            .any(|item| item["path"] == "wiki/concepts/b.md"
                && item["reasons"][0]
                    .as_str()
                    .is_some_and(|reason| reason.contains("is held"))),
        "{report}"
    );
}
