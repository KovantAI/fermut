use std::path::{Path, PathBuf};

use ruff_text_size::TextRange;

use super::*;
use crate::mutator::{Mutant, Operator};

fn mutant(file: &Path, src: &str, original: &str, repl: &str) -> Mutant {
    let start = src.find(original).expect("original in source") as u32;
    let end = start + original.len() as u32;
    Mutant {
        id: format!("{}@{start}", file.display()),
        file: file.to_path_buf(),
        operator: Operator::ArithOpSwap,
        range: TextRange::new(start.into(), end.into()),
        original: original.into(),
        replacement: repl.into(),
        line: 1,
        stmt_line: 1,
        body_line: 0,
        key: format!("key-{original}"),
        site: None,
    }
}

fn project(src: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("pkg/m.py");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, src).unwrap();
    (tmp, file)
}

#[test]
fn maps_statuses_and_drops_scoping_skips() {
    let src =
        "a = 1 + 2\nb = 3 - 4\nc = 5 * 6\nd = 7 / 8\ne = 9 % 9\nf = x | y\ng = x & y\nh = x ^ y\n";
    let (tmp, file) = project(src);
    let m = |o: &str| mutant(&file, src, o, "?");
    let report = Report::new(vec![
        MutantOutcome::killed_by(m("+"), Some("tests/t.py::test_a".into())),
        MutantOutcome::survived(m("-")),
        MutantOutcome::timed_out_in(m("*"), Some("tests/t.py::test_b".into())),
        MutantOutcome::error(m("/"), "boom".into()),
        MutantOutcome::equivalent(m("%"), "same bytecode", "ledger"),
        MutantOutcome::skipped(m("|"), "coverage"),
        MutantOutcome::skipped(m("&"), "ty"),
        MutantOutcome::skipped(m("^"), "shard"),
    ]);
    let v = report.stryker(tmp.path(), Default::default());
    assert_eq!(v["schemaVersion"], "2");
    let f = &v["files"]["pkg/m.py"];
    assert_eq!(f["language"], "python");
    assert_eq!(f["source"], src);
    let statuses: Vec<&str> = f["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["status"].as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        [
            "Killed",
            "Survived",
            "Timeout",
            "RuntimeError",
            "Ignored",
            "NoCoverage",
            "CompileError"
        ]
    );
    let killed = &f["mutants"][0];
    assert_eq!(killed["id"], "key-+");
    assert_eq!(killed["killedBy"], json!(["tests/t.py::test_a"]));
    assert_eq!(
        f["mutants"][2]["statusReason"],
        "hung in tests/t.py::test_b"
    );
}

#[test]
fn location_is_one_based_with_utf16_columns_and_exclusive_end() {
    // "é" is 2 UTF-8 bytes but 1 UTF-16 unit; "𝔁" is 4 bytes, 2 units.
    let src = "x = 1\ns = 'é𝔁' + t\n";
    let (tmp, file) = project(src);
    let report = Report::new(vec![MutantOutcome::survived(mutant(&file, src, "+", "-"))]);
    let loc = &report.stryker(tmp.path(), Default::default())["files"]["pkg/m.py"]["mutants"][0]
        ["location"];
    // Line 2: `s = '` (5) + é (1) + 𝔁 (2) + `' ` (2) → `+` at column 11.
    assert_eq!(loc["start"], json!({"line": 2, "column": 11}));
    assert_eq!(loc["end"], json!({"line": 2, "column": 12}));
}

#[test]
fn unreadable_source_and_out_of_root_files() {
    let src = "a = 1 + 2\n";
    let (tmp, file) = project(src);
    let gone = tmp.path().join("pkg/gone.py");
    let other = tempfile::tempdir().unwrap();
    let outside = other.path().join("o.py");
    std::fs::write(&outside, src).unwrap();
    let report = Report::new(vec![
        MutantOutcome::survived(mutant(&file, src, "+", "-")),
        MutantOutcome::survived(mutant(&gone, src, "+", "-")),
        MutantOutcome::survived(mutant(&outside, src, "+", "-")),
    ]);
    let v = report.stryker(tmp.path(), Default::default());
    let keys: Vec<&String> = v["files"].as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(v["files"].get("pkg/m.py").is_some());
    assert!(v["files"].get("pkg/gone.py").is_none());
}

#[test]
fn thresholds_come_from_config_and_partial_tables_keep_defaults() {
    let t: StrykerThresholds = toml::from_str("high = 95").unwrap();
    assert_eq!((t.high, t.low), (95, 60));
    let v = Report::new(vec![]).stryker(Path::new("/"), t);
    assert_eq!(
        v["thresholds"],
        serde_json::json!({ "high": 95, "low": 60 })
    );
    assert!(StrykerThresholds { high: 50, low: 60 }.validated().is_err());
    assert!(StrykerThresholds { high: 101, low: 60 }
        .validated()
        .is_err());
    assert!(toml::from_str::<StrykerThresholds>("hi = 1").is_err());
}
