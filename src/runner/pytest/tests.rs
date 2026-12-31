use super::select::ARGV_BUDGET;
use super::*;

// --- ordered_ids: locks the cold-start breadth prior (main #63).

use std::io::Write;
use std::path::Path;

// wide covers 3 lines, mid 1, narrow 1 — same fixture as the coverage tests.
fn breadth_ctx(dir: &Path) -> Arc<CoverageContexts> {
    std::fs::write(dir.join("foo.py"), "a = 1\nb = 2\nc = 3\n").unwrap();
    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": ["tests/t.py::wide|run"],
                        "2": ["tests/t.py::wide|run", "tests/t.py::narrow|run"],
                        "3": ["tests/t.py::wide|run", "tests/t.py::mid|run"]
                    }
                }
            }
        }"#;
    let path = dir.join("coverage.json");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(doc.as_bytes())
        .unwrap();
    CoverageContexts::from_json(&path, dir, dir).unwrap()
}

fn runner(smart_order: bool, coverage: Arc<CoverageContexts>) -> PytestRunner {
    PytestRunner::new(test_config(smart_order, coverage))
}

fn test_config(smart_order: bool, coverage: Arc<CoverageContexts>) -> PytestConfig {
    PytestConfig {
        tests: vec![PathBuf::from("tests")],
        timeout: Duration::from_secs(30),
        baseline_timeout: Duration::from_secs(300),
        timeout_ceiling: Duration::from_secs(300),
        hypothesis_seed: None,
        private_home: true,
        extra_args: Vec::new(),
        isolation: IsolationMode::Auto,
        coverage: Some(coverage),
        python: None,
        exe: "pytest",
        smart_order,
        kill_order: Arc::new(crate::kill_order::KillOrder::default()),
        kill_sink: Arc::new(Mutex::new(Vec::new())),
        record_kill_sets: false,
        kill_set_sink: Arc::new(Mutex::new(Vec::new())),
        learn_killer: false,
        key_base: PathBuf::from("."),
        plugin: false,
        baseline_ids: None,
        keep_output: false,
    }
}

#[cfg(unix)]
#[test]
fn import_probe_follows_interpreter_exit_status() {
    // `false` stands in for an interpreter without the module (import
    // fails → non-zero), `true` for one with it.
    assert!(!importable(Some(Path::new("false")), "hypothesis"));
    assert!(importable(Some(Path::new("true")), "hypothesis"));
    // Unspawnable interpreter → keep the flag; the pytest run reports it.
    assert!(importable(
        Some(Path::new("/nonexistent/python")),
        "hypothesis"
    ));
}

#[test]
fn limits_timeout_replaces_the_per_mutant_timeout() {
    let mut r = runner(false, Arc::new(CoverageContexts::default()));
    r.limits.timeout = Duration::from_secs(7);
    assert_eq!(r.limits.timeout, Duration::from_secs(7));
}

#[test]
fn rstest_launches_binary_not_python_module() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("python");
    let cov = Arc::new(CoverageContexts::default());
    let mut r = runner(false, cov);
    r.exe = "rstest";
    r.python = Some(py.clone());
    // No venv binary beside the interpreter → PATH lookup, never `-m`.
    let cmd = r.framework_command();
    assert_eq!(
        cmd.get_program(),
        crate::runner::python::absolute_program(Path::new("rstest")).as_os_str()
    );
    assert_eq!(cmd.get_args().count(), 0);
    let bin = tmp
        .path()
        .join("rstest")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::write(&bin, "").unwrap();
    let cmd = r.framework_command();
    assert_eq!(cmd.get_program(), bin.as_os_str());
    // The mirror has no `.venv` for rstest to find: name the interpreter.
    assert_eq!(
        cmd.get_args().collect::<Vec<_>>(),
        [std::ffi::OsStr::new("--python"), py.as_os_str()]
    );
    // pytest keeps `<python> -m pytest`.
    r.exe = "pytest";
    let cmd = r.framework_command();
    assert_eq!(cmd.get_program(), py.as_os_str());
    assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-m", "pytest"]);
}

