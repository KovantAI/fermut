use super::*;

#[test]
fn write_message_emits_one_newline_terminated_json_line() {
    let mut buf = Vec::new();
    write_message(&mut buf, &json!({"id": 1})).unwrap();
    assert_eq!(buf, b"{\"id\":1}\n");
}

#[test]
fn initialize_echoes_client_protocol_version() {
    let params = json!({"protocolVersion": "2024-11-05"});
    let r = initialize(&params);
    assert_eq!(r["protocolVersion"], "2024-11-05");
    assert_eq!(r["serverInfo"]["name"], "fermut");
    assert!(r["capabilities"]["tools"].is_object());
}

#[test]
fn initialize_falls_back_to_default_version() {
    let r = initialize(&json!({}));
    assert_eq!(r["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
}

#[test]
fn tools_list_advertises_every_tool() {
    let tools = tool_definitions();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "fermut_run",
        "fermut_next",
        "fermut_explain",
        "fermut_score",
        "fermut_list_survivors",
        "fermut_doctor",
        "fermut_baseline",
        "fermut_coverage",
    ] {
        assert!(names.contains(&expected), "missing tool {expected}");
    }
}

#[test]
fn fermut_run_advertises_max_time() {
    // The budget flag must be reachable over MCP, not just the CLI.
    let run = tool_definitions()
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "fermut_run")
        .unwrap()
        .clone();
    assert_eq!(
        run["inputSchema"]["properties"]["max_time"]["type"], "integer",
        "fermut_run must expose an integer max_time"
    );
    assert_eq!(
        run["inputSchema"]["properties"]["mutants"]["items"]["type"], "string",
        "fermut_run must take a list of mutant selectors"
    );
}

#[test]
fn every_tool_has_object_input_schema() {
    for t in tool_definitions().as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object", "tool {}", t["name"]);
    }
}

#[test]
fn dispatch_unknown_method_is_method_not_found() {
    let err = dispatch("bogus/method", &json!({})).unwrap_err();
    assert_eq!(err.code, -32601);
}

#[test]
fn dispatch_ping_is_empty_object() {
    assert_eq!(dispatch("ping", &json!({})).unwrap(), json!({}));
}

#[test]
fn tools_call_requires_name() {
    let err = tools_call(&json!({"arguments": {}})).unwrap_err();
    assert_eq!(err.code, -32602);
}

#[test]
fn tools_call_unknown_tool_is_invalid_params() {
    let err = tools_call(&json!({"name": "fermut_nope", "arguments": {}})).unwrap_err();
    assert_eq!(err.code, -32602);
}

#[test]
fn next_missing_report_is_tool_error_not_protocol_error() {
    // A missing required arg surfaces as a tools/call result with
    // isError:true, not a JSON-RPC error — the agent reads it as data.
    let result = tools_call(&json!({"name": "fermut_next", "arguments": {}})).unwrap();
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("report"), "got: {text}");
}

#[test]
fn next_ranks_survivors_from_a_report_file() {
    let tmp = tempfile::tempdir().unwrap();
    let report = tmp.path().join("r.json");
    std::fs::write(
            &report,
            r#"{"outcomes":[
                {"status":"killed","mutant":{"id":"a.py@1:arith-op-swap:+->-","file":"a.py","operator":"arith-op-swap","range":[1,2],"original":"+","replacement":"-","line":1}},
                {"status":"survived","mutant":{"id":"a.py@40:boundary-shift:>=->>","file":"a.py","operator":"boundary-shift","range":[40,42],"original":">=","replacement":">","line":12}},
                {"status":"survived","mutant":{"id":"a.py@60:boundary-shift:<=-><","file":"a.py","operator":"boundary-shift","range":[60,62],"original":"<=","replacement":"<","line":13}}
            ]}"#,
        )
        .unwrap();
    let result = tools_call(
        &json!({"name": "fermut_next", "arguments": {"report": report.display().to_string()}}),
    )
    .unwrap();
    assert_eq!(result["isError"], false);
    let text = result["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["total"], 1); // two boundary survivors → one cluster
    assert_eq!(payload["survivors"][0]["cluster_size"], 2);
}

