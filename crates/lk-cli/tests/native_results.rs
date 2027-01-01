#![cfg(unix)]

#[path = "support/home.rs"]
mod home;

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOST: &str = r#"#!/usr/bin/env python3
import os, sys
engine=os.environ['TEST_RESULT_ENGINE']
if sys.argv[1:]==['--version']:
    print('codex-cli 0.164.0' if engine=='codex' else '2.1.309 (Claude Code)'); raise SystemExit()
if sys.argv[-3:]==['mcp','list','--json']:
    print('[]'); raise SystemExit()
import json
from pathlib import Path
root=Path(os.environ['TEST_RESULT_ROOT'])
raw=sys.stdin.read()
request=json.loads(raw.split('\nNative request:\n',1)[1])
with (root/'calls.jsonl').open('a') as f: f.write(json.dumps(request)+'\n')
mode=(root/'mode').read_text()
def encode(output):
    encoded=json.dumps(output)
    if '"results":' in encoded:
        if mode=='duplicate-status': encoded=encoded.replace('"status": "complete"', '"status": "needs-action", "status": "complete"', 1)
        if mode=='duplicate-body': encoded=encoded.replace('"synthesis":', '"synthesis": "Ambiguous", "synthesis":', 1)
    return encoded
if mode=='host-exit' and (request.get('kind')=='finalize-section' or request.get('schema') in ['native-selected-results-v4','native-finalize-results-v5','native-finalize-frontier-v5']):
    raise SystemExit(7)
if mode=='host-empty' and request.get('schema') in ['native-selected-results-v4','native-finalize-results-v5','native-finalize-frontier-v5']:
    Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text('')
    raise SystemExit()
if mode in ['host-exit-retired','retired'] and request.get('schema') in ['native-selected-results-v4','native-finalize-results-v5','native-finalize-frontier-v5']:
    for queued in (root/'vault/.lorekeeper/queue').glob('*.jsonl'): queued.unlink()
    if mode=='host-exit-retired': raise SystemExit(7)
if mode=='frontier-exit' and request.get('schema')=='native-finalize-frontier-v5':
    raise SystemExit(7)
if mode=='host-exit-synthesizer' and '--model=stage-synthesis' in sys.argv:
    raise SystemExit(7)
if mode=='host-exit-target' and request.get('schema') in ['native-selected-results-v4','native-finalize-results-v5','native-finalize-frontier-v5'] and 'concepts/failing.md' in raw:
    raise SystemExit(7)
if mode=='host-down': raise SystemExit(7)
if mode=='host-signed-out':
    print(json.dumps({'type':'result','subtype':'success','is_error':True,'api_error':'no_credential','api_error_status':None,'result':'PRIVATE_CANARY'}))
    raise SystemExit(1)
if mode=='host-declines-target' and request.get('schema') in ['native-selected-results-v4','native-finalize-results-v5','native-finalize-frontier-v5'] and 'concepts/declined' in raw:
    print(json.dumps({'type':'result','subtype':'success','is_error':True,'api_error_status':None,'stop_reason':'refusal','result':'PRIVATE_CANARY'}))
    raise SystemExit(1)
if mode in ['host-failure','host-envelope-error']:
    print(json.dumps({'type':'result','subtype':'error_during_execution','is_error':True,'errors':['PRIVATE_CANARY_ERROR']}))
    raise SystemExit(1 if mode=='host-failure' else 0)
if request.get('kind') in ['whole-section','finalize-section']:
    assert 'New scoped issue' in json.dumps(request), 'fresh section must contain the current review'
    response={'result':{'status':'complete','body':'The source remains a proposal with a current scoped review.'}}
    if engine=='codex' and '--output-last-message' in sys.argv:
        Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(json.dumps(response))
    if engine=='claude-code':
        response={'type':'result','subtype':'success','is_error':False,'structured_output':response}
    print(json.dumps(response)); raise SystemExit()
if request.get('schema') in ['native-selected-results-v4','native-finalize-results-v5','native-finalize-frontier-v5']:
    assert '--safe-mode' not in sys.argv
    assert '--output-schema' in sys.argv or '--json-schema' in sys.argv
    if engine=='claude-code':
        assert '--allowedTools' in sys.argv and '--verbose' not in sys.argv
        assert sys.argv[sys.argv.index('--output-format')+1]=='json'
    else:
        assert sys.argv[sys.argv.index('--sandbox')+1]=='workspace-write'
    completed=request.get('completed') or request.get('frontier')
    if completed is not None:
        roster=request['inspected_resources']
        assert [entry['resource'] for entry in roster]==list(range(len(roster)))
        cited=completed['evidence_resources']
        assert len(set(cited))==len(cited)
        assert all(type(index) is int and 0<=index<len(roster) for index in cited)
        assert 'evidence' not in completed and 'text_digest' not in json.dumps(roster)
        assert request['source_read']['command'][1:3]==['work','source']
    if mode=='publication-scope':
        assert completed is not None
        outputs=[completed['output']] if 'output' in completed else [child['output'] for child in completed['observations']]
        assert any(output['source_questions'] for output in outputs)
        roster=request['inspected_resources']
        assert [entry['resource'] for entry in roster]==list(range(len(roster)))
        if (root/'expect-uncited-owner').exists():
            assert any(entry['resource'] not in completed['evidence_resources'] for entry in roster)
    if request['schema']=='native-finalize-frontier-v5':
        (root/'last-frontier.json').write_text(json.dumps(request))
        assert completed['observations'] and completed['proof']['nodes']
    tasks=request.get('tasks') or [{'task':{'kind':completed['context']['purpose']['task_kind'],
        'target':completed['context']['purpose']['target']}}]
    results=[]
    for item in tasks:
        task=item['task']; target=task['target']['vault_path']
        if (root/'stage-synthesis').exists() and task['kind']=='synthesize-concept':
            assert '--model=stage-synthesis' in sys.argv
            assert os.environ.get('LORE_EXECUTION_PROFILE')=='primary'
            if engine=='claude-code': assert os.environ.get('CLAUDE_CODE_EFFORT_LEVEL')=='high'
            else: assert 'model_reasoning_effort="high"' in sys.argv
        if mode in ['discovery-recipe-drift','recipe-drift'] and not (root/'recipe.json').exists():
            subject=(item.get('context') or completed['context'])['subject']; recipe=root/'recipe.json'
            recipe.write_text(json.dumps({'target_revision':subject['target_revision'],'queries':[{'query':'another writer','phrase':True,'spacing':False}]}))
            __import__('subprocess').run([os.environ['LORE_BIN'],'work','discover','--task-id',subject['task_id'],'--file',str(recipe)],check=True,stdout=sys.stderr)
        if mode.startswith('discovery') and ('recover' in target or 'frontier' in target):
            context=item.get('context') or completed['context']
            disclosed=item.get('discovery') or request.get('discovery')
            old=[row['query'] for row in disclosed] if disclosed else context['purpose'].get('discovery',{}).get('queries',[])
            fresh=any(q['query']=='fresh terminology' for q in old)
            if mode!='discovery-once' or not fresh:
                query='protocol' if mode=='discovery-same' or (mode=='discovery-cycle' and fresh) else 'fresh terminology'
                value={'queries':[{'query':query,'phrase':True,'spacing':False}]}
                if mode=='discovery-empty': value={'queries':[]}
                if mode=='discovery-identity': value['task_id']='forged'
                if mode=='discovery-target-drift':
                    path=root/'vault'/target; path.write_text(path.read_text()+'\nExternal change.\n')
                results.append({'status':'needs-discovery','value':value,'reason':'Explicit fresh owner discovery is required.'}); continue
        if mode=='null-reply' and 'blocked' in target:
            results.append(None); continue
        if (mode.startswith('frontier-action') and 'frontier' in target) or (mode=='action' and 'blocked' in target) or (mode=='batch-capacity' and 'blocked' in target and request['max_response_bytes'] < item['max_response_bytes']):
            results.append({'status':'needs-action','reason':'A scoped review action is required.'}); continue
        if mode.startswith('needs-review') and task['kind']=='synthesize-concept':
            roster=request['inspected_resources'] if completed is not None else item['resources']
            authority=lambda entry: entry.get('authority') or entry.get('guard',{}).get('authority')
            if mode in ['needs-review-always','needs-review-distinct','needs-review-gap-always','needs-review-then-linked-gap','needs-review-alternating'] or not any(authority(entry)=='review' for entry in roster):
                page=next(index for index,entry in enumerate(roster) if authority(entry)=='page')
                proposals=int((root/'review-proposals').read_text() if (root/'review-proposals').exists() else '0')+1
                (root/'review-proposals').write_text(str(proposals))
                later=mode=='needs-review-then-linked-gap' and proposals>1
                alternate=mode=='needs-review-alternating' and proposals%2==0
                kind='evidence-gap' if mode in ['needs-review-gap','needs-review-gap-always'] or later or alternate else 'conflict'
                def lookup(node, key):
                    if isinstance(node, dict):
                        if key in node: return node[key]
                        node=list(node.values())
                    if isinstance(node, list):
                        for child in node:
                            found=lookup(child, key)
                            if found is not None: return found
                    return None
                reviews=lookup(item, 'open_reviews') or lookup(request, 'open_reviews') or []
                distinct=[{'review':review['path'],'difference':'This asks whether the deployment was rolled back, not whether it happened.'} for review in reviews if review['kind']==kind] if mode in ['needs-review-distinct','needs-review-alternating'] else []
                synthesis={'synthesis':'The source reports a proposal; its deployment remains unknown.'+('\n\n## Sibling\n\nA heading the section cannot hold.' if mode=='needs-review-invalid-body' else ''),'related':'No other concept is evidenced.',
                    'review_refs':[review['path'] for review in reviews] if reviews else None,
                    'gap_claims':['The protocol is deployed in production.'] if any(review['kind']=='evidence-gap' for review in reviews) else None}
                results.append({'status':'needs-review','value':{'kind':kind,'title':'Deployment rollback question' if mode=='needs-review-distinct' else 'Deployment evidence gap' if alternate else 'Deployment status disagreement',
                    'body':'# Deployment status disagreement\n\nThe cited source reports a proposal whose deployment is unconfirmed.'+(' See [the concept](../concepts/protocol.md).' if mode=='needs-review-concept-link' or later else ''),'evidence':[page],
                    'distinct_from':distinct,'synthesis':synthesis},
                    'reason':'Cited sources disagree on deployment; no scoped review records it.'}); continue
        if mode=='changed-target':
            path=root/'vault'/target; path.write_text(path.read_text()+'\nExternal change.\n')
        if mode=='changed-review':
            path=root/'vault/wiki/explorations/review.md'; path.parent.mkdir(exist_ok=True)
            path.write_text('---\ntype: exploration\ntitle: Review\nreview:\n  status: unresolved\n  subjects: ['+target+']\n---\n# New scoped issue\n')
        if task['kind']=='extract-concepts':
            value={'concepts':[]}
            if mode=='unknown-owner' and ('blocked' in target or 'frontier' in target):
                value={'concepts':[{'name':'Not admitted','category':None,'aliases':[],
                    'admission':{'decision':'reuse','owner_ref':'o9999'},'synthesis':None,'rss_evidence':[]}]}
            if mode=='reuse':
                owners=item.get('owners', request.get('owners'))
                owner=next(owner for owner in owners if owner['path']=='wiki/concepts/protocol.md')
                value={'concepts':[{'name':'Protocol','category':None,'aliases':[],
                    'admission':{'decision':'reuse','owner_ref':owner['owner_ref']},'synthesis':None,'rss_evidence':[]}]}
            if mode=='new-concept': value={'concepts':[{'name':'Transactional Outbox','category':None,'aliases':[],
                'admission':{'decision':'new'},'synthesis':'The source proposes a transactional outbox; deployment is unverified.','rss_evidence':[]}]}
        else:
            value={'synthesis':'The source reports a proposal; its deployment remains unknown.','related':'No other concept is evidenced.'}
            def find(node, key):
                if isinstance(node, dict):
                    if key in node: return node[key]
                    node=list(node.values())
                if isinstance(node, list):
                    for child in node:
                        found=find(child, key)
                        if found is not None: return found
                return None
            reviews=find(item, 'open_reviews') or find(request, 'open_reviews')
            if reviews:
                value['review_refs']=[review['path'] for review in reviews]
                if any(review['kind']=='evidence-gap' for review in reviews):
                    value['gap_claims']=['The protocol is deployed in production.']
        if mode=='metadata': value['task_id']='forged'
        if mode=='oversized': value={'synthesis':'x'*40000,'related':''}
        if mode=='missing-related' and 'blocked' in target: value.pop('related')
        if mode=='invalid-body' and ('blocked' in target or 'frontier' in target):
            value={'synthesis':'## Unexpected section\nEscaped body.','related':''}
        results.append({'status':'complete','value':value})
    output={'results':results}
    if mode=='wrong-count': output={'results':[]}
    if mode=='prose': output='Completed without a native result.'
    if engine=='codex':
        if mode!='missing':
            Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(encode(output))
        print(json.dumps({'type':'item.completed','item':{'type':'command_execution','output':'x'*100000}}))
        print('NOT THE RESULT')
        raise SystemExit()
else:
    assert request['kind'] in ['inspect','reduce']
    assert mode!='frontier', 'complete paid frontier must not invoke another evidence node'
    if mode.startswith('frontier-action'):
        assert request['kind']=='reduce', 'paid inspections must not be repeated'
        action=root/'vault/.lorekeeper/work'/request['work_id']/'finalization-action.json'
        if not (root/'first-frontier-action.json').exists():
            (root/'first-frontier-action.json').write_bytes(action.read_bytes())
    output={'result':{'status':'complete','observation':{'summary':'Exact supplied evidence; deployment unknown.',
        'findings':[],'source_questions':[],'unresolved':[],'resolutions':[]}}}
    if mode=='frontier-action-root-capacity' and request['node_id']==(root/'capacity-root').read_text():
        output['result']['observation']['summary']='x'*40000
    if mode=='frontier-action-reduce-held':
        output={'result':{'status':'needs-action','reason':'This exact reducer requires an explicit processing action.'}}
if engine=='claude-code': output={'type':'result','subtype':'success','is_error':False,'structured_output':output}
print(encode(output))
"#;

struct Fixture {
    directory: tempfile::TempDir,
    config: PathBuf,
    engine: String,
}

#[test]
fn a_failed_finalizer_is_held_while_independent_work_publishes_in_the_same_run() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let (failing, _) = fixture.add("failing", lk_queue::TaskKind::SynthesizeConcept, true);
    let (steady, _) = fixture.add("steady", lk_queue::TaskKind::SynthesizeConcept, true);
    std::fs::write(fixture.root().join("mode"), "host-exit-target").unwrap();
    let report = fixture.run();
    let stages = |name: &str| {
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stage| stage["name"] == name)
            .count()
    };
    assert_eq!(report["halted"], false, "{report}");
    assert!(!fixture.done(&failing), "{report}");
    assert!(
        fixture.done(&steady),
        "independent work publishes after another target's host failure: {report}"
    );
    assert_eq!(
        stages("native result invocation held"),
        2,
        "the independent answer releases the failed request once and its repeat exhausts it: {report}"
    );
    assert_eq!(stages("host failures"), 0, "{report}");
}