fn selected() -> Vec<String> {
    ["tests/t.py::wide", "tests/t.py::narrow", "tests/t.py::mid"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

// A mutant in `foo.py` — the file the breadth fixture indexes — so scoped
// ordering resolves to that file's per-test breadth.
fn mutant_in(dir: &Path) -> Mutant {
    Mutant {
        id: "id".into(),
        file: dir.join("foo.py"),
        operator: crate::mutator::Operator::ArithOpSwap,
        range: ruff_text_size::TextRange::new(0u32.into(), 1u32.into()),
        original: "+".into(),
        replacement: "-".into(),
        line: 1,
        stmt_line: 1,
        body_line: 0,
        key: String::new(),
        site: None,
    }
}

#[test]
fn ordered_ids_smart_puts_narrowest_first() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = breadth_ctx(tmp.path());
    let r = runner(true, ctx.clone());
    let ids = selected();
    let m = mutant_in(tmp.path());
    let out: Vec<String> = r.ordered_ids(&ctx, &m, &ids).into_iter().cloned().collect();
    // wide (breadth 3) sinks; the two breadth-1 tests keep input order (stable).
    assert_eq!(
        out,
        vec![
            "tests/t.py::narrow".to_string(),
            "tests/t.py::mid".to_string(),
            "tests/t.py::wide".to_string(),
        ]
    );
}

#[test]
fn ordered_ids_no_smart_keeps_coverage_order() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = breadth_ctx(tmp.path());
    let r = runner(false, ctx.clone());
    let ids = selected();
    let m = mutant_in(tmp.path());
    let out: Vec<String> = r.ordered_ids(&ctx, &m, &ids).into_iter().cloned().collect();
    // Smart ordering off → caller's coverage order is preserved verbatim.
    assert_eq!(out, ids);
}

/// The schemata retry after an order-broken kill: coverage order, not the
/// breadth/learned order `selection` gives; nothing to retry without smart
/// ordering.
#[cfg(unix)]
#[test]
fn natural_selection_is_coverage_order_under_smart_ordering_only() {
    use crate::runner::schema::SchemaInner;
    let tmp = tempfile::tempdir().unwrap();
    let ctx = breadth_ctx(tmp.path());
    let m = Arc::new(Mutant {
        line: 2,
        stmt_line: 2,
        body_line: 0,
        key: String::new(),
        ..mutant_in(tmp.path())
    });
    let recorded = ctx.tests_for_mutant(&m).map(<[String]>::to_vec);
    assert_eq!(recorded.as_ref().map(Vec::len), Some(2));
    assert_eq!(runner(true, ctx.clone()).natural_selection(&m), recorded);
    assert_eq!(runner(false, ctx).natural_selection(&m), None);
}

#[test]
fn ordered_ids_is_a_permutation_either_way() {
    // Verdict-invariance: both branches return exactly the selected set,
    // only the order differs — so pytest's `-x` runs the same tests.
    let tmp = tempfile::tempdir().unwrap();
    let ctx = breadth_ctx(tmp.path());
    let ids = selected();
    let m = mutant_in(tmp.path());
    for smart in [true, false] {
        let r = runner(smart, ctx.clone());
        let mut out: Vec<String> = r.ordered_ids(&ctx, &m, &ids).into_iter().cloned().collect();
        let mut want = ids.clone();
        out.sort();
        want.sort();
        assert_eq!(
            out, want,
            "smart={smart} must be a permutation of the input"
        );
    }
}

// The exit-code → verdict mapping and anomaly messages now live in
// `runner::exit` and are unit-tested there (both tools in one place).

// --- classify_run: naming the killer on the outcome (killer-keyed cache).

#[cfg(unix)]
fn exited(code: i32) -> Option<ExitStatus> {
    use std::os::unix::process::ExitStatusExt;
    Some(ExitStatus::from_raw(code << 8))
}

/// Kill-set recording reads every failure from the reporter plugin when it
/// loaded, and falls back to the `-rfE` summary otherwise.
#[cfg(unix)]
#[test]
fn kill_set_prefers_plugin_failures_over_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    let r = runner(false, breadth_ctx(tmp.path()));
    let m = Arc::new(mutant_in(tmp.path()));
    let stdout = "=== short test summary info ===\nFAILED t.py::from_stdout - boom\n";
    let waited = (exited(1), Some(stdout.to_string()));
    let reported = RunResult {
        failures: vec!["t.py::a".into(), "t.py::b".into(), "t.py::a".into()],
        ..RunResult::default()
    };
    r.record_kill_set(&m, &waited, Some(&reported), false, "foo.py", "op");
    r.record_kill_set(&m, &waited, None, false, "foo.py", "op");
    let sets: Vec<_> = r.take_kill_sets().into_iter().map(|k| k.kill_set).collect();
    assert_eq!(
        sets,
        vec![
            vec!["t.py::a".to_string(), "t.py::b".to_string()],
            vec!["t.py::from_stdout".to_string()],
        ]
    );
}