#[test]
fn next_folds_subsumed_survivors_into_subsumed_ids() {
    // `a < b`: `>` (mask neg|pos) subsumes `>=` (all regions) at site 5.
    let tmp = tempfile::tempdir().unwrap();
    let report = tmp.path().join("r.json");
    std::fs::write(
            &report,
            r#"{"outcomes":[
                {"status":"survived","mutant":{"id":"a.py@7:compare-op-swap:<->>=","file":"a.py","operator":"compare-op-swap","range":[7,8],"original":"<","replacement":">=","line":1,"site":{"start":5,"mask":7,"minimal":false}}},
                {"status":"survived","mutant":{"id":"a.py@7:compare-op-swap:<->>","file":"a.py","operator":"compare-op-swap","range":[7,8],"original":"<","replacement":">","line":1,"site":{"start":5,"mask":5,"minimal":false}}}
            ]}"#,
        )
        .unwrap();
    let result = tools_call(
        &json!({"name": "fermut_next", "arguments": {"report": report.display().to_string()}}),
    )
    .unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["total"], 1);
    let top = &payload["survivors"][0];
    assert_eq!(top["replacement"], ">");
    assert_eq!(top["subsumed_ids"][0], "a.py@7:compare-op-swap:<->>=");
    assert_eq!(top["sibling_ids"].as_array().unwrap().len(), 0);
}

#[test]
fn list_survivors_returns_survivors_and_timeouts() {
    let tmp = tempfile::tempdir().unwrap();
    let report = tmp.path().join("r.json");
    std::fs::write(
            &report,
            r#"{"outcomes":[
                {"status":"survived","mutant":{"id":"a.py@1:boundary-shift:>=->>","file":"a.py","operator":"boundary-shift","range":[1,3],"original":">=","replacement":">","line":1}},
                {"status":"killed","mutant":{"id":"a.py@9:arith-op-swap:+->-","file":"a.py","operator":"arith-op-swap","range":[9,10],"original":"+","replacement":"-","line":2}}
            ]}"#,
        )
        .unwrap();
    let result = tools_call(
            &json!({"name": "fermut_list_survivors", "arguments": {"report": report.display().to_string()}}),
        )
        .unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    let payload: Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["survivors"][0]["operator"], "boundary-shift");
}

#[test]
fn explain_returns_hint_and_skeleton_for_a_survivor() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("a.py");
    std::fs::write(&src, "def f(x):\n    return x >= 18\n").unwrap();
    let report = tmp.path().join("r.json");
    let id = format!("{}@20:boundary-shift:>=->>", src.display());
    // Build via serde_json so Windows paths get their backslashes escaped.
    let report_json = json!({"outcomes":[{"status":"survived","mutant":{
        "id": id,
        "file": src.display().to_string(),
        "operator": "boundary-shift",
        "range": [20, 22],
        "original": ">=",
        "replacement": ">",
        "line": 2
    }}]});
    std::fs::write(&report, serde_json::to_string(&report_json).unwrap()).unwrap();
    let result = tools_call(&json!({
        "name": "fermut_explain",
        "arguments": {"report": report.display().to_string(), "target": "1"}
    }))
    .unwrap();
    assert_eq!(result["isError"], false);
    let payload: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["mutant"]["operator"], "boundary-shift");
    assert!(payload["hint"].as_str().unwrap().contains("boundary"));
    assert!(payload["skeleton"].is_string() || payload["skeleton"].is_object());
}

#[test]
fn explain_missing_target_is_tool_error() {
    let result = tools_call(&json!({
        "name": "fermut_explain", "arguments": {"report": "/nope.json"}
    }))
    .unwrap();
    assert_eq!(result["isError"], true);
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("target"));
}

#[test]
fn doctor_returns_checks_and_healthy_flag() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    let result = tools_call(&json!({
        "name": "fermut_doctor", "arguments": {"path": tmp.path().display().to_string()}
    }))
    .unwrap();
    assert_eq!(result["isError"], false);
    let payload: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(payload["checks"].is_array());
    assert!(payload["summary"]["fail"].is_number());
    assert!(payload["healthy"].is_boolean());
}

#[test]
fn baseline_in_broken_env_is_tool_error_not_protocol_error() {
    // No python/pytest/coverage in a bare temp dir → doctor reports the
    // env unhealthy → baseline refuses, surfacing as isError data rather
    // than a JSON-RPC transport fault.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    let result = tools_call(&json!({
        "name": "fermut_baseline", "arguments": {"path": tmp.path().display().to_string()}
    }))
    .unwrap();
    assert_eq!(result["isError"], true);
}

#[test]
fn history_defaults_to_scratch_log_and_honors_override() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    let root = crate::util::root::resolve_root(tmp.path());
    assert_eq!(
        history_arg(&json!({}), tmp.path()),
        root.join(".fermut").join("agent-history.jsonl")
    );
    assert_eq!(
        history_arg(&json!({"history_path": "h.jsonl"}), tmp.path()),
        PathBuf::from("h.jsonl")
    );
}

