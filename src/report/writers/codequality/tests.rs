use std::path::{Path, PathBuf};
use std::process::Command;

use ruff_text_size::TextRange;

use super::*;
use crate::mutator::{Mutant, Operator};

fn mutant(file: &Path, key_tail: &str, line: u32) -> Mutant {
    Mutant {
        id: format!("{}@0", file.display()),
        file: file.to_path_buf(),
        operator: Operator::ArithOpSwap,
        range: TextRange::new(0u32.into(), 1u32.into()),
        original: "+".into(),
        replacement: "-".into(),
        line,
        stmt_line: line,
        body_line: 0,
        key: format!("{}{key_tail}", file.display()),
        site: None,
    }
}

/// `<tmp>/repo` as a git checkout with the project nested at `pkg/`.
fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().join("repo");
    let project = top.join("pkg");
    std::fs::create_dir_all(project.join("src")).unwrap();
    let ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&top)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let file = project.join("src/m.py");
    std::fs::write(&file, "a = 1 + 2\n").unwrap();
    (tmp, project, file)
}

#[test]
fn lists_survivors_and_errors_with_repo_relative_paths() {
    let (_tmp, project, file) = repo();
    let m = |tail: &str| mutant(&file, tail, 3);
    let report = Report::new(vec![
        MutantOutcome::survived(m("::f@0:a")),
        MutantOutcome::error(m("::f@0:b"), "boom\nsecond line".into()),
        MutantOutcome::killed(m("::f@0:c")),
        MutantOutcome::timed_out(m("::f@0:d")),
        MutantOutcome::skipped(m("::f@0:e"), "coverage"),
        MutantOutcome::equivalent(m("::f@0:f"), "same bytecode", "ledger"),
    ]);
    let v = report.codequality(&project);
    let issues = v.as_array().unwrap();
    assert_eq!(issues.len(), 2);
    let s = &issues[0];
    assert_eq!(s["severity"], "major");
    assert_eq!(s["check_name"], "fermut/arith-op-swap");
    assert_eq!(s["location"]["path"], "pkg/src/m.py");
    assert_eq!(s["location"]["lines"]["begin"], 3);
    assert!(s["description"].as_str().unwrap().contains("survived"));
    let e = &issues[1];
    assert_eq!(e["severity"], "minor");
    assert_eq!(
        e["description"],
        "Mutant errored: boom (`+` → `-`, arith-op-swap)"
    );
    assert_ne!(s["fingerprint"], e["fingerprint"]);
}

#[test]
fn outside_git_paths_are_project_relative() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("m.py");
    std::fs::write(&file, "").unwrap();
    let report = Report::new(vec![MutantOutcome::survived(mutant(&file, ":k", 1))]);
    let v = report.codequality(tmp.path());
    assert_eq!(v[0]["location"]["path"], "m.py");
}

#[test]
fn fingerprint_ignores_line_and_checkout_location() {
    let (_a, pa, fa) = repo();
    let (_b, pb, fb) = repo();
    let fp = |p: &Path, m: Mutant| {
        Report::new(vec![MutantOutcome::survived(m)]).codequality(p)[0]["fingerprint"].clone()
    };
    let here = fp(&pa, mutant(&fa, "::f@4:x", 3));
    // Lines inserted above the def move the line, not the def-relative key.
    assert_eq!(here, fp(&pa, mutant(&fa, "::f@4:x", 9)));
    // Another clone path, same repo-relative file.
    assert_eq!(here, fp(&pb, mutant(&fb, "::f@4:x", 3)));
    assert_ne!(here, fp(&pa, mutant(&fa, "::f@5:x", 3)));
}

#[test]
fn nothing_to_act_on_writes_an_empty_array() {
    let tmp = tempfile::tempdir().unwrap();
    let report = Report::new(vec![MutantOutcome::killed(mutant(
        &tmp.path().join("m.py"),
        ":k",
        1,
    ))]);
    let out = tmp.path().join("out/gl-code-quality.json");
    report.write_codequality(&out, tmp.path()).unwrap();
    assert_eq!(std::fs::read_to_string(out).unwrap(), "[]");
}