#[cfg(unix)]
fn classify(
    smart_order: bool,
    code: i32,
    output: Option<&str>,
    sole: Option<&str>,
) -> (MutantOutcome, usize) {
    classify_reported(smart_order, code, output, None, false, sole)
}

#[cfg(unix)]
fn classify_reported(
    smart_order: bool,
    code: i32,
    output: Option<&str>,
    reported: Option<&RunResult>,
    import_broke: bool,
    sole: Option<&str>,
) -> (MutantOutcome, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let r = runner(smart_order, breadth_ctx(tmp.path()));
    let m = Arc::new(mutant_in(tmp.path()));
    let out = r.classify_run(
        &m,
        (exited(code), output.map(str::to_string)),
        reported,
        import_broke,
        sole.map(str::to_string),
        "foo.py",
        "op",
    );
    (out, r.take_kill_records().len())
}

/// `--keep-output` alone decides whether the killer's failure text
/// reaches the outcome; the plugin always reports it.
#[cfg(unix)]
#[test]
fn killer_output_needs_keep_output() {
    let tmp = tempfile::tempdir().unwrap();
    let m = Arc::new(mutant_in(tmp.path()));
    let reported = RunResult {
        failures: vec!["t.py::a".into()],
        killer_output: Some("E   FileNotFoundError: x".into()),
        ..RunResult::default()
    };
    let classify = |keep: bool| {
        let mut r = runner(false, breadth_ctx(tmp.path()));
        r.keep_output = keep;
        r.classify_run(
            &m,
            (exited(1), None),
            Some(&reported),
            false,
            None,
            "foo.py",
            "op",
        )
    };
    assert!(matches!(
        classify(false),
        MutantOutcome::Killed {
            killer_output: None,
            ..
        }
    ));
    assert!(matches!(
        classify(true),
        MutantOutcome::Killed { killer_output: Some(t), .. } if t == "E   FileNotFoundError: x"
    ));
}

#[cfg(unix)]
#[test]
fn reported_killer_names_the_kill_and_is_learned() {
    let reported = RunResult {
        failures: vec!["tests/t.py::b".into(), "tests/t.py::c".into()],
        ..RunResult::default()
    };
    let (o, recorded) = classify_reported(true, 1, None, Some(&reported), false, None);
    assert_eq!(o.killer(), Some("tests/t.py::b"));
    assert_eq!(recorded, 1, "smart ordering learns the reported killer");
    // The plugin's killer wins over a sole id (they agree in practice; the
    // report is the observed fact).
    let (o, _) = classify_reported(false, 1, None, Some(&reported), false, Some("t::x"));
    assert_eq!(o.killer(), Some("tests/t.py::b"));
}

#[cfg(unix)]
#[test]
fn timeout_names_the_test_it_hung_in() {
    let tmp = tempfile::tempdir().unwrap();
    let r = runner(false, breadth_ctx(tmp.path()));
    let m = Arc::new(mutant_in(tmp.path()));
    let reported = RunResult {
        unfinished: Some("tests/t.py::loops".into()),
        ..RunResult::default()
    };
    let o = r.classify_run(
        &m,
        (None, None),
        Some(&reported),
        false,
        None,
        "foo.py",
        "op",
    );
    assert_eq!(o.hung_in(), Some("tests/t.py::loops"));
    let o = r.classify_run(&m, (None, None), None, false, None, "foo.py", "op");
    assert!(matches!(o, MutantOutcome::TimedOut { hung_in: None, .. }));
}

/// An audit runs the patched mirror against the recorded killer alone; a
/// failing run reproduces the kill, credited to that killer.
#[cfg(unix)]
#[test]
fn audit_reruns_only_the_killer_in_the_patched_mirror() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    // Stands in for `python -m pytest`: fails, as the killer would.
    let py = tmp.path().join("python");
    std::fs::write(&py, "#!/bin/sh\necho FAILED \"$PWD\"\nexit 1\n").unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    let m = Arc::new(mutant_in(&proj));
    let src = std::fs::read(&m.file).unwrap();
    let o = r.audit(&m, "tests/t.py::k").unwrap().unwrap();
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    assert_eq!(o.killer(), Some("tests/t.py::k"));
    assert_eq!(
        std::fs::read(&m.file).unwrap(),
        src,
        "patched in the mirror"
    );
}

