use super::*;
use serde_json::{Value, json};

fn install_response(fixture: &Fixture, engine: &str, output: &str, exit: i32) {
    let version = if engine == "codex" {
        "codex-cli 0.164.0"
    } else {
        "2.1.311 (Claude Code)"
    };
    let script = format!(
        "#!/usr/bin/env python3\nimport sys\nif sys.argv[1:]==['--version']:\n print({version:?});raise SystemExit()\nif sys.argv[-3:]==['mcp','list','--json']:\n print('[]');raise SystemExit()\nsys.stdin.read()\nprint({})\nraise SystemExit({exit})\n",
        serde_json::to_string(output).unwrap()
    );
    std::fs::write(fixture.root().join("agent executable"), script).unwrap();
}

fn assert_no_semantic_record(
    fixture: &Fixture,
    output: &std::process::Output,
    job: &Value,
    halted: bool,
) {
    assert!(!output.status.success());
    assert_eq!(job["halted"], halted, "{job}");
    assert_eq!(job["cancelled"], false, "{job}");
    assert_eq!(job["budget_exhausted"], false, "{job}");
    assert!(
        !serde_json::to_string(job)
            .unwrap()
            .contains("PRIVATE_CANARY")
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("PRIVATE_CANARY"));
    let step = &job["work_steps"][0];
    assert!(step["result_json_bytes"].is_null(), "{job}");
    let directory = fixture
        .root()
        .join("vault/.lorekeeper/work")
        .join(step["work_id"].as_str().unwrap());
    let mut files = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    files.sort();
    let mut expected = vec![std::ffi::OsString::from("plan.json")];
    if !halted {
        expected.insert(0, std::ffi::OsString::from("inspection-timeouts.json"));
        let attempt: Value = serde_json::from_slice(
            &std::fs::read(directory.join("inspection-timeouts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            attempt["entries"][step["node_id"].as_str().unwrap()]["kind"],
            "failed"
        );
    }
    assert_eq!(files, expected);
}

#[test]
fn failed_structured_hosts_retain_safe_diagnostics_without_adopting_the_reply() {
    for engine in ["codex", "claude-code"] {
        for success_looking in [false, true] {
            let fixture = bounded_audit_fixture(engine, 4, RECORD_BOUNDED_AUDIT);
            let native = json!({"status":"needs-action","observation":null,"action":{"reason":"PRIVATE_CANARY_BODY"}});
            let response = if engine == "claude-code" {
                if success_looking {
                    json!({"type":"result","subtype":"success","is_error":false,"structured_output":native})
                } else {
                    json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["PRIVATE_CANARY_ERROR"],"result":"PRIVATE_CANARY_RESULT","session_id":"PRIVATE_CANARY_SESSION"})
                }
            } else if success_looking {
                native
            } else {
                json!({"error":{"message":"PRIVATE_CANARY_ERROR"},"unknown":"PRIVATE_CANARY_UNKNOWN"})
            };
            let raw = serde_json::to_string(&response).unwrap();
            install_response(&fixture, engine, &raw, 1);
            let (output, job) = fixture.run("knowledge");
            assert_no_semantic_record(&fixture, &output, &job, false);
            assert_eq!(job["semantic_calls"], 1);
            let step = &job["work_steps"][0];
            assert_eq!(step["outcome"], "failed");
            let failure = &step["host_failure"];
            assert_eq!(failure["engine"], engine);
            assert_eq!(failure["phase"], "invocation");
            assert_eq!(failure["exit_code"], 1);
            assert_eq!(failure["stdout_capture"], "complete");
            assert_eq!(failure["stdout_format"], "json");
            assert_eq!(failure["stdout_bytes"], raw.len() + 1);
            if engine == "claude-code" {
                assert_eq!(failure["message_type"]["recognized"], "result");
                assert_eq!(
                    failure["subtype"]["recognized"],
                    if success_looking {
                        "success"
                    } else {
                        "error_during_execution"
                    }
                );
            }
        }
    }
}

