use super::*;
#[cfg(unix)]
use crate::runner::process_group::{kill_group, with_new_process_group};
use std::process::Stdio;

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