/// A kill stands only when the same tests pass with no mutant applied;
/// otherwise it's an error naming them, and the check runs once per list.
#[cfg(unix)]
#[test]
fn a_kill_the_tests_cause_without_the_mutant_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let run = |script: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("tests")).unwrap();
        std::fs::write(proj.join("pyproject.toml"), "").unwrap();
        // Stands in for `python`, run in the mirror; `calls` logs its
        // arguments.
        let calls = tmp.path().join("calls");
        let py = tmp.path().join("python");
        std::fs::write(
            &py,
            format!("#!/bin/sh\necho \"$*\" >> {}\n{script}", calls.display()),
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut r = runner(false, breadth_ctx(&proj));
        r.tests = vec![proj.join("tests")];
        r.python = Some(py);
        r.record_kill_sets = true;
        let ids = ["tests/t.py::a".to_string(), "tests/t.py::b".to_string()];
        let m = Arc::new(mutant_in(&proj));
        let first = r.run_tests(&m, &ids).unwrap().unwrap();
        let second = r.run_tests(&m, &ids).unwrap().unwrap();
        let log = std::fs::read_to_string(&calls).unwrap();
        let runs = log.lines().filter(|l| l.starts_with("-m pytest")).count();
        let sets: Vec<_> = r
            .take_kill_sets()
            .into_iter()
            .map(|k| (k.status, k.kill_set))
            .collect();
        (first, second, runs, sets)
    };
    let killed = vec![("killed", vec!["tests/t.py::b".to_string()]); 2];
    // Fails whether or not `foo.py` is patched (`a` → `-`).
    let (o, again, runs, sets) = run("echo FAILED tests/t.py::b\nexit 1\n");
    let MutantOutcome::Error { message, .. } = &o else {
        panic!("{o:?}")
    };
    assert!(message.contains("tests/t.py::a tests/t.py::b"), "{message}");
    assert!(matches!(again, MutantOutcome::Error { .. }), "{again:?}");
    // The recorded kill-sets agree, so `subsume` credits no test.
    assert_eq!(sets, vec![("error", Vec::new()); 2]);
    assert_eq!(
        runs, 4,
        "two mutant runs, the check and its retry, then cached"
    );
    // Fails only on the patched file: a real kill.
    let (o, _, runs, sets) =
        run("if head -c1 foo.py | grep -q -- -; then echo FAILED tests/t.py::b; exit 1; fi\n");
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    assert_eq!(runs, 3);
    assert_eq!(sets, killed);
    // The re-check can't collect the ids (exit 4) while the patched run
    // failed: no evidence against the kill.
    let (o, _, _, _) = run(
        "if head -c1 foo.py | grep -q -- -; then echo FAILED tests/t.py::b; exit 1; fi\nexit 4\n",
    );
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    // The check fails once (a flaky test), then passes: the kill stands.
    let (o, _, runs, sets) = run(
            "if head -c1 foo.py | grep -q -- -; then echo FAILED tests/t.py::b; exit 1; fi\n\
             case \"$*\" in *pytest*) ;; *) exit 0;; esac\n\
             f=\"$(dirname \"$0\")/flaked\"\nif [ -e \"$f\" ]; then exit 0; fi\ntouch \"$f\"\nexit 1\n",
        );
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    assert_eq!(runs, 4, "two mutant runs, the check and its retry");
    assert_eq!(sets, killed);
}

/// The kill check loads the reporter too: it is what makes some ids
/// selectable, and an id pytest can't find (exit 4) confirms any kill.
#[cfg(unix)]
#[test]
fn the_kill_check_loads_the_reporter() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let py = tmp.path().join("python");
    std::fs::write(
        &py,
        "#!/bin/sh\necho \"args: $*\"\nls \"${PYTHONPATH##*:}\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    r.plugin = true;
    let out = r
        .no_mutant_failure(&["tests/t.py::a".to_string()])
        .expect("exit 1 is a failure");
    assert!(out.contains("-p _fermut_reporter"), "{out}");
    assert!(out.contains("_fermut_reporter.py"), "{out}");
}

