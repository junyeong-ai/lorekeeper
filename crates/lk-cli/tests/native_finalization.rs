#![cfg(unix)]

#[path = "support/home.rs"]
mod home;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use lk_queue::{QueueLlmClient, QueueTask, SummarizeRequest, TaskKind, ThemeRequest};
use serde_json::{Value, json};

const HOST: &str = r#"#!/usr/bin/env python3
import os, sys
engine=os.environ['TEST_SECTION_ENGINE']
if sys.argv[1:]==['--version']:
    print('codex-cli 0.163.0' if engine=='codex' else '2.1.309 (Claude Code)')
    raise SystemExit()
import json, signal, subprocess, time
from pathlib import Path
root=Path(os.environ['TEST_SECTION_ROOT'])
assert '--output-schema' in sys.argv or '--safe-mode' in sys.argv or '--json-schema' in sys.argv, 'unstructured fallback is forbidden'
tool_result='--output-last-message' in sys.argv or ('--json-schema' in sys.argv and '--safe-mode' not in sys.argv)
raw=sys.stdin.read()
request=json.loads(raw.split('\nNative request:\n',1)[1])
kind=request['kind']
work=request['work'] if kind in ['finalize-section','whole-section'] else request
work_id=work.get('work_id') or work.get('context_revision')
compaction='This request repeats one whose complete answer measured' in raw
with (root/'calls.jsonl').open('a') as f:
    f.write(json.dumps({'kind':kind,'work_id':work_id,'node_id':work.get('node_id'),'compaction':compaction,'draft':'draft' in request})+'\n')
if kind in ['finalize-section','whole-section']:
    if (root/'measure-planning').exists(): print('FINALIZER_ADMISSION_HOST',file=sys.stderr,flush=True)
    assert all(key in request for key in ['instructions','max_response_bytes','events'])
    assert ('No tools' in request['instructions']) == (kind=='whole-section')
    assert tool_result == (kind=='finalize-section')
    assert work['context']['purpose']['parameters']['locale']=='ko'
    if kind=='finalize-section': assert not work['output']['unresolved']
    else:
        assert work['resources'] and 'output' not in work
        assert 'Generate directly from those resources' in request['instructions']
        assert 'from the supplied completed guarded observations' not in request['instructions']
        assert 'parameters, completed observations and their evidence mapping' not in request['instructions']
    (root/'last-finalization.json').write_text(json.dumps(request))
    mode=(root/'mode').read_text()
    if mode=='exit': raise SystemExit(23)
    if mode=='cancel':
        os.kill(os.getppid(), signal.SIGINT)
        time.sleep(30)
    if mode=='malformed':
        print('not JSON'); raise SystemExit()
    if mode=='changed-target':
        path=root/'vault'/work['context']['subject']['target']
        path.write_text(path.read_text()+'\nExternal editor change.\n')
    if mode=='changed-operational-config':
        path=Path(os.environ['LORE_CONFIG'])
        path.write_text(path.read_text().replace('max_calls: 2','max_calls: 3'))
    if mode=='changed-review':
        path=root/'vault'/(root/'review-target').read_text()
        path.write_text(path.read_text()+'\nThe scoped assessment changed during finalization.\n')
    blocked=root/'blocked-work'
    needs=mode=='needs-action' and (not blocked.exists() or blocked.read_text()==work_id)
    if mode=='amend-after-action':
        if work_id==blocked.read_text(): needs=not (root/'amended').exists()
        elif not (root/'amended').exists():
            # Simulate another guarded writer while this read-only host is running.
            receipt=root/'vault/.lorekeeper/work'/blocked.read_text()/'finalization-action.json'
            (root/'original-action.json').write_bytes(receipt.read_bytes())
            subprocess.run([os.environ['LORE_BIN'],'work','record','--file',str(root/'amend-observation.json')],check=True,stdout=subprocess.DEVNULL,close_fds=False)
            (root/'amended').write_text('guarded correction recorded')
    if needs:
        output={'status':'needs-action','body':None,'reason':'A scoped open review must be recorded before completing this section.'}
    else:
        events=request['events']
        body='원문이 설명한 결정이며 실제 배포는 확인되지 않았다.'
        texts=None
        if events is not None:
            assert [e['index'] for e in events]==list(range(len(events)))
            texts=[body for e in events]
            if mode=='missing-event': texts=texts[:-1]
        if mode=='targeted-source':
            assert kind=='finalize-section' and request['source_read']['work_id']==work_id
            assert not work['output']['findings']
            assert 'Another observation.' not in json.dumps(work['output'])
            source=json.loads(subprocess.check_output([os.environ['LORE_BIN'],'work','source',work_id,'--find','### Second event','--limit','4000']))
            assert source['status']=='page' and source['guard']['authority']=='retained-input'
            assert 'Another observation.' in source['text']
            (root/'targeted-source.json').write_text(json.dumps(source))
            texts=['두 번째 이벤트에는 별도의 관찰이 기록되어 있다.' if i==1 else '원문은 제안을 설명하며 배포 여부는 확인되지 않았다.' for i,e in enumerate(events)]
        if mode=='oversized': body='x'*request['max_response_bytes']
        if mode=='empty': body=''
        if mode=='section-boundary': body='## Unexpected section\nEscaped body.'
        output={'status':'complete','body':body,'reason':None} if texts is None else {'status':'complete','body':None,'reason':None,
            'events':[{'index':e['index'],'text':t} for e,t in zip(events,texts)][::-1]}
        if mode=='forged-guards': output['task_id']='forged'
else:
    questions=[]
    if kind=='inspect' and 'draft' not in request:
        span=request['input']['ranges'][0]['range']
        questions=[{'question':'The retained source does not verify deployment.',
                    'evidence':[{key:span[key] for key in ['resource','start','end']}]}]
    unresolved=[]
    if (root/'mode').read_text()=='unresolved' and kind=='inspect':
        unresolved=[{'question':'A scoped review must be recorded first.',
                     'evidence':[request['input']['ranges'][0]['range']]}]
    output={'summary':'Read the assigned evidence. Deployment is not verified.',
            'findings':[],'source_questions':questions,'unresolved':unresolved,'resolutions':[]}
if kind in ['inspect','reduce']:
    output={'status':'complete','observation':output,'action':None}
    mode=(root/'mode').read_text()
    if mode in ['inspection-action','inspection-action-wrong-id','inspection-action-drift']:
        action={'reason':'Cannot complete this assigned evidence inspection without further action.'}
        if mode=='inspection-action-wrong-id': action['node_id']='not-selected'
        if mode=='inspection-action-drift':
            path=root/'vault'/request['context']['subject']['target']
            path.write_text(path.read_text()+'\nExternal edit during inspection.\n')
        output={'status':'needs-action','observation':None,'action':action}
    if mode=='compactable-inspection' and 'draft' in request:
        output['observation']={**request['draft'],'summary':'Condensed from the draft.'}
        (root/'compacted').write_text('compacted')
    oversized=mode in ['oversized-inspection','oversized-inspection-drift'] or (mode=='compactable-inspection' and not (root/'compacted').exists())
    if oversized and 'a-blocked' in request['context']['subject']['target']:
        output['observation']['summary']='x'*2048
        if mode=='oversized-inspection-drift':
            path=root/'vault'/request['context']['subject']['target']
            path.write_text(path.read_text()+'\nExternal edit during oversized inspection.\n')
    if mode=='empty-inspection-evidence':
        output['observation']['unresolved']=[{'question':'Cannot establish mapping.','evidence':[]}]
