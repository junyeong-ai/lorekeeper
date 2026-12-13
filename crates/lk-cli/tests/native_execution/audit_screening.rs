use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const INSPECT_FIXTURE: &str = r#"
import json, os, subprocess, sys
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
subject=sys.argv[1]
def cli(*args): return json.loads(subprocess.check_output([os.environ['LORE_BIN'],*args]))
while True:
    candidate=cli('wiki','audit-plan','--path',subject)['candidates'][0]
    if (candidate.get('discovery') or {}).get('selection') is None: break
    packet=cli('wiki','audit-candidates',subject)
    output=packet.get('refresh')
    if output is None:
        request=packet.get('request')
        if request is None:
            assert packet['progress']['complete'], packet
            break
        output={'action':'record','path':subject,'purpose_revision':request['purpose_revision'],
                'packet_revision':packet['request_revision'],'reassess':False,
                'decisions':[{'candidate_key':card['candidate_key'],'decision':'inspect',
                              'reason':'Explicit fixture decision to inspect the original full context.'}
                             for card in request['candidates']]}
    file=root/'fixture-audit-select.json'
    file.write_text(json.dumps(output))
    cli('wiki','audit-select','--file',str(file))
"#;

const SCREEN: &str = r#"
python3 - "$@" <<'SCREEN'
import hashlib, json, os, sys
from pathlib import Path
root=Path(os.environ['TEST_EXECUTION_ROOT'])
file=Path(os.environ['TEST_INTERACTIVE_INPUT'])
prompt=file.read_text() if file.exists() else ''
if '\nNative request:\n' not in prompt: raise SystemExit(100)
request=json.loads(prompt.split('\nNative request:\n',1)[1])
if request.get('kind')!='audit-screening': raise SystemExit(100)
mode=(root/'screen-mode').read_text()
assert mode!='forbid', 'capacity admission must not invoke a screening host'
subject=Path(request['subject']['path']).read_bytes()
if '--sandbox' in sys.argv:
    assert sys.argv[sys.argv.index('--sandbox')+1]=='read-only'
    assert 'Use read-only shell commands to read' in prompt
else:
    assert '--safe-mode' in sys.argv
    assert sys.argv[sys.argv.index('--tools')+1]=='Read'
    assert 'Bash(' not in ' '.join(sys.argv)
    assert 'Use the Read tool only' in prompt
assert 'Do not run CLI commands' not in prompt
with (root/'screen-calls.jsonl').open('a') as stream:
    stream.write(json.dumps({'request':hashlib.sha256(json.dumps(request,sort_keys=True).encode()).hexdigest(),
        'subject_text':subject.decode('utf-8'),
        'keys':[card['candidate']['path'] for card in request['candidates']]})+'\n')
reason='The declared scope is inapplicable, or its explicit prerequisite is unresolved.'
wave=root/'screen-wave'
if wave.exists():
    # Peers of one wave rendezvous before any of them answers, so a call that is sent alone
    # fails.
    import time
    config=json.loads(wave.read_text())
    digest=hashlib.sha256(json.dumps(request,sort_keys=True).encode()).hexdigest()
    path=request['subject']['path']
    name=path.rsplit('/',1)[-1]
    reason='Wave decision for '+path
    lock=root/('inflight-'+hashlib.sha256(path.encode()).hexdigest())
    if config.get('exclusive'):
        try: lock.open('x').close()
        except FileExistsError: raise SystemExit(77)
    marker=root/('screen-start-'+digest+'.json')
    staged=root/(marker.name+'.tmp')
    staged.write_text(json.dumps({'subject':path,'pid':os.getpid()}))
    staged.rename(marker)
    deadline=time.monotonic()+15
    while len(list(root.glob('screen-start-*.json')))<config.get('expected',1):
        if time.monotonic()>deadline: raise SystemExit('screening peers did not overlap')
        time.sleep(.01)
    starts=sorted(root.glob('screen-start-*.json'))
    peers=sorted(json.loads(start.read_text())['subject'] for start in starts)
    (root/('screen-overlap-'+digest+'.json')).write_text(json.dumps(peers))
    if config.get('wait'):
        while True: time.sleep(1)
    if config.get('fail')==name:
        (root/'screen-failed').write_text('')
        raise SystemExit(51)
    if config.get('fail'):
        # The failing peer ends first, so its profile answers after the failure.
        while not (root/'screen-failed').exists(): time.sleep(.01)
        time.sleep(.5)
    if config.get('hold'):
        try: (root/'first-paid').open('x').close(); first=True
        except FileExistsError: first=False
        if first:
            # The first paid call outlasts the arrival of a contending workflow.
            deadline=time.monotonic()+20
            while not (root/'contender-queued').exists():
                assert time.monotonic()<deadline, 'contender did not queue'
                time.sleep(.005)
    if config.get('edit')==name:
        # A writer changes one of this packet's own candidates while the wave runs.
        page=root/'vault'/request['candidates'][0]['candidate']['path']
        page.write_text(page.read_text()+'\nA concurrent correction.\n')
    if config.get('delete')==name:
        (root/'vault'/path).unlink()
    lock.unlink(missing_ok=True)
if mode=='failed': raise SystemExit(51)
if mode=='delete-subject' and request['subject']['path'].endswith('a-subject.md'):
    # A writer removes the subject itself while its packet runs.
    (root/'vault'/request['subject']['path']).unlink()