#[cfg(unix)]
#[test]
fn coverage_with_failing_pytest_is_tool_error() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();
    let py = root.join("python");
    std::fs::write(&py, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = tools_call(&json!({
        "name": "fermut_coverage",
        "arguments": {"path": root.display().to_string(), "python": py.display().to_string()}
    }))
    .unwrap();
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("pytest failed"), "got: {text}");
}

/// Absolute path of a `python3` on PATH with pytest + pytest-cov
/// importable; tests needing a real suite skip without it.
fn python_with_pytest() -> Option<String> {
    let out = std::process::Command::new("python3")
        .args([
            "-c",
            "import sys, pytest, pytest_cov, coverage; print(sys.executable)",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A one-function project whose test kills `>=`→`>` but not every mutant.
fn tiny_project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    std::fs::write(root.join("calc.py"), "def adult(x):\n    return x >= 18\n").unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(
            root.join("tests/test_calc.py"),
            "from calc import adult\n\ndef test_adult():\n    assert adult(18)\n    assert not adult(17)\n",
        )
        .unwrap();
    tmp
}

#[test]
fn error_response_carries_id_code_and_message() {
    let v = error_response(json!(7), RpcError::invalid_params("bad"));
    assert_eq!(
        v,
        json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32602, "message": "bad"}})
    );
}

#[test]
fn dispatch_routes_initialize_and_tools_list() {
    let init = dispatch("initialize", &json!({})).unwrap();
    assert_eq!(init["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
    let list = dispatch("tools/list", &json!({})).unwrap();
    assert_eq!(list["tools"], tool_definitions());
}

#[test]
fn parent_dir_paths_are_rejected() {
    for (name, args) in [
        ("fermut_next", json!({"report": "../r.json"})),
        (
            "fermut_explain",
            json!({"report": "../r.json", "target": "1"}),
        ),
        ("fermut_run", json!({"path": "a/../b"})),
    ] {
        let result = tools_call(&json!({"name": name, "arguments": args})).unwrap();
        assert_eq!(result["isError"], true, "{name}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Invalid input"), "{name}: {text}");
    }
}

#[test]
fn score_reads_history_and_reports_delta() {
    let tmp = tempfile::tempdir().unwrap();
    let hist = tmp.path().join("h.jsonl");
    let line = |ts: &str, score: f64, killed: usize, survived: usize| {
        json!({"timestamp": ts, "mutation_score": score, "killed": killed,
                   "survived": survived, "timed_out": 0, "skipped": 0, "errored": 0})
        .to_string()
    };
    std::fs::write(
        &hist,
        format!("{}\n{}\n", line("t1", 50.0, 1, 1), line("t2", 100.0, 2, 0)),
    )
    .unwrap();
    let result = tools_call(&json!({
        "name": "fermut_score",
        "arguments": {"history_path": hist.display().to_string(), "baseline": 1}
    }))
    .unwrap();
    assert_eq!(result["isError"], false, "{result}");
    let payload: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["score"], 100.0);
    assert_eq!(payload["delta"], 50.0);
}

#[test]
fn coverage_success_returns_db_path() {
    let Some(py) = python_with_pytest() else {
        eprintln!("skipping: python3 with pytest + pytest-cov not available");
        return;
    };
    let tmp = tiny_project();
    let result = tools_call(&json!({
        "name": "fermut_coverage",
        "arguments": {"path": tmp.path().display().to_string(), "python": py, "full": true}
    }))
    .unwrap();
    assert_eq!(result["isError"], false, "{result}");
    let payload: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    let db = PathBuf::from(payload["coverage_path"].as_str().unwrap());
    assert!(db.is_file(), "coverage db written at {}", db.display());
}

#[test]
fn run_writes_report_and_returns_summary() {
    let Some(py) = python_with_pytest() else {
        eprintln!("skipping: python3 with pytest + pytest-cov not available");
        return;
    };
    let tmp = tiny_project();
    let report = tmp.path().join("out.json");
    let result = tools_call(&json!({
        "name": "fermut_run",
        "arguments": {
            "path": tmp.path().display().to_string(),
            "tests": tmp.path().join("tests").display().to_string(),
            "python": py,
            "jobs": 1,
            "timeout": 30,
            "report_path": report.display().to_string(),
        }
    }))
    .unwrap();
    assert_eq!(result["isError"], false, "{result}");
    let payload: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["report_path"], report.display().to_string());
    assert!(payload["summary"].is_object());
    // The persisted report is what fermut_next / list_survivors read.
    assert!(!crate::report::load(&report).unwrap().outcomes.is_empty());
    // Default history is the scratch log, not the shared trend.
    let root = crate::util::root::resolve_root(tmp.path());
    assert!(root.join(".fermut").join(AGENT_HISTORY).is_file());
}