/// `--keep-output` puts an errored run's captured stdout and logged
/// stderr on the outcome; without it the output is dropped.
#[cfg(unix)]
#[test]
fn keep_output_attaches_an_errored_runs_output() {
    use std::os::unix::fs::PermissionsExt;
    let run = |keep: bool| {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("tests")).unwrap();
        std::fs::write(proj.join("pyproject.toml"), "").unwrap();
        let py = tmp.path().join("python");
        std::fs::write(
            &py,
            "#!/bin/sh\necho on-stdout\necho 'INTERNALERROR> boom' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut r = runner(false, breadth_ctx(&proj));
        r.tests = vec![proj.join("tests")];
        r.python = Some(py);
        r.keep_output = keep;
        let ids = ["tests/t.py::a".to_string(), "tests/t.py::b".to_string()];
        let m = Arc::new(mutant_in(&proj));
        r.run_tests(&m, &ids).unwrap().unwrap()
    };
    let o = run(true);
    let MutantOutcome::Error {
        output: Some(out), ..
    } = &o
    else {
        panic!("{o:?}")
    };
    assert!(
        out.contains("on-stdout") && out.ends_with("INTERNALERROR> boom"),
        "{out}"
    );
    assert!(
        matches!(run(false), MutantOutcome::Error { output: None, .. }),
        "dropped without --keep-output"
    );
}

/// A survivor's delta runs exactly the given tests, not the coverage
/// selection, against the patched mirror.
#[cfg(unix)]
#[test]
fn run_tests_passes_only_the_given_ids() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    // Stands in for `python -m pytest`: records its arguments, passes.
    let args = tmp.path().join("args");
    let py = tmp.path().join("python");
    std::fs::write(
        &py,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 0\n",
            args.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    let m = Arc::new(mutant_in(&proj));
    let o = r
        .run_tests(&m, &["tests/new.py::t1".into(), "tests/new.py::t2".into()])
        .unwrap()
        .unwrap();
    assert!(matches!(o, MutantOutcome::Survived { .. }), "{o:?}");
    let passed = std::fs::read_to_string(&args).unwrap();
    let ids: Vec<&str> = passed.lines().filter(|a| a.contains("::")).collect();
    assert_eq!(ids.len(), 2, "{passed}");
    assert!(ids[0].ends_with("tests/new.py::t1") && ids[1].ends_with("tests/new.py::t2"));
    assert!(
        passed.lines().any(|a| a == "-x"),
        "still stops at the first failure"
    );
}

/// `limits.timeout` (the `--timeout-factor` budget) replaces the per-mutant
/// cap the runner was built with.
#[cfg(unix)]
#[test]
fn limits_timeout_shortens_the_per_mutant_cap() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    // Outlives the new cap but not the built-in 30s one.
    let py = tmp.path().join("python");
    std::fs::write(&py, "#!/bin/sh\nsleep 3\nexit 1\n").unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    r.limits.timeout = Duration::from_millis(300);
    let m = Arc::new(mutant_in(&proj));
    let o = r.audit(&m, "tests/t.py::k").unwrap().unwrap();
    assert!(matches!(o, MutantOutcome::TimedOut { .. }), "{o:?}");
}

/// A runner whose fake interpreter writes reporter events from `body`
/// (sh, with `$R` the result file and `begin NAME [SECS_AGO]` emitting a
/// timestamped `begin`), 1 s budget and a 10 s ceiling.
#[cfg(unix)]
fn progress_runner(tmp: &Path, body: &str) -> (PytestRunner, Arc<Mutant>) {
    use std::os::unix::fs::PermissionsExt;
    let proj = tmp.join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let py = tmp.join("python");
    std::fs::write(
            &py,
            format!(
                "#!/bin/sh\ncase \"$*\" in *compileall*) exit 0;; esac\nR=\"$FERMUT_RESULT\"\n\
                 begin() {{ echo \"{{\\\"ev\\\":\\\"begin\\\",\\\"nodeid\\\":\\\"$1\\\",\
                 \\\"t\\\":$(python3 -c \"import time; print(time.time() - ${{2:-0}})\"),\\\"pid\\\":1}}\" >> \"$R\"; }}\n\
                 echo '{{\"v\":1,\"ev\":\"start\",\"pid\":1}}' >> \"$R\"\n{body}\n"
            ),
        )
        .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    r.plugin = true;
    r.limits.timeout = Duration::from_secs(1);
    r.timeout_ceiling = Duration::from_secs(10);
    (r, Arc::new(mutant_in(&proj)))
}

