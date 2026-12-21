//! Why a served run can't stand, and the warnings that explain it: failure
//! reasons, fork memory headroom, unreproduced kills, unconfirmed runs.

use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use tracing::warn;

use super::{hung_in_a_test, Normal, Served};

/// The distinct first lines of `failing`'s errors, most common first:
/// "; failures: MemoryError (95), AssertionError: … (2)". Empty when none
/// came with one.
pub(super) fn failure_reasons(failing: &[String], why: &HashMap<String, String>) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for test in failing {
        if let Some(w) = why.get(test) {
            *counts.entry(w.as_str()).or_default() += 1;
        }
    }
    if counts.is_empty() {
        return String::new();
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let shown: Vec<String> = counts
        .iter()
        .take(5)
        .map(|(w, n)| format!("{w} ({n})"))
        .collect();
    let more = counts.len().saturating_sub(5);
    format!(
        "; failures: {}{}",
        shown.join(", "),
        if more > 0 {
            format!(", {more} other(s)")
        } else {
            String::new()
        }
    )
}

/// How much room `--max-memory` leaves a fork: `RLIMIT_DATA` counts what the
/// child inherits from the template (the whole suite imported), so a test
/// gets `cap - data`, less than a normal run of it would. `(warn, message)`;
/// a warning under [`FORK_HEADROOM_WARN`].
pub(super) fn fork_headroom(data: u64, cap: u64) -> (bool, String) {
    const MIB: u64 = 1 << 20;
    let left = cap.saturating_sub(data);
    let msg = format!(
        "schemata: the template holds {} MiB, which each fork's --max-memory cap of {} MiB \
         counts; {} MiB left per mutant",
        data / MIB,
        cap / MIB,
        left / MIB
    );
    (left < FORK_HEADROOM_WARN, msg)
}

/// Below this much room under the cap (see [`fork_headroom`]), tests that
/// allocate fail in a fork with `MemoryError` where a normal run passes.
pub(super) const FORK_HEADROOM_WARN: u64 = 1 << 30;

/// Whether a served run can stand as the mutant's verdict. The schema has no
/// say over a child that broke itself (exit 3 with a traceback) or a selection
/// the template didn't collect (exit 4: pytest would have been asked for ids
/// outside the tests path); the spawn path answers those.
pub(super) fn usable(served: &Served) -> bool {
    unusable(served).is_none()
}

/// Why `served` can't stand as the verdict (see [`usable`]); `None` when it can.
pub(super) fn unusable(served: &Served) -> Option<Normal> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if let Some(tb) = &served.error {
        if !WARNED.swap(true, Ordering::Relaxed) {
            warn!("--schemata: a forked run failed internally; running such mutants normally. First failure:\n{tb}");
        }
        return Some(Normal::ChildBroke);
    }
    // A crashed child (a fork-unsafe system framework, macOS) isn't the
    // mutant's verdict either: pytest scores a signal death as a kill.
    // A timeout is one only inside a test whose run confirmation reproduced
    // with no mutant active; a hang before any test began (collection, the
    // helper) has nothing to confirm, so the spawn path decides.
    if served.status.is_none() && !hung_in_a_test(served) {
        Some(Normal::HungOutsideTest)
    } else if served.unconfirmed {
        Some(Normal::Unconfirmed)
    } else if served.unreproduced {
        Some(Normal::NotReproduced)
    } else if served.status.is_some_and(crash_signal) {
        Some(Normal::Crashed)
    } else if served.status.and_then(|s| s.code()) == Some(4) {
        Some(Normal::NotCollected)
    } else {
        None
    }
}

pub(super) fn warn_unreproduced(served: &Served, again: &Result<Served>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!("--schemata: {}", unreproduced_message(served, again));
    }
}

pub(super) fn unreproduced_message(served: &Served, again: &Result<Served>) -> String {
    let failed = if served.result.failures.is_empty() {
        "a test".to_string()
    } else {
        some_ids(&served.result.failures)
    };
    let rerun = match again {
        Ok(s) if s.error.is_none() && s.status.is_some_and(|st| st.success()) => {
            "passed".to_string()
        }
        again => format!("didn't fail the same way ({})", unconfirmed_cause(again)),
    };
    format!(
        "{failed} failed with a mutant active{}, and re-run with it the same tests \
         {rerun}; such kills run normally. Forks share one copy of the project: a \
         test that writes files into it, even briefly, can break tests running at \
         the same time in other forks (use tmp_path for files tests write)",
        failure_reasons(&served.result.failures, &served.why)
    )
}

pub(super) fn warn_unconfirmed(ran: &[String], run: &Result<Served>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!(
            "--schemata: {}, run after {} test(s) in a forked run with no mutant active; \
             mutants such tests kill or hang run normally",
            unconfirmed_cause(run),
            ran.len()
        );
    }
}

/// What went wrong in a no-mutant confirmation run: the tests that failed
/// and why, the test it hung in, or how the run itself broke.
pub(super) fn unconfirmed_cause(run: &Result<Served>) -> String {
    match run {
        Err(e) => format!("the run got no answer ({e:#})"),
        Ok(s) if s.error.is_some() => format!(
            "the forked run broke ({})",
            s.error
                .as_deref()
                .unwrap_or_default()
                .trim()
                .lines()
                .last()
                .unwrap_or_default()
        ),
        Ok(s) if !s.result.failures.is_empty() => format!(
            "{} fail{}",
            some_ids(&s.result.failures),
            failure_reasons(&s.result.failures, &s.why)
        ),
        Ok(s) => match (&s.result.unfinished, s.status) {
            (Some(test), _) => format!("{test} hangs"),
            (None, Some(st)) => format!("the run exited {st}"),
            (None, None) => "the run timed out before any test".to_string(),
        },
    }
}

/// `ids` for a log line: the first ten, then how many more.
pub(super) fn some_ids(ids: &[String]) -> String {
    const SHOWN: usize = 10;
    let head = ids[..ids.len().min(SHOWN)].join(", ");
    match ids.len().saturating_sub(SHOWN) {
        0 => head,
        more => format!("{head} and {more} more"),
    }
}

/// Died of a crash signal. A timeout's kill isn't one: a timed-out run has no
/// status at all.
pub(super) fn crash_signal(status: ExitStatus) -> bool {
    matches!(
        status.signal(),
        Some(
            libc::SIGSEGV
                | libc::SIGBUS
                | libc::SIGABRT
                | libc::SIGILL
                | libc::SIGFPE
                | libc::SIGTRAP
        )
    )
}
