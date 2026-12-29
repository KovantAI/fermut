use std::path::Path;
use std::time::Duration;

use super::*;
use crate::config::IsolationMode;

/// The reporter's result is read through the mirror: node ids it names
/// come back in the real project's path. Mapped after parsing, so a path
/// JSON must escape (`"` here, `\` on Windows) still round-trips.
#[test]
fn read_reported_maps_result_ids_out_of_the_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    // `"` is not a legal filename character on Windows, where the
    // escaped `\\` separators already exercise the JSON escaping.
    let name = if cfg!(windows) { "pq" } else { r#"p"q"# };
    let proj = tmp.path().canonicalize().unwrap().join(name);
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let mirror = crate::runner::build_mirror(&[proj.join("tests")], IsolationMode::Copy).unwrap();
    let path = next_result_path(tmp.path());
    let id = |root: &Path| format!("tests/t.py::k[{}/x]", crate::runner::id_path(root));
    let event = |ev: &str, nodeid: &Path| {
        serde_json::json!({"ev": ev, "nodeid": id(nodeid), "pid": 1}).to_string()
    };
    std::fs::write(
        &path,
        [
            r#"{"v":1,"ev":"start","pid":1}"#.to_string(),
            event("collect", &mirror.root),
            event("test", &mirror.root),
            event("begin", &mirror.root),
        ]
        .join("\n"),
    )
    .unwrap();
    let file = ResultFile(path);
    let got = read_reported(&mirror, Some(&file), true).unwrap();
    assert_eq!(got.collect_errors, vec![id(&proj)]);
    assert_eq!(got.failures, vec![id(&proj)]);
    assert_eq!(got.unfinished, Some(id(&proj)));
    assert!(read_reported(&mirror, None, true).is_none());
}

#[test]
fn run_timing_takes_test_time_from_the_plugin_only() {
    let reported = RunResult {
        test_secs: 0.4567,
        ..RunResult::default()
    };
    let t = run_timing(Duration::from_millis(1200), Some(&reported));
    assert_eq!((t.duration_ms, t.test_ms), (1200, Some(457)));
    assert_eq!(run_timing(Duration::from_millis(5), None).test_ms, None);
}

#[test]
fn result_file_is_removed_on_drop_and_paths_are_unique() {
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let mirror =
        crate::runner::build_mirror(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    let a = next_result_path(tmp.path());
    let b = next_result_path(tmp.path());
    assert_ne!(a, b);
    std::fs::write(&a, "{\"v\":1,\"ev\":\"start\"}\n").unwrap();
    let file = ResultFile(a.clone());
    assert!(file.read(&mirror).is_some());
    drop(file);
    assert!(!a.exists());
    assert!(ResultFile(tmp.path().join("absent.jsonl"))
        .read(&mirror)
        .is_none());
}