/// Still starting tests at the deadline: the deadline moves, and the
/// run's verdict stands.
#[cfg(unix)]
#[test]
fn a_slow_run_gets_more_time() {
    let tmp = tempfile::tempdir().unwrap();
    let (r, m) = progress_runner(
        tmp.path(),
        "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do begin t$i; sleep 0.1; done\n\
             echo '{\"ev\":\"finish\",\"exit\":0,\"pid\":1}' >> \"$R\"; exit 0",
    );
    // All 15 selected: the extension projects from the observed rate, so
    // a slow host (each `begin` spawns python3) still fits with margin.
    let ids: Vec<String> = (1..=15).map(|i| format!("tests/t.py::t{i}")).collect();
    let o = r.run_tests(&m, &ids).unwrap().unwrap();
    assert!(matches!(o, MutantOutcome::Survived { .. }), "{o:?}");
}

/// One test running for half the budget: a hang, no more time.
#[cfg(unix)]
#[test]
fn a_test_stuck_half_the_budget_is_timed_out_at_the_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let runs = tmp.path().join("runs");
    let (r, m) = progress_runner(
        tmp.path(),
        &format!("echo run >> '{}'; begin loops 30; sleep 5", runs.display()),
    );
    let o = r.run_tests(&m, &["tests/t.py::k".into()]).unwrap().unwrap();
    assert!(
        matches!(&o, MutantOutcome::TimedOut { hung_in: Some(t), .. } if t == "loops"),
        "{o:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap().lines().count(),
        1,
        "restarted"
    );
}

/// Still making progress at the extended deadline: too slow to decide,
/// and the run was never restarted.
#[cfg(unix)]
#[test]
fn still_slow_when_extended_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let runs = tmp.path().join("runs");
    let (r, m) = progress_runner(
        tmp.path(),
        &format!(
            "echo run >> '{}'; i=0; while :; do i=$((i+1)); begin t$i; sleep 0.1; done",
            runs.display()
        ),
    );
    let o = r.run_tests(&m, &["tests/t.py::k".into()]).unwrap().unwrap();
    assert!(
        matches!(&o, MutantOutcome::Error { message, .. } if message.contains("too slow to decide")),
        "{o:?}"
    );
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1);
}

/// A mutant that allocates past `limits.mem_cap` fails with `MemoryError`
/// and is killed; uncapped, the same run survives.
#[cfg(target_os = "linux")]
#[test]
fn memory_cap_kills_a_runaway_allocation() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let py = tmp.path().join("python");
    std::fs::write(&py, "#!/bin/sh\nexec python3 -c 'bytearray(1 << 30)'\n").unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    let m = Arc::new(mutant_in(&proj));
    let o = r.audit(&m, "tests/t.py::k").unwrap().unwrap();
    assert!(matches!(o, MutantOutcome::Survived { .. }), "{o:?}");
    r.limits.mem_cap = Some(256 << 20);
    let o = r.audit(&m, "tests/t.py::k").unwrap().unwrap();
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
}

/// A lone selected id with no output capture names the killer; several
/// ids don't. Ids carrying the project path are passed in mirror form.
#[test]
fn sole_killer_only_for_a_single_uncaptured_id() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    let mirror = crate::runner::build_mirror(&r.tests, IsolationMode::Copy).unwrap();
    // Line 2: covered by two tests.
    let m = Mutant {
        line: 2,
        ..mutant_in(&proj)
    };
    let many = r
        .build_mutant_command(&mirror, &m, "foo.py", "op", None)
        .unwrap();
    assert_eq!(many.sole, None);
    let killer = format!("tests/t.py::k[{}/x]", crate::runner::id_path(&proj));
    let one = r
        .build_mutant_command(&mirror, &m, "foo.py", "op", Some(&[killer.as_str()]))
        .unwrap();
    assert_eq!(one.sole.as_deref(), Some(killer.as_str()));
    let passed = format!("tests/t.py::k[{}/x]", crate::runner::id_path(&mirror.root));
    assert!(one.cmd.get_args().any(|a| a == passed.as_str()));
}

