use super::*;

#[test]
fn rstest_mutant_runs_use_one_worker_unless_the_user_sets_n() {
    let args = |exe, user: &[&str]| {
        let mut cmd = Command::new("x");
        let user: Vec<String> = user.iter().map(|s| s.to_string()).collect();
        single_worker(&mut cmd, exe, &user);
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(args("rstest", &[]), ["-n", "0"]);
    assert!(args("rstest", &["-n4"]).is_empty());
    assert!(args("rstest", &["--numprocesses=2"]).is_empty());
    assert!(args("pytest", &[]).is_empty());
}

// --- should_capture: locks the #4 wiring (no capture unless it can pay off).

#[test]
fn should_capture_only_when_ordering_on_and_multiple_tests() {
    // Off → never capture, regardless of how many tests were selected.
    assert!(!should_capture(false, 0));
    assert!(!should_capture(false, 1));
    assert!(!should_capture(false, 5));
    // On but ≤1 selected → nothing to reorder next run, so no capture.
    assert!(!should_capture(true, 0));
    assert!(!should_capture(true, 1));
    // On and >1 selected → capture to learn the killer.
    assert!(should_capture(true, 2));
    assert!(should_capture(true, 100));
}

// --- select_args: locks the arg wiring (ordering, `-rfE`, sweep fallback).

use crate::kill_order::KillOrder;

fn sids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn assert_ids(sel: Selection, want_args: &[&str], want_capture: bool) -> Vec<String> {
    match sel {
        Selection::Ids { args, capture } => {
            assert_eq!(args, sids(want_args), "positional args");
            assert_eq!(capture, want_capture, "capture flag");
            args
        }
        Selection::Sweep => panic!("expected Ids, got Sweep"),
    }
}

#[test]
fn select_args_puts_whole_modules_last_and_drops_their_node_ids() {
    // click: an import-time module id between two `test_basic.py` ids made
    // pytest re-collect test_basic.py and exit 4.
    let ko = KillOrder::default();
    for smart in [true, false] {
        let sel = select_args(
            Some(&sids(&[
                "tests/a.py::x",
                "tests/m.py",
                "tests/m.py::inside",
                "tests/a.py::y[1-2]",
                "tests/n.py",
            ])),
            smart,
            false,
            &ko,
            "src/f.py",
            "op",
        );
        assert_ids(
            sel,
            &[
                "tests/a.py::x",
                "tests/a.py::y[1-2]",
                "tests/m.py",
                "tests/n.py",
            ],
            false,
        );
    }
}

#[test]
fn select_args_multi_test_captures_and_appends_rfe() {
    // Smart order on + >1 test → capture, and `-rfE` must be the last arg
    // so the summary surfaces the killer. This is the wiring the ignored
    // e2e can't cheaply guard.
    let ko = KillOrder::default();
    let sel = select_args(
        Some(&sids(&["t::a", "t::b"])),
        true,
        true,
        &ko,
        "src/f.py",
        "op",
    );
    assert_ids(sel, &["t::a", "t::b", "-rfE"], true);
}

#[test]
fn select_args_single_test_neither_captures_nor_adds_rfe() {
    // One selected test → nothing to reorder next run, so no capture and no
    // `-rfE` (piping + summary would be pure overhead).
    let ko = KillOrder::default();
    let sel = select_args(Some(&sids(&["t::only"])), true, true, &ko, "src/f.py", "op");
    assert_ids(sel, &["t::only"], false);
}

#[test]
fn select_args_smart_order_off_keeps_input_order_no_rfe() {
    // Ordering off → ids pass through untouched, never capture even with
    // many tests.
    let ko = KillOrder::default();
    let sel = select_args(
        Some(&sids(&["t::a", "t::b", "t::c"])),
        false,
        false,
        &ko,
        "src/f.py",
        "op",
    );
    assert_ids(sel, &["t::a", "t::b", "t::c"], false);
}

#[test]
fn select_args_reorders_by_history_then_appends_rfe() {
    // A learned killer must be lifted ahead of the coverage order, and
    // `-rfE` still trails the reordered ids.
    let mut ko = KillOrder::default();
    ko.record("src/f.py", "op", "t::c");
    ko.record("src/f.py", "op", "t::c");
    let sel = select_args(
        Some(&sids(&["t::a", "t::b", "t::c"])),
        true,
        true,
        &ko,
        "src/f.py",
        "op",
    );
    assert_ids(sel, &["t::c", "t::a", "t::b", "-rfE"], true);
}

#[test]
fn select_args_no_or_empty_coverage_is_sweep() {
    let ko = KillOrder::default();
    assert!(matches!(
        select_args(None, true, false, &ko, "src/f.py", "op"),
        Selection::Sweep
    ));
    assert!(matches!(
        select_args(Some(&[]), true, false, &ko, "src/f.py", "op"),
        Selection::Sweep
    ));
}

// --- wait_draining_stdout: guards the #2 deadlock fix.

fn never_called(_: &mut Child) {
    panic!("on_timeout must not fire when the child exits before the timeout");
}

#[test]
#[cfg(unix)]
fn wait_draining_does_not_deadlock_on_large_output() {
    // The child writes ~264 KiB to stdout — far past the ~64 KiB pipe
    // buffer. Without concurrent draining the child would block on `write`,
    // wedging the wait forever (the exact bug that turned a kill into a
    // false timeout). With draining it must complete and capture all bytes.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
            .arg("i=0; while [ $i -lt 8000 ]; do printf 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\\n'; i=$((i+1)); done")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn sh flooder");

    let (status, output) =
        wait_draining_stdout(child, Duration::from_secs(30), never_called).unwrap();
    assert!(status.expect("child exited, not timed out").success());
    let out = output.expect("stdout was piped");
    assert!(
        out.len() >= 200_000,
        "expected the full flood to be drained, got {} bytes",
        out.len()
    );
}

#[test]
#[cfg(unix)]
fn wait_draining_reaps_grandchild_holding_stdout_and_recovers() {
    // Regression for the bounded-drain fix: the direct child exits, but a
    // backgrounded grandchild inherited the stdout write end, so the read
    // never EOFs. An unbounded `join` would wedge the worker forever *and*
    // leak the reader thread. Instead, once the grace elapses we kill the
    // process group (via `on_timeout`) to reap the grandchild — closing the
    // pipe so the reader EOFs and its thread exits — then make one final
    // collect that recovers the `done` the child already wrote.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("sleep 30 & echo done") // shell exits; the `sleep` keeps stdout open
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    with_new_process_group(&mut cmd); // so kill_group reaches the `sleep`
    let child = cmd.spawn().expect("spawn sh");

    let settle = Duration::from_millis(150);
    let grace = Duration::from_millis(300);
    let mut fired = 0;
    let start = std::time::Instant::now();
    let (status, output) = wait_draining_stdout_with_grace(
        child,
        Duration::from_secs(30),
        || None,
        settle,
        grace,
        |c| {
            fired += 1;
            kill_group(c); // reap the lingering grandchild → releases the pipe
        },
    )
    .unwrap();
    let elapsed = start.elapsed();

    assert!(
        status.expect("child exited, not timed out").success(),
        "the direct child exited 0"
    );
    assert_eq!(
        fired, 1,
        "grace overrun must fire the group-kill exactly once"
    );
    assert_eq!(
        output.as_deref().map(str::trim),
        Some("done"),
        "reaping the grandchild must recover the child's output, got {output:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "must return within ~2×grace, not block on the never-EOFing pipe (took {elapsed:?})"
    );
}

#[test]
#[cfg(unix)]
fn wait_draining_leaked_subprocess_bounded_by_settle_not_grace() {
    // Finding #2 regression guard: a test that leaks a background
    // subprocess holding stdout must cost only ~DRAIN_SETTLE per captured
    // mutant, NOT the full DRAIN_GRACE. Prove it with a SMALL settle and a
    // LARGE grace: the first collect must overrun `settle` and fire the
    // group-kill promptly, so the whole call returns on the order of
    // `settle` even though `grace` is many times larger. A regression that
    // waited `grace` before killing (the old single-timeout behavior) would
    // blow this bound.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("sleep 30 & echo done")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    with_new_process_group(&mut cmd);
    let child = cmd.spawn().expect("spawn sh");

    let settle = Duration::from_millis(100);
    let grace = Duration::from_secs(5); // deliberately >> settle
    let start = std::time::Instant::now();
    let (status, output) = wait_draining_stdout_with_grace(
        child,
        Duration::from_secs(30),
        || None,
        settle,
        grace,
        |c| {
            kill_group(c);
        },
    )
    .unwrap();
    let elapsed = start.elapsed();

    assert!(status.expect("child exited").success());
    assert_eq!(output.as_deref().map(str::trim), Some("done"));
    // The kill fires after `settle`; the post-kill collect EOFs at once. Must
    // be far below `grace` — generous headroom for a loaded CI scheduler.
    assert!(
        elapsed < Duration::from_secs(2),
        "leaked-subprocess drain must be bounded by settle ({settle:?}), not grace \
             ({grace:?}); took {elapsed:?}"
    );
}

#[test]
#[cfg(unix)]
fn wait_draining_lagging_drain_without_grandchild_does_not_group_kill() {
    // The drain-overrun-race fix. The direct child writes a large flood and
    // exits with NO grandchild, so the pipe's write end is already closed —
    // but the reader's lossy-decode of ~30 MiB takes longer than a tiny
    // `settle`, so the first collect times out. The OLD code read that
    // timeout as "a grandchild holds the pipe" and fired the group-kill;
    // since `wait_timeout` had already reaped the leader (freeing its pid),
    // that `kill(-pgid)` could land on a recycled process group. The fix
    // gates the kill on `eof_reached`: `read_to_end` has already returned
    // (EOF observed, flag set before the slow decode), so the kill MUST NOT
    // fire — the lagging bytes are simply collected over the grace.
    //
    // `settle` is tiny (decode outlasts it → first collect misses) but the
    // residual read after the leader exits is only a pipe-buffer's worth
    // (~microseconds), so `eof_reached` is reliably true by the time the
    // branch is reached.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("head -c 31457280 /dev/zero | tr '\\0' a") // 30 MiB of 'a', no grandchild
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    with_new_process_group(&mut cmd); // group exists, but nothing survives the leader
    let child = cmd.spawn().expect("spawn sh flooder");

    let settle = Duration::from_millis(2);
    let grace = Duration::from_secs(10);
    let (status, output) = wait_draining_stdout_with_grace(
        child,
        Duration::from_secs(30),
        || None,
        settle,
        grace,
        |_| {
            panic!("group-kill must not fire when the pipe is already EOF'd (no grandchild)");
        },
    )
    .unwrap();

    assert!(status.expect("child exited, not timed out").success());
    let out = output.expect("lagging drain must still be recovered over the grace");
    assert_eq!(
        out.len(),
        31_457_280,
        "the full flood must be captured without a group-kill"
    );
}

#[test]
#[cfg(unix)]
fn wait_draining_keeps_capture_despite_non_utf8_bytes() {
    // A stray non-UTF-8 byte must not discard the whole capture (the old
    // `read_to_string` behavior): we lossy-decode, so the surrounding
    // `FAILED <nodeid>` line still survives to be parsed. Prints a raw
    // 0xFF byte, then a normal summary line.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("printf '\\377\\n'; printf 'FAILED tests/t.py::x - E\\n'")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn sh");

    let (status, output) =
        wait_draining_stdout(child, Duration::from_secs(30), never_called).unwrap();
    assert!(status.expect("exited").success());
    let out = output.expect("stdout was piped");
    assert_eq!(
        crate::kill_order::parse_first_failed(&out).as_deref(),
        Some("tests/t.py::x"),
        "lossy decode must preserve the FAILED line, got {out:?}"
    );
}

#[test]
fn wait_draining_returns_none_output_when_stdout_not_piped() {
    // stdout null → no reader thread, output is None, status still returned.
    let mut cmd = Command::new(if cfg!(windows) { "cmd" } else { "true" });
    if cfg!(windows) {
        cmd.arg("/C").arg("exit 0");
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn trivial process");

    let (status, output) =
        wait_draining_stdout(child, Duration::from_secs(30), never_called).unwrap();
    assert!(status.expect("exited").success());
    assert!(output.is_none(), "no pipe → no captured output");
}

#[test]
#[cfg(unix)]
fn wait_draining_times_out_and_invokes_on_timeout() {
    // A child that outlives the timeout must return `(None, None)` and have
    // `on_timeout` invoked exactly once to terminate it.
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("sleep 30")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn sleeper");

    let mut killed = false;
    let (status, output) = wait_draining_stdout(child, Duration::from_millis(200), |c| {
        killed = true;
        let _ = c.kill();
    })
    .unwrap();
    assert!(status.is_none(), "should have timed out");
    assert!(output.is_none(), "timeout path captures no output");
    assert!(killed, "on_timeout must fire to kill the hung child");
}

#[test]
#[cfg(unix)]
fn timeout_makes_the_verdict_order_sensitive() {
    // Guards the corrected docs claim: ordering never changes kill/survive,
    // but WITH a per-mutant timeout the killed↔timed_out verdict *is*
    // order-sensitive — which is exactly why smart ordering (killer first)
    // helps, and why enabling it can flip a borderline mutant.
    //
    // `runner` emulates pytest `-x`: it runs its positional "tests" in the
    // given order, `slow` sleeps past the timeout (a passing-but-slow test),
    // `fail` exits non-zero immediately (the killing test, short-circuiting).
    // Same test SET, two orders, one short timeout → two different verdicts.
    let runner = "for t in \"$@\"; do \
                        case $t in \
                          slow) sleep 5;; \
                          fail) exit 1;; \
                        esac; \
                      done; exit 0";
    let spawn = |order: &[&str]| {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(runner).arg("sh"); // $0 then positionals
        for t in order {
            cmd.arg(t);
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        with_new_process_group(&mut cmd); // so kill_group reaps the `sleep`
        cmd.spawn().expect("spawn sh runner")
    };
    let timeout = Duration::from_millis(300);

    // Killer first → `-x` short-circuits before the slow test → KILLED
    // (non-zero exit within the timeout).
    let (status, _) = wait_draining_stdout(spawn(&["fail", "slow"]), timeout, kill_group).unwrap();
    let killer_first = status.expect("killer-first must exit, not time out");
    assert!(
        !killer_first.success(),
        "killer-first is a kill (non-zero exit)"
    );

    // Killer last → the slow test runs first and blows the timeout before the
    // killer is ever reached → TIMED_OUT. Same set, opposite verdict.
    let (status, _) = wait_draining_stdout(spawn(&["slow", "fail"]), timeout, kill_group).unwrap();
    assert!(
        status.is_none(),
        "killer-last must time out before reaching the killer"
    );
}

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
        tests: PathBuf::from("tests"),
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

#[test]
fn baseline_ids_over_the_argv_budget_do_not_fit() {
    let id = "tests/test_x.py::test_case".to_string();
    assert!(fits_argv(&vec![id.clone(); 10]));
    assert!(!fits_argv(&vec![id; ARGV_BUDGET]));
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
fn set_timeout_replaces_the_per_mutant_timeout() {
    let mut r = runner(false, Arc::new(CoverageContexts::default()));
    r.set_timeout(Duration::from_secs(7));
    assert_eq!(r.timeout, Duration::from_secs(7));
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
    r.tests = proj.join("tests");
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
        r.tests = proj.join("tests");
        r.python = Some(py);
        let ids = ["tests/t.py::a".to_string(), "tests/t.py::b".to_string()];
        let m = Arc::new(mutant_in(&proj));
        let first = r.run_tests(&m, &ids).unwrap().unwrap();
        let second = r.run_tests(&m, &ids).unwrap().unwrap();
        let log = std::fs::read_to_string(&calls).unwrap();
        let runs = log.lines().filter(|l| l.starts_with("-m pytest")).count();
        (first, second, runs)
    };
    // Fails whether or not `foo.py` is patched (`a` → `-`).
    let (o, again, runs) = run("echo FAILED tests/t.py::b\nexit 1\n");
    let MutantOutcome::Error { message, .. } = &o else {
        panic!("{o:?}")
    };
    assert!(message.contains("tests/t.py::a tests/t.py::b"), "{message}");
    assert!(matches!(again, MutantOutcome::Error { .. }), "{again:?}");
    assert_eq!(
        runs, 4,
        "two mutant runs, the check and its retry, then cached"
    );
    // Fails only on the patched file: a real kill.
    let (o, _, runs) =
        run("if head -c1 foo.py | grep -q -- -; then echo FAILED tests/t.py::b; exit 1; fi\n");
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    assert_eq!(runs, 3);
    // The re-check can't collect the ids (exit 4) while the patched run
    // failed: no evidence against the kill.
    let (o, _, _) = run(
        "if head -c1 foo.py | grep -q -- -; then echo FAILED tests/t.py::b; exit 1; fi\nexit 4\n",
    );
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    // The check fails once (a flaky test), then passes: the kill stands.
    let (o, _, runs) = run(
            "if head -c1 foo.py | grep -q -- -; then echo FAILED tests/t.py::b; exit 1; fi\n\
             case \"$*\" in *pytest*) ;; *) exit 0;; esac\n\
             f=\"$(dirname \"$0\")/flaked\"\nif [ -e \"$f\" ]; then exit 0; fi\ntouch \"$f\"\nexit 1\n",
        );
    assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
    assert_eq!(runs, 4, "two mutant runs, the check and its retry");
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
        r.tests = proj.join("tests");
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
    r.tests = proj.join("tests");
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

/// `set_timeout` (the `--timeout-factor` budget) replaces the per-mutant
/// cap the runner was built with.
#[cfg(unix)]
#[test]
fn set_timeout_shortens_the_per_mutant_cap() {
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
    r.tests = proj.join("tests");
    r.python = Some(py);
    r.set_timeout(Duration::from_millis(300));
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
    r.tests = proj.join("tests");
    r.python = Some(py);
    r.plugin = true;
    r.set_timeout(Duration::from_secs(1));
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

/// A mutant that allocates past `set_memory_cap` fails with `MemoryError`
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
    r.tests = proj.join("tests");
    r.python = Some(py);
    let m = Arc::new(mutant_in(&proj));
    let o = r.audit(&m, "tests/t.py::k").unwrap().unwrap();
    assert!(matches!(o, MutantOutcome::Survived { .. }), "{o:?}");
    r.set_memory_cap(256 << 20);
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
    r.tests = proj.join("tests");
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
    r.tests = proj.join("tests");
    r.python = Some(py);
    let id = |root: &Path| format!("tests/t.py::k[{}/x]", root.display());
    r.baseline_ids = Some(vec![id(&proj)]);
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
    r.tests = proj.join("tests");
    r.python = Some(py);
    r.baseline().unwrap();
    let root = std::fs::read_to_string(&seen).unwrap();
    assert!(!root.trim().is_empty(), "PYTEST_DEBUG_TEMPROOT unset");
}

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
    let mirror = crate::runner::build_mirror(&proj.join("tests"), IsolationMode::Copy).unwrap();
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
    let mirror = crate::runner::build_mirror(&tests, IsolationMode::Copy).unwrap();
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

#[test]
fn result_file_is_removed_on_drop_and_paths_are_unique() {
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let mirror = crate::runner::build_mirror(&tests, IsolationMode::Copy).unwrap();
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

#[test]
fn select_args_learn_killer_captures_without_smart_order() {
    // The killer-keyed cache needs the killer even with ordering off.
    let ko = KillOrder::default();
    let sel = select_args(Some(&sids(&["t::a", "t::b"])), false, true, &ko, "f", "op");
    assert_ids(sel, &["t::a", "t::b", "-rfE"], true);
    let sel = select_args(Some(&sids(&["t::only"])), false, true, &ko, "f", "op");
    assert_ids(sel, &["t::only"], false);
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
    r.tests = proj.join("tests");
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
    assert!(args.contains(&mirror.tests.as_os_str()));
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
    r.tests = proj.join("tests");
    r.python = Some(py);
    r.hypothesis_seed = Some(9);
    let id = "tests/test_x.py::test_case".to_string();
    r.baseline_ids = Some(vec![id.clone(); ARGV_BUDGET]);
    assert!(matches!(
        r.baseline().unwrap(),
        BaselineStatus::Passed { .. }
    ));
    let out = std::fs::read_to_string(&argv).unwrap();
    assert!(out.lines().any(|a| a == "--hypothesis-seed=9"), "{out}");
    assert!(!out.lines().any(|a| a == id), "ids dropped: {out}");
    assert!(out.lines().any(|a| a.ends_with("/tests")), "{out}");
}