#[test]
fn syntheses_of_concepts_that_link_each_other_publish_from_one_wave() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64, max_parallel: 2"),
    )
    .unwrap();
    let names = ["a-linked", "b-linked"];
    let tasks = names.map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, false)
            .0
    });
    for (name, peer) in [(names[0], names[1]), (names[1], names[0])] {
        let path = fixture
            .root()
            .join(format!("vault/wiki/concepts/{name}.md"));
        let page = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{page}- [{peer}]({peer}.md)\n")).unwrap();
    }
    let synced = fixture
        .command()
        .args(["graph", "backlinks-sync"])
        .output()
        .unwrap();
    assert!(synced.status.success(), "{synced:?}");
    for task in &tasks {
        fixture.json(&["work", "plan", "--task-id", &task.task_id]);
    }
    let report = fixture.run();
    let finalizers = report["work_steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["role"] == "finalizer")
        .map(|step| step["outcome"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(finalizers, ["staged", "staged"], "{report}");
    assert!(tasks.iter().all(|task| fixture.done(task)), "{report}");
    assert_eq!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stage| stage["name"] == "selected queue apply")
            .count(),
        1,
        "{report}"
    );
}

#[test]
fn an_unanswered_hold_is_probed_then_released_once_by_an_answer_and_exhausted_by_a_repeat() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let (failing, _) = fixture.add("failing", lk_queue::TaskKind::SynthesizeConcept, true);
    std::fs::write(fixture.root().join("mode"), "host-exit-target").unwrap();
    let receipt = || -> Value {
        let store = fixture
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections");
        let path = std::fs::read_dir(store)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let stage = |report: &Value, name: &str| {
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stage| stage["name"] == name)
            .map(|stage| stage["detail"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };

    let held = fixture.run();
    assert_eq!(held["halted"], false, "{held}");
    let first = receipt();
    assert!(
        first["cause"]["failure"]["host"]["at"].is_string(),
        "{first}"
    );
    assert!(first["cause"].get("exhausted").is_none(), "{first}");
    let calls = fixture.calls();

    let probed = fixture.run();
    assert_eq!(fixture.calls(), calls + 1, "one probe per run: {probed}");
    assert_eq!(stage(&probed, "host probe").len(), 1, "{probed}");
    let renewed = receipt();
    assert!(
        renewed["cause"].get("exhausted").is_none(),
        "an outage exhausts nothing: {renewed}"
    );
    assert_ne!(
        renewed["cause"]["failure"]["host"]["at"],
        first["cause"]["failure"]["host"]["at"]
    );
    assert!(
        stage(&probed, "queue dependencies")
            .iter()
            .any(|detail| detail.contains("retried automatically once the primary host answers")),
        "{probed}"
    );

    let (steady, _) = fixture.add("steady", lk_queue::TaskKind::SynthesizeConcept, true);
    let mut answered = fixture.run();
    if receipt()["cause"].get("exhausted").is_none() {
        answered = fixture.run();
    }
    assert!(fixture.done(&steady), "{answered}");
    assert_eq!(receipt()["cause"]["exhausted"], true, "{answered}");
    assert!(!fixture.done(&failing));

    let calls = fixture.calls();
    let exhausted = fixture.run();
    assert_eq!(
        fixture.calls(),
        calls,
        "an exhausted hold is never probed: {exhausted}"
    );
    assert!(
        stage(&exhausted, "queue dependencies")
            .iter()
            .any(|detail| detail
                .contains("again after the host answered; asked again automatically after")),
        "{exhausted}"
    );
}

#[test]
fn a_probe_passes_over_holds_that_cannot_run_to_a_reachable_hold_in_the_same_run() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    std::fs::write(fixture.root().join("mode"), "host-exit").unwrap();
    let (reachable, _) = fixture.add("reachable", lk_queue::TaskKind::SynthesizeConcept, false);
    fixture.run();
    let waiting = ["first", "second"].map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, false)
            .0
    });
    fixture.run();
    let holds = std::fs::read_dir(
        fixture
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections"),
    )
    .unwrap()
    .count();
    assert_eq!(holds, 3, "every finalizer is held");
    for name in ["first", "second"] {
        let path = fixture
            .root()
            .join(format!("vault/wiki/documents/evidence-{name}.md"));
        let raw = std::fs::read_to_string(&path).unwrap().replacen(
            "---\ntype: document\n",
            &format!(
                "---\ntype: document\nllm_inputs:\n  summary: {}\n",
                "a".repeat(32)
            ),
            1,
        );
        std::fs::write(path, raw).unwrap();
    }
    std::fs::write(fixture.root().join("mode"), "complete").unwrap();

    let calls = fixture.calls();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(
        fixture.calls(),
        calls + 1,
        "only the reachable hold is sent: {report}"
    );
    assert!(fixture.done(&reachable), "{report}");
    assert!(waiting.iter().all(|task| !fixture.done(task)), "{report}");
    let probes = report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|stage| stage["name"] == "host probe")
        .map(|stage| stage["detail"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        probes.len(),
        3,
        "the two later holds whose synthesis awaits its source are withdrawn within the run: {report}"
    );
    assert!(probes[2].contains(&reachable.task_id), "{report}");
    assert_eq!(
        report["queue_planning"]["prepared_targets"], 2,
        "the idle plan and the sent probe prepare the reachable target, a withdrawn probe none: {report}"
    );
}

/// The profile that failed may be gone from the configuration. Its holds go to the profile their
/// stage routes to now, and one answer there releases all of them.
#[test]
fn an_answer_from_the_profile_that_replaced_a_failed_one_releases_every_hold_it_left() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    std::fs::write(fixture.root().join("mode"), "host-failure").unwrap();
    let held = ["first", "second"].map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, false)
            .0
    });
    fixture.run();
    let receipts = fixture
        .root()
        .join("vault/.lorekeeper/queue/generation-rejections");
    for entry in std::fs::read_dir(&receipts).unwrap() {
        let path = entry.unwrap().path();
        let mut receipt: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        receipt["cause"]["failure"]["host"]["profile"] = "retired".into();
        std::fs::write(&path, receipt.to_string()).unwrap();
    }

    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    let report = fixture.run();
    assert!(held.iter().all(|task| fixture.done(task)), "{report}");
    let probes = report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|stage| stage["name"] == "host probe")
        .count();
    assert_eq!(probes, 1, "{report}");
}

#[test]
fn a_host_that_stops_answering_shows_in_status_and_is_reminded_of_once() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64").replace(
            "execution:\n",
            "  board: {type: tasks}\npersonal: {tasks: {board: tasks.md}}\nexecution:\n  automation: {process_schedule: \"0 * * * *\", max_calls_per_day: 64, max_run_seconds: 120}\n",
        ),
    )
    .unwrap();
    std::fs::write(fixture.root().join("mode"), "host-failure").unwrap();
    for name in ["first", "second", "third"] {
        fixture.add(name, lk_queue::TaskKind::SynthesizeConcept, true);
    }
    let scheduled = || {
        let output = fixture
            .command()
            .args(["run", "process", "--scheduled", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let outages = || fixture.json(&["status", "--json"])["data"]["host_outages"].clone();
    let reminders = || {
        std::fs::read_to_string(
            fixture
                .root()
                .join("vault/.lorekeeper/reminders/pending.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .count()
    };
    assert_eq!(outages(), json!([]));

    let first = scheduled();
    let out = outages();
    assert_eq!(out[0]["profile"], "primary", "{first}");
    assert_eq!(out[0]["answered_at"], Value::Null, "{out}");
    assert_eq!(out[0]["failed_at"].as_array().unwrap().len(), 2, "{out}");
    assert_eq!(reminders(), 1, "{first}");

    let second = scheduled();
    assert_eq!(outages()[0]["profile"], "primary", "{second}");
    assert_eq!(reminders(), 1, "one outage is reminded of once: {second}");

    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    let recovered = fixture.run();
    assert_eq!(outages(), json!([]), "{recovered}");
}

/// A changed input bound plans a held finalizer's task under a new Work, whose first request is
/// an inspection on another profile. The recovery turn probes the failed host with its latest
/// hold, which is still asked, rather than spending its one call on the new inspection.
#[test]
fn a_recovery_turn_probes_the_latest_hold_of_the_failed_host_before_work_planned_anew() {
    let fixture = Fixture::new("codex");
    fixture.route_synthesis();
    let (replanned, _, _) =
        fixture.build_paid_frontier(lk_queue::TaskKind::SynthesizeConcept, 6, 180);
    let calls = |count: usize| {
        let config = std::fs::read_to_string(&fixture.config).unwrap();
        let start = config.find("max_calls: ").unwrap();
        let end = start + config[start..].find(',').unwrap();
        std::fs::write(
            &fixture.config,
            format!("{}max_calls: {count}{}", &config[..start], &config[end..]),
        )
        .unwrap();
    };
    calls(1);
    std::fs::write(fixture.root().join("mode"), "host-exit-synthesizer").unwrap();
    fixture.run();
    // The new bound cuts the source into other parts, so the Work planned under it reuses no
    // observation and starts with inspections on the primary profile.
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config
            .replace("max_input_bytes: 262144", "max_input_bytes: 70000")
            .replace("max_result_bytes: 32768", "max_result_bytes: 16384")
            .replace(
                "extraction_context:",
                "max_consecutive_calls: 1, extraction_context:",
            ),
    )
    .unwrap();
    let (held, _) = fixture.add("held", lk_queue::TaskKind::SynthesizeConcept, false);
    calls(2);
    fixture.run();
    let receipts = fixture
        .root()
        .join("vault/.lorekeeper/queue/generation-rejections");
    assert_eq!(
        std::fs::read_dir(&receipts).unwrap().count(),
        2,
        "the old Work's frontier and then the selected synthesis are held on the failed profile"
    );

    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    calls(1);
    let before = fixture.calls();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(fixture.calls(), before + 1, "{report}");
    let sent: Value = serde_json::from_str(
        std::fs::read_to_string(fixture.root().join("calls.jsonl"))
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        sent["schema"], "native-selected-results-v4",
        "the recovery turn probes the failed profile: {report}"
    );
    assert!(fixture.done(&held), "{report}");
    assert!(!fixture.done(&replanned), "{report}");
    let probes = report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|stage| stage["name"] == "host probe")
        .map(|stage| stage["detail"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(probes.len(), 1, "{report}");
    assert!(probes[0].contains(&held.task_id), "{report}");
}

#[test]
fn a_task_retired_while_its_finalizer_ran_is_prepared_afresh_not_fatal() {
    for (mode, planned, stage) in [
        ("host-exit-retired", false, "native result inputs changed"),
        ("retired", false, "expanded extraction work"),
        ("retired", true, "bounded finalization inputs changed"),
    ] {
        let fixture = Fixture::new("codex");
        let (task, _) = fixture.add("retired", lk_queue::TaskKind::SynthesizeConcept, planned);
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{mode}: {report}");
        assert!(report["halt_kind"].is_null(), "{mode}: {report}");
        assert!(!fixture.done(&task), "{mode}: {report}");
        let stages = report["stages"].as_array().unwrap();
        let count = |name: &str| stages.iter().filter(|stage| stage["name"] == name).count();
        assert_eq!(
            count("native result invocation hold"),
            0,
            "{mode}: {report}"
        );
        assert!(count(stage) >= 1, "{mode}: {report}");
    }
}

#[test]
fn consecutive_host_failures_end_the_run_without_spending_further_calls() {
    for mode in ["host-exit", "host-empty"] {
        consecutive_unanswered_finalizers_end_the_run(mode);
    }
}

fn consecutive_unanswered_finalizers_end_the_run(mode: &str) {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let tasks = ["first", "second", "third"].map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, true)
            .0
    });
    std::fs::write(fixture.root().join("mode"), mode).unwrap();
    let report = fixture.run();
    let names = report["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| stage["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let count = |name: &str| names.iter().filter(|stage| *stage == name).count();
    assert_eq!(report["halted"], false, "{report}");
    assert!(tasks.iter().all(|task| !fixture.done(task)));
    assert_eq!(
        count("native result invocation held"),
        2,
        "the second consecutive unanswered finalizer ends the run ({mode}): {report}"
    );
    assert_eq!(count("host failures"), 1, "{mode}: {report}");
}

#[test]
fn a_request_the_models_safeguards_declined_is_held_alone_and_asked_once() {
    let fixture = Fixture::new("claude-code");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let add = |name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, true)
            .0
    };
    let declined = ["declined-first", "declined-second"].map(add);
    let steady = add("steady");
    std::fs::write(fixture.root().join("mode"), "host-declines-target").unwrap();
    let report = fixture.run();
    let held = |name: &str| {
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stage| stage["name"] == name)
            .map(|stage| stage["detail"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(
        fixture.done(&steady),
        "declined requests in a row are no host failure: {report}"
    );
    assert!(declined.iter().all(|task| !fixture.done(task)), "{report}");
    assert!(held("host failures").is_empty(), "{report}");
    let reasons = held("native result invocation held");
    assert_eq!(
        reasons.len(),
        2,
        "an answer to another request does not ask a declined one again: {report}"
    );
    assert!(
        reasons
            .iter()
            .all(|reason| reason.contains("safeguards declined")),
        "{reasons:?}"
    );
    assert!(!report.to_string().contains("PRIVATE_CANARY"));
    let again = fixture.run();
    assert_eq!(again["semantic_calls"], 0, "{again}");
}

#[test]
fn a_recovered_profiles_hold_gets_a_turn_while_another_profile_keeps_receiving_work() {
    let fixture = Fixture::new("codex");
    fixture.route_synthesis();
    let (held, _) = fixture.add("held", lk_queue::TaskKind::SynthesizeConcept, false);
    std::fs::write(fixture.root().join("mode"), "host-exit-synthesizer").unwrap();
    let first = fixture.run();
    assert!(!fixture.done(&held), "{first}");
    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 1"),
    )
    .unwrap();
    let mut fresh = Vec::new();
    let mut runs = 0;
    while !fixture.done(&held) {
        runs += 1;
        assert!(
            runs <= 2,
            "the held request waits at most one run for its turn"
        );
        let (task, _) = fixture.add(
            &format!("fresh{runs}"),
            lk_queue::TaskKind::ExtractConcepts,
            false,
        );
        fresh.push(task);
        let report = fixture.run();
        assert_eq!(report["semantic_calls"], 1, "{report}");
    }
    let (task, _) = fixture.add("after", lk_queue::TaskKind::ExtractConcepts, false);
    fresh.push(task);
    fixture.run();
    assert!(
        fresh.iter().any(|task| fixture.done(task)),
        "recovery does not take every turn from ordinary work"
    );
}

/// A recovery-due probe is planned first and alone: beside another synthesis of the same
/// profile it is neither batched with it (whose reservation would disagree with the expected
/// order) nor left behind it.
#[test]
fn a_probed_synthesis_runs_alone_before_a_same_profile_synthesis() {
    let fixture = Fixture::new("codex");
    fixture.route_synthesis();
    let (held, _) = fixture.add("held", lk_queue::TaskKind::SynthesizeConcept, false);
    std::fs::write(fixture.root().join("mode"), "host-exit-synthesizer").unwrap();
    let first = fixture.run();
    assert!(!fixture.done(&held), "{first}");
    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 1"),
    )
    .unwrap();
    // This run gives its one call to ordinary work, so the next owes recovery its first turn.
    fixture.add("fresh", lk_queue::TaskKind::ExtractConcepts, false);
    let ordinary = fixture.run();
    assert!(!fixture.done(&held), "{ordinary}");
    std::fs::write(&fixture.config, config).unwrap();
    let (other, _) = fixture.add("aaa-other", lk_queue::TaskKind::SynthesizeConcept, false);
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert!(fixture.done(&held) && fixture.done(&other), "{report}");
    assert_eq!(
        report["semantic_calls"], 2,
        "the probe is sent alone, then the other synthesis: {report}"
    );
}

