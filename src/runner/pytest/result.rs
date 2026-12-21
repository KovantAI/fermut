//! Per-run reporter result files: allocate, read through the mirror,
//! delete on drop; plus the timing and `--keep-output` tail built from a run.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::report::Timing;
use crate::runner::pytest_result::RunResult;
use crate::runner::Mirror;

/// Timing for one run: `wall` from spawn to exit, plus the reporter plugin's
/// test time when it loaded.
pub(super) fn run_timing(wall: Duration, reported: Option<&RunResult>) -> Timing {
    Timing {
        duration_ms: u64::try_from(wall.as_millis()).unwrap_or(u64::MAX),
        test_ms: reported.map(|r| (r.test_secs * 1000.0).round() as u64),
    }
}

/// A per-run reporter result file, deleted when dropped so a long run doesn't
/// accumulate one file per mutant in the worker's plugin directory.
pub(super) struct ResultFile(pub(super) PathBuf);

impl ResultFile {
    pub(super) fn read(&self, mirror: &Mirror) -> Option<RunResult> {
        // Map the parsed ids, not the raw JSON: there the path is escaped
        // (Windows `\\`), so a text replace would miss it or break a string.
        let bytes = std::fs::read(&self.0).ok()?;
        let mut r = RunResult::parse(&String::from_utf8_lossy(&bytes))?;
        let map = |id: &mut String| *id = mirror.text_from_mirror(id);
        r.collect_errors.iter_mut().for_each(map);
        r.failures.iter_mut().for_each(map);
        r.unfinished.iter_mut().for_each(map);
        r.began.iter_mut().for_each(map);
        r.deselected.iter_mut().for_each(map);
        Some(r)
    }
}

impl Drop for ResultFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Read a run's reporter result. When the plugin was requested and the run
/// exited on its own yet left no usable result, the plugin failed to load in
/// this environment: warn once per process (the run still gets a verdict via
/// the exit-code fallback) so a silently degraded run is visible.
pub(super) fn read_reported(
    mirror: &Mirror,
    result: Option<&ResultFile>,
    exited: bool,
) -> Option<RunResult> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let file = result?;
    let reported = file.read(mirror);
    if reported.is_none() && exited && !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "fermut's pytest reporter plugin produced no result; falling back to \
             exit codes and output parsing (disable it with --no-pytest-plugin)"
        );
    }
    reported
}

/// The tail of an errored run's output for `--keep-output`: the captured
/// stdout, then the log (stderr, and stdout when not captured), with mirror
/// paths shown as project paths. `None` when the run printed nothing.
pub(super) fn run_output(
    captured: Option<String>,
    log: Option<&tempfile::NamedTempFile>,
    mirror: &Mirror,
) -> Option<String> {
    let logged = log
        .and_then(|f| std::fs::read(f.path()).ok())
        .map(|b| mirror.text_from_mirror(&String::from_utf8_lossy(&b)));
    let text = [captured, logged]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    crate::report::output_tail(&text)
}

/// A result-file path unique across every run in this process.
pub(super) fn next_result_path(dir: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(
        "result-{}.jsonl",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

#[cfg(test)]
mod tests;