#[test]
fn invalid_success_exit_responses_are_summarized_without_semantic_results() {
    for engine in ["codex", "claude-code"] {
        let fixture = bounded_audit_fixture(engine, 4, RECORD_BOUNDED_AUDIT);
        let raw = if engine == "claude-code" {
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["PRIVATE_CANARY_ERROR"]}"#
        } else {
            "PRIVATE_CANARY_NOT_JSON"
        };
        install_response(&fixture, engine, raw, 0);
        let (output, job) = fixture.run("knowledge");
        assert_no_semantic_record(&fixture, &output, &job, false);
        assert_eq!(job["semantic_calls"], 1);
        let failure = &job["work_steps"][0]["host_failure"];
        assert_eq!(failure["phase"], "response");
        assert_eq!(failure["exit_code"], 0);
        assert_eq!(failure["stdout_capture"], "complete");
        assert_eq!(
            failure["stdout_format"],
            if engine == "claude-code" {
                "json"
            } else {
                "invalid-json"
            }
        );
    }
}

#[test]
fn failed_version_preflight_is_distinct_from_a_semantic_attempt() {
    for (engine, exit) in [
        ("codex", 0),
        ("codex", 1),
        ("claude-code", 0),
        ("claude-code", 1),
    ] {
        let fixture = bounded_audit_fixture(engine, 4, RECORD_BOUNDED_AUDIT);
        let path = fixture.root().join("agent executable");
        let raw=std::fs::read_to_string(&path).unwrap().replace(
            "if [ \"$1\" = --version ]; then",
            &format!("if [ \"$1\" = --version ]; then printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"errors\":[\"PRIVATE_CANARY_ERROR\"]}}'; exit {exit};"),
        );
        std::fs::write(path, raw).unwrap();
        let (output, job) = fixture.run("knowledge");
        assert_no_semantic_record(&fixture, &output, &job, true);
        assert_eq!(job["semantic_calls"], 0);
        let step = &job["work_steps"][0];
        assert!(step["agent_duration_ms"].is_null());
        assert_eq!(step["host_failure"]["phase"], "version-preflight");
        assert_eq!(
            step["host_failure"]["subtype"]["recognized"],
            "error_during_execution"
        );
        assert_eq!(step["host_failure"]["exit_code"], exit);
    }
}

/// Replaces what the fake Codex of `fixture` answers to `mcp list --json`, and has it record each
/// read-only call with the directory it runs in.
fn list_servers(fixture: &Fixture, answer: &str) {
    let path = fixture.root().join("agent executable");
    let script = std::fs::read_to_string(&path).unwrap();
    assert_eq!(script.matches("printf '[]'; exit").count(), 1);
    let script = script.replace("printf '[]'; exit", answer).replacen(
        '\n',
        "\ncase \"$*\" in *read-only*) printf '%s %s\\n' \"$(pwd -P)\" \"$*\" >> \"$TEST_EXECUTION_ROOT/read-only-calls\" ;; esac\n",
        1,
    );
    std::fs::write(path, script).unwrap();
}

#[test]
fn a_read_only_codex_call_turns_off_the_servers_listed_where_it_runs() {
    for (fixture, expected) in [
        (
            super::audit_screening::fixture("codex", 1, "not-selected", false, RECORD_AUDIT),
            r#"-c mcp_servers={"vault server"={enabled=false}}"#,
        ),
        (
            bounded_audit_fixture("codex", 4, RECORD_BOUNDED_AUDIT),
            r#"-c mcp_servers={"user.server"={enabled=false}}"#,
        ),
    ] {
        list_servers(
            &fixture,
            r#"case "$(pwd -P)" in
                */vault) printf '[{"name":"vault server","enabled":true}]' ;;
                *) printf '[{"name":"user.server","enabled":true},{"name":"unused","enabled":false}]' ;;
            esac; exit"#,
        );
        fixture.run("knowledge");
        let calls = std::fs::read_to_string(fixture.root().join("read-only-calls")).unwrap();
        assert!(
            calls.lines().all(|call| call.contains(expected)),
            "{expected}: {calls}"
        );
    }
}

#[test]
fn a_codex_host_whose_servers_cannot_be_listed_is_sent_no_call() {
    let fixture = bounded_audit_fixture("codex", 4, RECORD_BOUNDED_AUDIT);
    list_servers(
        &fixture,
        r#"printf '[{"name":"tool","env":{"TOKEN":"PRIVATE_CANARY_ERROR"}}]'; exit"#,
    );
    let (output, job) = fixture.run("knowledge");
    assert_no_semantic_record(&fixture, &output, &job, true);
    assert_eq!(job["semantic_calls"], 0);
    assert_eq!(job["work_steps"][0]["host_failure"]["phase"], "mcp-listing");
}