#[test]
fn a_failing_profile_trips_alone_while_a_healthy_profile_keeps_its_work() {
    let fixture = Fixture::new("codex");
    fixture.route_synthesis();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let synthesis = ["first", "second", "third"].map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, true)
            .0
    });
    let extraction = ["alpha", "beta", "gamma"].map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::ExtractConcepts, false)
            .0
    });
    std::fs::write(fixture.root().join("mode"), "host-exit-synthesizer").unwrap();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    let stages = report["stages"].as_array().unwrap();
    let named = |name: &str| stages.iter().filter(|stage| stage["name"] == name).count();
    assert_eq!(named("host failures"), 1, "{report}");
    assert!(named("host unavailable") >= 1, "{report}");
    assert!(
        extraction.iter().all(|task| fixture.done(task)),
        "the healthy profile keeps calling after the other trips: {report}"
    );
    assert!(synthesis.iter().all(|task| !fixture.done(task)));
    let held = std::fs::read_dir(
        fixture
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections"),
    )
    .unwrap()
    .count();
    assert_eq!(
        held, 2,
        "the tripped profile is sent nothing more; its remaining work is deferred, not held: {report}"
    );
}

/// A signed-out host would refuse every request alike: the run learns it from one call, plans
/// nothing more, and the refused request waits like the unsent ones for the host to answer.
#[test]
fn a_signed_out_host_is_called_once_and_its_requests_resume_with_the_login() {
    let fixture = Fixture::new("claude-code");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let tasks = ["first", "second", "third"].map(|name| {
        fixture
            .add(name, lk_queue::TaskKind::SynthesizeConcept, true)
            .0
    });
    std::fs::write(fixture.root().join("mode"), "host-signed-out").unwrap();
    let report = fixture.run();
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(report["queue_planning"]["attempts"], 1, "{report}");
    assert!(!report.to_string().contains("PRIVATE_CANARY"));
    let status = fixture.json(&["status", "--json"]);
    assert_eq!(
        status["data"]["host_outages"][0]["refusal"], "sign-in",
        "one refused request shows the outage: {status}"
    );
    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    let report = fixture.run();
    assert!(tasks.iter().all(|task| fixture.done(task)), "{report}");
}

/// Observations and results fail through separate channels, so either may break alone. Once both
/// stopped answering, planning the remaining targets would only keep the vault from other jobs.
#[test]
fn a_run_stops_planning_once_a_profile_answers_on_neither_channel() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    // Too large to share one call, so each whole input is a result call of its own.
    let text = "The protocol is proposed. ".repeat(1200);
    for index in 0..4 {
        fixture.add(
            &format!("read{index}"),
            lk_queue::TaskKind::SynthesizeConcept,
            true,
        );
        fixture.add_with_text(
            &format!("whole{index}"),
            lk_queue::TaskKind::SynthesizeConcept,
            false,
            &text,
        );
    }
    std::fs::write(fixture.root().join("mode"), "host-down").unwrap();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 4, "{report}");
    let stages = report["stages"].as_array().unwrap();
    let excluded = stages
        .iter()
        .position(|stage| stage["name"] == "host excluded")
        .unwrap_or_else(|| panic!("{report}"));
    assert!(
        stages[excluded..]
            .iter()
            .all(|stage| stage["name"] != "host unavailable"),
        "the targets left are not planned one by one to be deferred: {report}"
    );
}

