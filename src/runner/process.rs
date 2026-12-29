//! Waiting on a spawned test process: bounded stdout drain, timeout kill,
//! and the per-mutant worker count. Shared by every runner and `fermut hom`.

use std::io::Read;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use wait_timeout::ChildExt;

/// How long to wait for the stdout drain to *settle* once the direct child has
/// exited. An exited child has already flushed and closed its own write end, so
/// its bytes are sitting in the pipe and the reader EOFs after a microsecond
/// memcpy — this only needs to cover reading whatever is buffered, even a large
/// flood. If it overruns, the write end is still open, which after the leader
/// exited means a *grandchild* inherited it: the process group is therefore
/// still alive, so it is safe to release the pipe by killing the group. Kept
/// short so a test that leaks a background subprocess costs ~this, not the full
/// [`DRAIN_GRACE`], per captured mutant.
const DRAIN_SETTLE: Duration = Duration::from_millis(500);

/// Upper bound on the *final* collect after the process group has been killed
/// (grandchild reaped, pipe closing). Only a backstop — the reader EOFs almost
/// immediately once the write end is gone.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Wait for `child` with `timeout` while concurrently draining its stdout on a
/// dedicated thread. Draining concurrently is load-bearing: if the child fills
/// its stdout pipe (~64 KiB) it blocks on `write`, which would wedge
/// `wait_timeout` forever and turn a kill into a false timeout — silently
/// changing the verdict. `on_timeout` terminates the child's process group;
/// it fires on the timeout path, and also on the rare grace-overrun path below.
/// Returns the exit status (`None` = timed out) and the captured stdout (`None`
/// when stdout wasn't piped, or when even the group-kill couldn't recover it).
///
/// The drain result is delivered over a channel, not a bare `JoinHandle::join`,
/// so the wait for it is *bounded*: if the child exits but a grandchild still
/// holds the pipe's write end the read never EOFs, and joining would wedge this
/// worker forever. We wait only [`DRAIN_SETTLE`] for the drain to finish; on
/// overrun (⇒ a grandchild holds the pipe) we call `on_timeout` (the same
/// process-group kill used on the timeout path) to reap the lingering grandchild
/// — closing the write end so the reader EOFs and its thread exits instead of
/// leaking for the worker's lifetime — then make one final collect bounded by
/// [`DRAIN_GRACE`], which usually *recovers* the datapoint the child already
/// wrote. Bytes are decoded lossily rather than via `read_to_string` so a single
/// non-UTF-8 byte can't discard the whole capture.
pub(crate) fn wait_draining_stdout(
    child: Child,
    timeout: Duration,
    on_timeout: impl FnMut(&mut Child),
) -> Result<(Option<ExitStatus>, Option<String>)> {
    wait_draining_stdout_with_grace(
        child,
        timeout,
        || None,
        DRAIN_SETTLE,
        DRAIN_GRACE,
        on_timeout,
    )
}

/// [`wait_draining_stdout`], but at the deadline `extend` may grant the child
/// more time (once): `Some(more)` waits `more` longer before killing it.
pub(crate) fn wait_draining_stdout_extending(
    child: Child,
    timeout: Duration,
    extend: impl FnOnce() -> Option<Duration>,
    on_timeout: impl FnMut(&mut Child),
) -> Result<(Option<ExitStatus>, Option<String>)> {
    wait_draining_stdout_with_grace(
        child,
        timeout,
        extend,
        DRAIN_SETTLE,
        DRAIN_GRACE,
        on_timeout,
    )
}