if engine=='codex' and tool_result:
    Path(sys.argv[sys.argv.index('--output-last-message')+1]).write_text(json.dumps(output))
    print('Tool events are not the structured terminal result.')
    raise SystemExit()
if engine=='claude-code':
    output={'type':'result','subtype':'success','is_error':False,'structured_output':output}
print(json.dumps(output))
"#;

struct Fixture {
    directory: tempfile::TempDir,
    config: PathBuf,
    engine: String,
}

impl Fixture {
    fn new(engine: &str, input_limit: usize) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let agent = root.join("agent");
        std::fs::write(&agent, HOST).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = root.join("config.yaml");
        std::fs::write(&config, format!(
            "vault:\n  root: vault\n  locale: ko\nidentity: {{name: Test, email: test@example.com}}\nsources:\n  notes:\n    type: manual\n    params: {{inbox_dir: inbox}}\n    concept_policy: disabled\nexecution:\n  default_profile: primary\n  work: {{max_input_bytes: {input_limit}, max_result_bytes: 1024, max_calls: 2}}\n  profiles:\n    primary:\n      engine: {engine}\n      executable: {}\n      timeout_seconds: 30\n",
            serde_json::to_string(&agent).unwrap()
        )).unwrap();
        std::fs::create_dir_all(root.join("vault/wiki/documents")).unwrap();
        std::fs::create_dir_all(root.join("vault/inbox")).unwrap();
        std::fs::write(root.join("mode"), "complete").unwrap();
        let fixture = Self {
            directory,
            config,
            engine: engine.into(),
        };
        let output = fixture
            .command()
            .args(["self", "deploy", "--skills", "none"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fixture
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn command(&self) -> Command {
        let mut command = home::lore_command();
        command
            .arg("--config")
            .arg(&self.config)
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("LORE_INSTALL_DATA_DIR", self.root().join("data"))
            .env("TEST_SECTION_ROOT", self.root())
            .env("TEST_SECTION_ENGINE", &self.engine);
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

    fn run(&self) -> (Output, Value) {
        let output = self
            .command()
            .args(["run", "process", "--json"])
            .output()
            .unwrap();
        let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "{e}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, report)
    }

    fn add(&self, name: &str, kind: TaskKind) -> (QueueTask, Value) {
        self.add_with_plan(name, kind, true)
    }

    fn add_with_plan(&self, name: &str, kind: TaskKind, planned: bool) -> (QueueTask, Value) {
        let target_kind = match kind {
            TaskKind::RefineEvents => "daily-refine-events",
            TaskKind::IdentifyThemes => "weekly-synthesis-themes",
            _ => "document-summary",
        };
        let anchor = if kind == TaskKind::RefineEvents {
            "## Events"
        } else {
            "## Summary"
        };
        let text = if kind == TaskKind::RefineEvents {
            "### First event\n\nA proposal with unverified deployment.\n[Original](https://example.com/first)\n\n```text\n### Not an event\n```\n\n### Second event\n\nAnother observation.\n[Original](https://example.com/second)\n"
        } else {
            "The retained source describes a proposal; deployment is unverified."
        };
        let target = json!({"vault_path":format!("wiki/documents/{name}.md"),"kind":target_kind,"anchor":anchor});
        let client = QueueLlmClient::new(self.root().join("vault/.lorekeeper/queue"));
        let task = if kind == TaskKind::IdentifyThemes {
            client.build_task(
                "fixture",
                kind,
                serde_json::from_value::<ThemeRequest>(
                    json!({"text":text,"max_themes":3,"locale":"ko","target":target}),
                )
                .unwrap(),
            )
        } else {
            client.build_task("fixture", kind, serde_json::from_value::<SummarizeRequest>(json!({"text":text,"max_sentences":3,"focus":"Preserve proposal versus observed deployment.","locale":"ko","source_type":"manual","target":target})).unwrap())
        };
        let page = format!(
            "---\ntype: {}\ntitle: {name}\nllm_inputs:\n  {}: {}\n---\n# {name}\n\n{anchor}\n\n{}\n\n## Content\n{text}\n",
            task.target.kind.page_format(),
            task.target.kind.llm_inputs_key(),
            task.cache_hash,
            if kind == TaskKind::RefineEvents {
                text
            } else {
                ""
            }
        );
        std::fs::write(
            self.root().join("vault").join(&task.target.vault_path),
            page,
        )
        .unwrap();
        let queue = self.root().join("vault/.lorekeeper/queue");
        std::fs::create_dir_all(&queue).unwrap();
        lk_queue::write_tasks_atomic(
            &queue.join(format!("{name}.jsonl")),
            std::slice::from_ref(&task),
        )
        .unwrap();
        let plan = if planned {
            let plan = self.json(&["work", "plan", "--task-id", &task.task_id]);
            assert_eq!(plan["parts"], 1);
            plan
        } else {
            Value::Null
        };
        (task, plan)
    }

    fn work_path(&self, plan: &Value, file: &str) -> PathBuf {
        self.root()
            .join("vault/.lorekeeper/work")
            .join(plan["work_id"].as_str().unwrap())
            .join(file)
    }

    fn calls(&self) -> Vec<Value> {
        let path = self.root().join("calls.jsonl");
        if !path.exists() {
            return Vec::new();
        }
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.root().join("mode"), mode).unwrap();
    }

    fn complete_source(&self, plan: &Value) -> Value {
        let original = std::fs::read_to_string(&self.config).unwrap();
        std::fs::write(
            &self.config,
            original.replace("max_calls: 2", "max_calls: 1"),
        )
        .unwrap();
        let (output, report) = self.run();
        assert!(
            !output.status.success(),
            "finalization remains pending: {report}"
        );
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert_eq!(self.calls().len(), 1);
        assert_eq!(self.calls()[0]["kind"], "inspect");
        let completed = self.json(&["work", "result", plan["work_id"].as_str().unwrap()]);
        assert!(completed["output"].is_object());
        assert!(!self.work_path(plan, "seal.json").exists());
        std::fs::write(&self.config, original).unwrap();
        completed
    }

    fn record_source(&self, plan: &Value) {
        let id = plan["work_id"].as_str().unwrap();
        loop {
            let status = self.json(&["work", "status", id]);
            if status["complete"] == true {
                return;
            }
            for node in status["ready"].as_array().unwrap() {
                let node = node.as_str().unwrap();
                let request = self.json(&["work", "read", id, node]);
                let output = json!({"work_id":id,"node_id":node,"input_revision":request["input_revision"],
                    "summary":"The source describes a proposal; deployment remains unverified.",
                    "findings":[],"source_questions":[],"unresolved":[],"resolutions":[]});
                let file = self.root().join("source-observation.json");
                std::fs::write(&file, serde_json::to_vec(&output).unwrap()).unwrap();
                self.json(&["work", "record", "--file", file.to_str().unwrap()]);
            }
        }
    }

    fn source_snapshot(&self, plan: &Value) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::from([(
            PathBuf::from("plan.json"),
            std::fs::read(self.work_path(plan, "plan.json")).unwrap(),
        )]);
        for entry in std::fs::read_dir(self.work_path(plan, "nodes")).unwrap() {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            files.insert(
                PathBuf::from("nodes").join(entry.file_name()),
                std::fs::read(entry.path()).unwrap(),
            );
        }
        assert!(files.len() > 1, "completed source observation is retained");
        files
    }

    fn add_review(&self, task: &QueueTask, body: &str) -> (String, String) {
        let evidence = "wiki/documents/review-evidence.md";
        let evidence_raw = "---\ntype: document\ntitle: Authoritative policy\n---\n# Authoritative policy\nDeployment requires a separately recorded approval.\n";
        std::fs::write(self.root().join("vault").join(evidence), evidence_raw).unwrap();
        let evidence_revision =
            lk_core::concept::source_revision(&lk_vault::parse_page(evidence_raw).unwrap());
        let review = "wiki/explorations/section-review.md";
        let absolute = self.root().join("vault").join(review);
        std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
        std::fs::write(&absolute, format!(
            "---\ntype: exploration\ntitle: Scoped section review\nreview:\n  status: open\n  subjects: [{}]\n  evidence:\n    - path: {evidence}\n      revision: {evidence_revision}\n---\n# Scoped section review\n{body}\n",
            task.target.vault_path
        )).unwrap();
        std::fs::write(self.root().join("review-target"), review).unwrap();
        let reports = self.json(&["wiki", "reviews"]);
        assert_eq!(reports[0]["effective_state"], "open", "{reports}");
        assert_eq!(reports[0]["errors"], json!([]));
        (review.into(), evidence.into())
    }
}

#[test]
fn bounded_sections_read_missing_retained_facts_without_replaying_paid_observations() {
    let fixture = Fixture::new("codex", 32768);
    let (task, plan) = fixture.add("source", TaskKind::RefineEvents);
    fixture.record_source(&plan);
    let before = fixture.source_snapshot(&plan);
    fixture.mode("targeted-source");
    let (output, report) = fixture.run();
    assert!(
        output.status.success(),
        "{report}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report["semantic_calls"], 1);
    assert_eq!(fixture.calls().len(), 1);
    assert_eq!(fixture.calls()[0]["kind"], "finalize-section");
    assert!(fixture.root().join("targeted-source.json").exists());
    assert_eq!(fixture.source_snapshot(&plan), before);
    let page =
        std::fs::read_to_string(fixture.root().join("vault").join(task.target.vault_path)).unwrap();
    let (first, second) = lk_vault::section_body(&page, "Events")
        .unwrap()
        .split_once("### Second event")
        .unwrap();
    assert!(
        first.contains("원문은 제안을 설명하며 배포 여부는 확인되지 않았다.")
            && second.contains("두 번째 이벤트에는 별도의 관찰이 기록되어 있다."),
        "a reply listing its events in reverse still writes each text under its own heading"
    );
    assert!(fixture.work_path(&plan, "seal.json").exists());
    assert!(fixture.work_path(&plan, "publication.json").exists());
}

fn source_start(fixture: &Fixture, id: &str) -> Value {
    fixture.json(&["work", "source", id, "--limit", "16"])["range"].clone()
}

#[test]
fn retained_source_reads_are_guarded_as_planned_and_leave_paid_work_unchanged() {
    let fixture = Fixture::new("codex", 8192);
    let (task, plan) = fixture.add("source", TaskKind::Summarize);
    fixture.record_source(&plan);
    let before = fixture.source_snapshot(&plan);
    let id = plan["work_id"].as_str().unwrap();
    let source = fixture.json(&["work", "source", id, "--find", "proposal", "--limit", "16"]);
    assert_eq!(source["status"], "page");
    assert_eq!(source["guard"]["authority"], "retained-input");
    assert!(source["text"].as_str().unwrap().starts_with("proposal"));
    assert!(source["next_offset"].is_number());
    let index = source["resource"].to_string();
    let selected = fixture.json(&["work", "source", id, "--resource", &index, "--limit", "16"]);
    assert_eq!(selected["range"], source_start(&fixture, id));
    let outside = fixture
        .command()
        .args(["work", "source", id, "--resource", "999"])
        .output()
        .unwrap();
    assert!(!outside.status.success());
    assert_eq!(fixture.source_snapshot(&plan), before);
    assert!(fixture.calls().is_empty());
    assert!(!fixture.work_path(&plan, "seal.json").exists());
    // A read guards only the resource it serves: a changed target leaves the retained input
    // readable, and publication still guards the target.
    let path = fixture.root().join("vault").join(&task.target.vault_path);
    let original = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, original + "\nChanged publication context.\n").unwrap();
    assert_eq!(
        fixture.json(&["work", "source", id, "--find", "proposal", "--limit", "16"])["text"],
        source["text"]
    );
    assert_eq!(fixture.source_snapshot(&plan), before);
    assert!(fixture.calls().is_empty());
}

#[test]
fn completed_root_actions_are_admitted_before_dispatch_without_restarting_planning() {
    let engine = "codex";
    let fixture = Fixture::new(engine, 32768);
    let mut blocked = Vec::new();
    for name in ["a-blocked", "b-blocked", "c-blocked"] {
        let (task, plan) = fixture.add(name, TaskKind::Summarize);
        fixture.record_source(&plan);
        std::fs::write(
            fixture.root().join("blocked-work"),
            plan["work_id"].as_str().unwrap(),
        )
        .unwrap();
        fixture.mode("needs-action");
        let (_, report) = fixture.run();
        assert_eq!(report["semantic_calls"], 1, "{engine}: {report}");
        blocked.push((task, plan.clone(), fixture.source_snapshot(&plan)));
    }
    let (ready, plan) = fixture.add("z-ready", TaskKind::Summarize);
    fixture.record_source(&plan);
    fixture.mode("complete");
    std::fs::write(fixture.root().join("measure-planning"), "").unwrap();
    let calls = fixture.calls().len();
    let (output, report) = fixture.run();
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert_eq!(fixture.calls().len(), calls + 1);
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    let mut plans = 0;
    let mut reached_host = false;
    for line in stderr.lines() {
        if line == "FINALIZER_ADMISSION_HOST" {
            reached_host = true;
            break;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            plans += usize::from(
                value["type"] == "lore.queue-planning" && value["state"] == "completed",
            );
        }
    }
    assert!(reached_host, "{stderr}");
    assert_eq!(
        plans, 1,
        "cached root actions must be excluded in the same planning checkpoint: {report}"
    );
    let status = fixture.json(&["queue", "status", "--json"]);
    let rows = status["data"]["tasks"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["task_id"] == ready.task_id && row["status"] == "done"),
        "{status}"
    );
    for (task, plan, snapshot) in blocked {
        assert!(
            rows.iter()
                .any(|row| row["task_id"] == task.task_id && row["status"] == "current")
        );
        assert_eq!(fixture.source_snapshot(&plan), snapshot);
        assert!(!fixture.work_path(&plan, "seal.json").exists());
    }
    assert!(
        !output.status.success(),
        "blocked work remains honestly incomplete"
    );
}