#[test]
fn native_generation_failure_reports_only_observed_host_metadata() {
    for (engine, mode) in [
        ("codex", "host-failure"),
        ("claude-code", "host-failure"),
        ("claude-code", "host-envelope-error"),
    ] {
        let fixture = Fixture::new(engine);
        let (task, _) = fixture.add("diagnostic", lk_queue::TaskKind::SynthesizeConcept, false);
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], mode == "host-envelope-error", "{report}");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert_eq!(report["queue_application"]["applied"], 0);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("PRIVATE_CANARY")
        );
        let step = &report["work_steps"][0];
        assert_eq!(step["role"], "finalizer");
        assert!(step["result_json_bytes"].is_null());
        let failure = &step["host_failure"];
        assert_eq!(
            failure["phase"],
            if mode == "host-failure" {
                "invocation"
            } else {
                "response"
            }
        );
        assert_eq!(
            failure["exit_code"],
            if mode == "host-failure" { 1 } else { 0 }
        );
        if engine == "codex" {
            assert_eq!(failure["stdout_capture"], "not-captured");
            assert!(failure["stdout_bytes"].is_null());
            assert!(failure["stdout_format"].is_null());
        } else {
            assert_eq!(failure["stdout_capture"], "complete");
            assert_eq!(failure["subtype"]["recognized"], "error_during_execution");
            assert_eq!(failure["errors"]["members"], 1);
        }
        let queue = fixture.json(&["queue", "status", "--json"]);
        assert!(
            queue["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["task_id"] == task.task_id && row["status"] == "current")
        );
    }
}
impl Fixture {
    fn new(engine: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let agent = root.join("agent");
        std::fs::write(&agent, HOST).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = root.join("config.yaml");
        std::fs::write(&config,format!("vault: {{root: vault, locale: en}}\nidentity: {{name: Test, email: test@example.com}}\nsources:\n  notes: {{type: manual, params: {{inbox_dir: inbox}}, concept_policy: supported-new}}\nexecution:\n  default_profile: primary\n  work: {{max_input_bytes: 65536, max_result_bytes: 8192, max_calls: 6, extraction_context: full-context}}\n  profiles:\n    primary: {{engine: {engine}, executable: {}, timeout_seconds: 30}}\n",serde_json::to_string(&agent).unwrap())).unwrap();
        for path in ["vault/wiki/documents", "vault/wiki/concepts", "vault/inbox"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join("mode"), "complete").unwrap();
        let fixture = Self {
            directory,
            config,
            engine: engine.into(),
        };
        let deployed = fixture
            .command()
            .args(["self", "deploy", "--skills", "none"])
            .output()
            .unwrap();
        assert!(
            deployed.status.success(),
            "{}",
            String::from_utf8_lossy(&deployed.stderr)
        );
        fixture
    }
    fn root(&self) -> &Path {
        self.directory.path()
    }
    fn route_synthesis(&self) {
        let executable = serde_json::to_string(&self.root().join("agent")).unwrap();
        let effort = if self.engine == "codex" {
            "model_reasoning_effort: high"
        } else {
            "effort: high"
        };
        let config=std::fs::read_to_string(&self.config).unwrap().replace("  profiles:\n",
            &format!("  stages: {{synthesis: synthesizer}}\n  profiles:\n    synthesizer: {{engine: {}, executable: {executable}, timeout_seconds: 30, model: stage-synthesis, {effort}}}\n",self.engine));
        std::fs::write(&self.config, config).unwrap();
        std::fs::write(self.root().join("stage-synthesis"), "enabled").unwrap();
    }
    fn command(&self) -> Command {
        let mut command = home::lore_command();
        command
            .args(["--config", self.config.to_str().unwrap()])
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("LORE_INSTALL_DATA_DIR", self.root().join("data"))
            .env("TEST_RESULT_ROOT", self.root())
            .env("TEST_RESULT_ENGINE", &self.engine);
        command
    }
    fn json(&self, args: &[&str]) -> Value {
        let output = self.command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn run(&self) -> Value {
        let output = self
            .command()
            .args(["run", "process", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{error}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }
    fn add(
        &self,
        name: &str,
        kind: lk_queue::TaskKind,
        planned: bool,
    ) -> (lk_queue::QueueTask, Option<Value>) {
        self.add_with_text(
            name,
            kind,
            planned,
            "An explicit protocol proposal; deployment is unknown.",
        )
    }
    fn add_with_text(
        &self,
        name: &str,
        kind: lk_queue::TaskKind,
        planned: bool,
        text: &str,
    ) -> (lk_queue::QueueTask, Option<Value>) {
        let queue = self.root().join("vault/.lorekeeper/queue");
        let client = lk_queue::QueueLlmClient::new(queue.clone());
        let task = if kind == lk_queue::TaskKind::ExtractConcepts {
            client.build_task("fixture",kind,serde_json::from_value::<lk_queue::ExtractConceptsRequest>(json!({
                "text":text,"source_id":"notes","source_type":"manual","date":"2026-10-24","locale":"en","concept_policy":"supported-new","focus":null,"categories":[],
                "target":{"vault_path":format!("wiki/documents/{name}.md"),"kind":"document-concepts","anchor":"## Related Concepts"}
            })).unwrap())
        } else {
            let path = format!("wiki/documents/evidence-{name}.md");
            let raw = format!(
                "---\ntype: document\ntitle: Evidence {name}\n---\n# Evidence\nThe protocol defines [{name}](../concepts/{name}.md); deployment is unknown.\n{text}\n"
            );
            std::fs::write(self.root().join("vault").join(&path), &raw).unwrap();
            let revision = lk_core::concept::source_revision(&lk_vault::parse_page(&raw).unwrap());
            client.build_task("fixture",kind,serde_json::from_value::<lk_queue::ConceptSynthesisRequest>(json!({
                "citations":[{"path":path,"revision":revision}],"locale":"en","related_anchor":"## Related",
                "target":{"vault_path":format!("wiki/concepts/{name}.md"),"kind":"concept-synthesis","anchor":"## Synthesis"}
            })).unwrap())
        };
        let page = format!(
            "---\ntype: {}\ntitle: {name}\nsource_count: 0\nllm_inputs:\n  {}: {}\n---\n# {name}\n\n{}\n\n## Content\nAn explicit protocol proposal; deployment is unknown.\n\n## Sources\n\n## Related\n",
            task.target.kind.page_format(),
            task.target.kind.llm_inputs_key(),
            task.cache_hash,
            task.target.anchor
        );
        std::fs::write(
            self.root().join("vault").join(&task.target.vault_path),
            page,
        )
        .unwrap();
        std::fs::create_dir_all(&queue).unwrap();
        lk_queue::write_tasks_atomic(
            &queue.join(format!("{name}.jsonl")),
            std::slice::from_ref(&task),
        )
        .unwrap();
        if kind == lk_queue::TaskKind::ExtractConcepts {
            let status = self.json(&["queue", "status", "--json"]);
            let row = status["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["task_id"] == task.task_id)
                .unwrap();
            let file = self.root().join("discovery.json");
            std::fs::write(&file,serde_json::to_vec(&json!({"target_revision":row["target_revision"],"queries":[{"query":"protocol","phrase":true,"spacing":false}]})).unwrap()).unwrap();
            self.json(&[
                "work",
                "discover",
                "--task-id",
                &task.task_id,
                "--file",
                file.to_str().unwrap(),
            ]);
        }
        if planned {
            let output = self
                .command()
                .args(["graph", "backlinks-sync"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let plan = planned.then(|| self.json(&["work", "plan", "--task-id", &task.task_id]));
        (task, plan)
    }
    fn record_ready_inspections(&self, plan: &Value) -> usize {
        self.record_inspections(plan, false)
    }
    fn record_inspections(&self, plan: &Value, source_questions: bool) -> usize {
        let id = plan["work_id"].as_str().unwrap();
        let progress = self.json(&["work", "status", id, "--limit", "100"]);
        let ready = progress["ready"].as_array().unwrap();
        assert!(!ready.is_empty());
        for node in ready {
            let node = node.as_str().unwrap();
            let request = self.json(&["work", "read", id, node]);
            assert_eq!(request["kind"], "inspect");
            // A question cites the part's first non-context range, so a context page an
            // inspection read stays uncited.
            let cited = request["input"]["ranges"]
                .as_array()
                .unwrap()
                .iter()
                .find(|range| range["authority"] != "context");
            let questions = match cited {
                Some(range) if source_questions => vec![
                    json!({"id":format!("{node}:source:0"),"question":"Was the unrelated captured deployment completed?","evidence":[range["range"]]}),
                ],
                _ => Vec::new(),
            };
            let observation = json!({"work_id":id,"node_id":node,"input_revision":request["input_revision"],
                "summary":"Exact retained evidence.","findings":[],"source_questions":questions,"unresolved":[],"resolutions":[]});
            let file = self.root().join("observation.json");
            std::fs::write(&file, serde_json::to_vec(&observation).unwrap()).unwrap();
            self.json(&["work", "record", "--file", file.to_str().unwrap()]);
        }
        ready.len()
    }

    fn paid_frontier(&self, kind: lk_queue::TaskKind) -> (lk_queue::QueueTask, Value, Vec<Value>) {
        self.build_paid_frontier(kind, 6, 180)
    }

    /// A bounded Work of at least `minimum_inspection_parts` parts whose every inspection is
    /// recorded, each observation stating `detail_repetitions` repetitions of its detail.
    fn build_paid_frontier(
        &self,
        kind: lk_queue::TaskKind,
        minimum_inspection_parts: usize,
        detail_repetitions: usize,
    ) -> (lk_queue::QueueTask, Value, Vec<Value>) {
        let config = std::fs::read_to_string(&self.config).unwrap();
        std::fs::write(
            &self.config,
            config
                .replace("max_input_bytes: 65536", "max_input_bytes: 262144")
                .replace("max_result_bytes: 8192", "max_result_bytes: 32768"),
        )
        .unwrap();
        assert!(minimum_inspection_parts >= 5);
        let reading_bound = lk_core::semantic::INSPECTION_CHARACTERS.get();
        let characters = reading_bound * (minimum_inspection_parts - 1) + reading_bound / 2;
        let source = "A retained protocol observation. ";
        let repetitions = characters.div_ceil(source.chars().count());
        let (task, plan) = self.add_with_text("frontier", kind, true, &source.repeat(repetitions));
        let plan = plan.unwrap();
        let id = plan["work_id"].as_str().unwrap();
        let status = self.json(&["work", "status", id, "--limit", "100"]);
        let ready = status["ready"].as_array().unwrap();
        assert!(ready.len() >= minimum_inspection_parts, "{status}");
        assert_eq!(
            status["ready_total"].as_u64().unwrap() as usize,
            ready.len()
        );
        let mut observations = Vec::new();
        for (index, node) in ready.iter().enumerate() {
            let node = node.as_str().unwrap();
            let request = self.json(&["work", "read", id, node]);
            assert_eq!(request["kind"], "inspect");
            let evidence = request["input"]["ranges"][0]["range"].clone();
            let output = json!({"work_id":id,"node_id":node,"input_revision":request["input_revision"],
                "summary":"Complete assigned source; deployment remains unknown.",
                "findings":[{"statement":format!("Source {index}: {}", "observed detail ".repeat(detail_repetitions)),"evidence":[evidence.clone()]}],
                "source_questions":(0..4).map(|n|json!({"id":format!("{node}:source:{n}"),"question":format!("Was condition {index}/{n} verified? {}", "unknown source condition ".repeat(35)),"evidence":[evidence.clone()]})).collect::<Vec<_>>(),
                "unresolved":[],"resolutions":[]});
            let file = self.root().join("observation.json");
            std::fs::write(&file, serde_json::to_vec(&output).unwrap()).unwrap();
            self.json(&["work", "record", "--file", file.to_str().unwrap()]);
            observations.push(output);
        }
        assert!(serde_json::to_vec(&observations).unwrap().len() > 32768);
        (task, plan, observations)
    }

    /// A summary task with planned bounded Work, recorded inspections and the scoped review the
    /// host's section finalizer expects.
    fn planned_section(&self) -> lk_queue::QueueTask {
        let root = self.root().join("vault");
        let task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "summary", lk_queue::TaskKind::Summarize,
            serde_json::from_value::<lk_queue::SummarizeRequest>(json!({
                "text":"An explicit protocol proposal; deployment is unknown.", "max_sentences":3, "locale":"en", "source_type":"manual",
                "target":{"vault_path":"wiki/documents/summary.md","kind":"document-summary","anchor":"## Summary"}
            })).unwrap());
        let target = root.join(&task.target.vault_path);
        std::fs::write(&target, format!("---\ntype: document\ntitle: Source\nllm_inputs:\n  summary: {}\n---\n# Source\n\n## Summary\n\n## Content\nA protocol proposal.\n", task.cache_hash)).unwrap();
        std::fs::create_dir_all(root.join(".lorekeeper/queue")).unwrap();
        lk_queue::write_tasks_atomic(
            &root.join(".lorekeeper/queue/tasks.jsonl"),
            std::slice::from_ref(&task),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("wiki/explorations")).unwrap();
        let evidence = lk_core::concept::source_revision(
            &lk_vault::parse_page(&std::fs::read_to_string(&target).unwrap()).unwrap(),
        );
        let metadata = json!({"status":"open","subjects":[task.target.vault_path],"evidence":[{"path":task.target.vault_path,"revision":evidence}]});
        std::fs::write(root.join("wiki/explorations/review.md"), format!("---\ntype: exploration\ntitle: Review\nreview: {metadata}\n---\n# Review\nNew scoped issue.\n")).unwrap();
        let plan = self.json(&["work", "plan", "--task-id", &task.task_id]);
        assert_eq!(self.record_ready_inspections(&plan), 1);
        task
    }
    fn recovery(&self, task: &lk_queue::QueueTask) -> PathBuf {
        self.root()
            .join("vault/.lorekeeper/queue/discovery")
            .join(format!(
                "{}.recovery.json",
                lk_core::rss_original::digest(task.task_id.as_bytes())
            ))
    }
    fn done(&self, task: &lk_queue::QueueTask) -> bool {
        let raw = std::fs::read_to_string(self.root().join("vault").join(&task.target.vault_path))
            .unwrap();
        let page = lk_vault::parse_page(&raw).unwrap();
        page.frontmatter
            .get("llm_inputs")
            .and_then(|inputs| inputs.get(task.target.kind.completion_key()))
            .and_then(Value::as_str)
            == Some(task.cache_hash.as_str())
    }
    /// Moves every generation hold's failure earlier by `elapsed`, as if that much time had
    /// passed since it, so its probe backoff can elapse within a test.
    fn age_generation_holds(&self, elapsed: jiff::SignedDuration) {
        let store = self
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections");
        for entry in std::fs::read_dir(store).unwrap() {
            let path = entry.unwrap().path();
            let mut receipt: Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let host = &mut receipt["cause"]["failure"]["host"];
            let at: jiff::Timestamp = host["at"].as_str().unwrap().parse().unwrap();
            host["at"] = json!((at - elapsed).to_string());
            std::fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        }
    }
    fn calls(&self) -> usize {
        std::fs::read_to_string(self.root().join("calls.jsonl"))
            .map(|raw| raw.lines().count())
            .unwrap_or(0)
    }
}

#[test]
fn native_owns_extraction_and_synthesis_results_for_selected_and_bounded_work_on_both_hosts() {
    for engine in ["codex", "claude-code"] {
        for kind in [
            lk_queue::TaskKind::ExtractConcepts,
            lk_queue::TaskKind::SynthesizeConcept,
        ] {
            for planned in [false, true] {
                let fixture = Fixture::new(engine);
                if kind == lk_queue::TaskKind::SynthesizeConcept {
                    fixture.route_synthesis();
                }
                let (task, plan) = fixture.add("subject", kind, planned);
                let report = fixture.run();
                assert!(fixture.done(&task), "{engine}/{kind:?}/{planned}: {report}");
                assert!(!report["halted"].as_bool().unwrap(), "{report}");
                let steps = report["work_steps"].as_array().unwrap();
                let step = steps
                    .iter()
                    .find(|step| step["role"] == "finalizer")
                    .unwrap();
                assert_eq!(step["outcome"], "staged");
                if kind == lk_queue::TaskKind::SynthesizeConcept {
                    assert_eq!(step["stages"][0], "synthesis");
                    assert_eq!(step["execution"]["profile"], "synthesizer");
                }
                assert!(step["result_json_bytes"].as_u64().unwrap() > 0);
                if let Some(plan) = plan {
                    let directory = fixture
                        .root()
                        .join("vault/.lorekeeper/work")
                        .join(plan["work_id"].as_str().unwrap());
                    assert!(directory.join("seal.json").exists());
                    let result: Value = serde_json::from_slice(
                        &std::fs::read(directory.join("final.json")).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(result["task_id"], task.task_id);
                    assert_eq!(result["cache_hash"], task.cache_hash);
                }
            }
        }
    }
}

/// A review proposal whose fallback synthesis breaks the section-body contract is that task's
/// unusable reply: the task holds for its action and the run continues without halting.
#[test]
fn a_review_proposal_with_an_invalid_synthesis_holds_its_task_without_halting() {
    for planned in [false, true] {
        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review-invalid-body").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let report = fixture.run();
        assert!(!report["halted"].as_bool().unwrap(), "{planned}: {report}");
        assert!(!fixture.done(&task), "{planned}: {report}");
        let step = report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["role"] == "finalizer")
            .unwrap();
        assert_eq!(step["outcome"], "needs-action", "{planned}: {report}");
    }
}

/// A synthesis finalizer proposes a review instead of holding its task; the run publishes it as
/// an open review of the concept, replans, and the next finalization completes against it.
#[test]
fn a_proposed_synthesis_review_is_published_and_the_synthesis_completes_against_it() {
    for planned in [false, true] {
        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let report = fixture.run();
        assert!(fixture.done(&task), "{planned}: {report}");
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 1,
            "{report}"
        );
        assert_eq!(
            report["queue_application"]["applied_syntheses"], 1,
            "{report}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root().join("review-proposals")).unwrap(),
            "1"
        );
        let review = std::fs::read_to_string(
            fixture
                .root()
                .join("vault/wiki/explorations/deployment-status-disagreement.md"),
        )
        .unwrap();
        let page = lk_core::frontmatter::parse_page(&review).unwrap();
        let metadata = &page.frontmatter.fields["review"];
        assert_eq!(metadata["status"], "open");
        assert_eq!(metadata["subjects"][0], task.target.vault_path.as_str());
        assert_eq!(metadata["evidence"].as_array().unwrap().len(), 1);
        assert!(
            fixture
                .root()
                .join("vault/.lorekeeper/evidence")
                .read_dir()
                .unwrap()
                .next()
                .is_some(),
            "the review's evidence is archived"
        );

        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review-gap").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let report = fixture.run();
        assert!(fixture.done(&task), "{planned}: {report}");
        let review = std::fs::read_to_string(
            fixture
                .root()
                .join("vault/wiki/explorations/deployment-status-disagreement.md"),
        )
        .unwrap();
        let metadata = &lk_core::frontmatter::parse_page(&review)
            .unwrap()
            .frontmatter
            .fields["review"];
        assert_eq!(metadata["kind"], "evidence-gap");
        assert_eq!(
            metadata["judged_citation_digest"], task.cache_hash,
            "the gap records the citations it was judged against"
        );
        let concept =
            std::fs::read_to_string(fixture.root().join("vault").join(&task.target.vault_path))
                .unwrap();
        assert!(
            concept.contains("> [!gap] These defining claims await supporting evidence.\n> - The protocol is deployed in production.\n>\n> Evidence gap review: [Deployment status disagreement](../explorations/deployment-status-disagreement.md)"),
            "Rust renders the callout with the claims and an exact review reference: {concept}"
        );
        let review_path = fixture
            .root()
            .join("vault/wiki/explorations/deployment-status-disagreement.md");
        let resolved = review
            .replace("\"status\":\"open\"", "\"status\":\"resolved\"")
            .replace(
                "\"resolution\":null",
                "\"resolution\":\"The operator confirmed the deployment.\"",
            );
        assert_ne!(resolved, review);
        std::fs::write(&review_path, resolved).unwrap();
        let report = fixture.run();
        assert!(
            report["stages"].as_array().unwrap().iter().any(|stage| {
                stage["detail"].as_str().is_some_and(|detail| {
                    detail.contains("concepts whose open reviews changed since their synthesis")
                })
            }),
            "{report}"
        );
        let concept =
            std::fs::read_to_string(fixture.root().join("vault").join(&task.target.vault_path))
                .unwrap();
        assert!(
            !concept.contains("[!gap]")
                && concept
                    .contains("The source reports a proposal; its deployment remains unknown."),
            "a closed review's callout is resynthesized away: {concept}"
        );
        let report = fixture.run();
        assert!(
            !report["stages"].as_array().unwrap().iter().any(|stage| {
                stage["detail"].as_str().is_some_and(|detail| {
                    detail.contains("concepts whose open reviews changed since their synthesis")
                })
            }),
            "a rewritten synthesis owes nothing further: {report}"
        );

        let with_open_review = |mode: &str, status: &str| {
            let fixture = Fixture::new("codex");
            fixture.route_synthesis();
            std::fs::write(fixture.root().join("mode"), mode).unwrap();
            let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
            let explorations = fixture.root().join("vault/wiki/explorations");
            std::fs::create_dir_all(&explorations).unwrap();
            let cited = &task.input["citations"][0];
            std::fs::write(
                explorations.join("rollback-principle.md"),
                format!(
                    "---\ntype: exploration\ntitle: Rollback principle\nreview:\n  status: {status}\n  kind: conflict\n  subjects: [{}]\n  evidence:\n    - path: {}\n      revision: {}\n  resolution: {}\n---\n# Rollback principle\n\nAnother author's open question about this concept.\n",
                    task.target.vault_path,
                    cited["path"].as_str().unwrap(),
                    cited["revision"].as_str().unwrap(),
                    if status == "open" { "null" } else { "The operator settled it." }
                ),
            )
            .unwrap();
            (fixture, task, explorations)
        };
        let reviews = |explorations: &Path| explorations.read_dir().unwrap().count();
        // A same-kind proposal that leaves an open review of its kind undeclared is refused,
        // and the synthesis its reply carries is published instead of holding the task.
        let (fixture, task, explorations) = with_open_review("needs-review-always", "open");
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{report}");
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 0,
            "{report}"
        );
        assert_eq!(reviews(&explorations), 1, "{report}");
        assert!(
            fixture.done(&task),
            "a refused proposal never holds the synthesis: {report}"
        );
        // Declaring how the question differs admits a distinct same-kind review; the
        // resynthesis that review causes is the loop, so its next proposal is refused while
        // the synthesis publishes.
        let (fixture, task, explorations) = with_open_review("needs-review-distinct", "open");
        let report = fixture.run();
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 1,
            "{report}"
        );
        assert_eq!(reviews(&explorations), 2, "{report}");
        let published =
            std::fs::read_to_string(explorations.join("deployment-rollback-question.md")).unwrap();
        let metadata = &lk_core::frontmatter::parse_page(&published)
            .unwrap()
            .frontmatter
            .fields["review"];
        assert_eq!(metadata["judged_citation_digest"], task.cache_hash);
        assert!(
            metadata["judged_input_digest"].is_string(),
            "a synthesis-proposed review records the other reviews it was judged against"
        );
        assert!(fixture.done(&task), "{report}");
        let calls = fixture.calls();
        fixture.run();
        assert_eq!(fixture.calls(), calls, "the paraphrase loop ends");
        assert_eq!(reviews(&explorations), 2);
        // A review recorded before the other reviews were part of its judgment cannot show the
        // loop, so a distinct proposal beside it publishes.
        let (fixture, task, explorations) = with_open_review("needs-review-distinct", "open");
        let legacy = explorations.join("rollback-principle.md");
        let raw = std::fs::read_to_string(&legacy).unwrap();
        let recorded = raw.replace(
            "  kind: conflict\n",
            &format!(
                "  kind: conflict\n  judged_citation_digest: \"{}\"\n",
                task.cache_hash
            ),
        );
        assert_ne!(recorded, raw);
        std::fs::write(&legacy, recorded).unwrap();
        let report = fixture.run();
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 1,
            "{report}"
        );
        assert_eq!(reviews(&explorations), 2, "{report}");
        assert!(fixture.done(&task), "{report}");
        // The causal loop alone: a synthesis that keeps proposing publishes one review, and
        // the resynthesis that review causes publishes the synthesis instead of another.
        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review-always").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let report = fixture.run();
        let explorations = fixture.root().join("vault/wiki/explorations");
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 1,
            "{report}"
        );
        assert_eq!(reviews(&explorations), 1, "{report}");
        assert!(
            fixture.done(&task),
            "the loop is refused and the synthesis published: {report}"
        );
        fixture.run();
        assert_eq!(reviews(&explorations), 1, "no paraphrased review follows");
        for (mode, status, reason) in [
            (
                "needs-review-gap-always",
                "open",
                "an open review of another kind does not refuse an evidence gap",
            ),
            (
                "needs-review-always",
                "resolved",
                "a resolved review no longer refuses a new one",
            ),
        ] {
            let (fixture, task, explorations) = with_open_review(mode, status);
            let report = fixture.run();
            assert_eq!(
                report["retained_progress"]["synthesis_reviews"], 1,
                "{reason}: {report}"
            );
            assert_eq!(reviews(&explorations), 2, "{reason}: {report}");
            assert!(fixture.done(&task), "{reason}: {report}");
            fixture.run();
            assert_eq!(reviews(&explorations), 2, "{reason}");
        }

        // A resynthesis owed only to the review a synthesis proposed may propose no review of
        // any kind: alternating kinds does not reopen the loop, in this run or a later one.
        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review-alternating").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let explorations = fixture.root().join("vault/wiki/explorations");
        let report = fixture.run();
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 1,
            "{report}"
        );
        assert!(fixture.done(&task), "{planned}: {report}");
        fixture.run();
        assert_eq!(
            reviews(&explorations),
            1,
            "no review of the other kind follows"
        );
        // An operator's edit to the published review is an input automation did not cause: the
        // resynthesis it brings may propose again.
        let published = explorations.join("deployment-status-disagreement.md");
        let raw = std::fs::read_to_string(&published).unwrap();
        assert!(raw.contains("publication_digest"), "{raw}");
        std::fs::write(
            &published,
            format!("{raw}\nThe operator narrowed this to the staging rollout.\n"),
        )
        .unwrap();
        let report = fixture.run();
        assert_eq!(reviews(&explorations), 2, "{report}");
        // After a target published its review in this run, a refused proposal still publishes
        // its synthesis rather than waiting for a later run.
        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review-then-linked-gap").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let report = fixture.run();
        assert_eq!(
            report["retained_progress"]["synthesis_reviews"], 1,
            "{report}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root().join("review-proposals")).unwrap(),
            "2",
            "{report}"
        );
        assert!(fixture.done(&task), "{planned}: {report}");
        assert_eq!(
            reviews(&fixture.root().join("vault/wiki/explorations")),
            1,
            "{report}"
        );

        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        std::fs::write(fixture.root().join("mode"), "needs-review-concept-link").unwrap();
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{report}");
        assert!(
            fixture.done(&task),
            "a refused review publishes its synthesis: {planned}: {report}"
        );
        assert!(!fixture.root().join("vault/wiki/explorations").exists());
        let refusal = report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stage| stage["name"] == "synthesis review refused")
            .unwrap_or_else(|| panic!("the run reports the refusal: {report}"));
        let detail = refusal["detail"].as_str().unwrap();
        assert!(
            detail.starts_with(task.target.vault_path.as_str())
                && detail.contains("would make the review that concept's citation"),
            "{detail}"
        );
        let concept =
            std::fs::read_to_string(fixture.root().join("vault").join(&task.target.vault_path))
                .unwrap();
        assert!(
            !concept.contains("would become"),
            "the refusal stays out of pages: {concept}"
        );
    }
}