#[test]
fn run_with_mutants_splices_rerun_into_existing_report() {
    let Some(py) = python_with_pytest() else {
        eprintln!("skipping: python3 with pytest + pytest-cov not available");
        return;
    };
    let tmp = tiny_project();
    // No `report_path`: the report lands at the default `.fermut/last.json`.
    let report = crate::util::root::resolve_root(tmp.path())
        .join(".fermut")
        .join("last.json");
    let run = |extra: Value| {
        let mut args = json!({
            "path": tmp.path().display().to_string(),
            "tests": tmp.path().join("tests").display().to_string(),
            "python": py,
            "jobs": 1,
            "timeout": 30,
        });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let result = tools_call(&json!({"name": "fermut_run", "arguments": args})).unwrap();
        assert_eq!(result["isError"], false, "{result}");
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    run(json!({}));
    let full = crate::report::load(&report).unwrap();
    assert!(
        full.outcomes.len() > 1,
        "need several mutants to splice into"
    );
    let id = full.outcomes[0].mutant().id.clone();

    // Non-string entries are ignored, not an error.
    let payload = run(json!({"mutants": [id, 7]}));
    // The summary covers only the re-run mutant...
    assert_eq!(payload["summary"]["scored"], 1, "{payload}");
    // ...while the report on disk keeps every mutant from the full run.
    let labels = |r: &Report| -> Vec<String> {
        r.outcomes
            .iter()
            .map(|o| o.status_label().to_string())
            .collect()
    };
    assert_eq!(
        labels(&crate::report::load(&report).unwrap()),
        labels(&full)
    );
}

#[test]
fn score_with_no_history_is_tool_error() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    let result = tools_call(
        &json!({"name": "fermut_score", "arguments": {"path": tmp.path().display().to_string()}}),
    )
    .unwrap();
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("no history"), "got: {text}");
}

fn call_tool(name: &str, args: Value) -> (bool, String) {
    let r = tools_call(&json!({"name": name, "arguments": args})).unwrap();
    (
        r["isError"].as_bool().unwrap(),
        r["content"][0]["text"].as_str().unwrap().to_string(),
    )
}

#[test]
fn report_and_project_paths_reject_parent_dir_components() {
    for (tool, args) in [
        ("fermut_next", json!({"report": "../r.json"})),
        (
            "fermut_explain",
            json!({"report": "a/../r.json", "target": "1"}),
        ),
        ("fermut_run", json!({"path": "../proj"})),
    ] {
        let (is_err, text) = call_tool(tool, args);
        assert!(is_err, "{tool}");
        assert!(text.contains("Invalid input"), "{tool}: {text}");
    }
}

#[test]
fn run_surfaces_config_errors_as_tool_errors() {
    // A malformed fermut.toml fails config building before any engine work.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "not = = valid\n").unwrap();
    let (is_err, text) = call_tool(
        "fermut_run",
        json!({
            "path": tmp.path().display().to_string(),
            "tests": "tests",
            "coverage": ".coverage",
            "since": "main",
            "jobs": 2,
            "timeout": 5,
            "max_time": 60,
            "python": "python3",
        }),
    );
    assert!(is_err);
    assert!(text.contains("fermut.toml"), "got: {text}");
}

#[test]
fn score_returns_the_reward_signal_from_history() {
    let tmp = tempfile::tempdir().unwrap();
    let history = tmp.path().join("history.jsonl");
    let entry = |ts: &str, score: f64| crate::history::HistoryEntry {
        schema_version: crate::history::CURRENT_SCHEMA_V,
        timestamp: ts.into(),
        mutation_score: score,
        killed: 1,
        survived: 0,
        timed_out: 0,
        skipped: 0,
        errored: 0,
        equivalent: 0,
        total: None,
        duration_ms: None,
        config_hash: None,
        fermut_version: None,
        git_sha: None,
        git_branch: Some("main".into()),
        survivor_ids: Some(Vec::new()),
        excluded_ids: None,
        baseline: false,
        partial: false,
        projects: Vec::new(),
    };
    let body = [entry("t1", 80.0), entry("t2", 90.0)]
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&history, body).unwrap();
    let (is_err, text) = call_tool(
        "fermut_score",
        json!({"history_path": history.display().to_string()}),
    );
    assert!(!is_err, "{text}");
    let payload: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(payload["score"], 90.0);
    assert_eq!(payload["delta"], 10.0);
}