#[test]
fn cached_root_action_cannot_hide_an_orphaned_completion_seal() {
    let engine = "codex";
    for seal in ["seal.json", "frontier-seal.json"] {
        let fixture = Fixture::new(engine, 32768);
        let (_, plan) = fixture.add("source", TaskKind::Summarize);
        fixture.record_source(&plan);
        fixture.mode("needs-action");
        fixture.run();
        let path = fixture.work_path(&plan, seal);
        std::fs::write(&path, "{}").unwrap();
        let calls = fixture.calls().len();
        let (_, report) = fixture.run();
        assert_eq!(report["semantic_calls"], 0, "{engine}/{seal}: {report}");
        assert_eq!(report["halted"], true, "{engine}/{seal}: {report}");
        assert_eq!(fixture.calls().len(), calls);
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        assert!(!fixture.work_path(&plan, "final.json").exists());
    }
}

#[test]
fn changed_same_work_request_reconsiders_a_deferred_root_within_one_run() {
    let engine = "codex";
    let fixture = Fixture::new(engine, 32768);
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("max_calls: 2", "max_calls: 4"),
    )
    .unwrap();
    let (_, first) = fixture.add("a-first", TaskKind::Summarize);
    fixture.record_source(&first);
    let (_, independent) = fixture.add("z-independent", TaskKind::Summarize);
    fixture.record_source(&independent);
    let id = first["work_id"].as_str().unwrap();
    std::fs::write(fixture.root().join("blocked-work"), id).unwrap();
    let completed = fixture.json(&["work", "result", id]);
    let mut corrected = completed["output"].clone();
    corrected["summary"] = json!("A guarded correction preserves unverified deployment.");
    std::fs::write(
        fixture.root().join("amend-observation.json"),
        serde_json::to_vec(&corrected).unwrap(),
    )
    .unwrap();
    let manifest = std::fs::read(fixture.work_path(&first, "plan.json")).unwrap();
    fixture.mode("amend-after-action");
    let (output, report) = fixture.run();
    assert!(output.status.success(), "{engine}: {report}");
    assert_eq!(report["semantic_calls"], 3, "{report}");
    assert!(fixture.work_path(&first, "publication.json").exists());
    assert!(fixture.work_path(&independent, "publication.json").exists());
    assert_eq!(
        std::fs::read(fixture.work_path(&first, "plan.json")).unwrap(),
        manifest
    );
    assert_eq!(
        std::fs::read(fixture.work_path(&first, "finalization-action.json")).unwrap(),
        std::fs::read(fixture.root().join("original-action.json")).unwrap()
    );
}