/// [`wait_draining_stdout`] with the settle and grace injected, so a test can
/// prove the bounds hold without waiting the full [`DRAIN_SETTLE`]/[`DRAIN_GRACE`].
fn wait_draining_stdout_with_grace(
    mut child: Child,
    timeout: Duration,
    extend: impl FnOnce() -> Option<Duration>,
    settle: Duration,
    grace: Duration,
    mut on_timeout: impl FnMut(&mut Child),
) -> Result<(Option<ExitStatus>, Option<String>)> {
    // `eof_reached` is flipped by the reader thread the instant `read_to_end`
    // returns — which happens only when *every* write end of the pipe is
    // closed. It is the provable "pipe is closed" signal the success arm needs:
    // an atomic load can't lag the way an `mpsc` delivery can under a loaded
    // scheduler, so `!eof_reached` after the settle means a write end is still
    // open (a grandchild inherited it), not merely that the drained string is
    // slow to arrive over the channel.
    let eof_reached = Arc::new(AtomicBool::new(false));
    let mut reader = child.stdout.take().map(|mut out| {
        let (tx, rx) = std::sync::mpsc::channel();
        let eof_reached = Arc::clone(&eof_reached);
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            // Record EOF before the (potentially large) lossy decode + send, so
            // the flag reflects "pipe closed" the moment it is true, regardless
            // of how long delivery takes.
            eof_reached.store(true, Ordering::Release);
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
        rx
    });
    let had_pipe = reader.is_some();
    // Take the drained output within `wait`. On overrun the receiver is left in
    // place (`reader` untouched) so a later attempt can still reap it; on success
    // it's consumed. `None` when stdout wasn't piped or `wait` elapsed.
    let collect =
        |reader: &mut Option<std::sync::mpsc::Receiver<String>>, wait: Duration| match reader {
            Some(rx) => match rx.recv_timeout(wait) {
                Ok(s) => {
                    *reader = None;
                    Some(s)
                }
                Err(_) => None,
            },
            None => None,
        };

    let mut status = child
        .wait_timeout(timeout)
        .context("waiting on test runner")?;
    if status.is_none() {
        if let Some(more) = extend() {
            status = child.wait_timeout(more).context("waiting on test runner")?;
        }
    }
    match status {
        Some(status) => {
            // Only the short settle here — an exited leader's own output drains
            // in microseconds, so an *un-EOF'd* pipe past the settle means a
            // grandchild holds the write end (group still alive), not a slow
            // normal read.
            let mut output = collect(&mut reader, settle);
            // Two distinct reasons the collect can come back `None`:
            //
            //   1. A grandchild inherited the write end, so `read_to_end` is
            //      still blocked and `eof_reached` is false. The group is alive:
            //      kill it to release the pipe (also reaping the stray
            //      subprocess), then make one final bounded collect — this closes
            //      the reader's EOF so its thread exits instead of leaking, and
            //      usually recovers the datapoint the child already wrote.
            //   2. The pipe already EOF'd (`eof_reached` true) but the drained
            //      string is merely lagging over the channel on a loaded box.
            //      `kill(-pgid)` MUST NOT fire: `wait_timeout` already reaped the
            //      leader, freeing its pid, and if no member keeps the pgid
            //      reserved the id can be recycled — the kill would land on an
            //      unrelated group. Just wait out the grace for the lagging
            //      bytes; no signal.
            //
            //      Accepted cost: EOF means every write end is *closed*, but a
            //      grandchild that closed its stdout copy could still be running
            //      (and would keep the pgid reserved, making a kill technically
            //      safe *here*). We still don't kill: we can't distinguish that
            //      from the recycled-pgid case without a `kill(-pgid, 0)` probe
            //      that carries the identical TOCTOU race. Such a grandchild is
            //      left to run to completion rather than risk signalling a
            //      recycled group. Do NOT add a kill back on this branch.
            //
            // The `eof_reached` load is what makes case 2 *provable* rather than
            // inferred from timing — an atomic can't lag like the mpsc delivery.
            // (Contrast the timeout arm below, which kills *before* the child is
            // reaped, so recycling is impossible there.)
            if output.is_none() && had_pipe {
                if eof_reached.load(Ordering::Acquire) {
                    output = collect(&mut reader, grace);
                } else {
                    on_timeout(&mut child);
                    let _ = child.wait();
                    output = collect(&mut reader, grace);
                }
            }
            Ok((Some(status), output))
        }
        None => {
            on_timeout(&mut child);
            let _ = child.wait();
            // Reap the drain now that the pipe has closed (bounded like above).
            let _ = collect(&mut reader, grace);
            Ok((None, None))
        }
    }
}

/// One rstest worker per mutant run. rstest defaults to a pool of one
/// worker per core (`-n auto`), each collecting the suite, but fermut
/// already runs a mutant per core: one application suite ran ~200 interpreters at
/// once and every mutant hit its 30 s timeout. The baseline, a single run,
/// keeps the pool. A `-n` the user passes wins.
pub(crate) fn single_worker(cmd: &mut Command, exe: &str, user_args: &[String]) {
    let set = user_args
        .iter()
        .any(|a| a.starts_with("-n") || a.starts_with("--numprocesses"));
    if exe == "rstest" && !set {
        cmd.arg("-n").arg("0");
    }
}

#[cfg(test)]
mod tests;