if mode=='edit-subject' and not (root/'subject-edited').exists():
    # A writer appends prose to the subject itself while its packet runs.
    (root/'subject-edited').write_text('')
    page=root/'vault'/request['subject']['path']
    page.write_text(page.read_text()+'\nAn authored addition.\n')
if mode=='edit-own' and not (root/'own-edited').exists():
    # A writer changes one of this packet's own candidates while it runs.
    (root/'own-edited').write_text('')
    page=root/'vault'/request['candidates'][0]['candidate']['path']
    page.write_text(page.read_text()+'\nA concurrent correction.\n')
if mode=='edit-peer' and not (root/'peer-edited').exists():
    # A writer changes another planned subject's candidate while this packet runs.
    (root/'peer-edited').write_text('')
    for subject_path, page in json.loads((root/'peer-edits.json').read_text()).items():
        if request['subject']['path'].endswith(subject_path):
            page=root/'vault'/page
            page.write_text(page.read_text()+'\nA concurrent correction.\n')
response={'status':'complete','reason':None,'decisions':[{'candidate_ref':card['candidate_ref'],
    'decision':('defer' if mode=='defer-first' and card['candidate']['path'].endswith('/candidate-00.md') else 'inspect' if mode=='inspect' else 'not-selected'),
    'reason':reason}
    for card in request['candidates']]}
if mode=='missing': response['decisions']=[]
if mode=='other-packet': response['decisions'][0]['candidate_ref']='unassigned'
if mode=='action': response={'status':'needs-action','decisions':None,'reason':'A required candidate read needs an explicit decision.'}
if '--output-last-message' in sys.argv:
    Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(json.dumps(response))
if '--json-schema' in sys.argv:
    response={'type':'result','subtype':'success','is_error':False,'structured_output':response}
print(json.dumps(response))
SCREEN
screen_status=$?
if [ "$screen_status" -ne 100 ]; then exit "$screen_status"; fi
"#;

const SUBJECT: &str = "wiki/concepts/a-subject.md";
/// The subject's discovery queries. Candidates are spread over them so that each query's
/// roster, bounded by `lk_graph::audit::AUDIT_CANDIDATES_PER_QUERY`, holds all of its own.
const QUERIES: [&str; 3] = ["candidate-window", "candidate-door", "candidate-gate"];