#[test]
fn planned_section_finalizers_read_current_reviews_without_repeating_saved_source_work() {
    let engine = "codex";
    for review_preexists in [false, true] {
        let fixture = Fixture::new(engine, 32768);
        let (task, plan) = fixture.add("source", TaskKind::Summarize);
        let mut paths = review_preexists.then(|| {
            fixture.add_review(
                &task,
                "The proposal is not evidence of approved deployment.",
            )
        });
        let completed = fixture.complete_source(&plan);
        let source_before = fixture.source_snapshot(&plan);
        let (review, evidence) = paths.take().unwrap_or_else(|| {
            fixture.add_review(
                &task,
                "A newly scoped assessment requires explicit approval.",
            )
        });
        let (output, report) = fixture.run();
        assert!(
            output.status.success(),
            "{engine}/{review_preexists}: {report}"
        );
        assert_eq!(report["semantic_calls"], 1, "{report}");
        assert_eq!(fixture.source_snapshot(&plan), source_before);
        assert_eq!(fixture.calls().len(), 2);
        assert_eq!(fixture.calls()[1]["kind"], "finalize-section");
        let request: Value = serde_json::from_slice(
            &std::fs::read(fixture.root().join("last-finalization.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(request["work"], completed);
        let context = &request["review_context"];
        assert!(!context["context_revision"].as_str().unwrap().is_empty());
        assert!(!context["dependencies"].is_null());
        let resources = context["resources"].as_array().unwrap();
        for (path, authority) in [(&review, "review"), (&evidence, "page")] {
            let resource = resources
                .iter()
                .find(|r| r["address"] == path.as_str())
                .unwrap_or_else(|| panic!("missing {path}: {context}"));
            assert_eq!(resource["authority"], authority);
            assert_eq!(
                resource["text"],
                std::fs::read_to_string(fixture.root().join("vault").join(path)).unwrap()
            );
        }
        assert_eq!(resources.len(), 2, "source evidence must not be duplicated");
        let result: Value =
            serde_json::from_slice(&std::fs::read(fixture.work_path(&plan, "final.json")).unwrap())
                .unwrap();
        assert_eq!(result["context_revision"], context["context_revision"]);
        assert!(fixture.work_path(&plan, "publication.json").exists());
    }
}

#[test]
fn planned_section_review_changes_during_finalization_refuse_then_reuse_paid_nodes() {
    let engine = "codex";
    let fixture = Fixture::new(engine, 32768);
    let (task, plan) = fixture.add("source", TaskKind::Summarize);
    fixture.complete_source(&plan);
    fixture.add_review(
        &task,
        "The approval requirement remains an open assessment.",
    );
    let source_before = fixture.source_snapshot(&plan);
    let target = fixture.root().join("vault").join(&task.target.vault_path);
    let target_before = std::fs::read(&target).unwrap();
    fixture.mode("changed-review");
    let (output, report) = fixture.run();
    assert!(!output.status.success(), "{engine}: {report}");
    assert_eq!(report["halted"], false, "{engine}: {report}");
    assert_eq!(
        report["semantic_calls"], 2,
        "one fresh replan, then deferral: {report}"
    );
    assert_eq!(fixture.source_snapshot(&plan), source_before);
    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert!(!fixture.work_path(&plan, "seal.json").exists());
    assert!(!fixture.work_path(&plan, "final.json").exists());
    let staged = fixture.root().join("vault/.lorekeeper/queue/results");
    assert!(!staged.exists() || std::fs::read_dir(staged).unwrap().next().is_none());
    let old_request: Value = serde_json::from_slice(
        &std::fs::read(fixture.root().join("last-finalization.json")).unwrap(),
    )
    .unwrap();
    fixture.mode("complete");
    let (output, report) = fixture.run();
    assert!(output.status.success(), "{engine}: {report}");
    assert_eq!(report["semantic_calls"], 1);
    assert_eq!(fixture.source_snapshot(&plan), source_before);
    let new_request: Value = serde_json::from_slice(
        &std::fs::read(fixture.root().join("last-finalization.json")).unwrap(),
    )
    .unwrap();
    assert_ne!(old_request["review_context"], new_request["review_context"]);
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|c| c["kind"] == "inspect")
            .count(),
        1
    );
    assert!(fixture.work_path(&plan, "publication.json").exists());
}

#[test]
fn planned_section_review_capacity_defers_without_blocking_independent_publication() {
    let engine = "codex";
    let fixture = Fixture::new(engine, 32768);
    let (blocked, plan) = fixture.add("a-blocked", TaskKind::Summarize);
    fixture.complete_source(&plan);
    fixture.add_review(
        &blocked,
        &"A material scoped assessment remains open. ".repeat(2000),
    );
    let source_before = fixture.source_snapshot(&plan);
    let (independent, _) = fixture.add_with_plan("z-independent", TaskKind::Summarize, false);
    let target = fixture
        .root()
        .join("vault")
        .join(&blocked.target.vault_path);
    let target_before = std::fs::read(&target).unwrap();
    let (output, report) = fixture.run();
    assert!(
        !output.status.success(),
        "blocked Work remains incomplete: {report}"
    );
    assert_eq!(report["semantic_calls"], 1, "{engine}: {report}");
    assert_eq!(fixture.source_snapshot(&plan), source_before);
    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert!(!fixture.work_path(&plan, "seal.json").exists());
    assert!(
        !fixture
            .work_path(&plan, "finalization-action.json")
            .exists()
    );
    assert_eq!(fixture.calls().len(), 2);
    assert_eq!(fixture.calls()[1]["kind"], "whole-section");
    let status = fixture.json(&["queue", "status", "--json"]);
    for (id, expected) in [(blocked.task_id, "current"), (independent.task_id, "done")] {
        assert!(
            status["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["task_id"] == id && entry["status"] == expected),
            "{status}"
        );
    }
    assert!(
        report["stages"].as_array().unwrap().iter().any(|stage| {
            stage["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("max_input_bytes"))
        }),
        "{report}"
    );
    let (output, repeated) = fixture.run();
    assert!(!output.status.success());
    assert_eq!(repeated["semantic_calls"], 0, "{repeated}");
    assert_eq!(fixture.source_snapshot(&plan), source_before);
}

#[test]
fn whole_sections_use_one_tool_free_call_without_fabricated_work_on_both_hosts() {
    for engine in ["codex", "claude-code"] {
        for kind in [
            TaskKind::Summarize,
            TaskKind::RefineEvents,
            TaskKind::IdentifyThemes,
        ] {
            for mode in if kind == TaskKind::RefineEvents {
                &["complete"][..]
            } else {
                &["complete", "empty"][..]
            } {
                let fixture = Fixture::new(engine, 32768);
                fixture.mode(mode);
                let (task, _) = fixture.add_with_plan("source", kind, false);
                let (output, report) = fixture.run();
                assert!(
                    output.status.success(),
                    "{report}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(report["semantic_calls"], 1);
                assert_eq!(fixture.calls().len(), 1);
                assert_eq!(fixture.calls()[0]["kind"], "whole-section");
                assert!(!fixture.root().join("vault/.lorekeeper/work").exists());
                let status = fixture.json(&["queue", "status", "--json"]);
                assert!(
                    status["data"]["tasks"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["task_id"] == task.task_id && entry["status"] == "done")
                );
                if *mode == "empty" {
                    let raw = std::fs::read_to_string(
                        fixture.root().join("vault").join(&task.target.vault_path),
                    )
                    .unwrap();
                    let page = lk_vault::parse_page(&raw).unwrap();
                    let heading = task.target.anchor.strip_prefix("## ").unwrap();
                    assert!(
                        lk_vault::section_body(&page.body, heading)
                            .unwrap()
                            .trim()
                            .is_empty()
                    );
                }
                let (_, repeated) = fixture.run();
                assert_eq!(repeated["semantic_calls"], 0);
            }
        }
    }
}

#[test]
fn whole_section_actions_defer_unchanged_requests_and_allow_independent_publication() {
    for mode in ["needs-action", "section-boundary"] {
        let fixture = Fixture::new("codex", 32768);
        fixture.mode(mode);
        let (task, _) = fixture.add_with_plan("a", TaskKind::Summarize, false);
        let (output, report) = fixture.run();
        assert!(!output.status.success());
        assert_eq!(report["semantic_calls"], 1);
        let (_, repeated) = fixture.run();
        assert_eq!(repeated["semantic_calls"], 0);
        fixture.mode("complete");
        let (other, _) = fixture.add_with_plan("b", TaskKind::Summarize, false);
        let (output, report) = fixture.run();
        assert!(!output.status.success(), "blocked a must remain incomplete");
        assert_eq!(report["semantic_calls"], 1);
        let status = fixture.json(&["queue", "status", "--json"]);
        for (id, expected) in [(task.task_id, "current"), (other.task_id, "done")] {
            assert!(
                status["data"]["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["task_id"] == id && entry["status"] == expected)
            );
        }
    }
}

#[test]
fn whole_sections_reject_malformed_forged_changed_and_oversized_results() {
    let engine = "codex";
    for mode in [
        "malformed",
        "forged-guards",
        "changed-target",
        "oversized",
        "exit",
    ] {
        let fixture = Fixture::new(engine, 32768);
        let (task, _) = fixture.add_with_plan("source", TaskKind::Summarize, false);
        fixture.mode(mode);
        let (output, report) = fixture.run();
        assert!(!output.status.success(), "{engine}/{mode}: {report}");
        // A changed target is prepared again, once per run.
        let calls = if mode == "changed-target" { 2 } else { 1 };
        assert_eq!(report["semantic_calls"], calls, "{engine}/{mode}: {report}");
        let status = fixture.json(&["queue", "status", "--json"]);
        assert!(
            !status["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["task_id"] == task.task_id && entry["status"] == "done")
        );
        assert!(
            !fixture
                .root()
                .join("vault/.lorekeeper/queue/section-actions")
                .exists()
        );
    }
}

#[test]
fn whole_section_actions_reconsider_changed_inputs_and_refuse_corruption() {
    let fixture = Fixture::new("codex", 32768);
    let (task, _) = fixture.add_with_plan("source", TaskKind::Summarize, false);
    fixture.mode("needs-action");
    let (_, report) = fixture.run();
    assert_eq!(report["semantic_calls"], 1);
    let store = fixture
        .root()
        .join("vault/.lorekeeper/queue/section-actions");
    let action = std::fs::read_dir(&store)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(&action, "{}").unwrap();
    let (output, report) = fixture.run();
    assert!(!output.status.success());
    assert_eq!(report["semantic_calls"], 0);
    assert_eq!(std::fs::read_to_string(&action).unwrap(), "{}");
    std::fs::remove_file(&action).unwrap();
    let (_, report) = fixture.run();
    assert_eq!(report["semantic_calls"], 1);
    let page = fixture.root().join("vault").join(&task.target.vault_path);
    let raw = std::fs::read_to_string(&page).unwrap();
    std::fs::write(&page, format!("{raw}\nA changed source observation.\n")).unwrap();
    fixture.mode("complete");
    let (output, report) = fixture.run();
    assert!(output.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 1);
    assert_eq!(std::fs::read_dir(store).unwrap().count(), 0);
}

#[test]
fn whole_section_action_retention_preserves_pending_and_removes_unreferenced_receipts() {
    let fixture = Fixture::new("codex", 32768);
    fixture.add_with_plan("source", TaskKind::Summarize, false);
    fixture.mode("needs-action");
    fixture.run();
    let store = fixture
        .root()
        .join("vault/.lorekeeper/queue/section-actions");
    let before = std::fs::read_dir(&store)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let raw = std::fs::read(&before).unwrap();
    let output = fixture
        .command()
        .args(["queue", "prune", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(std::fs::read(&before).unwrap(), raw);
    let output = fixture.command().args(["queue", "prune"]).output().unwrap();
    assert!(output.status.success());
    assert_eq!(std::fs::read(&before).unwrap(), raw);
    std::fs::remove_file(fixture.root().join("vault/.lorekeeper/queue/source.jsonl")).unwrap();
    let calls = fixture.calls().len();
    let output = fixture
        .command()
        .args(["queue", "prune", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("[dry-run] would prune 1 unreferenced whole-section action receipt(s)")
    );
    assert_eq!(std::fs::read(&before).unwrap(), raw);
    assert_eq!(fixture.calls().len(), calls);
    let output = fixture.command().args(["queue", "prune"]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!before.exists());
}

#[test]
fn a_section_no_route_can_answer_defers_before_any_call_without_blocking_independent_work() {
    let fixture = Fixture::new("codex", 32768);
    let (blocked, _) = fixture.add_with_plan("a", TaskKind::Summarize, false);
    let (independent, _) = fixture.add_with_plan("b", TaskKind::Summarize, false);
    let reviews = fixture.root().join("vault/wiki/explorations");
    std::fs::create_dir_all(&reviews).unwrap();
    std::fs::write(reviews.join("large-review.md"), format!(
        "---\ntype: exploration\ntitle: Large review\nreview:\n  status: unresolved\n  subjects: [{}]\n---\n# Large review\n{}\n", blocked.target.vault_path, "Scoped review evidence. ".repeat(2000)
    )).unwrap();
    let target_before = std::fs::read(
        fixture
            .root()
            .join("vault")
            .join(&blocked.target.vault_path),
    )
    .unwrap();
    let (output, report) = fixture.run();
    assert!(
        !output.status.success(),
        "capacity remains incomplete: {report}"
    );
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert!(
        !fixture.root().join("vault/.lorekeeper/work").exists(),
        "a section neither route can answer saves no Work"
    );
    assert_eq!(
        std::fs::read(
            fixture
                .root()
                .join("vault")
                .join(&blocked.target.vault_path)
        )
        .unwrap(),
        target_before
    );
    let status = fixture.json(&["queue", "status", "--json"]);
    for (id, expected) in [(blocked.task_id, "current"), (independent.task_id, "done")] {
        assert!(
            status["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["task_id"] == id && entry["status"] == expected),
            "{status}"
        );
    }
    assert!(
        report["queue_deferred"]
            .as_array()
            .unwrap()
            .iter()
            .any(|deferred| {
                deferred["target"] == blocked.target.vault_path.as_str()
                    && deferred["reasons"][0]
                        .as_str()
                        .is_some_and(|reason| reason.contains("smallest bounded finalizer request"))
            }),
        "{report}"
    );
}

#[test]
fn section_finalizers_use_typed_bodies_and_resume_saved_work_on_both_hosts() {
    for engine in ["codex", "claude-code"] {
        for kind in [
            TaskKind::Summarize,
            TaskKind::RefineEvents,
            TaskKind::IdentifyThemes,
        ] {
            let fixture = Fixture::new(engine, 32768);
            let (task, plan) = fixture.add("source", kind);
            let plan_before = std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap();
            let (output, report) = fixture.run();
            assert!(
                output.status.success(),
                "{report}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(report["semantic_calls"], 2);
            assert_eq!(
                fixture
                    .calls()
                    .iter()
                    .filter(|c| c["kind"] == "finalize-section")
                    .count(),
                1
            );
            let steps = report["work_steps"].as_array().unwrap();
            let step = steps.iter().find(|s| s["role"] == "finalizer").unwrap();
            assert_eq!(step["outcome"], "staged");
            assert!(step["request_json_bytes"].as_u64().unwrap() <= 32768);
            assert!(step["result_json_bytes"].as_u64().unwrap() > 0);
            assert!(step["revalidation_record_duration_ms"].is_number());
            assert_eq!(
                std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap(),
                plan_before
            );
            assert!(fixture.work_path(&plan, "publication.json").exists());
            assert!(
                std::fs::read(fixture.work_path(&plan, "final.json"))
                    .unwrap()
                    .len()
                    <= 1024
            );
            let status = fixture.json(&["queue", "status", "--json"]);
            assert!(
                status["data"]["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["task_id"] == task.task_id && t["status"] == "done")
            );
            let request: Value = serde_json::from_slice(
                &std::fs::read(fixture.root().join("last-finalization.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                request["work"]["output"]["source_questions"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            let (_, report) = fixture.run();
            assert_eq!(report["semantic_calls"], 0);
        }
    }
}

#[test]
fn quiescent_operational_changes_resume_paid_nodes_but_active_changes_refuse_publication() {
    let engine = "codex";
    let fixture = Fixture::new(engine, 32768);
    let original = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        original.replace("max_calls: 2", "max_calls: 1"),
    )
    .unwrap();
    let (_, plan) = fixture.add("source", TaskKind::Summarize);
    let before = std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap();
    let (output, first) = fixture.run();
    assert!(!output.status.success());
    assert_eq!(first["semantic_calls"], 1);
    assert_eq!(fixture.calls()[0]["kind"], "inspect");
    std::fs::write(
        &fixture.config,
        original
            .replace(
                "max_calls: 2",
                "max_calls: 3, max_parallel: 2, max_screening_batches: 1",
            )
            .replace("timeout_seconds: 30", "timeout_seconds: 60"),
    )
    .unwrap();
    let replanned = fixture.json(&[
        "work",
        "plan",
        "--task-id",
        plan["subject"]["task_id"].as_str().unwrap(),
    ]);
    assert_eq!(replanned["work_id"], plan["work_id"]);
    let (output, second) = fixture.run();
    assert!(output.status.success(), "{second}");
    assert_eq!(second["semantic_calls"], 1);
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|call| call["kind"] == "inspect")
            .count(),
        1
    );
    assert_eq!(
        std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap(),
        before
    );
    assert!(fixture.work_path(&plan, "publication.json").exists());

    let fixture = Fixture::new(engine, 32768);
    let (_, plan) = fixture.add("active", TaskKind::Summarize);
    fixture.mode("changed-operational-config");
    let (output, report) = fixture.run();
    assert!(!output.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 2);
    assert!(!fixture.work_path(&plan, "seal.json").exists());
    assert!(!fixture.work_path(&plan, "publication.json").exists());
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("configuration changed"))),
        "{report}"
    );
}

#[test]
fn native_section_records_use_the_verified_vault_owner_through_a_root_alias() {
    let fixture = Fixture::new("codex", 32768);
    std::os::unix::fs::symlink(
        fixture.root().join("vault"),
        fixture.root().join("vault-alias"),
    )
    .unwrap();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("root: vault", "root: vault-alias"),
    )
    .unwrap();
    let (task, plan) = fixture.add("source", TaskKind::Summarize);
    let before = std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap();
    let (output, report) = fixture.run();
    assert!(
        output.status.success(),
        "{report}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report["semantic_calls"], 2);
    assert_eq!(
        std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap(),
        before
    );
    assert!(fixture.work_path(&plan, "publication.json").exists());
    let status = fixture.json(&["queue", "status", "--json"]);
    assert!(
        status["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["task_id"] == task.task_id && entry["status"] == "done")
    );
}

#[test]
fn needs_action_retries_spend_no_calls_and_do_not_starve_independent_work() {
    let fixture = Fixture::new("codex", 32768);
    let (_, blocked) = fixture.add("a-blocked", TaskKind::Summarize);
    fixture.mode("needs-action");
    std::fs::write(
        fixture.root().join("blocked-work"),
        blocked["work_id"].as_str().unwrap(),
    )
    .unwrap();
    let (_, independent) = fixture.add("z-independent", TaskKind::Summarize);
    for _ in 0..4 {
        fixture.run();
    }
    assert!(
        fixture
            .work_path(&blocked, "finalization-action.json")
            .exists()
    );
    assert!(!fixture.work_path(&blocked, "seal.json").exists());
    assert!(fixture.work_path(&independent, "publication.json").exists());
    let calls = fixture.calls().len();
    let (output, report) = fixture.run();
    assert!(!output.status.success());
    assert_eq!(report["semantic_calls"], 0);
    assert_eq!(fixture.calls().len(), calls);
    assert!(
        report["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "queue dependencies")
    );
    let receipt = fixture.work_path(&blocked, "finalization-action.json");
    let original = std::fs::read(&receipt).unwrap();
    std::fs::write(&receipt, "{}").unwrap();
    let (output, report) = fixture.run();
    assert!(!output.status.success());
    assert_eq!(report["semantic_calls"], 0);
    assert_eq!(std::fs::read(&receipt).unwrap(), b"{}");
    std::fs::write(receipt, original).unwrap();
}

#[test]
fn rejected_structured_finalizers_never_fall_back_or_mark_completion() {
    for engine in ["codex", "claude-code"] {
        for mode in [
            "malformed",
            "forged-guards",
            "oversized",
            "section-boundary",
            "changed-target",
            "exit",
            "cancel",
        ] {
            let fixture = Fixture::new(engine, 32768);
            let (_, plan) = fixture.add("source", TaskKind::Summarize);
            fixture.mode(mode);
            let (output, report) = fixture.run();
            assert!(!output.status.success(), "{mode}: {report}");
            assert_eq!(report["semantic_calls"], 2, "{mode}: {report}");
            assert!(!fixture.work_path(&plan, "seal.json").exists(), "{mode}");
            assert_eq!(
                fixture
                    .work_path(&plan, "finalization-action.json")
                    .exists(),
                mode == "section-boundary",
                "{mode}"
            );
            assert!(!fixture.work_path(&plan, "final.json").exists(), "{mode}");
            // Codex reads only its result file, so printed text leaves it without an answer.
            let answerless = mode == "exit" || (engine == "codex" && mode == "malformed");
            assert_eq!(
                fixture
                    .root()
                    .join("vault/.lorekeeper/queue/generation-rejections")
                    .exists(),
                mode == "forged-guards" || answerless,
                "{mode}"
            );
            // A held needs-action stays zero-call; a run without admissible work probes an
            // unanswered hold once.
            let probes = usize::from(answerless);
            // A result object that breaks its contract is its task's rejection; output that is
            // no result object, or over its allowance, stops the run.
            if matches!(mode, "section-boundary" | "forged-guards") || answerless {
                assert_eq!(report["halted"], false, "{report}");
                let (_, again) = fixture.run();
                assert_eq!(again["semantic_calls"], probes, "{again}");
            } else if mode != "cancel" {
                assert_eq!(report["halted"], mode != "changed-target", "{report}");
            }
            assert_eq!(fixture.calls().len(), 2 + probes);
            let step = report["work_steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|step| step["role"] == "finalizer")
                .unwrap();
            assert_eq!(
                step["outcome"],
                if mode == "cancel" {
                    "cancelled"
                } else if matches!(mode, "exit" | "malformed" | "oversized") {
                    "failed"
                } else if mode == "changed-target" {
                    "inputs-changed"
                } else {
                    "rejected"
                },
                "{engine}/{mode}: {report}"
            );
        }
    }
}

#[test]
fn changed_complete_observations_reconsider_an_old_action() {
    let fixture = Fixture::new("codex", 32768);
    let (_, plan) = fixture.add("source", TaskKind::Summarize);
    fixture.mode("needs-action");
    fixture.run();
    let id = plan["work_id"].as_str().unwrap();
    let receipt = fixture.work_path(&plan, "finalization-action.json");
    let original = std::fs::read(&receipt).unwrap();
    let (_, report) = fixture.run();
    assert_eq!(report["semantic_calls"], 0);
    let completed = fixture.json(&["work", "result", id]);
    let mut output = completed["output"].clone();
    output["summary"] =
        json!("Explicitly corrected guarded observation; deployment remains unverified.");
    let path = fixture.root().join("corrected-observation.json");
    std::fs::write(&path, serde_json::to_vec(&output).unwrap()).unwrap();
    fixture.json(&["work", "record", "--file", path.to_str().unwrap()]);
    fixture.mode("complete");
    let (run, report) = fixture.run();
    assert!(run.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 1);
    assert!(fixture.work_path(&plan, "publication.json").exists());
    assert_eq!(std::fs::read(receipt).unwrap(), original);
}

#[test]
fn explicitly_finished_work_restages_before_considering_old_action_receipts() {
    let fixture = Fixture::new("codex", 32768);
    let (task, plan) = fixture.add("source", TaskKind::Summarize);
    fixture.mode("needs-action");
    fixture.run();
    let id = plan["work_id"].as_str().unwrap();
    let completed = fixture.json(&["work", "result", id]);
    let result = lk_queue::SectionResult {
        context_revision: None,
        task_id: task.task_id,
        cache_hash: task.cache_hash,
        target_revision: completed["context"]["subject"]["target_revision"]
            .as_str()
            .unwrap()
            .into(),
        body: "명시적 검수에서 원문의 제안과 확인되지 않은 배포 상태를 보존했다.".into(),
    };
    let path = fixture.root().join("explicit-result.json");
    std::fs::write(&path, serde_json::to_vec(&result).unwrap()).unwrap();
    let staged = fixture.json(&["work", "finish", id, "--file", path.to_str().unwrap()]);
    std::fs::remove_file(
        fixture
            .root()
            .join("vault")
            .join(staged["staged_result"].as_str().unwrap()),
    )
    .unwrap();
    let (run, report) = fixture.run();
    assert!(run.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 0);
    assert!(fixture.work_path(&plan, "publication.json").exists());
}

#[test]
fn known_processing_blockers_remain_incomplete_without_a_finalizer_call() {
    let fixture = Fixture::new("codex", 32768);
    let (_, plan) = fixture.add("source", TaskKind::Summarize);
    fixture.mode("unresolved");
    for _ in 0..2 {
        let (run, report) = fixture.run();
        assert!(!run.status.success(), "{report}");
    }
    assert_eq!(fixture.calls().len(), 1);
    assert!(!fixture.work_path(&plan, "seal.json").exists());
    assert!(
        !fixture
            .work_path(&plan, "finalization-action.json")
            .exists()
    );
}

#[test]
fn a_refinement_reply_without_an_entry_for_each_event_is_rejected_before_sealing() {
    let fixture = Fixture::new("codex", 32768);
    let (_, plan) = fixture.add("events", TaskKind::RefineEvents);
    fixture.mode("missing-event");
    let (output, report) = fixture.run();
    assert!(!output.status.success(), "{report}");
    assert!(!fixture.work_path(&plan, "seal.json").exists());
}

#[test]
fn a_section_whose_finalizer_cannot_fit_spends_no_call() {
    let fixture = Fixture::new("codex", 4096);
    let (_, plan) = fixture.add("source", TaskKind::Summarize);
    let (output, report) = fixture.run();
    assert!(!output.status.success(), "{report}");
    assert_eq!(report["semantic_calls"], 0, "{report}");
    assert!(fixture.calls().is_empty());
    assert!(
        report["queue_deferred"][0]["reasons"][0]
            .as_str()
            .is_some_and(|reason| reason.contains("smallest finalizer request")),
        "{report}"
    );
    assert!(fixture.work_path(&plan, "plan.json").exists());
    assert!(!fixture.work_path(&plan, "seal.json").exists());
}

#[test]
fn inspection_actions_retain_unfinished_work_skip_unchanged_calls_and_publish_independent_sections()
{
    let fixture = Fixture::new("codex", 32768);
    let (task, plan) = fixture.add("a", TaskKind::Summarize);
    let before = std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap();
    fixture.mode("inspection-action");
    let (output, report) = fixture.run();
    assert!(!output.status.success());
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 1, "{report}");
    assert!(fixture.work_path(&plan, "inspection-actions.json").exists());
    let status = fixture.json(&["work", "status", plan["work_id"].as_str().unwrap()]);
    assert_eq!(status["completed"], 0);
    assert_eq!(status["complete"], false);
    assert_eq!(
        std::fs::read(fixture.work_path(&plan, "plan.json")).unwrap(),
        before
    );
    let (_, repeated) = fixture.run();
    assert_eq!(repeated["semantic_calls"], 0, "{repeated}");
    assert_eq!(repeated["halted"], false);
    fixture.mode("complete");
    let (other, _) = fixture.add_with_plan("b", TaskKind::Summarize, false);
    let (_, independent) = fixture.run();
    assert_eq!(independent["semantic_calls"], 1, "{independent}");
    assert_eq!(independent["halted"], false);
    let status = fixture.json(&["queue", "status", "--json"]);
    for (id, expected) in [(task.task_id, "current"), (other.task_id, "done")] {
        assert!(
            status["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["task_id"] == id && row["status"] == expected),
            "{status}"
        );
    }
    let raw = fixture.command().args(["queue", "check"]).output().unwrap();
    let receipts: Value = serde_json::from_slice(&raw.stdout).unwrap();
    assert_eq!(receipts["data"]["pending_mutation"], false);
}

#[test]
fn inspection_actions_and_evidence_reject_forged_stale_empty_and_hold_damaged_states() {
    let engine = "codex";
    for mode in [
        "inspection-action-wrong-id",
        "inspection-action-drift",
        "empty-inspection-evidence",
    ] {
        let fixture = Fixture::new(engine, 32768);
        let (_, plan) = fixture.add("source", TaskKind::Summarize);
        fixture.mode(mode);
        let (_, report) = fixture.run();
        let authored = mode == "empty-inspection-evidence";
        // An external edit during the inspection discards its reply and replans; no
        // action is recorded for the old request and the run is not halted.
        assert_eq!(report["halted"], false, "{engine}/{mode}: {report}");
        assert!(!fixture.work_path(&plan, "inspection-actions.json").exists());
        let rejection = fixture.work_path(&plan, "observation-rejections.json");
        if authored {
            let raw = std::fs::read(&rejection).unwrap();
            let value: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(value["schema"], "observation-rejections-v2");
            assert!(
                value["entries"]
                    .as_object()
                    .unwrap()
                    .values()
                    .any(|entry| entry["violation"]["kind"] == "empty")
            );
            let (_, held) = fixture.run();
            assert_eq!(held["halted"], false, "{held}");
            assert_eq!(held["semantic_calls"], 0);
            assert_eq!(held["retained_progress"]["action_receipts"], 0);
            assert_eq!(std::fs::read(&rejection).unwrap(), raw);
        } else {
            assert!(!rejection.exists());
            if mode == "inspection-action-wrong-id" {
                let attempt = fixture.work_path(&plan, "inspection-timeouts.json");
                let raw = std::fs::read(&attempt).unwrap();
                let (_, held) = fixture.run();
                assert_eq!(held["semantic_calls"], 0, "{held}");
                assert_eq!(held["halted"], false, "{held}");
                assert_eq!(std::fs::read(attempt).unwrap(), raw);
            }
        }
        if mode != "inspection-action-drift" {
            let status = fixture.json(&["work", "status", plan["work_id"].as_str().unwrap()]);
            assert_eq!(status["completed"], 0);
        }
    }
    let fixture = Fixture::new(engine, 32768);
    let (_, plan) = fixture.add("source", TaskKind::Summarize);
    std::fs::write(fixture.work_path(&plan, "inspection-actions.json"), "[]").unwrap();
    let (_, report) = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert_eq!(report["semantic_calls"], 0);
    assert!(report.to_string().contains("hold record"), "{report}");
}

#[test]
fn an_oversized_observation_is_condensed_while_it_shrinks_without_blocking_independent_work() {
    for (mode, compacts) in [
        ("oversized-inspection", false),
        ("compactable-inspection", true),
    ] {
        let fixture = Fixture::new("codex", 32768);
        let config = std::fs::read_to_string(&fixture.config).unwrap();
        std::fs::write(
            &fixture.config,
            config.replace("max_calls: 2", "max_calls: 6"),
        )
        .unwrap();
        let (_, blocked) = fixture.add("a-blocked", TaskKind::Summarize);
        let plan = std::fs::read(fixture.work_path(&blocked, "plan.json")).unwrap();
        let (_, ready) = fixture.add("z-independent", TaskKind::Summarize);
        fixture.mode(mode);
        let (_, report) = fixture.run();
        assert_eq!(report["halted"], false, "{mode}: {report}");
        assert!(
            fixture.work_path(&ready, "publication.json").exists(),
            "{mode}: {report}"
        );
        assert!(!fixture.work_path(&blocked, "seal.json").exists());
        assert_eq!(
            std::fs::read(fixture.work_path(&blocked, "plan.json")).unwrap(),
            plan
        );
        let receipt = fixture.work_path(&blocked, "inspection-actions.json");
        let action: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(action["schema"], "inspection-actions-v2");
        let (node, action) = action["actions"]
            .as_object()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        let capacity = &action["capacity"];
        assert!(capacity["actual_bytes"].as_u64() > capacity["max_bytes"].as_u64());
        let compactions = fixture.work_path(&blocked, "inspection-compactions.json");
        let stored: Value = serde_json::from_slice(&std::fs::read(&compactions).unwrap()).unwrap();
        assert_eq!(
            stored["nodes"][node]["previous_reply_bytes"], capacity["actual_bytes"],
            "{mode}: the refused answer is the draft of its compaction"
        );
        assert_eq!(stored["nodes"][node]["draft"]["summary"], "x".repeat(2048));
        assert!(
            !fixture
                .work_path(&blocked, &format!("nodes/{node}.json"))
                .exists()
        );

        let calls = fixture.calls().len();
        fixture.run();
        let asked = fixture.calls()[calls..]
            .iter()
            .filter(|call| call["kind"] != "finalize-section" && call["node_id"] == node.as_str())
            .map(|call| (call["compaction"].clone(), call["draft"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            asked,
            [(json!(true), json!(true))],
            "{mode}: the node is asked once more to condense its draft"
        );
        if compacts {
            assert!(
                fixture
                    .work_path(&blocked, &format!("nodes/{node}.json"))
                    .exists()
            );
            fixture.run();
            assert!(
                fixture.work_path(&blocked, "publication.json").exists(),
                "{mode}: the compacted observation completes its Work"
            );
            continue;
        }
        // The condensation shrank, so its answer is the next draft; one no shorter holds it.
        let condensed: Value =
            serde_json::from_slice(&std::fs::read(&compactions).unwrap()).unwrap();
        assert_eq!(condensed["nodes"][node]["condensations"], 1);
        assert!(
            condensed["nodes"][node]["previous_reply_bytes"].as_u64()
                < stored["nodes"][node]["previous_reply_bytes"].as_u64()
        );
        let calls = fixture.calls().len();
        fixture.run();
        assert_eq!(
            fixture.calls()[calls..]
                .iter()
                .filter(|call| call["node_id"] == node.as_str())
                .count(),
            1,
            "{mode}: the shorter draft is condensed once more"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&compactions).unwrap()).unwrap(),
            condensed,
            "the held compaction request stays the one asked"
        );
        let raw = std::fs::read(&receipt).unwrap();
        let calls = fixture.calls().len();
        let (_, report) = fixture.run();
        assert_eq!(report["halted"], false, "{report}");
        assert_eq!(report["semantic_calls"], 0, "{report}");
        assert_eq!(fixture.calls().len(), calls);
        assert_eq!(std::fs::read(&receipt).unwrap(), raw);
        let mut corrupted: Value = serde_json::from_slice(&raw).unwrap();
        corrupted["actions"][node]["capacity"]["actual_bytes"] = json!(1);
        std::fs::write(&receipt, serde_json::to_vec(&corrupted).unwrap()).unwrap();
        let (_, report) = fixture.run();
        assert_eq!(report["halted"], false, "{report}");
        assert!(report.to_string().contains("hold record"), "{report}");
        assert_eq!(fixture.calls().len(), calls);
    }
}

#[test]
fn oversized_observation_refuses_to_bind_a_changed_request() {
    let fixture = Fixture::new("codex", 32768);
    let (_, blocked) = fixture.add("a-blocked", TaskKind::Summarize);
    fixture.mode("oversized-inspection-drift");
    let (_, report) = fixture.run();
    assert_eq!(report["halted"], false, "{report}");
    assert!(
        !fixture
            .work_path(&blocked, "inspection-actions.json")
            .exists()
    );
    assert!(!fixture.work_path(&blocked, "seal.json").exists());
}
