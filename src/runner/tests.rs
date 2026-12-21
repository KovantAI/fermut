use super::mirror::tests::make_mutant;
use super::tail_lines;
use crate::mutator::Mutant;

#[test]
fn baseline_status_displays_its_verdict() {
    use super::BaselineStatus;
    let wall = std::time::Duration::ZERO;
    assert_eq!(BaselineStatus::Passed { wall }.to_string(), "passed");
    let output = String::new();
    assert_eq!(BaselineStatus::Failed { output }.to_string(), "failed");
}

#[cfg(unix)]
#[test]
fn baseline_run_reports_pass_fail_timeout_and_missing_runner() {
    use super::BaselineStatus;
    use super::{process_group::with_new_process_group, run_baseline_with_timeout};
    use std::time::Duration;
    let sh = |script: &str| {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", script]);
        with_new_process_group(&mut c);
        c
    };
    let secs = Duration::from_secs;

    let ok = run_baseline_with_timeout(sh("exit 0"), secs(30)).unwrap();
    assert!(matches!(ok, BaselineStatus::Passed { .. }), "{ok:?}");

    let red = run_baseline_with_timeout(sh("echo out; echo err >&2; exit 1"), secs(30));
    match red.unwrap() {
        BaselineStatus::Failed { output } => assert_eq!(output, "out\nerr"),
        other => panic!("{other:?}"),
    }

    let hung = run_baseline_with_timeout(sh("echo started; sleep 30"), secs(1));
    match hung.unwrap() {
        BaselineStatus::TimedOut { output } => {
            assert!(
                output.contains("exceeded --baseline-timeout (1s)"),
                "{output}"
            );
            assert!(output.ends_with("started"), "{output}");
        }
        other => panic!("{other:?}"),
    }

    let missing = std::process::Command::new("fermut-no-such-runner");
    let err = run_baseline_with_timeout(missing, secs(30)).unwrap_err();
    assert!(
        err.to_string()
            .contains("`fermut-no-such-runner` was not found"),
        "{err}"
    );
}

#[test]
fn tail_lines_keeps_all_when_under_limit() {
    let s = "a\nb\nc";
    assert_eq!(tail_lines(s, 40), "a\nb\nc");
}

#[test]
fn tail_lines_truncates_and_marks_elision() {
    let s = (1..=10)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let out = tail_lines(&s, 3);
    assert!(out.starts_with("… (7 earlier lines elided)\n"));
    assert!(out.ends_with("8\n9\n10"));
}
use std::fs;

#[test]
fn baseline_exit_status_decides_passed_or_failed() {
    use super::{run_baseline_with_timeout, BaselineStatus};
    let py = super::interpreter(None);
    let run = |code: &str| {
        let mut cmd = std::process::Command::new(&py);
        cmd.args(["-c", code]);
        run_baseline_with_timeout(cmd, std::time::Duration::from_secs(60)).unwrap()
    };
    if std::process::Command::new(&py)
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no Python on this box
    }
    assert!(matches!(run("pass"), BaselineStatus::Passed { .. }));
    match run("import sys; print('boom'); sys.exit(3)") {
        BaselineStatus::Failed { output } => assert!(output.contains("boom"), "{output}"),
        other => panic!("exit 3 must fail the baseline, got {other:?}"),
    }
}

/// The trait defaults are what test doubles and the unittest runner get:
/// no deselection, no learned kills or kill-sets, no single-test audit.
#[test]
fn runner_trait_defaults_are_inert() {
    use super::{BaselineStatus, Runner};
    use crate::report::MutantOutcome;
    struct Bare;
    impl Runner for Bare {
        fn run(&self, m: &std::sync::Arc<Mutant>) -> anyhow::Result<MutantOutcome> {
            Ok(MutantOutcome::killed(m.clone()))
        }
        fn baseline(&self) -> anyhow::Result<BaselineStatus> {
            Ok(BaselineStatus::Passed {
                wall: std::time::Duration::ZERO,
            })
        }
    }
    let mut r = Bare;
    let m = std::sync::Arc::new(make_mutant("a.py".into(), 0, 1, "y"));
    r.prepare(std::slice::from_ref(&m)).unwrap();
    r.set_timeout(std::time::Duration::from_secs(1));
    r.set_memory_cap(1 << 20);
    assert_eq!(r.baseline_deselection(), None);
    assert!(r.take_kill_records().is_empty());
    assert!(r.take_kill_sets().is_empty());
    assert!(r.audit(&m, "tests/test_a.py::test_a").unwrap().is_none());
}

#[test]
fn project_root_stops_at_any_marker_before_an_outer_pyproject() {
    // #76: a Django app with only `pytest.ini` (or tox.ini / setup.py /
    // a worktree's `.git` file) under a dir holding `pyproject.toml` used
    // to resolve to the outer dir and mirror the wrong tree.
    for marker in ["pytest.ini", ".pytest.ini", "tox.ini", "setup.py", ".git"] {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        let app = tmp.path().join("app");
        fs::create_dir_all(app.join("tests")).unwrap();
        fs::write(app.join(marker), "").unwrap();
        assert_eq!(
            super::find_project_root(&app.join("tests")),
            Some(app),
            "{marker}"
        );
    }
}

#[cfg(unix)]
#[test]
fn baseline_spawn_failure_other_than_not_found_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("not-executable");
    fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    let err = super::run_baseline_with_timeout(
        std::process::Command::new(&script),
        std::time::Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("spawning baseline test process"),
        "{err}"
    );
}