fn json(fixture: &Fixture, args: &[&str]) -> serde_json::Value {
    let output = fixture.command().args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn discover(fixture: &Fixture, subject: &str, queries: &[&str]) {
    let output = fixture
        .command()
        .args(["graph", "backlinks-sync"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read_to_string(fixture.root().join("vault").join(subject)).unwrap();
    let file = fixture.root().join("screening-discovery.json");
    std::fs::write(
        &file,
        serde_json::to_vec(&serde_json::json!({
            "path":subject,"file_revision":lk_core::concept::file_revision(&raw),
            "queries":queries.iter().map(|query| serde_json::json!({"query":query,"phrase":true,"spacing":false})).collect::<Vec<_>>(),
        }))
        .unwrap(),
    )
    .unwrap();
    let output = fixture
        .command()
        .args(["wiki", "audit-discover", "--file"])
        .arg(file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(super) fn fixture(
    engine: &str,
    candidates: usize,
    mode: &str,
    capacity: bool,
    audit_host: &str,
) -> Fixture {
    let fixture = Fixture::new(engine, 30, &format!("{SCREEN}\n{audit_host}"));
    let limit = if capacity {
        ", max_screening_batches: 1"
    } else {
        ""
    };
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        &format!("  default_profile: primary\n  work: {{max_input_bytes: 65536, max_result_bytes: 16384, max_calls: 1{limit}}}\n"),
    ) + if capacity { "graph:\n  audit: {batch_size: 2, subjects: [concept, document]}\n" } else { "graph:\n  audit: {batch_size: 1, subjects: [concept, document]}\n" };
    std::fs::write(&fixture.config, config).unwrap();
    std::fs::write(fixture.root().join("screen-mode"), mode).unwrap();
    let vault = fixture.root().join("vault");
    std::fs::create_dir_all(vault.join("wiki/concepts")).unwrap();
    std::fs::create_dir_all(vault.join("wiki/documents")).unwrap();
    std::fs::write(
        vault.join(SUBJECT),
        "---\ntype: concept\ntitle: Subject\n---\n## Synthesis\nA scoped claim.\n\n## Sources\n",
    )
    .unwrap();
    for index in 0..candidates {
        std::fs::write(vault.join(format!("wiki/documents/candidate-{index:02}.md")),
            format!("---\ntype: document\ntitle: Candidate {index:02}\n---\nThe {} scope covers candidate {index:02}.\n", QUERIES[index % QUERIES.len()])).unwrap();
    }
    discover(&fixture, SUBJECT, &QUERIES);
    fixture
}

fn packet(fixture: &Fixture) -> serde_json::Value {
    json(fixture, &["wiki", "audit-candidates", SUBJECT])
}

fn calls(fixture: &Fixture) -> Vec<serde_json::Value> {
    std::fs::read_to_string(fixture.root().join("screen-calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn receipts(fixture: &Fixture) -> BTreeMap<PathBuf, Vec<u8>> {
    let directory = fixture
        .root()
        .join("vault/.lorekeeper/audit-selection")
        .join(lk_core::concept::file_revision(SUBJECT))
        .join("packets");
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap())
        })
        .collect()
}

#[test]
fn native_audit_screening_resumes_partial_packets_without_repeating_paid_decisions() {
    let fixture = fixture("codex", 21, "not-selected", false, RECORD_AUDIT);
    let (_, first) = fixture.run("knowledge");
    assert_eq!(first["halted"], false, "{first}");
    assert_eq!(first["semantic_calls"], 1, "{first}");
    assert_eq!(first["work_steps"].as_array().unwrap().len(), 1, "{first}");
    let partial = packet(&fixture);
    assert!(partial["progress"]["not_selected"].as_u64().unwrap() > 0);
    assert!(partial["progress"]["unknown"].as_u64().unwrap() > 0);
    let before = receipts(&fixture);
    let (_, second) = fixture.run("knowledge");
    assert_eq!(second["halted"], false, "{second}");
    assert_eq!(second["semantic_calls"], 1, "{second}");
    let complete = packet(&fixture);
    assert_eq!(complete["progress"]["not_selected"], 21);
    assert_eq!(complete["progress"]["unknown"], 0);
    let recorded = calls(&fixture);
    assert_eq!(recorded.len(), 2);
    let subject = std::fs::read_to_string(fixture.root().join("vault").join(SUBJECT)).unwrap();
    assert!(recorded.iter().all(|call| call["subject_text"] == subject));
    let keys = recorded
        .iter()
        .flat_map(|call| call["keys"].as_array().unwrap())
        .map(|key| key.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(keys.len(), 21);
    assert_eq!(keys.iter().copied().collect::<BTreeSet<_>>().len(), 21);
    for (path, raw) in before {
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }
    let (_, third) = fixture.run("knowledge");
    assert_eq!(third["semantic_calls"], 1, "{third}");
    assert_eq!(third["audit"][0]["assessed_path"], SUBJECT, "{third}");
    assert_eq!(calls(&fixture).len(), 2);
}

#[test]
fn native_audit_screening_continues_its_packets_and_assessment_in_one_run() {
    for engine in ["codex", "claude-code"] {
        let fixture = fixture(engine, 21, "not-selected", false, RECORD_AUDIT);
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("max_calls: 1", "max_calls: 3");
        std::fs::write(&fixture.config, config).unwrap();
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["halted"], false, "{report}");
        assert_eq!(report["semantic_calls"], 3, "{report}");
        assert_eq!(
            report["retained_progress"]["screening_packets"], 2,
            "{report}"
        );
        assert_eq!(report["audit"][0]["assessed_path"], SUBJECT, "{report}");
        assert_eq!(report["screening_preparation_io"]["captures"], 2);
        assert!(report["audit_planning"]["admission_duration_ms"].is_u64());
        assert!(report["audit_planning"]["selected_planning_duration_ms"].is_u64());
        assert!(report["audit_planning"]["screened_subject_reload_duration_ms"].is_u64());
        for step in report["work_steps"].as_array().unwrap() {
            if step["role"] == "screening" {
                assert!(step["preparation_duration_ms"].is_u64(), "{step}");
            }
        }
        let complete = packet(&fixture);
        assert_eq!(complete["progress"]["not_selected"], 21);
        assert_eq!(complete["progress"]["unknown"], 0);
        let keys = calls(&fixture)
            .iter()
            .flat_map(|call| call["keys"].as_array().unwrap().clone())
            .map(|key| key.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(keys.len(), 21, "each candidate is screened once");
        assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), 21);
    }
}

#[test]
fn native_audit_screening_reads_again_a_subject_whose_candidates_changed_during_another_packet() {
    let fixture = fixture("codex", 3, "edit-peer", false, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 1", "max_calls: 4")
        .replace("batch_size: 1", "batch_size: 2");
    std::fs::write(&fixture.config, config).unwrap();
    let peer = "wiki/documents/candidate-00.md";
    let vault = fixture.root().join("vault");
    std::fs::write(
        vault.join("wiki/documents/peer-00.md"),
        "---\ntype: document\ntitle: Peer 00\n---\nThe peer-roof scope covers peer 00.\n",
    )
    .unwrap();
    discover(&fixture, peer, &["peer-roof"]);
    // Whichever subject screens first, its call edits a candidate only the other reads.
    std::fs::write(
        fixture.root().join("peer-edits.json"),
        serde_json::to_vec(&serde_json::json!({
            SUBJECT: "wiki/documents/peer-00.md",
            peer: "wiki/documents/candidate-01.md",
        }))
        .unwrap(),
    )
    .unwrap();
    let planned = json(&fixture, &["wiki", "audit-plan"])["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .take(2)
        .map(|candidate| candidate["path"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        planned,
        BTreeSet::from([SUBJECT.to_owned(), peer.to_owned()])
    );

    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(fixture.root().join("peer-edited").exists());
    assert_eq!(
        calls(&fixture).len(),
        2,
        "one packet for each subject: {report}"
    );
    for subject in [SUBJECT, peer] {
        let packet = json(&fixture, &["wiki", "audit-candidates", subject]);
        assert_eq!(packet["progress"]["unknown"], 0, "{subject}: {packet}");
    }
}

#[test]
fn native_audit_discovers_again_a_bounded_subject_edited_during_another_packet() {
    let fixture = fixture("codex", 3, "edit-peer", false, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 1", "max_calls: 2")
        .replace("batch_size: 1", "batch_size: 2")
        .replace("subjects: [concept, document]", "subjects: [concept]");
    std::fs::write(&fixture.config, config).unwrap();
    let peer = "wiki/concepts/a-peer.md";
    for (path, title, claims) in [(peer, "peer-roof", 1), (SUBJECT, "Subject", 3000)] {
        let page = format!(
            "---\ntype: concept\ntitle: {title}\n---\n## Synthesis\n{}\n## Sources\n",
            "Another scoped claim of this subject.\n".repeat(claims)
        );
        std::fs::write(fixture.root().join("vault").join(path), page).unwrap();
    }
    discover(&fixture, SUBJECT, &QUERIES);
    discover(&fixture, peer, &[QUERIES[0]]);
    std::fs::write(
        fixture.root().join("peer-edits.json"),
        serde_json::to_vec(&serde_json::json!({ peer: SUBJECT })).unwrap(),
    )
    .unwrap();

    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    let sent = report["work_steps"].as_array().unwrap().iter();
    let sent = sent.filter(|step| !step["agent_duration_ms"].is_null());
    assert_eq!(
        sent.map(|step| step["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["screening", "discovery"],
        "{report}"
    );
}

#[test]
fn native_knowledge_screens_a_recipe_stored_without_screening_state() {
    let fixture = fixture("codex", 6, "inspect", false, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 1", "max_calls: 4");
    std::fs::write(&fixture.config, config).unwrap();
    let state = fixture
        .root()
        .join("vault/.lorekeeper/knowledge-audit.json");
    let mut receipts = receipts_of(&state);
    receipts["discovery"][SUBJECT]
        .as_object_mut()
        .unwrap()
        .remove("selection");
    std::fs::write(&state, serde_json::to_vec_pretty(&receipts).unwrap()).unwrap();

    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["audit"][0]["assessed_path"], SUBJECT, "{report}");
    let receipts = receipts_of(&state);
    assert!(
        !receipts["discovery"][SUBJECT]["selection"]["state"].is_null(),
        "{receipts}"
    );
    let scope = &receipts["scopes"][SUBJECT];
    assert_eq!(scope["context_pages"], 4, "{receipts}");
    assert_eq!(scope["context_cards"], 2, "{receipts}");
}

fn receipts_of(state: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(state).unwrap()).unwrap()
}

#[test]
fn a_candidate_edited_during_the_assessment_replans_the_subject_instead_of_halting() {
    // The assessment's host edits a selected candidate once, which reopens screening.
    let host = RECORD_AUDIT.replace(
            "if '--output-last-message' in sys.argv:",
            "marker=root/'assessment-edited'\nif not marker.exists():\n    marker.write_text('')\n    page=root/'vault'/'wiki/documents/candidate-00.md'\n    page.write_text(page.read_text()+'\\nA concurrent correction.\\n')\nif '--output-last-message' in sys.argv:",
        );
    let fixture = fixture("codex", 3, "inspect", false, &host);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 1", "max_calls: 6");
    std::fs::write(&fixture.config, config).unwrap();
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(fixture.root().join("assessment-edited").exists());
    assert!(
        !report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["state"] == "failed"
                && stage["name"].as_str().unwrap().starts_with("audit input")),
        "{report}"
    );
    assert_eq!(report["audit"][0]["assessed_path"], SUBJECT, "{report}");
}

#[test]
fn a_subject_removed_during_its_screening_packet_is_deferred_and_its_peer_screens() {
    let fixture = fixture("codex", 3, "delete-subject", false, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_calls: 1", "max_calls: 4")
        .replace("batch_size: 1", "batch_size: 2");
    std::fs::write(&fixture.config, config).unwrap();
    let peer = "wiki/documents/peer.md";
    std::fs::write(
        fixture.root().join("vault").join(peer),
        "---\ntype: document\ntitle: Peer\n---\nA peer note.\n",
    )
    .unwrap();
    discover(&fixture, peer, &QUERIES);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(!fixture.root().join("vault").join(SUBJECT).exists());
    let screened = calls(&fixture)
        .iter()
        .filter(|call| {
            call["subject_text"]
                .as_str()
                .unwrap()
                .contains("A peer note.")
        })
        .count();
    assert!(screened > 0, "the peer still screens: {report}");
}

/// An inventory refresh leaves a released screening probe nothing to send once its undecided
/// candidate left the vault: its turn passes to the next held request, never to an assessment
/// of its own subject.
#[test]
fn a_screening_probe_left_nothing_to_screen_passes_its_turn_to_the_next_hold() {
    let fixture = fixture("codex", 1, "failed", false, RECORD_AUDIT);
    let peer = "wiki/documents/peer.md";
    let documents = fixture.root().join("vault/wiki/documents");
    std::fs::write(
        documents.join("peer.md"),
        "---\ntype: document\ntitle: Peer\n---\nA peer note.\n",
    )
    .unwrap();
    std::fs::write(
        documents.join("peer-candidate.md"),
        "---\ntype: document\ntitle: Peer candidate\n---\nThe peer-window scope.\n",
    )
    .unwrap();
    discover(&fixture, peer, &["peer-window"]);
    let mut held = Vec::new();
    for _ in 0..2 {
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        held = calls(&fixture);
    }
    assert!(
        held[0]["subject_text"]
            .as_str()
            .unwrap()
            .contains("Subject")
            && held[1]["subject_text"]
                .as_str()
                .unwrap()
                .contains("A peer note."),
        "{held:?}"
    );
    retire_audit_attempts_profile(&fixture);
    std::fs::remove_file(documents.join("candidate-00.md")).unwrap();
    std::fs::write(fixture.root().join("screen-mode"), "inspect").unwrap();
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    let sent = calls(&fixture);
    assert!(
        sent.len() == 3
            && sent[2]["subject_text"]
                .as_str()
                .unwrap()
                .contains("A peer note."),
        "{sent:?}"
    );
    assert!(!fixture.root().join("maintain-command").exists());
}

/// A screening reply that holds its subject, or a host that gave none, leaves the batch's peers
/// to the rest of the run, as a held discovery does.
#[test]
fn a_damaged_action_holds_its_subject_before_screening_while_its_peer_is_assessed() {
    for damage in ["record", "directory"] {
        let fixture = fixture("codex", 1, "forbid", false, RECORD_AUDIT);
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("max_calls: 1", "max_calls: 2")
            .replace("batch_size: 1", "batch_size: 2");
        std::fs::write(&fixture.config, config).unwrap();
        let peer = "wiki/documents/a-peer.md";
        std::fs::write(
            fixture.root().join("vault").join(peer),
            "---\ntype: document\ntitle: Peer\n---\nA ready note.\n",
        )
        .unwrap();
        discover(&fixture, peer, &["unmatched fixture phrase"]);
        let action = fixture
            .root()
            .join("vault/.lorekeeper/audit-actions")
            .join(format!("{}.json", lk_core::concept::file_revision(SUBJECT)));
        std::fs::create_dir_all(action.parent().unwrap()).unwrap();
        match damage {
            "record" => std::fs::write(&action, "{").unwrap(),
            _ => std::fs::create_dir(&action).unwrap(),
        }
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["halted"], false, "{damage}: {report}");
        assert!(calls(&fixture).is_empty(), "{damage}: no screening call");
        let assessed = report["audit"]
            .as_array()
            .unwrap()
            .iter()
            .map(|audit| audit["assessed_path"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(assessed.contains(&peer), "{damage}: {report}");
        assert!(!assessed.contains(&SUBJECT), "{damage}: {report}");
        assert!(
            report["audit_deferred"]
                .as_array()
                .unwrap()
                .iter()
                .any(|deferred| deferred["path"] == SUBJECT
                    && deferred["reasons"][0]
                        .as_str()
                        .unwrap()
                        .contains("hold record .lorekeeper/audit-actions/")),
            "{damage}: {report}"
        );
    }
}

#[test]
fn a_held_screening_leaves_its_peer_assessed_in_the_same_run() {
    for mode in ["action", "failed"] {
        let fixture = fixture("codex", 1, mode, false, RECORD_AUDIT);
        let config = std::fs::read_to_string(&fixture.config)
            .unwrap()
            .replace("max_calls: 1", "max_calls: 2")
            .replace("batch_size: 1", "batch_size: 2");
        std::fs::write(&fixture.config, config).unwrap();
        let peer = "wiki/documents/a-peer.md";
        std::fs::write(
            fixture.root().join("vault").join(peer),
            "---\ntype: document\ntitle: Peer\n---\nA ready note.\n",
        )
        .unwrap();
        discover(&fixture, peer, &["unmatched fixture phrase"]);
        let (_, report) = fixture.run("knowledge");
        assert_eq!(calls(&fixture).len(), 1, "{mode}: {report}");
        assert_eq!(report["semantic_calls"], 2, "{mode}: {report}");
        assert_eq!(
            std::fs::read_to_string(fixture.root().join("maintain-command")).unwrap(),
            r#"["wiki/documents/a-peer.md"]"#,
            "{mode}: {report}"
        );
    }
}

#[test]
fn a_subject_edited_during_its_screening_packet_is_drift_not_a_halt() {
    let fixture = fixture("codex", 3, "edit-subject", false, RECORD_AUDIT);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(fixture.root().join("subject-edited").exists());
    assert!(
        report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step["role"] == "screening" && step["outcome"] == "inputs-changed"),
        "{report}"
    );
}

#[test]
fn a_candidate_edited_during_its_own_packet_is_drift_not_a_halt() {
    let fixture = fixture("codex", 3, "edit-own", false, RECORD_AUDIT);
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(fixture.root().join("own-edited").exists());
    assert!(
        report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step["role"] == "screening" && step["outcome"] == "inputs-changed"),
        "{report}"
    );
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "audit inputs changed"),
        "{report}"
    );
}

#[test]
fn native_audit_screening_reads_a_deferred_card_and_advances_later_unknown_candidates() {
    let fixture = fixture("codex", 21, "defer-first", false, RECORD_AUDIT);
    let (_, first) = fixture.run("knowledge");
    assert_eq!(first["halted"], false, "{first}");
    assert_eq!(first["semantic_calls"], 1, "{first}");
    assert_eq!(packet(&fixture)["progress"]["deferred"], 1);
    let before = receipts(&fixture);
    let (_, second) = fixture.run("knowledge");
    assert_eq!(second["semantic_calls"], 1, "{second}");
    let complete = packet(&fixture);
    assert_eq!(complete["progress"]["deferred"], 1);
    assert_eq!(complete["progress"]["not_selected"], 20);
    assert_eq!(complete["progress"]["unknown"], 0);
    assert!(complete["request"].is_null());
    assert_eq!(complete["progress"]["complete"], true);
    let (_, third) = fixture.run("knowledge");
    assert_eq!(third["halted"], false, "{third}");
    assert_eq!(third["audit"][0]["assessed_path"], SUBJECT, "{third}");
    assert_eq!(
        calls(&fixture).len(),
        2,
        "the deferred card is read, not screened again"
    );
    for (path, raw) in before {
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }
}

#[test]
fn native_audit_screening_requires_complete_unique_returned_candidates() {
    for mode in ["missing", "other-packet", "failed", "action"] {
        let fixture = fixture("codex", 3, mode, false, RECORD_AUDIT);
        let (_, report) = fixture.run("knowledge");
        assert_eq!(report["halted"], false, "{mode}: {report}");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert!(
            report["stages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|stage| stage["name"] == "audit screening input held"
                    && stage["state"] == "failed"),
            "{report}"
        );
        assert_eq!(packet(&fixture)["progress"]["unknown"], 3);
        let (_, repeated) = fixture.run("knowledge");
        assert_eq!(repeated["halted"], false, "{repeated}");
        assert_eq!(
            calls(&fixture).len(),
            1,
            "the held packet must not be invoked again: {repeated}"
        );
    }
}

#[test]
fn native_audit_screening_capacity_spends_no_screening_calls_and_preserves_ready_peer() {
    let fixture = fixture("codex", 21, "forbid", true, RECORD_AUDIT);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("batch_size: 2", "batch_size: 1");
    std::fs::write(&fixture.config, config).unwrap();
    let peer = "wiki/documents/candidate-00.md";
    discover(&fixture, peer, &["unmatched independent fixture"]);
    screen_fixture_candidates(&fixture, peer);
    assert_eq!(
        json(&fixture, &["wiki", "audit-plan"])["candidates"][0]["path"],
        SUBJECT
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(report["audit"][0]["assessed_path"], peer, "{report}");
    assert!(calls(&fixture).is_empty());
    let held = packet(&fixture);
    assert_eq!(held["progress"]["unknown"], 21);
    assert_eq!(held["admission"]["required_batches"], 2);
}

#[test]
fn native_audit_screening_indivisible_capacity_without_batch_cap_advances_ready_peer() {
    let fixture = fixture("codex", 1, "forbid", false, RECORD_BOUNDED_AUDIT);
    // The peer's whole request exceeds the bound while the smallest bounded assessment request
    // fits it, so the peer takes its bounded route and that route can complete. The bound leaves
    // that smallest request room for the assessment contract's text to change.
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "max_input_bytes: 65536, max_result_bytes: 16384",
        "max_input_bytes: 8064, max_result_bytes: 1024",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let peer_page = fixture.root().join("vault/wiki/documents/candidate-00.md");
    let mut text = std::fs::read_to_string(&peer_page).unwrap();
    text.push_str(&"The bounded peer evidence continues. ".repeat(60));
    std::fs::write(&peer_page, text).unwrap();
    let subject = format!(
        "---\ntype: concept\ntitle: {}\n---\n## Synthesis\nA scoped claim.\n\n## Sources\n",
        "Bounded subject scope ".repeat(256),
    );
    std::fs::write(fixture.root().join("vault").join(SUBJECT), &subject).unwrap();
    discover(&fixture, SUBJECT, &QUERIES);
    let subject = std::fs::read_to_string(fixture.root().join("vault").join(SUBJECT)).unwrap();
    let peer = "wiki/documents/candidate-00.md";
    discover(&fixture, peer, &["unmatched independent fixture"]);
    screen_fixture_candidates(&fixture, peer);
    assert_eq!(
        json(&fixture, &["wiki", "audit-plan"])["candidates"][0]["path"],
        SUBJECT
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(report["budget_exhausted"], true, "{report}");
    assert_eq!(report["retained_progress"]["evidence_nodes"], 1, "{report}");
    let steps = report["work_steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1, "{report}");
    assert_eq!(steps[0]["role"], "evidence", "{report}");
    assert_eq!(steps[0]["node_kind"], "inspect", "{report}");
    let work_id = steps[0]["work_id"].as_str().unwrap();
    let plan: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            fixture
                .root()
                .join("vault/.lorekeeper/work")
                .join(work_id)
                .join("plan.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(plan["context"]["subject"]["path"], peer);
    assert!(calls(&fixture).is_empty());
    assert!(
        report["execution"]["work"]["max_screening_batches"].is_null(),
        "{report}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("vault").join(SUBJECT)).unwrap(),
        subject,
    );
    let plan = json(&fixture, &["wiki", "audit-plan", "--path", SUBJECT]);
    assert_eq!(
        plan["candidates"][0]["discovery"]["selection"]["unknown"],
        1
    );
}

const WAVE_SUBJECTS: [&str; 3] = ["alpha", "beta", "gamma"];

pub(super) fn wave_subject(name: &str) -> String {
    format!("wiki/concepts/subject-{name}.md")
}

/// Concept subjects named `alpha`, `beta` and `gamma`, each with its own documents (one per
/// entry of `candidates`, spread over three queries so each query's roster holds all of its
/// own), whose screening hosts rendezvous as `wave` says.
pub(super) fn wave_fixture(
    engine: &str,
    candidates: &[usize],
    parallel: usize,
    calls: usize,
    wave: serde_json::Value,
) -> Fixture {
    let fixture = Fixture::new(engine, 30, &format!("{SCREEN}\n{RECORD_AUDIT}"));
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "  default_profile: primary\n",
        &format!("  default_profile: primary\n  work: {{max_input_bytes: 65536, max_result_bytes: 16384, max_calls: {calls}, max_parallel: {parallel}}}\n"),
    ) + &format!(
        "graph:\n  audit: {{batch_size: {}, subjects: [concept]}}\n",
        candidates.len()
    );
    std::fs::write(&fixture.config, config).unwrap();
    std::fs::write(fixture.root().join("screen-mode"), "not-selected").unwrap();
    std::fs::write(
        fixture.root().join("screen-wave"),
        serde_json::to_vec(&wave).unwrap(),
    )
    .unwrap();
    let vault = fixture.root().join("vault");
    std::fs::create_dir_all(vault.join("wiki/concepts")).unwrap();
    std::fs::create_dir_all(vault.join("wiki/documents")).unwrap();
    for (name, count) in WAVE_SUBJECTS.iter().zip(candidates) {
        std::fs::write(
            vault.join(wave_subject(name)),
            format!("---\ntype: concept\ntitle: Subject {name}\n---\n## Synthesis\nA scoped claim.\n\n## Sources\n"),
        )
        .unwrap();
        for index in 0..*count {
            std::fs::write(
                vault.join(format!("wiki/documents/{name}-{index:02}.md")),
                format!("---\ntype: document\ntitle: Candidate {name} {index:02}\n---\nThe scope{name}{} scope covers candidate {index:02}.\n", index % 3),
            )
            .unwrap();
        }
        let queries = (0..3)
            .map(|query| format!("scope{name}{query}"))
            .collect::<Vec<_>>();
        discover(
            &fixture,
            &wave_subject(name),
            &queries.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
    fixture
}

/// The `lore.audit-screening-wave` events a run printed.
fn wave_events(output: &std::process::Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["type"] == "lore.audit-screening-wave")
        .collect()
}

/// The subjects each screening host saw running beside it, one set per host.
fn overlaps(fixture: &Fixture) -> Vec<BTreeSet<String>> {
    std::fs::read_dir(fixture.root())
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            path.file_name()?
                .to_string_lossy()
                .starts_with("screen-overlap-")
                .then(|| {
                    serde_json::from_slice::<BTreeSet<String>>(&std::fs::read(path).unwrap())
                        .unwrap()
                })
        })
        .collect()
}

/// Every recorded packet, by the subject it screened.
pub(super) fn recorded_packets(fixture: &Fixture) -> BTreeMap<String, Vec<serde_json::Value>> {
    let mut packets = BTreeMap::<String, Vec<_>>::new();
    let store = fixture.root().join("vault/.lorekeeper/audit-selection");
    for subject in std::fs::read_dir(store).into_iter().flatten() {
        for file in std::fs::read_dir(subject.unwrap().path().join("packets"))
            .into_iter()
            .flatten()
        {
            let packet: serde_json::Value =
                serde_json::from_slice(&std::fs::read(file.unwrap().path()).unwrap()).unwrap();
            packets
                .entry(packet["request"]["subject"].as_str().unwrap().to_owned())
                .or_default()
                .push(packet);
        }
    }
    packets
}

fn screening_steps<'a>(report: &'a serde_json::Value, outcome: &str) -> Vec<&'a serde_json::Value> {
    report["work_steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["role"] == "screening" && step["outcome"] == outcome)
        .collect()
}

fn has_stage(report: &serde_json::Value, name: &str) -> bool {
    report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|stage| stage["name"] == name)
}

#[test]
fn audit_screening_sends_distinct_subjects_as_one_wave_on_both_hosts() {
    for engine in ["codex", "claude-code"] {
        let fixture = wave_fixture(engine, &[3, 3, 3], 3, 3, serde_json::json!({"expected": 3}));
        let (output, report) = fixture.run("knowledge");
        assert_eq!(report["halted"], false, "{engine}: {report}");
        assert_eq!(report["semantic_calls"], 3, "{engine}: {report}");
        assert_eq!(
            report["retained_progress"]["screening_packets"], 3,
            "{engine}: {report}"
        );
        let events = wave_events(&output);
        assert_eq!(events.len(), 1, "{engine}: {events:?}");
        assert_eq!(events[0]["request_count"], 3);
        assert_eq!(events[0]["max_parallel"], 3);
        let subjects = WAVE_SUBJECTS
            .iter()
            .map(|name| wave_subject(name))
            .collect::<BTreeSet<_>>();
        let seen = overlaps(&fixture);
        assert_eq!(seen.len(), 3, "{engine}");
        assert!(seen.iter().all(|peers| *peers == subjects), "{seen:?}");
        // Each reply answers the request its own host read: its reasons name its subject.
        let packets = recorded_packets(&fixture);
        assert_eq!(packets.len(), 3, "{engine}");
        for (subject, packets) in &packets {
            assert_eq!(packets.len(), 1, "{subject}");
            for decision in packets[0]["decisions"].as_array().unwrap() {
                assert_eq!(decision["reason"], format!("Wave decision for {subject}"));
            }
            assert_eq!(
                json(&fixture, &["wiki", "audit-candidates", subject])["progress"]["unknown"],
                0
            );
        }
        assert_eq!(screening_steps(&report, "recorded").len(), 3, "{report}");
    }
}

#[test]
fn a_subject_has_one_screening_packet_in_flight_while_its_peers_overlap() {
    // The first subject needs two packets; the host refuses a packet whose subject has another
    // one running.
    let fixture = wave_fixture(
        "codex",
        &[21, 3],
        4,
        3,
        serde_json::json!({"expected": 2, "exclusive": true}),
    );
    let (output, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 3, "{report}");
    let sizes = wave_events(&output)
        .iter()
        .map(|event| event["request_count"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(sizes, [2, 1], "{report}");
    let keys = calls(&fixture)
        .iter()
        .flat_map(|call| call["keys"].as_array().unwrap().clone())
        .map(|key| key.as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(keys.len(), 24, "each candidate is screened once");
    assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), 24);
    for name in &WAVE_SUBJECTS[..2] {
        let subject = wave_subject(name);
        assert_eq!(
            json(&fixture, &["wiki", "audit-candidates", &subject])["progress"]["unknown"],
            0
        );
    }
}

#[test]
fn a_failed_screening_peer_is_held_and_its_wave_peers_record() {
    // The last subject of the plan fails and ends before its peers answer through the same
    // profile, and it settles after them: its hold stands released by the time it is recorded.
    let fixture = wave_fixture(
        "codex",
        &[3, 3, 3],
        3,
        3,
        serde_json::json!({"expected": 3, "fail": "subject-gamma.md"}),
    );
    let planned = json(&fixture, &["wiki", "audit-plan"])["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["path"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(planned, WAVE_SUBJECTS.map(wave_subject));
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 3, "{report}");
    assert_eq!(
        recorded_packets(&fixture).into_keys().collect::<Vec<_>>(),
        [wave_subject("alpha"), wave_subject("beta")],
        "{report}"
    );
    assert_eq!(screening_steps(&report, "recorded").len(), 2, "{report}");
    assert_eq!(screening_steps(&report, "failed").len(), 1, "{report}");
    let held = report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|stage| stage["name"] == "audit screening input held")
        .collect::<Vec<_>>();
    assert_eq!(held.len(), 1, "{report}");
    assert_eq!(
        held[0]["detail"],
        "native invocation exited with status 51; no provider cause was classified",
        "{report}"
    );
    assert_eq!(
        report["retained_progress"]["action_receipts"], 0,
        "{report}"
    );
}

#[test]
fn a_candidate_edited_during_a_wave_defers_its_subject_alone() {
    let fixture = wave_fixture(
        "codex",
        &[3, 3, 3],
        3,
        3,
        serde_json::json!({"expected": 3, "edit": "subject-alpha.md"}),
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 3, "{report}");
    assert_eq!(
        recorded_packets(&fixture).into_keys().collect::<Vec<_>>(),
        [wave_subject("beta"), wave_subject("gamma")],
        "{report}"
    );
    assert_eq!(
        screening_steps(&report, "inputs-changed").len(),
        1,
        "{report}"
    );
    assert!(has_stage(&report, "audit inputs changed"), "{report}");
}

#[test]
fn a_subject_removed_during_a_wave_is_deferred_and_its_peers_record() {
    let fixture = wave_fixture(
        "codex",
        &[3, 3, 3],
        3,
        3,
        serde_json::json!({"expected": 3, "delete": "subject-beta.md"}),
    );
    let (_, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert!(
        !fixture
            .root()
            .join("vault")
            .join(wave_subject("beta"))
            .exists()
    );
    assert_eq!(
        recorded_packets(&fixture).into_keys().collect::<Vec<_>>(),
        [wave_subject("alpha"), wave_subject("gamma")],
        "{report}"
    );
    assert!(has_stage(&report, "audit subject removed"), "{report}");
}

#[test]
fn an_audit_screening_wave_stays_within_the_remaining_call_allowance() {
    let fixture = wave_fixture(
        "codex",
        &[3, 3, 3],
        4,
        2,
        serde_json::json!({"expected": 2}),
    );
    let (output, report) = fixture.run("knowledge");
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 2, "{report}");
    assert_eq!(wave_events(&output)[0]["request_count"], 2);
    assert_eq!(recorded_packets(&fixture).len(), 2, "{report}");
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["skip_reason"] == "call-allowance-spent"),
        "{report}"
    );
}

#[test]
fn a_cancelled_audit_screening_wave_records_nothing_and_reaps_every_host() {
    let fixture = wave_fixture(
        "codex",
        &[3, 3, 3],
        3,
        3,
        serde_json::json!({"expected": 3, "wait": true}),
    );
    let output = fixture.root().join("cancelled-screening.json");
    let mut child = fixture
        .command()
        .args(["run", "knowledge", "--json"])
        .stdout(std::fs::File::create(&output).unwrap())
        .stderr(std::fs::File::create(fixture.root().join("cancelled-screening.log")).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while overlaps(&fixture).len() < 3 {
        assert!(Instant::now() < deadline, "screening peers never started");
        assert!(child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(20));
    }
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap(),
        rustix::process::Signal::INT,
    )
    .unwrap();
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "cancelled screening did not stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(report["cancelled"], true, "{report}");
    assert_eq!(report["semantic_calls"], 3, "{report}");
    for entry in std::fs::read_dir(fixture.root()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("screen-start-")
        {
            let marker: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert!(
                !Command::new("kill")
                    .args(["-0", &marker["pid"].as_i64().unwrap().to_string()])
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
    }
    assert!(recorded_packets(&fixture).is_empty(), "{report}");
    assert_eq!(screening_steps(&report, "cancelled").len(), 3, "{report}");
}