/// `--select-tests` ids come from the real project; an id embedding its
/// path must reach the baseline in mirror form or pytest can't resolve it.
#[cfg(unix)]
#[test]
fn baseline_passes_selected_ids_in_mirror_form() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    // Stands in for `python -m pytest`: records its argv and the cwd
    // (the mirror root), then passes.
    let argv = tmp.path().join("argv");
    let py = tmp.path().join("python");
    std::fs::write(
        &py,
        format!(
            "#!/bin/sh\npwd -P > '{0}'\nfor a in \"$@\"; do echo \"$a\"; done >> '{0}'\n",
            argv.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    let id = |root: &Path| format!("tests/t.py::k[{}/x]", root.display());
    r.limits.baseline_ids = Some(vec![id(&proj)]);
    r.baseline().unwrap();
    let out = std::fs::read_to_string(&argv).unwrap();
    let mut lines = out.lines();
    let mirror_root = Path::new(lines.next().unwrap());
    assert!(lines.any(|a| a == id(mirror_root)), "{out}");
}

/// The baseline runs in a mutant run's environment, pytest temp root
/// included: a suite that only passes under the global root (typer wraps
/// tmp paths at 80 columns) must fail here, not in every mutant run.
#[cfg(unix)]
#[test]
fn baseline_uses_the_mirror_pytest_temp_root() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let seen = tmp.path().join("seen");
    let py = tmp.path().join("python");
    std::fs::write(
        &py,
        format!(
            "#!/bin/sh\necho \"$PYTEST_DEBUG_TEMPROOT\" > '{}'\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    r.baseline().unwrap();
    let root = std::fs::read_to_string(&seen).unwrap();
    assert!(!root.trim().is_empty(), "PYTEST_DEBUG_TEMPROOT unset");
}

#[cfg(unix)]
#[test]
fn reported_run_without_failures_falls_back_to_sole_on_exit_1() {
    let reported = RunResult::default();
    let (o, _) = classify_reported(false, 1, None, Some(&reported), false, Some("t::only"));
    assert_eq!(o.killer(), Some("t::only"));
}

#[cfg(unix)]
#[test]
fn exit_4_is_a_kill_only_when_import_broke() {
    let (o, _) = classify_reported(false, 4, None, None, true, None);
    assert!(matches!(o, MutantOutcome::Killed { .. }));
    assert_eq!(o.killer(), None, "collection failed before any test ran");
    let (o, _) = classify_reported(false, 4, None, None, false, None);
    assert!(matches!(o, MutantOutcome::Error { .. }));
}

/// pytest 9.2: a `-p` plugin importing the broken package exits 3.
#[cfg(unix)]
#[test]
fn exit_3_is_a_kill_only_when_import_broke() {
    let (o, _) = classify_reported(false, 3, None, None, true, None);
    assert!(matches!(o, MutantOutcome::Killed { .. }));
    let (o, _) = classify_reported(false, 3, None, None, false, None);
    assert!(
        matches!(o, MutantOutcome::Error { .. }),
        "a real internal error"
    );
}

#[test]
fn plugin_pythonpath_appends_plugin_dir_after_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let mirror =
        crate::runner::build_mirror(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    assert!(
        mirror.plugin_dir.join("_fermut_reporter.py").is_file(),
        "the mirror ships the reporter module"
    );
    assert!(
        !mirror.plugin_dir.starts_with(&mirror.root),
        "the plugin dir lives outside the project copy"
    );
    let pp = plugin_pythonpath(&mirror).unwrap();
    let paths: Vec<PathBuf> = std::env::split_paths(&pp).collect();
    assert_eq!(paths.first(), Some(&mirror.root));
    assert_eq!(paths.last(), Some(&mirror.plugin_dir));
}

#[cfg(unix)]
#[test]
fn killer_parsed_from_captured_output_for_parametrized_ids() {
    let out = "F\n= short test summary info =\n\
                   FAILED tests/t.py::TestX::test_x[1-2] - assert 3 == 4\n";
    let (o, recorded) = classify(true, 1, Some(out), None);
    assert_eq!(o.killer(), Some("tests/t.py::TestX::test_x[1-2]"));
    assert_eq!(recorded, 1, "smart ordering still learns the killer");
    // Without smart ordering the outcome still names it, but nothing is
    // queued for the kill-order sidecar.
    let (o, recorded) = classify(false, 1, Some(out), None);
    assert_eq!(o.killer(), Some("tests/t.py::TestX::test_x[1-2]"));
    assert_eq!(recorded, 0);
}

#[cfg(unix)]
#[test]
fn sole_selected_test_is_the_killer_only_on_a_test_failure() {
    let (o, _) = classify(false, 1, None, Some("tests/t.py::only"));
    assert_eq!(o.killer(), Some("tests/t.py::only"));
    // Exit 2 = collection error: no test failed, so no killer to name.
    let (o, _) = classify(false, 2, None, Some("tests/t.py::only"));
    assert!(matches!(o, MutantOutcome::Killed { .. }));
    assert_eq!(o.killer(), None);
    // Survived never carries one.
    let (o, _) = classify(false, 0, None, Some("tests/t.py::only"));
    assert_eq!(o.killer(), None);
}

#[cfg(unix)]
#[test]
fn new_drops_the_hypothesis_seed_only_without_hypothesis() {
    let with = |py: &str| {
        let cfg = PytestConfig {
            hypothesis_seed: Some(3),
            python: Some(PathBuf::from(py)),
            ..test_config(false, Arc::new(CoverageContexts::default()))
        };
        PytestRunner::new(cfg).hypothesis_seed
    };
    assert_eq!(with("false"), None, "import fails: seed dropped");
    assert_eq!(with("true"), Some(3), "importable: seed kept");
}

/// No coverage selection: the whole tests dir is swept; recording kill-sets
/// drops `-x` and adds `-rfE`; the hypothesis seed is passed through.
#[test]
fn sweep_with_recording_and_seed_builds_the_full_command() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let mut r = runner(false, Arc::new(CoverageContexts::default()));
    r.tests = vec![proj.join("tests")];
    r.hypothesis_seed = Some(9);
    r.record_kill_sets = true;
    let mirror = crate::runner::build_mirror(&r.tests, IsolationMode::Copy).unwrap();
    let mc = r
        .build_mutant_command(&mirror, &mutant_in(&proj), "foo.py", "op", None)
        .unwrap();
    let args: Vec<_> = mc.cmd.get_args().collect();
    assert!(args.contains(&std::ffi::OsStr::new("--hypothesis-seed=9")));
    assert!(args.contains(&std::ffi::OsStr::new("-rfE")));
    assert!(!args.contains(&std::ffi::OsStr::new("-x")));
    assert!(args.contains(&mirror.tests[0].as_os_str()));
    assert_eq!(mc.sole, None);
}

/// Too many `--select-tests` ids for argv: the baseline sweeps the whole
/// suite instead, still with the hypothesis seed.
#[cfg(unix)]
#[test]
fn baseline_falls_back_to_the_suite_when_ids_overflow_argv() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    let argv = tmp.path().join("argv");
    let py = tmp.path().join("python");
    std::fs::write(
        &py,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done > '{}'\n",
            argv.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    r.hypothesis_seed = Some(9);
    let id = "tests/test_x.py::test_case".to_string();
    r.limits.baseline_ids = Some(vec![id.clone(); ARGV_BUDGET]);
    assert!(matches!(
        r.baseline().unwrap(),
        BaselineStatus::Passed { .. }
    ));
    let out = std::fs::read_to_string(&argv).unwrap();
    assert!(out.lines().any(|a| a == "--hypothesis-seed=9"), "{out}");
    assert!(!out.lines().any(|a| a == id), "ids dropped: {out}");
    assert!(out.lines().any(|a| a.ends_with("/tests")), "{out}");
}

/// A mutant whose covering tests overflow the OS argument limit still runs,
/// and so does its no-mutant check: the ids go in an `@file`.
#[cfg(unix)]
#[test]
fn a_selection_too_long_for_the_command_line_still_runs() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    // Stands in for `python`: logs how many ids each run's `@file` holds, and
    // fails only on the patched `foo.py` (`a` → `-`).
    let counts = tmp.path().join("counts");
    let py = tmp.path().join("python");
    std::fs::write(
        &py,
        format!(
            "#!/bin/sh\nfor a; do case \"$a\" in @*) grep -c :: \"${{a#@}}\" >> {};; esac; done\n\
             if head -c1 foo.py | grep -q -- -; then exit 1; fi\n",
            counts.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = runner(false, breadth_ctx(&proj));
    r.tests = vec![proj.join("tests")];
    r.python = Some(py);
    let pad = "x".repeat(1000);
    let n = select::argv_room() / pad.len() + 100;
    let ids: Vec<String> = (0..n).map(|i| format!("tests/t.py::t{i}_{pad}")).collect();
    let o = r
        .run_tests(&Arc::new(mutant_in(&proj)), &ids)
        .unwrap()
        .unwrap();
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    let counts = std::fs::read_to_string(&counts).unwrap();
    assert_eq!(
        counts,
        format!("{n}\n{n}\n"),
        "the mutant run and the check"
    );
}