#[test]
fn native_owner_references_publish_selected_root_and_frontier_results() {
    let engine = "codex";
    for mode in ["selected", "root", "frontier"] {
        let fixture = Fixture::new(engine);
        let owner = fixture.root().join("vault/wiki/concepts/protocol.md");
        std::fs::write(&owner, "---\ntype: concept\ntitle: Protocol\nsource_count: 0\n---\n# Protocol\n\n## Synthesis\nAn explicit protocol proposal.\n\n## Sources\n\n## Related\n").unwrap();
        std::fs::write(fixture.root().join("mode"), "reuse").unwrap();
        let (task, plan) = if mode == "frontier" {
            let (task, plan, _) = fixture.paid_frontier(lk_queue::TaskKind::ExtractConcepts);
            (task, Some(plan))
        } else {
            fixture.add(
                "source",
                lk_queue::TaskKind::ExtractConcepts,
                mode == "root",
            )
        };
        let report = fixture.run();
        assert!(fixture.done(&task), "{engine}/{mode}: {report}");
        assert_eq!(report["halted"], false, "{report}");
        let raw =
            std::fs::read_to_string(fixture.root().join("vault").join(&task.target.vault_path))
                .unwrap();
        assert!(raw.contains("../concepts/protocol.md"), "{raw}");
        if let Some(plan) = plan {
            let value: Value = serde_json::from_slice(
                &std::fs::read(
                    fixture
                        .root()
                        .join("vault/.lorekeeper/work")
                        .join(plan["work_id"].as_str().unwrap())
                        .join("final.json"),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(
                value["concepts"][0]["admission"]["owner"]["path"],
                "wiki/concepts/protocol.md"
            );
            assert_eq!(
                value["concepts"][0]["admission"]["owner"]["revision"]
                    .as_str()
                    .unwrap()
                    .len(),
                64
            );
            assert!(value["concepts"][0]["admission"].get("owner_ref").is_none());
        }
    }
}

#[test]
fn native_owner_rejections_hold_only_their_input_and_require_guarded_retry() {
    for mode in ["selected", "root", "frontier"] {
        let fixture = Fixture::new("codex");
        let (peer, _) = fixture.add_with_text(
            "ready",
            lk_queue::TaskKind::ExtractConcepts,
            false,
            "Independent notes about ocean currents.",
        );
        let peer_path = fixture.root().join("vault").join(&peer.target.vault_path);
        let peer_raw = std::fs::read_to_string(&peer_path)
            .unwrap()
            .replace("protocol", "weather");
        std::fs::write(peer_path, peer_raw).unwrap();
        let (task, plan) = if mode == "frontier" {
            let (task, plan, _) = fixture.paid_frontier(lk_queue::TaskKind::ExtractConcepts);
            (task, Some(plan))
        } else {
            fixture.add(
                "blocked",
                lk_queue::TaskKind::ExtractConcepts,
                mode == "root",
            )
        };
        std::fs::write(fixture.root().join("mode"), "unknown-owner").unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{mode}: {report}");
        assert!(!fixture.done(&task));
        assert!(fixture.done(&peer), "{report}");
        assert_eq!(
            report["retained_progress"]["action_receipts"], 0,
            "{report}"
        );
        let store = fixture
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections");
        let path = std::fs::read_dir(store)
            .unwrap_or_else(|error| panic!("{mode}: {error}; {report}"))
            .next()
            .unwrap()
            .unwrap()
            .path();
        let raw = std::fs::read(&path).unwrap();
        let receipt: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(receipt["task_id"], task.task_id);
        assert_eq!(
            receipt["cause"]["rejection"]["reason"],
            "unknown-owner-reference"
        );
        let calls = fixture.calls();
        let source = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
        let sent = source
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let digest = |request: &Value| {
            lk_core::concept::file_revision(&serde_json::to_string(request).unwrap())
        };
        if plan.is_some() {
            assert!(
                sent.iter()
                    .any(|request| digest(request) == receipt["request_revision"]),
                "a Work finalizer's request is its task's own"
            );
        } else {
            let revision = receipt["request_revision"].as_str().unwrap();
            assert!(
                lk_core::rss_original::is_valid_digest(revision),
                "{receipt}"
            );
            assert!(
                sent.iter()
                    .filter(|request| request["tasks"]
                        .as_array()
                        .is_some_and(|tasks| tasks.len() > 1))
                    .all(|request| digest(request) != revision),
                "a selected task is held by its own request, not its batch's: {receipt}"
            );
        }
        let paid = plan.as_ref().map(|plan| {
            let directory = fixture
                .root()
                .join("vault/.lorekeeper/work")
                .join(plan["work_id"].as_str().unwrap());
            walkdir::WalkDir::new(directory)
                .into_iter()
                .map(Result::unwrap)
                .filter(|entry| {
                    entry.file_type().is_file()
                        && entry
                            .path()
                            .extension()
                            .is_some_and(|extension| extension == "json")
                })
                .map(|entry| {
                    (
                        entry.path().to_path_buf(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        });
        std::fs::write(fixture.root().join("mode"), "complete").unwrap();
        let held = fixture.run();
        assert_eq!(held["semantic_calls"], 0, "{mode}: {held}");
        assert_eq!(held["halted"], false, "{held}");
        assert_eq!(fixture.calls(), calls);
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        let wrong = fixture
            .command()
            .args([
                "work",
                "retry-generation",
                "--task-id",
                &task.task_id,
                "--input-revision",
                &"f".repeat(64),
            ])
            .output()
            .unwrap();
        assert!(!wrong.status.success());
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        for dry_run in [true, false] {
            let mut command = fixture.command();
            command.args([
                "work",
                "retry-generation",
                "--task-id",
                &task.task_id,
                "--input-revision",
                receipt["input_revision"].as_str().unwrap(),
            ]);
            if dry_run {
                command.arg("--dry-run");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if dry_run {
                assert_eq!(std::fs::read(&path).unwrap(), raw);
            }
            assert_eq!(fixture.calls(), calls);
            if let Some(paid) = &paid {
                for (path, raw) in paid {
                    assert_eq!(std::fs::read(path).unwrap(), *raw);
                }
            }
        }
        assert!(!path.exists());
        let recovered = fixture.run();
        assert!(fixture.done(&task), "{mode}: {recovered}");
        assert_eq!(fixture.calls(), calls + 1, "{recovered}");
    }
}

#[test]
fn tool_enabled_host_exits_hold_only_their_exact_input_until_guarded_retry() {
    for mode in ["selected", "root", "frontier", "section"] {
        let fixture = Fixture::new("codex");
        let task = match mode {
            "frontier" => fixture.paid_frontier(lk_queue::TaskKind::ExtractConcepts).0,
            "section" => fixture.planned_section(),
            _ => {
                fixture
                    .add(
                        "blocked",
                        lk_queue::TaskKind::ExtractConcepts,
                        mode == "root",
                    )
                    .0
            }
        };
        std::fs::write(fixture.root().join("mode"), "host-exit").unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{mode}: {report}");
        assert!(!fixture.done(&task));
        let store = fixture
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections");
        let path = std::fs::read_dir(store)
            .unwrap_or_else(|error| panic!("{mode}: {error}; {report}"))
            .next()
            .unwrap()
            .unwrap()
            .path();
        let raw = std::fs::read(&path).unwrap();
        let receipt: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(receipt["schema"], "native-generation-rejection-v2");
        assert_eq!(receipt["task_id"], task.task_id);
        assert_eq!(receipt["cause"]["failure"]["kind"], "exited", "{receipt}");
        assert_eq!(receipt["cause"]["failure"]["code"], 7);
        let calls = fixture.calls();
        let probed = fixture.run();
        assert_eq!(
            probed["semantic_calls"], 1,
            "a run without admissible work probes the hold once: {mode}: {probed}"
        );
        assert_eq!(probed["halted"], false, "{probed}");
        let renewed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_ne!(
            renewed["cause"]["failure"]["host"]["at"],
            receipt["cause"]["failure"]["host"]["at"]
        );
        assert!(renewed["cause"].get("exhausted").is_none(), "{renewed}");
        let calls = calls + 1;
        std::fs::write(fixture.root().join("mode"), "complete").unwrap();
        let retried = fixture
            .command()
            .args([
                "work",
                "retry-generation",
                "--task-id",
                &task.task_id,
                "--input-revision",
                receipt["input_revision"].as_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            retried.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&retried.stderr)
        );
        assert!(!path.exists());
        let recovered = fixture.run();
        assert!(fixture.done(&task), "{mode}: {recovered}");
        assert_eq!(fixture.calls(), calls + 1, "{recovered}");
    }
}

#[test]
fn scheduled_controller_recovers_a_cooperating_writers_journal_before_preparing_its_request() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap().replace(
        "execution:\n",
        "execution:\n  automation: {process_schedule: '0 * * * *', max_calls_per_day: 8, max_run_seconds: 60}\n",
    );
    std::fs::write(&fixture.config, config).unwrap();
    let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, false);
    let vault = fixture.root().join("vault");
    let before = std::fs::read_to_string(vault.join(&task.target.vault_path)).unwrap();
    let after = before.replace(
        "\n\n## Sources",
        "\nRecovered cooperating edit.\n\n## Sources",
    );
    let mut plan = lk_vault::MutationPlan::default();
    plan.edit(&task.target.vault_path, before, after);
    let journal = vault.join(".lorekeeper/mutation/pending.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(
        &journal,
        serde_json::to_vec(&json!({"version":1,"plan":plan})).unwrap(),
    )
    .unwrap();
    let output = fixture
        .command()
        .args(["run", "process", "--scheduled", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(report["runs"][0]["halted"], false, "{report}");
    let usage: Value = serde_json::from_slice(
        &std::fs::read(vault.join(".lorekeeper/automation-usage.json")).unwrap(),
    )
    .unwrap();
    assert!(usage["paused"].as_object().unwrap().is_empty(), "{usage}");
    assert!(!journal.exists());
    assert!(
        std::fs::read_to_string(vault.join(&task.target.vault_path))
            .unwrap()
            .contains("Recovered cooperating edit.")
    );
    let calls = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
    assert!(
        calls.contains("Recovered cooperating edit."),
        "the prepared request reads the recovered page: {calls}"
    );
    assert!(fixture.done(&task), "{report}");
}

#[test]
fn another_profile_of_the_same_engine_never_releases_a_held_request() {
    let fixture = Fixture::new("codex");
    fixture.route_synthesis();
    let (extraction, _) = fixture.add("extract", lk_queue::TaskKind::ExtractConcepts, false);
    let (failing, _) = fixture.add("failing", lk_queue::TaskKind::SynthesizeConcept, false);
    std::fs::write(fixture.root().join("mode"), "host-exit-synthesizer").unwrap();
    let receipt = || -> Value {
        let store = fixture
            .root()
            .join("vault/.lorekeeper/queue/generation-rejections");
        let path = std::fs::read_dir(store)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let report = fixture.run();
    assert!(fixture.done(&extraction), "{report}");
    assert!(!fixture.done(&failing), "{report}");
    assert_eq!(
        receipt()["cause"]["failure"]["host"]["profile"],
        "synthesizer"
    );
    assert!(
        receipt()["cause"].get("exhausted").is_none(),
        "the primary profile's answer does not release the synthesizer's hold: {report}"
    );
    let probed = fixture.run();
    assert_eq!(probed["semantic_calls"], 1, "{probed}");
    assert!(receipt()["cause"].get("exhausted").is_none(), "{probed}");
    assert_eq!(
        receipt()["cause"]["failure"]["host"]["probe_failures"],
        1,
        "{probed}"
    );
    std::fs::write(fixture.root().join("mode"), "complete").unwrap();
    let spaced = fixture.run();
    assert_eq!(
        spaced["semantic_calls"], 0,
        "a failed probe spaces the next one: {spaced}"
    );
    assert!(
        spaced.to_string().contains("probed again no earlier than"),
        "{spaced}"
    );
    fixture.age_generation_holds(jiff::SignedDuration::from_mins(6));
    let recovered = fixture.run();
    assert!(fixture.done(&failing), "{recovered}");
}

#[test]
fn generation_batches_split_only_when_resolved_profiles_differ() {
    for routed in [false, true] {
        let fixture = Fixture::new("codex");
        if routed {
            fixture.route_synthesis();
        }
        let (extraction, _) = fixture.add("extract", lk_queue::TaskKind::ExtractConcepts, false);
        let (synthesis, _) =
            fixture.add("synthesize", lk_queue::TaskKind::SynthesizeConcept, false);
        let report = fixture.run();
        assert!(fixture.done(&synthesis), "{report}");
        assert!(fixture.done(&extraction), "{report}");
        if !routed {
            assert!(
                report["queue_application"]["superseded"].as_u64().unwrap() > 0,
                "shared read scope must be revalidated after synthesis publication: {report}"
            );
        }
        // A shared batch drafts the superseded extraction again; routed profiles split it.
        assert_eq!(fixture.calls(), 2, "{report}");
        assert_eq!(report["semantic_calls"], 2);
        if !routed {
            let raw = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
            let request: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
            assert_eq!(request["tasks"].as_array().unwrap().len(), 2);
        }
    }
}

#[test]
fn native_invalid_bodies_hold_selected_root_and_frontier_work() {
    let engine = "codex";
    for topology in ["selected", "root", "frontier"] {
        let fixture = Fixture::new(engine);
        let (task, plan) = if topology == "frontier" {
            let (task, plan) = fixture.add_with_text(
                "frontier",
                lk_queue::TaskKind::SynthesizeConcept,
                true,
                &"A retained protocol observation. ".repeat(3000),
            );
            let plan = plan.unwrap();
            assert!(fixture.record_ready_inspections(&plan) >= 2);
            (task, Some(plan))
        } else {
            fixture.add(
                "a-blocked",
                lk_queue::TaskKind::SynthesizeConcept,
                topology == "root",
            )
        };
        let original_files = plan
            .as_ref()
            .map(|plan| {
                let directory = fixture
                    .root()
                    .join("vault/.lorekeeper/work")
                    .join(plan["work_id"].as_str().unwrap());
                walkdir::WalkDir::new(directory)
                    .into_iter()
                    .map(Result::unwrap)
                    .filter(|entry| entry.file_type().is_file())
                    .map(|entry| {
                        (
                            entry.path().to_owned(),
                            std::fs::read(entry.path()).unwrap(),
                        )
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let (independent, _) = fixture.add("z-ready", lk_queue::TaskKind::SynthesizeConcept, false);
        std::fs::write(fixture.root().join("mode"), "invalid-body").unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{engine}/{topology}: {report}");
        if topology == "frontier" {
            assert!(fixture.root().join("last-frontier.json").is_file());
        }
        assert!(!fixture.done(&task), "{report}");
        assert!(fixture.done(&independent), "{report}");
        for (path, raw) in &original_files {
            assert_eq!(&std::fs::read(path).unwrap(), raw);
        }
        let directory = if let Some(plan) = &plan {
            let directory = fixture
                .root()
                .join("vault/.lorekeeper/work")
                .join(plan["work_id"].as_str().unwrap());
            for name in [
                "final.json",
                "seal.json",
                "frontier-seal.json",
                "publication.json",
            ] {
                assert!(!directory.join(name).exists(), "{engine}/{topology}/{name}");
            }
            assert!(directory.join("finalization-action.json").is_file());
            directory
        } else {
            fixture
                .root()
                .join("vault/.lorekeeper/queue/result-actions")
        };
        let snapshot = || {
            walkdir::WalkDir::new(&directory)
                .into_iter()
                .map(Result::unwrap)
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| {
                    (
                        entry.path().to_owned(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = snapshot();
        assert!(!before.is_empty());
        let calls = fixture.calls();
        let again = fixture.run();
        assert_eq!(again["halted"], false, "{engine}/{topology}: {again}");
        assert_eq!(fixture.calls(), calls, "{again}");
        assert_eq!(snapshot(), before);
        assert!(!fixture.done(&task));
        let results = fixture.root().join("vault/.lorekeeper/queue/results");
        assert!(
            !results.exists()
                || std::fs::read_dir(results).unwrap().all(|entry| entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_none_or(|ext| ext != "json"))
        );
    }
}

#[test]
fn native_recovers_stale_scoped_sections_without_repeating_paid_inspections() {
    let engine = "codex";
    for bounded in [false, true] {
        let fixture = Fixture::new(engine);
        let root = fixture.root().join("vault");
        let task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
                "summary", lk_queue::TaskKind::Summarize,
                serde_json::from_value::<lk_queue::SummarizeRequest>(json!({
                    "text":"An explicit protocol proposal; deployment is unknown.", "max_sentences":3, "locale":"en", "source_type":"manual",
                    "target":{"vault_path":"wiki/documents/summary.md","kind":"document-summary","anchor":"## Summary"}
                })).unwrap());
        let target = root.join(&task.target.vault_path);
        std::fs::write(&target, format!("---\ntype: document\ntitle: Source\nllm_inputs:\n  summary: {}\n---\n# Source\n\n## Summary\n\n## Content\nA protocol proposal.\n", task.cache_hash)).unwrap();
        std::fs::create_dir_all(root.join(".lorekeeper/queue")).unwrap();
        lk_queue::write_tasks_atomic(
            &root.join(".lorekeeper/queue/tasks.jsonl"),
            std::slice::from_ref(&task),
        )
        .unwrap();
        let context = fixture.json(&["work", "context", "--task-id", &task.task_id]);
        let result = json!({"task_id":task.task_id, "cache_hash":task.cache_hash,
                "target_revision":lk_core::concept::file_revision(&std::fs::read_to_string(&target).unwrap()),
                "context_revision":context["context_revision"], "body":"The source proposes a protocol."});
        let plan = bounded.then(|| fixture.json(&["work", "plan", "--task-id", &task.task_id]));
        let staged = if let Some(plan) = &plan {
            assert_eq!(fixture.record_ready_inspections(plan), 1);
            let file = fixture.root().join("prior.json");
            std::fs::write(&file, serde_json::to_vec(&result).unwrap()).unwrap();
            let finished = fixture.json(&[
                "work",
                "finish",
                plan["work_id"].as_str().unwrap(),
                "--file",
                file.to_str().unwrap(),
            ]);
            root.join(finished["staged_result"].as_str().unwrap())
        } else {
            let path = root.join(".lorekeeper/queue/results/prior.section.json");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, serde_json::to_vec(&result).unwrap()).unwrap();
            path
        };
        let paid = plan.as_ref().map(|plan| {
            let directory = root
                .join(".lorekeeper/work")
                .join(plan["work_id"].as_str().unwrap());
            walkdir::WalkDir::new(directory)
                .into_iter()
                .map(Result::unwrap)
                .filter(|entry| {
                    entry.file_type().is_file()
                        && (entry.path().parent().unwrap().file_name().unwrap() == "nodes"
                            || entry.file_name() == "plan.json")
                })
                .map(|entry| {
                    (
                        entry.path().to_owned(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        });
        let prior = std::fs::read_to_string(&staged).unwrap();
        let config = std::fs::read(&fixture.config).unwrap();
        std::fs::create_dir_all(root.join("wiki/explorations")).unwrap();
        let evidence = lk_core::concept::source_revision(
            &lk_vault::parse_page(&std::fs::read_to_string(&target).unwrap()).unwrap(),
        );
        let metadata = json!({"status":"open","subjects":[task.target.vault_path],"evidence":[{"path":task.target.vault_path,"revision":evidence}]});
        std::fs::write(root.join("wiki/explorations/review.md"), format!("---\ntype: exploration\ntitle: Review\nreview: {metadata}\n---\n# Review\nNew scoped issue.\n")).unwrap();
        let current = fixture.json(&["work", "context", "--task-id", &task.task_id]);
        assert_ne!(current["context_revision"], context["context_revision"]);
        assert_eq!(
            current["source_context_revision"],
            context["source_context_revision"]
        );
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{engine}/{bounded}: {report}");
        assert_eq!(report["recovered_section_proposals"], 1, "{report}");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert!(fixture.done(&task), "{report}");
        assert!(!staged.exists());
        let receipt = std::fs::read_dir(root.join(".lorekeeper/queue/recovery"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let archived: Value = serde_json::from_slice(&std::fs::read(receipt).unwrap()).unwrap();
        assert_eq!(archived["proposal_raw"], prior);
        assert_eq!(
            archived["completions"].as_object().unwrap().len(),
            if bounded { 2 } else { 0 }
        );
        if let Some(paid) = paid {
            assert!(!paid.is_empty());
            for (path, raw) in paid {
                assert_eq!(std::fs::read(path).unwrap(), raw);
            }
        }
        let calls = fixture.calls();
        assert_eq!(fixture.run()["semantic_calls"], 0);
        assert_eq!(fixture.calls(), calls);
        assert_eq!(std::fs::read(&fixture.config).unwrap(), config);
    }
}

#[test]
fn a_synthesis_its_target_cannot_take_is_never_sealed_and_its_reading_serves_the_next_draft() {
    let fixture = Fixture::new("codex");
    let (task, plan) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, true);
    let plan = plan.unwrap();
    let id = plan["work_id"].as_str().unwrap();
    assert_eq!(fixture.record_ready_inspections(&plan), 1);
    let context = fixture.json(&["work", "context", "--task-id", &task.task_id]);
    let directory = fixture.root().join("vault/.lorekeeper/work").join(id);
    let file = fixture.root().join("result.json");
    for (synthesis, related, refusal) in [
        (
            "## Unexpected sibling\nInvalid body.",
            json!(""),
            "must not introduce a sibling or parent heading",
        ),
        (
            "The source reports a proposal.",
            Value::Null,
            "related section must match the task's anchors",
        ),
    ] {
        let result = json!({"task_id":task.task_id,"cache_hash":task.cache_hash,
            "target_revision":context["subject"]["target_revision"],
            "context_revision":context["context_revision"],"synthesis":synthesis,"related":related});
        std::fs::write(&file, serde_json::to_vec(&result).unwrap()).unwrap();
        let refused = fixture
            .command()
            .args(["work", "finish", id, "--file", file.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(!refused.status.success());
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(error.contains(refusal), "{error}");
        assert!(!directory.join("final.json").exists());
    }
    let report = fixture.run();
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert!(fixture.done(&task), "{report}");
}

#[test]
fn native_empty_extraction_keeps_questions_and_distinct_read_coverage() {
    let engine = "codex";
    for frontier in [false, true] {
        let fixture = Fixture::new(engine);
        std::fs::write(fixture.root().join("expect-uncited-owner"), "expected").unwrap();
        std::fs::write(
                fixture.root().join("vault/wiki/concepts/existing-owner.md"),
                "---\ntype: concept\ntitle: Existing Owner\nsource_count: 0\n---\n# Existing Owner\n\n## Synthesis\nThis protocol describes a separate identity.\n\n## Sources\n\n## Related\n",
            ).unwrap();
        let text = "The protocol records categories; deployment is unknown. ";
        let (task, plan) = fixture.add_with_text(
            "frontier",
            lk_queue::TaskKind::ExtractConcepts,
            true,
            &text.repeat(if frontier { 3000 } else { 1 }),
        );
        let plan = plan.unwrap();
        let count = fixture.record_inspections(&plan, true);
        assert_eq!(count > 1, frontier);
        let directory = fixture
            .root()
            .join("vault/.lorekeeper/work")
            .join(plan["work_id"].as_str().unwrap());
        let paid = walkdir::WalkDir::new(&directory)
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                (
                    entry.path().to_owned(),
                    std::fs::read(entry.path()).unwrap(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        std::fs::write(fixture.root().join("mode"), "publication-scope").unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{engine}/{frontier}: {report}");
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert!(fixture.done(&task), "{report}");
        for (path, raw) in &paid {
            assert_eq!(&std::fs::read(path).unwrap(), raw);
        }
        let calls = fixture.calls();
        assert_eq!(fixture.run()["semantic_calls"], 0);
        assert_eq!(fixture.calls(), calls);
        for (path, raw) in &paid {
            assert_eq!(&std::fs::read(path).unwrap(), raw);
        }
    }
}

#[test]
fn native_actions_defer_unchanged_work_without_calls_and_keep_independent_publication() {
    for planned in [false, true] {
        let fixture = Fixture::new("codex");
        let (blocked, _) = fixture.add("blocked", lk_queue::TaskKind::ExtractConcepts, planned);
        let (ready, _) = fixture.add("ready", lk_queue::TaskKind::ExtractConcepts, planned);
        std::fs::write(fixture.root().join("mode"), "action").unwrap();
        let report = fixture.run();
        assert!(!fixture.done(&blocked), "{report}");
        assert!(fixture.done(&ready), "{report}");
        let count = fixture.calls();
        let report = fixture.run();
        assert_eq!(fixture.calls(), count, "{report}");
        assert!(!fixture.done(&blocked));
    }
}

#[test]
fn extraction_discovery_recovery_replans_selected_and_root() {
    let engine = "codex";
    for planned in [false, true] {
        let fixture = Fixture::new(engine);
        let (task, plan) = fixture.add("recover", lk_queue::TaskKind::ExtractConcepts, planned);
        std::fs::write(fixture.root().join("mode"), "discovery-once").unwrap();
        let report = fixture.run();
        assert!(fixture.done(&task), "{engine}/{planned}: {report}");
        assert!(!report["halted"].as_bool().unwrap(), "{report}");
        assert!(
            report["stages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "extraction discovery recovery"),
            "{report}"
        );
        let outcomes = report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["outcome"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes.first(),
            Some(&"recorded"),
            "a recorded discovery is retained progress, not a rejection: {report}"
        );
        assert!(!outcomes.contains(&"rejected"), "{report}");
        let elapsed = report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stage| stage["elapsed_job_ms"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert!(elapsed.is_sorted(), "{report}");
        let calls = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
        let requests: Vec<Value> = calls
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert!(
            requests
                .iter()
                .any(|r| r.to_string().contains("fresh terminology")),
            "{calls}"
        );
        if let Some(plan) = plan {
            let directory = fixture
                .root()
                .join("vault/.lorekeeper/work")
                .join(plan["work_id"].as_str().unwrap());
            assert!(directory.join("plan.json").exists());
            assert!(
                !directory.join("seal.json").exists(),
                "recovery must not seal old-scope work"
            );
        }
    }
}

#[test]
fn unchanged_discovery_and_cycles_defer_without_repeating_calls_and_keep_independent_progress() {
    let engine = "codex";
    for mode in ["discovery-same", "discovery-cycle"] {
        let fixture = Fixture::new(engine);
        let (task, _) = fixture.add("recover", lk_queue::TaskKind::ExtractConcepts, false);
        let (ready, _) = fixture.add("ready", lk_queue::TaskKind::ExtractConcepts, false);
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        assert!(!fixture.done(&task), "{engine}/{mode}: {report}");
        assert!(fixture.done(&ready), "{report}");
        assert!(!report["halted"].as_bool().unwrap(), "{report}");
        let raw = std::fs::read(fixture.recovery(&task)).unwrap();
        let receipt: Value = serde_json::from_slice(&raw).unwrap();
        assert!(!receipt["receipts"].as_array().unwrap().is_empty());
        let requests = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
        let actual: Vec<_> = requests
            .lines()
            .map(|line| {
                let request: Value = serde_json::from_str(line).unwrap();
                lk_core::concept::file_revision(&serde_json::to_string(&request).unwrap())
            })
            .collect();
        for receipt in receipt["receipts"].as_array().unwrap() {
            assert!(
                actual
                    .iter()
                    .any(|digest| receipt["request_revision"] == *digest),
                "receipt must bind an actually delivered request"
            );
        }
        let calls = fixture.calls();
        let report = fixture.run();
        assert_eq!(fixture.calls(), calls, "{engine}/{mode}: {report}");
        assert_eq!(std::fs::read(fixture.recovery(&task)).unwrap(), raw);
    }
}

#[test]
fn discovery_recovery_refuses_invalid_queries_non_extraction_and_changed_inputs() {
    let engine = "codex";
    let extraction = lk_queue::TaskKind::ExtractConcepts;
    for (mode, kind, planned) in [
        ("discovery-empty", extraction, false),
        ("discovery-identity", extraction, false),
        ("discovery-target-drift", extraction, false),
        ("discovery-recipe-drift", extraction, false),
        ("discovery-recipe-drift", extraction, true),
        (
            "discovery-same",
            lk_queue::TaskKind::SynthesizeConcept,
            false,
        ),
    ] {
        let fixture = Fixture::new(engine);
        let (task, _) = fixture.add("recover", kind, planned);
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        // Each reply is attributed to its task: an invalid recovery is that task's
        // rejection and a drifted target or recipe its replan; none stops the run.
        assert_eq!(report["halted"], false, "{engine}/{mode}: {report}");
        assert!(!fixture.done(&task));
        // The replanned request reads the other writer's recipe, so its own recovery is recorded.
        assert_eq!(
            fixture.recovery(&task).exists(),
            mode == "discovery-recipe-drift",
            "{engine}/{mode}: {report}"
        );
    }
}

#[test]
fn an_extraction_whose_recipe_another_writer_replaced_is_not_published_before_it_is_read() {
    for planned in [false, true] {
        let fixture = Fixture::new("codex");
        let (task, _) = fixture.add("recover", lk_queue::TaskKind::ExtractConcepts, planned);
        std::fs::write(fixture.root().join("mode"), "recipe-drift").unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{planned}: {report}");
        assert!(fixture.done(&task), "{planned}: {report}");
        let outcomes = report["work_steps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|step| step["role"] == "finalizer")
            .map(|step| step["outcome"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes,
            ["inputs-changed", "staged"],
            "{planned}: {report}"
        );
        let calls = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
        assert!(
            calls.lines().last().unwrap().contains("another writer"),
            "{planned}: the published extraction answered the replaced recipe"
        );
    }
}

#[test]
fn a_corrupt_discovery_history_holds_its_task_and_is_never_overwritten() {
    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("recover", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.recovery(&task), "{corrupt").unwrap();
    let report = fixture.run();
    assert!(!report["halted"].as_bool().unwrap(), "{report}");
    assert!(report.to_string().contains("hold record"), "{report}");
    assert_eq!(fixture.calls(), 0);
    assert_eq!(
        std::fs::read_to_string(fixture.recovery(&task)).unwrap(),
        "{corrupt"
    );
}

#[test]
fn discovery_recovery_does_not_hide_a_corrupt_active_generation_action() {
    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("recover", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.root().join("mode"), "discovery-same").unwrap();
    fixture.run();
    let calls = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
    let request: Value = serde_json::from_str(calls.lines().last().unwrap()).unwrap();
    let key = blake3::hash(&serde_json::to_vec(&(&task.task_id, &task.cache_hash)).unwrap());
    let directory = fixture
        .root()
        .join("vault/.lorekeeper/queue/result-actions");
    std::fs::create_dir_all(&directory).unwrap();
    let wrong_context = "f".repeat(64);
    assert_ne!(request["tasks"][0]["context_revision"], wrong_context);
    let action = json!({"schema":"native-result-action-v1","task_id":task.task_id,"cache_hash":task.cache_hash,
        "context_revision":wrong_context,"request_revision":lk_core::concept::file_revision(&serde_json::to_string(&request).unwrap()),
        "reason":"A stored action with an inconsistent scope."});
    let path = directory.join(format!("{key}.json"));
    std::fs::write(&path, serde_json::to_vec(&action).unwrap()).unwrap();
    let count = fixture.calls();
    let report = fixture.run();
    assert!(!report["halted"].as_bool().unwrap(), "{report}");
    assert!(report.to_string().contains("hold record"), "{report}");
    assert_eq!(fixture.calls(), count);
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap(),
        action
    );
    assert!(!fixture.done(&task));
}

#[test]
fn frontier_discovery_keeps_paid_nodes_unsealed_and_same_request_spends_no_more_calls() {
    let engine = "codex";
    let fixture = Fixture::new(engine);
    let (task, plan, _) = fixture.paid_frontier(lk_queue::TaskKind::ExtractConcepts);
    let directory = fixture
        .root()
        .join("vault/.lorekeeper/work")
        .join(plan["work_id"].as_str().unwrap());
    let saved: Vec<_> = std::fs::read_dir(directory.join("nodes"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let raw = std::fs::read(&path).unwrap();
            (path, raw)
        })
        .collect();
    std::fs::write(fixture.root().join("mode"), "discovery-same").unwrap();
    let report = fixture.run();
    assert!(!report["halted"].as_bool().unwrap(), "{engine}: {report}");
    assert!(!fixture.done(&task));
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(fixture.recovery(&task)).unwrap()).unwrap();
    assert_eq!(receipt["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(receipt["receipts"][0]["disposition"], "unchanged");
    assert!(!directory.join("final.json").exists());
    assert!(!directory.join("seal.json").exists());
    assert!(!directory.join("frontier-seal.json").exists());
    for (path, raw) in saved {
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }
    let calls = fixture.calls();
    let report = fixture.run();
    assert_eq!(fixture.calls(), calls, "{report}");
    assert!(!fixture.done(&task));
}

#[test]
fn changed_target_reconsiders_discovery_without_retagging_old_receipts() {
    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("recover", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.root().join("mode"), "discovery-same").unwrap();
    let report = fixture.run();
    assert!(!report["halted"].as_bool().unwrap(), "{report}");
    let prior: Value =
        serde_json::from_slice(&std::fs::read(fixture.recovery(&task)).unwrap()).unwrap();
    let count = fixture.calls();
    let target = fixture.root().join("vault").join(&task.target.vault_path);
    let mut raw = std::fs::read_to_string(&target).unwrap();
    raw.push_str("\nA newly authored source detail.\n");
    std::fs::write(target, raw).unwrap();
    let report = fixture.run();
    assert!(!report["halted"].as_bool().unwrap(), "{report}");
    assert!(fixture.calls() > count, "{report}");
    let next: Value =
        serde_json::from_slice(&std::fs::read(fixture.recovery(&task)).unwrap()).unwrap();
    assert_eq!(next["receipts"][0], prior["receipts"][0]);
    assert!(
        next["receipts"].as_array().unwrap().len() > prior["receipts"].as_array().unwrap().len()
    );
    let count = fixture.calls();
    fixture.run();
    assert_eq!(fixture.calls(), count);
    assert!(!fixture.done(&task));
}

#[test]
fn native_assembled_new_concept_keeps_original_target_policy_and_source_support() {
    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("subject", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.root().join("mode"), "new-concept").unwrap();
    let report = fixture.run();
    assert!(fixture.done(&task), "{report}");
    let page = std::fs::read_to_string(
        fixture
            .root()
            .join("vault/wiki/concepts/transactional-outbox.md"),
    )
    .unwrap();
    assert!(page.contains("deployment is unverified"));
    assert_eq!(
        lk_vault::parse_page(&page)
            .unwrap()
            .frontmatter
            .get("source_count"),
        Some(&json!(1))
    );
    let snapshot = fixture.json(&["wiki", "prepare"]);
    let citations = fixture.json(&[
        "wiki",
        "citations",
        "wiki/concepts/transactional-outbox.md",
        "--snapshot",
        snapshot["snapshot"].as_str().unwrap(),
    ]);
    assert!(
        citations.to_string().contains(&task.target.vault_path),
        "{citations}"
    );
}

#[test]
fn native_generation_rejects_ambiguous_results_without_staging() {
    let engine = "codex";
    for planned in [false, true] {
        for mode in ["duplicate-status", "duplicate-body"] {
            let fixture = Fixture::new(engine);
            let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, planned);
            std::fs::write(fixture.root().join("mode"), mode).unwrap();
            let report = fixture.run();
            assert_eq!(
                report["halted"], true,
                "{engine}/{planned}/{mode}: {report}"
            );
            assert!(!fixture.done(&task));
            assert!(
                report["work_steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|step| step["role"] == "finalizer"),
                "{report}"
            );
            assert!(
                report["stages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|stage| stage["detail"]
                        .as_str()
                        .is_some_and(|detail| detail.contains("invalid or ambiguous JSON"))),
                "{report}"
            );
            let results = fixture.root().join("vault/.lorekeeper/queue/results");
            assert!(!results.exists() || std::fs::read_dir(results).unwrap().next().is_none());
        }
    }
}

#[test]
fn malformed_missing_oversized_and_changed_scope_results_never_publish() {
    let engine = "codex";
    // A reply the run cannot attribute to a task stops the run: a wrong result count, no
    // result at all, or an output over the request's allowance, which is never read.
    for mode in ["wrong-count", "prose", "oversized"] {
        let fixture = Fixture::new(engine);
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, false);
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], true, "{engine}/{mode}: {report}");
        assert!(!fixture.done(&task));
    }
    // A reply attributed to its task that breaks the result contract is that task's
    // rejection; an independent task still publishes, and the rejection reads back as
    // written: the next run holds the task without a call and its retry is available.
    let contract = "native reply breaks its result contract";
    for (mode, target, refusal) in [
        ("metadata", "subject", contract),
        (
            "missing-related",
            "blocked",
            "publication guards refused the result",
        ),
        ("null-reply", "blocked", contract),
    ] {
        for planned in [false, true] {
            let fixture = Fixture::new(engine);
            let (task, _) = fixture.add(target, lk_queue::TaskKind::SynthesizeConcept, planned);
            let (independent, _) = (mode != "metadata")
                .then(|| fixture.add("z-ready", lk_queue::TaskKind::SynthesizeConcept, planned))
                .unzip();
            std::fs::write(fixture.root().join("mode"), mode).unwrap();
            let report = fixture.run();
            assert_eq!(
                report["halted"], false,
                "{engine}/{mode}/{planned}: {report}"
            );
            assert!(!fixture.done(&task), "{engine}/{mode}/{planned}: {report}");
            if let Some(independent) = independent {
                assert!(
                    fixture.done(&independent),
                    "{engine}/{mode}/{planned}: {report}"
                );
            }
            assert!(
                report["stages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|stage| stage["detail"]
                        .as_str()
                        .is_some_and(|detail| detail.contains(refusal))),
                "{engine}/{mode}/{planned}: {report}"
            );
            let report = fixture.run();
            assert_eq!(
                (report["halted"].clone(), report["semantic_calls"].clone()),
                (json!(false), json!(0)),
                "{engine}/{mode}/{planned}: {report}"
            );
            let store = fixture
                .root()
                .join("vault/.lorekeeper/queue/generation-rejections");
            let path = std::fs::read_dir(store)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let receipt: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let output = fixture
                .command()
                .args([
                    "work",
                    "retry-generation",
                    "--task-id",
                    &task.task_id,
                    "--input-revision",
                    receipt["input_revision"].as_str().unwrap(),
                    "--dry-run",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{engine}/{mode}/{planned}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    for mode in ["changed-target", "changed-review"] {
        let fixture = Fixture::new(engine);
        let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, false);
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        // One fresh replan follows the changed scope. The host changes the target on every
        // call, so that target is deferred; its review change happens once, so the fresh
        // request publishes. The review is itself invalid, which review health treats as fatal.
        assert_eq!(report["semantic_calls"], 2, "{engine}/{mode}: {report}");
        assert_eq!(
            report["halted"],
            mode == "changed-review",
            "{engine}/{mode}: {report}"
        );
        assert_eq!(
            fixture.done(&task),
            mode == "changed-review",
            "{engine}/{mode}"
        );
    }

    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("subject", lk_queue::TaskKind::SynthesizeConcept, true);
    std::fs::write(fixture.root().join("mode"), "changed-target").unwrap();
    let report = fixture.run();
    let finalizers = report["work_steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["role"] == "finalizer")
        .count();
    assert_eq!(
        finalizers, 2,
        "bounded Work spends its one replan, then defers: {report}"
    );
    assert_eq!(report["halted"], false, "{report}");
    assert!(!fixture.done(&task));
    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("subject", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.root().join("mode"), "missing").unwrap();
    let report = fixture.run();
    assert_eq!(
        report["halted"], false,
        "an answerless finalizer holds its request: {report}"
    );
    assert!(!fixture.done(&task));
}

#[test]
fn result_identity_capacity_defers_without_calls_and_preserves_independent_work() {
    for planned in [false, true] {
        let fixture = Fixture::new("codex");
        let config = std::fs::read_to_string(&fixture.config).unwrap();
        std::fs::write(
            &fixture.config,
            config.replace("max_result_bytes: 8192", "max_result_bytes: 4096"),
        )
        .unwrap();
        let (blocked, _) = fixture.add("blocked", lk_queue::TaskKind::ExtractConcepts, false);
        let status = fixture.json(&["queue", "status", "--json"]);
        let row = status["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task_id"] == blocked.task_id)
            .unwrap();
        let discovery = fixture.root().join("large-discovery.json");
        std::fs::write(&discovery, serde_json::to_vec(&json!({"target_revision":row["target_revision"],"queries":[{"query":"x".repeat(4096),"phrase":true,"spacing":false}]})).unwrap()).unwrap();
        fixture.json(&[
            "work",
            "discover",
            "--task-id",
            &blocked.task_id,
            "--file",
            discovery.to_str().unwrap(),
        ]);
        if planned {
            fixture.json(&["work", "plan", "--task-id", &blocked.task_id]);
        }
        let (ready, _) = fixture.add("ready", lk_queue::TaskKind::ExtractConcepts, false);
        let report = fixture.run();
        assert!(!report["halted"].as_bool().unwrap(), "{planned}: {report}");
        assert!(fixture.done(&ready), "{planned}: {report}");
        assert!(!fixture.done(&blocked));
        let calls = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
        let mut observed_capacity = false;
        for line in calls.lines() {
            let call: Value = serde_json::from_str(line).unwrap();
            if call["schema"] == "native-selected-results-v4" {
                assert!(
                    call["tasks"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|task| task["task"]["task_id"] != blocked.task_id)
                );
            } else {
                assert_ne!(call["schema"], "native-finalize-results-v5");
            }
        }
        for stage in report["stages"].as_array().unwrap() {
            observed_capacity |= stage["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("the smallest complete native result"));
        }
        assert!(observed_capacity, "{report}");
    }
}

#[test]
fn selected_response_capacity_splits_before_calling_and_publishes_every_task() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("max_input_bytes: 65536", "max_input_bytes: 262144")
        .replace("max_result_bytes: 8192", "max_result_bytes: 1024")
        .replace("max_calls: 6", "max_calls: 64");
    std::fs::write(&fixture.config, &config).unwrap();
    let tasks = (0..16)
        .map(|index| {
            fixture
                .add(
                    &format!("sized-{index:02}"),
                    lk_queue::TaskKind::ExtractConcepts,
                    false,
                )
                .0
        })
        .collect::<Vec<_>>();
    let status = fixture.json(&["queue", "status", "--json"]);
    for task in &tasks {
        let row = status["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task_id"] == task.task_id)
            .unwrap();
        let file = fixture.root().join("response-scope.json");
        std::fs::write(&file, serde_json::to_vec(&json!({"target_revision":row["target_revision"],"queries":[{"query":"unmatched response sizing evidence","phrase":true,"spacing":false}]})).unwrap()).unwrap();
        fixture.json(&[
            "work",
            "discover",
            "--task-id",
            &task.task_id,
            "--file",
            file.to_str().unwrap(),
        ]);
    }
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert!(tasks.iter().all(|task| fixture.done(task)), "{report}");
    let calls = std::fs::read_to_string(fixture.root().join("calls.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(calls.len() > 1 && calls.len() < tasks.len(), "{calls:?}");
    assert_eq!(
        report["semantic_calls"].as_u64().unwrap() as usize,
        calls.len()
    );
    let mut combined = calls[0].clone();
    let all = calls
        .iter()
        .flat_map(|call| {
            assert_eq!(call["schema"], "native-selected-results-v4");
            assert_eq!(call["contracts"], combined["contracts"]);
            let count = call["tasks"].as_array().unwrap().len();
            let minimum =
                json!({"results":vec![json!({"status":"complete","value":{"concepts":[]}});count]});
            assert!(
                serde_json::to_vec(&minimum).unwrap().len()
                    <= call["max_response_bytes"].as_u64().unwrap() as usize
            );
            call["tasks"].as_array().unwrap().clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(all.len(), tasks.len());
    combined["tasks"] = json!(all);
    assert!(serde_json::to_vec(&combined).unwrap().len() <= 262144);
    let characters = combined["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|task| task["resources"].as_array().unwrap())
        .map(|resource| resource["text"].as_str().unwrap().chars().count())
        .sum::<usize>();
    assert!(characters <= lk_core::semantic::INSPECTION_CHARACTERS.get());
    let minimum =
        json!({"results":vec![json!({"status":"complete","value":{"concepts":[]}});tasks.len()]});
    assert!(
        serde_json::to_vec(&minimum).unwrap().len()
            > combined["max_response_bytes"].as_u64().unwrap() as usize
    );
    assert_eq!(std::fs::read_to_string(&fixture.config).unwrap(), config);
}

#[test]
fn changed_batch_response_allowance_reconsiders_capacity_action() {
    let fixture = Fixture::new("codex");
    let (blocked, _) = fixture.add("blocked", lk_queue::TaskKind::ExtractConcepts, false);
    let (other, _) = fixture.add("other", lk_queue::TaskKind::ExtractConcepts, false);
    for (task, query) in [
        (&blocked, "unmatched-alone".to_string()),
        (&other, "z".repeat(2000)),
    ] {
        let status = fixture.json(&["queue", "status", "--json"]);
        let row = status["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task_id"] == task.task_id)
            .unwrap();
        let file = fixture.root().join("recipe.json");
        std::fs::write(&file,serde_json::to_vec(&json!({"target_revision":row["target_revision"],"queries":[{"query":query,"phrase":true,"spacing":false}]})).unwrap()).unwrap();
        fixture.json(&[
            "work",
            "discover",
            "--task-id",
            &task.task_id,
            "--file",
            file.to_str().unwrap(),
        ]);
    }
    std::fs::write(fixture.root().join("mode"), "batch-capacity").unwrap();
    let report = fixture.run();
    assert!(fixture.done(&other), "{report}");
    assert!(
        fixture.done(&blocked),
        "a larger standalone response allowance is a changed request: {report}"
    );
    let calls: Vec<Value> = std::fs::read_to_string(fixture.root().join("calls.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0]["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(calls[1]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(calls[1]["tasks"][0]["task"]["task_id"], blocked.task_id);
    assert!(
        calls[1]["max_response_bytes"].as_u64().unwrap()
            > calls[0]["max_response_bytes"].as_u64().unwrap()
    );
}

#[test]
fn batch_actions_reconsider_once_individually_then_defer_without_calls() {
    let fixture = Fixture::new("codex");
    let (first, _) = fixture.add("blocked-first", lk_queue::TaskKind::ExtractConcepts, false);
    let (second, _) = fixture.add("blocked-second", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.root().join("mode"), "action").unwrap();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert!(!fixture.done(&first));
    assert!(!fixture.done(&second));
    let calls: Vec<Value> = std::fs::read_to_string(fixture.root().join("calls.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0]["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(calls[1]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(calls[2]["tasks"].as_array().unwrap().len(), 1);
    assert_ne!(
        calls[1]["tasks"][0]["task"]["task_id"],
        calls[2]["tasks"][0]["task"]["task_id"]
    );
    let directory = fixture
        .root()
        .join("vault/.lorekeeper/queue/result-actions");
    let before: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let raw = std::fs::read(&path).unwrap();
            (path, raw)
        })
        .collect();
    let report = fixture.run();
    assert_eq!(fixture.calls(), 3, "{report}");
    assert_eq!(report["halted"], false, "{report}");
    for (path, raw) in before {
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }
}

#[test]
fn legacy_request_action_does_not_suppress_current_singleton_contract() {
    let fixture = Fixture::new("codex");
    let (task, _) = fixture.add("blocked", lk_queue::TaskKind::ExtractConcepts, false);
    std::fs::write(fixture.root().join("mode"), "action").unwrap();
    let report = fixture.run();
    assert_eq!(fixture.calls(), 1, "{report}");
    let raw = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
    let mut old_request: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    old_request["schema"] = json!("native-selected-results-v1");
    let old_revision =
        lk_core::concept::file_revision(&serde_json::to_string(&old_request).unwrap());
    let directory = fixture
        .root()
        .join("vault/.lorekeeper/queue/result-actions");
    let path = std::fs::read_dir(directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut action: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    action["request_revision"] = json!(old_revision);
    std::fs::write(&path, serde_json::to_vec(&action).unwrap()).unwrap();
    let report = fixture.run();
    assert_eq!(
        fixture.calls(),
        2,
        "the changed native contract requires one fresh singleton: {report}"
    );
    let current: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_ne!(current["request_revision"], old_revision);
    let report = fixture.run();
    assert_eq!(fixture.calls(), 2, "{report}");
    assert!(!fixture.done(&task));
}

#[test]
fn current_complete_frontier_finalizes_without_a_reduction_or_rewriting_paid_nodes() {
    let engine = "codex";
    for kind in [
        lk_queue::TaskKind::ExtractConcepts,
        lk_queue::TaskKind::SynthesizeConcept,
    ] {
        let fixture = Fixture::new(engine);
        if kind == lk_queue::TaskKind::SynthesizeConcept {
            fixture.route_synthesis();
        }
        let (task, plan, observations) = fixture.paid_frontier(kind);
        let id = plan["work_id"].as_str().unwrap();
        let directory = fixture.root().join("vault/.lorekeeper/work").join(id);
        let original_plan = std::fs::read(directory.join("plan.json")).unwrap();
        let nodes = observations
            .iter()
            .map(|output| {
                let path = directory
                    .join("nodes")
                    .join(format!("{}.json", output["node_id"].as_str().unwrap()));
                let raw = std::fs::read(&path).unwrap();
                (path, raw)
            })
            .collect::<Vec<_>>();
        std::fs::write(fixture.root().join("mode"), "frontier").unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{engine}/{kind:?}: {report}");
        assert!(
            report["finalization_admissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| {
                    check["work_id"] == id
                        && check["task_id"] == task.task_id.as_str()
                        && check["mode"] == "frontier"
                        && check["state"] == "available"
                        && check["request_bytes"]
                            .as_u64()
                            .is_some_and(|bytes| bytes <= 262144)
                }),
            "{report}"
        );
        assert!(fixture.done(&task), "{report}");
        assert_eq!(fixture.calls(), 1, "{report}");
        assert!(directory.join("frontier-seal.json").is_file());
        assert!(!directory.join("seal.json").exists());
        assert_eq!(
            std::fs::read(directory.join("plan.json")).unwrap(),
            original_plan
        );
        for (path, raw) in nodes {
            assert_eq!(std::fs::read(path).unwrap(), raw);
        }
        let request: Value = serde_json::from_slice(
            &std::fs::read(fixture.root().join("last-frontier.json")).unwrap(),
        )
        .unwrap();
        let frontier = &request["frontier"];
        let revision = lk_core::rss_original::digest(&serde_json::to_vec(&request).unwrap());
        assert!(
            report["finalization_admissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| {
                    check["work_id"] == id
                        && check["request_revision"] == revision
                        && check["canonical_input_revision"] == frontier["input_revision"]
                        && check["completion_revision"] == frontier["result_revision"]
                }),
            "{report}"
        );
        assert_eq!(
            frontier["observations"].as_array().unwrap().len(),
            observations.len()
        );
        for (sent, original) in frontier["observations"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&observations)
        {
            assert_eq!(
                sent["output"]["source_questions"],
                original["source_questions"]
            );
        }
        let root = frontier["root_node"].as_str().unwrap();
        assert!(
            !directory
                .join("nodes")
                .join(format!("{root}.json"))
                .exists()
        );
        assert!(serde_json::to_vec(&request).unwrap().len() <= 262144);
    }
}

#[test]
fn changed_publication_contract_recovers_frontier_without_retrying_capacity_held_root() {
    let engine = "codex";
    let fixture = Fixture::new(engine);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    // The frontier request, with its packaged contracts, fits with room for them to grow;
    // the root request carries the 40000-character capacity observation on top of it and
    // does not.
    std::fs::write(
        &fixture.config,
        config
            .replace("max_calls: 6", "max_calls: 64")
            .replace("max_input_bytes: 65536", "max_input_bytes: 143360")
            .replace("max_result_bytes: 8192", "max_result_bytes: 16384"),
    )
    .unwrap();
    let (independent, _) = fixture.add("independent", lk_queue::TaskKind::SynthesizeConcept, false);
    let (task, plan, _) =
        fixture.build_paid_frontier(lk_queue::TaskKind::SynthesizeConcept, 10, 180);
    let id = plan["work_id"].as_str().unwrap();
    let status = fixture.json(&["work", "status", id]);
    let root = status["root_node"].as_str().unwrap();
    std::fs::write(fixture.root().join("capacity-root"), root).unwrap();
    std::fs::write(fixture.root().join("mode"), "frontier-action-root-capacity").unwrap();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{engine}: {report}");
    assert!(
        report["finalization_admissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["work_id"] == id
                && entry["mode"] == "frontier"
                && entry["state"] == "available"),
        "{report}"
    );
    assert!(fixture.done(&independent), "{report}");
    assert!(!fixture.done(&task), "{report}");
    let status = fixture.json(&["work", "status", id]);
    assert_eq!(status["complete"], false);
    assert!(status["total"].as_u64().unwrap() - status["parts"].as_u64().unwrap() >= 3);
    assert_eq!(
        status["completed"].as_u64().unwrap() + 1,
        status["total"].as_u64().unwrap()
    );
    let directory = fixture.root().join("vault/.lorekeeper/work").join(id);
    let action_file = directory.join("finalization-action.json");
    let mut old_request: Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join("last-frontier.json")).unwrap())
            .unwrap();
    old_request
        .as_object_mut()
        .unwrap()
        .remove("inspected_resources");
    old_request["instructions"] =
        json!("Prior publication contract requiring every question in prose.");
    let mut old_action: Value =
        serde_json::from_slice(&std::fs::read(&action_file).unwrap()).unwrap();
    old_action["request_revision"] = json!(lk_core::rss_original::digest(
        &serde_json::to_vec(&old_request).unwrap()
    ));
    std::fs::write(&action_file, serde_json::to_vec(&old_action).unwrap()).unwrap();
    let preserved = walkdir::WalkDir::new(&directory)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            (
                entry.path().to_owned(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let calls = fixture.calls();
    std::fs::write(fixture.root().join("mode"), "publication-scope").unwrap();
    let recovered = fixture.run();
    assert_eq!(recovered["halted"], false, "{engine}: {recovered}");
    assert_eq!(fixture.calls(), calls + 1, "{recovered}");
    assert!(fixture.done(&task), "{recovered}");
    assert!(directory.join("frontier-seal.json").is_file());
    assert!(!directory.join("seal.json").exists());
    assert!(
        !directory
            .join("nodes")
            .join(format!("{root}.json"))
            .exists()
    );
    for (path, bytes) in &preserved {
        assert_eq!(&std::fs::read(path).unwrap(), bytes);
    }
    let calls = fixture.calls();
    assert_eq!(fixture.run()["semantic_calls"], 0);
    assert_eq!(fixture.calls(), calls);
    for (path, bytes) in &preserved {
        assert_eq!(&std::fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn frontier_finalization_keeps_exact_action_and_fresh_scope_guards() {
    for mode in ["changed-target", "changed-review"] {
        let fixture = Fixture::new("codex");
        fixture.route_synthesis();
        let (task, plan, _) = fixture.paid_frontier(lk_queue::TaskKind::SynthesizeConcept);
        let directory = fixture
            .root()
            .join("vault/.lorekeeper/work")
            .join(plan["work_id"].as_str().unwrap());
        std::fs::write(fixture.root().join("mode"), mode).unwrap();
        let report = fixture.run();
        assert!(!directory.join("frontier-seal.json").exists());
        // A target the host keeps changing never settles. A newly scoped review replans the
        // Work, whose unchanged inspections are reused, so it publishes within the budget.
        assert_eq!(
            fixture.done(&task),
            mode == "changed-review",
            "{mode}: {report}"
        );
        // Changed scope replans without halting; the host's changed review is itself invalid,
        // which review health treats as fatal.
        assert_eq!(
            report["halted"],
            mode == "changed-review",
            "{mode}: {report}"
        );
    }
}

#[test]
fn a_frontier_that_fits_after_a_reduction_is_finalized_before_the_planned_root() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let (task, plan, _) =
        fixture.build_paid_frontier(lk_queue::TaskKind::SynthesizeConcept, 9, 1650);
    let id = plan["work_id"].as_str().unwrap();
    std::fs::write(fixture.root().join("mode"), "reduce-to-fit").unwrap();
    let report = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert!(
        report["finalization_admissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["work_id"] == id
                && check["mode"] == "frontier"
                && check["reason"]["kind"] == "observations-capacity"),
        "the complete frontier first exceeds its input bound: {report}"
    );
    assert!(fixture.done(&task), "{report}");
    let directory = fixture.root().join("vault/.lorekeeper/work").join(id);
    assert!(directory.join("frontier-seal.json").is_file());
    let request: Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join("last-frontier.json")).unwrap())
            .unwrap();
    let root = request["frontier"]["root_node"].as_str().unwrap();
    assert!(
        !directory
            .join("nodes")
            .join(format!("{root}.json"))
            .exists(),
        "the frontier a reduction made admissible is finalized before the planned root: {report}"
    );
    let reductions = report["work_steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["node_kind"] == "reduce")
        .count();
    assert_eq!(reductions, 1, "{report}");
    assert_eq!(report["semantic_calls"], 2, "{report}");
}

#[test]
fn a_failed_frontier_finalizer_leaves_its_reductions_and_the_root_they_reach() {
    let fixture = Fixture::new("codex");
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 6", "max_calls: 64"),
    )
    .unwrap();
    let (task, _, _) = fixture.build_paid_frontier(lk_queue::TaskKind::SynthesizeConcept, 6, 180);
    std::fs::write(fixture.root().join("mode"), "frontier-exit").unwrap();
    // Each frontier a reduction reaches is a fresh request; two failed in a row trip the
    // result host for the run, and the next run sends the root they reduced to.
    let receipts = fixture
        .root()
        .join("vault/.lorekeeper/queue/generation-rejections");
    for run in 0..2 {
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{report}");
        if run == 0 {
            assert_eq!(
                std::fs::read_dir(&receipts).unwrap().count(),
                0,
                "each reduction supersedes the failed frontier it replaced: {report}"
            );
        }
    }
    assert!(
        fixture.done(&task),
        "a held frontier blocks neither its reductions nor the root finalization"
    );
    let schemas = std::fs::read_to_string(fixture.root().join("calls.jsonl"))
        .unwrap()
        .lines()
        .map(|line| {
            let request: Value = serde_json::from_str(line).unwrap();
            request["schema"]
                .as_str()
                .or(request["kind"].as_str())
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    let count = |schema: &str| schemas.iter().filter(|sent| *sent == schema).count();
    assert!(count("native-finalize-frontier-v5") >= 1, "{schemas:?}");
    assert!(count("reduce") >= 1, "{schemas:?}");
    assert_eq!(count("native-finalize-results-v5"), 1, "{schemas:?}");
    assert_eq!(schemas.last().unwrap(), "native-finalize-results-v5");
}

#[test]
fn held_frontier_reduces_under_native_supervision_and_preserves_paid_history() {
    for (engine, held_reduce) in [("codex", false), ("claude-code", false), ("codex", true)] {
        let fixture = Fixture::new(engine);
        let config = std::fs::read_to_string(&fixture.config).unwrap();
        std::fs::write(
            &fixture.config,
            config.replace("max_calls: 6", "max_calls: 64"),
        )
        .unwrap();
        let (independent, _) =
            fixture.add("independent", lk_queue::TaskKind::SynthesizeConcept, false);
        let multilevel = engine == "codex" && !held_reduce;
        let (task, plan, observations) = fixture.build_paid_frontier(
            lk_queue::TaskKind::SynthesizeConcept,
            if multilevel { 10 } else { 6 },
            180,
        );
        let id = plan["work_id"].as_str().unwrap();
        let directory = fixture.root().join("vault/.lorekeeper/work").join(id);
        let original = std::fs::read(directory.join("plan.json")).unwrap();
        let positives = std::fs::read_dir(directory.join("nodes"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let raw = std::fs::read(&path).unwrap();
                (path, raw)
            })
            .collect::<Vec<_>>();
        std::fs::write(
            fixture.root().join("mode"),
            if held_reduce {
                "frontier-action-reduce-held"
            } else {
                "frontier-action"
            },
        )
        .unwrap();
        let report = fixture.run();
        assert_eq!(report["halted"], false, "{report}");
        assert!(
            report["finalization_admissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["work_id"] == id
                    && entry["mode"] == "frontier"
                    && entry["state"] == "available"),
            "{report}"
        );
        assert!(!fixture.done(&task));
        assert!(fixture.done(&independent));
        let status = fixture.json(&["work", "status", id, "--limit", "100"]);
        assert_eq!(status["complete"], !held_reduce, "{report}\n{status}");
        if multilevel {
            assert!(status["total"].as_u64().unwrap() - status["parts"].as_u64().unwrap() >= 3);
        }
        assert_eq!(
            std::fs::read(directory.join("plan.json")).unwrap(),
            original
        );
        for (path, raw) in &positives {
            assert_eq!(&std::fs::read(path).unwrap(), raw);
        }
        let active = directory.join("finalization-action.json");
        let before = std::fs::read(&active).unwrap();
        if held_reduce {
            assert!(directory.join("inspection-actions.json").exists());
            assert!(!directory.join("finalization-action-history.json").exists());
        } else {
            let result = fixture.json(&["work", "result", id]);
            let questions = observations
                .iter()
                .flat_map(|output| output["source_questions"].as_array().unwrap().iter())
                .cloned()
                .collect::<Vec<_>>();
            let returned = result["output"]["source_questions"].as_array().unwrap();
            assert_eq!(returned.len(), questions.len());
            for question in questions {
                assert!(returned.contains(&question));
            }
            let old =
                std::fs::read_to_string(fixture.root().join("first-frontier-action.json")).unwrap();
            let history: Value = serde_json::from_slice(
                &std::fs::read(directory.join("finalization-action-history.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                history["actions"][lk_core::rss_original::digest(old.as_bytes())],
                old
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&before).unwrap()["schema"],
                "bounded-finalization-action-v1"
            );
        }
        let count = fixture.calls();
        let again = fixture.run();
        assert_eq!(again["halted"], false, "{again}");
        assert_eq!(
            fixture.calls(),
            count,
            "unchanged held requests must spend no calls"
        );
        assert_eq!(again["semantic_calls"], 0, "{again}");
        assert!(
            again["work_steps"].as_array().unwrap().is_empty(),
            "{again}"
        );
        assert!(
            again["finalization_admissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| {
                    check["work_id"] == id
                        && check["task_id"] == task.task_id.as_str()
                        && matches!(
                            check["state"].as_str(),
                            Some("processing-action" | "needs-action")
                        )
                }),
            "{again}"
        );
        assert_eq!(std::fs::read(&active).unwrap(), before);
        let requests = std::fs::read_to_string(fixture.root().join("calls.jsonl")).unwrap();
        let frames = requests.lines().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            frames.len(),
            requests.lines().count(),
            "same exact frame retried"
        );
        assert!(
            requests
                .lines()
                .any(|raw| serde_json::from_str::<Value>(raw).unwrap()["kind"] == "reduce")
        );
    }
}
