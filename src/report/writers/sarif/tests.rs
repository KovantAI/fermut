use std::path::Path;

use ruff_text_size::TextRange;

use super::*;
use crate::mutator::Operator;
use crate::report::MutantOutcome;

const SRC: &str = "a = 1\nb = '😀' + 2\n";

fn mutant(file: &Path, operator: Operator) -> Mutant {
    let start = SRC.find('+').unwrap() as u32;
    Mutant {
        id: format!("{}@{start}", file.display()),
        file: file.to_path_buf(),
        operator,
        range: TextRange::new(start.into(), (start + 1).into()),
        original: "+".into(),
        replacement: "-".into(),
        line: 2,
        stmt_line: 2,
        body_line: 0,
        key: format!("{}@{start}:{}", file.display(), operator.name()),
        site: None,
    }
}

#[test]
fn lists_survivors_and_errors_with_rules_and_regions() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("my m.py");
    std::fs::write(&file, SRC).unwrap();
    let m = |op| mutant(&file, op);
    let report = Report::new(vec![
        MutantOutcome::survived(m(Operator::ArithOpSwap)),
        MutantOutcome::error(m(Operator::NumberShift), "boom\nmore".into()),
        MutantOutcome::killed(m(Operator::ArgToNone)),
        MutantOutcome::timed_out(m(Operator::ArgToNone)),
        MutantOutcome::skipped(m(Operator::ArgToNone), "coverage"),
        MutantOutcome::equivalent(m(Operator::ArgToNone), "same bytecode", "ledger"),
    ]);
    let v = report.sarif(tmp.path());
    assert_eq!(v["version"], "2.1.0");
    let run = &v["runs"][0];
    let rules: Vec<_> = run["tool"]["driver"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(rules, ["arith-op-swap", "number-shift"]);

    let results = run["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    let (s, e) = (&results[0], &results[1]);
    assert_eq!(s["ruleId"], "arith-op-swap");
    assert_eq!(s["level"], "warning");
    let loc = &s["locations"][0]["physicalLocation"];
    assert_eq!(loc["artifactLocation"]["uri"], "my%20m.py");
    // The emoji is two UTF-16 units.
    assert_eq!(
        loc["region"],
        json!({"startLine": 2, "startColumn": 10, "endLine": 2, "endColumn": 11})
    );
    assert_eq!(e["level"], "note");
    assert_eq!(
        e["message"]["text"],
        "Mutant errored: boom (`+` → `-`, number-shift)"
    );
    let fp = |r: &Value| r["partialFingerprints"]["primaryLocationLineHash"].clone();
    assert!(fp(s).is_string());
    assert_ne!(fp(s), fp(e));
}

#[test]
fn missing_or_changed_source_falls_back_to_the_line() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("m.py");
    let report = Report::new(vec![MutantOutcome::survived(mutant(
        &file,
        Operator::ArithOpSwap,
    ))]);
    let region = || {
        report.sarif(tmp.path())["runs"][0]["results"][0]["locations"][0]["physicalLocation"]
            ["region"]
            .clone()
    };
    assert_eq!(region(), json!({"startLine": 2}));
    std::fs::write(&file, "x = 1\n").unwrap();
    assert_eq!(region(), json!({"startLine": 2}));
}

#[test]
fn no_findings_still_writes_a_run_with_empty_results() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out/fermut.sarif");
    Report::new(vec![]).write_sarif(&out, tmp.path()).unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(v["runs"][0]["results"], json!([]));
    assert_eq!(v["runs"][0]["tool"]["driver"]["rules"], json!([]));
}
