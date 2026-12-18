//! pytest-compatible runner.
//!
//! Invokes `<exe> -x --tb=no -q [--hypothesis-seed=N] [<extra args>]
//! <mirrored-tests>` per mutant inside the per-worker project mirror managed
//! by `with_worker_mirror`. Exit 0 → mutant
//! survived; non-zero → killed; wall-clock past `--timeout` → timed out.
//!
//! `exe` is the framework executable — `pytest`, or `rstest` (a pytest-CLI-
//! compatible drop-in). Both accept the same flags and node-id positionals, so
//! one implementation drives either; only the program name differs.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wait_timeout::ChildExt;

use super::exit::{
    anomaly_message, classify_exit, is_collection_failure, is_project_config_error, ExitVerdict,
    TestTool, PYTEST_INTERNAL_ERROR, PYTEST_USAGE_ERROR,
};
use super::pristine::{record_clean_run, Pristine};
use super::process_group::kill_group;
#[cfg(all(test, unix))]
use super::process_group::with_new_process_group;
use super::pytest_result::{RunResult, REPORTER_MODULE, RESULT_ENV};
use super::{
    build_baseline_mirror, configure_mirror_cmd, mirror_pythonpath, run_baseline_with_timeout,
    run_patched, BaselineStatus, Runner,
};
use crate::config::IsolationMode;
use crate::filter::coverage::CoverageContexts;
use crate::mutator::Mutant;
use crate::report::{MutantOutcome, Timing};
use crate::sync::lock_recover;

pub struct PytestRunner {
    pub(super) tests: PathBuf,
    pub(super) timeout: Duration,
    /// Per-mutant memory cap in bytes, set after the baseline.
    pub(super) mem_cap: Option<u64>,
    pub(super) baseline_timeout: Duration,
    /// The most a slow run may take in all, extension included (see
    /// [`super::stall`]).
    pub(super) timeout_ceiling: Duration,
    pub(super) hypothesis_seed: Option<u64>,
    pub(super) extra_args: Vec<String>,
    pub(super) isolation: IsolationMode,
    pub(super) coverage: Option<Arc<CoverageContexts>>,
    /// Interpreter to run the framework with. `Some` → `<python> -m <exe>`
    /// (rstest: the binary beside it); `None` → bare `<exe>` from `PATH`.
    pub(super) python: Option<PathBuf>,
    /// Framework executable / module name: `pytest` or the `rstest` drop-in.
    pub(super) exe: &'static str,
    /// Smart test ordering on. When set, coverage-selected ids are reordered —
    /// the cold-start breadth prior (fewest of the mutated file's lines) first,
    /// then any learned `(file, operator)` killer lifted ahead of that — and
    /// killers observed this run are learned into `kill_sink`.
    pub(super) smart_order: bool,
    /// Immutable kill-order history, read to order selected tests (no lock).
    pub(super) kill_order: Arc<crate::kill_order::KillOrder>,
    /// Kills learned this run, folded into the sidecar by the engine afterward.
    kill_sink: Arc<Mutex<Vec<crate::kill_order::KillRecord>>>,
    /// Kill-set recording on (the higher-order-mutant experiment). When set, the
    /// per-mutant command drops `-x` and always captures stdout, and every
    /// mutant's full kill-set is pushed to `kill_set_sink`.
    pub(super) record_kill_sets: bool,
    /// Per-mutant kill-sets recorded this run, drained by the engine to JSONL.
    kill_set_sink: Arc<Mutex<Vec<super::kill_sets::KillSetRecord>>>,
    /// Name the killing test on each `Killed` outcome (for the killer-keyed
    /// cache), capturing output when several tests are selected. On whenever
    /// the verdict cache is.
    learn_killer: bool,
    /// Base for the `(file, operator)` history key — the run's `source_root`.
    /// Mutant files are made relative to this so the sidecar survives
    /// moves/checkouts.
    key_base: PathBuf,
    /// Load fermut's reporter plugin into each per-mutant run and read its
    /// structured result (see [`super::pytest_result`]) instead of parsing
    /// stdout. Off → the exit-code + `-rfE` path only.
    plugin: bool,
    /// `--select-tests`: the baseline runs only these node ids (the tests
    /// mutants will be run against), not the whole suite. `None` → full suite.
    baseline_ids: Option<Vec<String>>,
    /// What the last green baseline deselected (needs the plugin).
    deselection: Mutex<Option<super::Deselection>>,
    /// A private `HOME` per mirror (and per schemata fork).
    pub(super) private_home: bool,
    /// `--keep-output`: put the killer's failure text and an errored run's
    /// pytest output on the outcome.
    keep_output: bool,
    /// Whether a killing run's ordered test ids pass with no mutant applied,
    /// by id list (see [`Self::confirms`]).
    confirmed: Mutex<HashMap<Vec<String>, bool>>,
}

/// Construction parameters for [`PytestRunner`], bundled so the runner is
/// built from one value instead of a 13-argument call. Every field is sourced
/// off the runtime [`Config`] (or derived from it) by [`super::build`].
pub struct PytestConfig {
    pub tests: PathBuf,
    pub timeout: Duration,
    pub baseline_timeout: Duration,
    pub timeout_ceiling: Duration,
    pub hypothesis_seed: Option<u64>,
    pub extra_args: Vec<String>,
    pub private_home: bool,
    pub isolation: IsolationMode,
    pub coverage: Option<Arc<CoverageContexts>>,
    pub python: Option<PathBuf>,
    pub exe: &'static str,
    pub smart_order: bool,
    pub kill_order: Arc<crate::kill_order::KillOrder>,
    pub kill_sink: Arc<Mutex<Vec<crate::kill_order::KillRecord>>>,
    pub record_kill_sets: bool,
    pub kill_set_sink: Arc<Mutex<Vec<super::kill_sets::KillSetRecord>>>,
    pub learn_killer: bool,
    pub key_base: PathBuf,
    pub plugin: bool,
    pub baseline_ids: Option<Vec<String>>,
    pub keep_output: bool,
}

impl PytestRunner {
    pub fn new(config: PytestConfig) -> Self {
        let PytestConfig {
            tests,
            timeout,
            baseline_timeout,
            timeout_ceiling,
            hypothesis_seed,
            extra_args,
            private_home,
            isolation,
            coverage,
            python,
            exe,
            smart_order,
            kill_order,
            kill_sink,
            record_kill_sets,
            kill_set_sink,
            learn_killer,
            key_base,
            plugin,
            baseline_ids,
            keep_output,
        } = config;
        // pytest rejects `--hypothesis-seed` outright ("unrecognized
        // arguments") when the Hypothesis plugin isn't installed, which would
        // abort the baseline. Probe once and drop the seed instead.
        let hypothesis_seed = hypothesis_seed.filter(|_| {
            let ok = importable(python.as_deref(), "hypothesis");
            if !ok {
                tracing::warn!("hypothesis not installed; ignoring hypothesis_seed");
            }
            ok
        });
        Self {
            tests,
            timeout,
            mem_cap: None,
            baseline_timeout,
            timeout_ceiling,
            hypothesis_seed,
            extra_args,
            private_home,
            isolation,
            coverage,
            python,
            exe,
            smart_order,
            kill_order,
            kill_sink,
            record_kill_sets,
            kill_set_sink,
            learn_killer,
            key_base,
            plugin,
            baseline_ids,
            keep_output,
            deselection: Mutex::new(None),
            confirmed: Mutex::new(HashMap::new()),
        }
    }

    /// `(source-root-relative file, operator name)` history key for a mutant.
    /// The file is stripped of `key_base` (the run's `source_root`).
    pub(super) fn kill_key(&self, mutant: &Mutant) -> (String, &'static str) {
        let file = mutant
            .file
            .strip_prefix(&self.key_base)
            .unwrap_or(&mutant.file)
            .to_string_lossy()
            .replace('\\', "/");
        (file, mutant.operator.name())
    }

    /// Parse the killing test's node id from captured pytest output (the `-rfE`
    /// summary) and, under smart ordering, append it to the shared sink for the
    /// engine to fold into the kill-order sidecar. Returns the node id so the
    /// outcome can carry it too (one parse, two uses). Best-effort: any misfire
    /// (no failure line, unparsable) just forfeits this datapoint. A poisoned
    /// sink is recovered via [`lock_recover`] so a panicked worker can't
    /// silently stop ordering from learning for the rest of the run.
    fn record_killer(&self, output: &str, file: &str, op: &'static str) -> Option<String> {
        let nodeid = crate::kill_order::parse_first_failed(output)?;
        Some(self.learn_killer_id(nodeid, file, op))
    }

    /// Under smart ordering, queue `nodeid` as the `(file, op)` killer for the
    /// kill-order sidecar. Returns it for the outcome to carry.
    fn learn_killer_id(&self, nodeid: String, file: &str, op: &'static str) -> String {
        if self.smart_order {
            lock_recover(&self.kill_sink).push(crate::kill_order::KillRecord {
                file: file.to_string(),
                operator: op.to_string(),
                nodeid: nodeid.clone(),
            });
        }
        nodeid
    }

    /// The node ids to run `mutant` against, breadth-ordered under smart
    /// ordering (the learned-killer lift comes after, in [`select_args`] or the
    /// schemata runner): `only` when given (an audit), else the coverage
    /// selection. `None` without coverage data — run the whole suite.
    pub(super) fn coverage_ids(
        &self,
        mutant: &Mutant,
        only: Option<&[&str]>,
    ) -> Option<Vec<String>> {
        match only {
            Some(ts) => Some(ts.iter().map(|t| (*t).to_string()).collect()),
            None => self.coverage.as_ref().and_then(|ctx| {
                ctx.tests_for_mutant(mutant).map(|ids| {
                    self.ordered_ids(ctx, mutant, ids)
                        .into_iter()
                        .cloned()
                        .collect()
                })
            }),
        }
    }

    /// Cold-start breadth ordering of the coverage-selected node ids: with smart
    /// ordering the test most focused on the mutated file (fewest of its lines
    /// covered) leads so `-x` short-circuits sooner; otherwise the caller's
    /// coverage order is kept. Only permutes `ids` — never adds or drops — so the
    /// verdict is unchanged. Learned `(file, operator)` history is layered on top
    /// of this order by [`select_args`], so breadth fills the no-history gap.
    fn ordered_ids<'a>(
        &self,
        ctx: &CoverageContexts,
        mutant: &Mutant,
        ids: &'a [String],
    ) -> Vec<&'a String> {
        if self.smart_order {
            ctx.order_by_breadth_in(&mutant.file, ids)
        } else {
            ids.iter().collect()
        }
    }

    fn framework_command(&self) -> Command {
        framework_command(self.python.as_deref(), self.exe)
    }

    /// Assemble the per-mutant test command inside `mirror`: base flags, the
    /// reporter plugin, the coverage/smart-ordering test selection (or
    /// whole-dir sweep), working directory, PYTHONPATH/pyc env, and stdio.
    /// Returns the ready-to-spawn `Command` (stdout piped when capturing to
    /// learn the killer), the sole selected node id when exactly one test was
    /// selected, and the result file the reporter plugin writes to.
    ///
    /// `only` replaces the coverage selection with that one node id — the
    /// cache audit re-running just the recorded killer.
    fn build_mutant_command(
        &self,
        mirror: &super::Mirror,
        mutant: &Mutant,
        key_file: &str,
        key_op: &'static str,
        only: Option<&[&str]>,
    ) -> Result<MutantCommand> {
        let mut cmd = self.framework_command();
        cmd.arg("--tb=no").arg("-q");
        // `-x` stops at the first failing test — all a Killed/Survived verdict
        // needs. Kill-set recording needs EVERY covering test that fails, so drop
        // `-x` when recording (at the cost of running the full selected set on a
        // killed mutant instead of short-circuiting).
        if !self.record_kill_sets {
            cmd.arg("-x");
        }
        // A fresh file per run: a process leaked by an earlier run can still
        // hold its own (already unlinked) file open, but never this one.
        let result = self.plugin.then(|| next_result_path(&mirror.plugin_dir));
        if result.is_some() {
            cmd.arg("-p").arg(REPORTER_MODULE);
        }
        if let Some(seed) = self.hypothesis_seed {
            cmd.arg(format!("--hypothesis-seed={seed}"));
        }
        for arg in &self.extra_args {
            cmd.arg(arg);
        }
        single_worker(&mut cmd, self.exe, &self.extra_args);
        // Coverage-driven selection: when contexts are available we know
        // exactly which tests cross the mutated line. Pass them as positional
        // node ids and skip the default "whole tests dir" sweep. The filter
        // chain has already dropped mutants with no recorded context, so
        // we only get here when at least one test id exists.
        //
        // Smart ordering reorders those ids without changing the set, so the
        // mutation score is identical. (Under a timeout, reaching the killer
        // sooner can convert a would-be `timed_out` into a `killed` — but
        // both count as detected, so the score is unmoved; ordering only
        // ever changes speed.) Two layers: the cold-start breadth
        // prior (`ordered_ids`) puts the most *targeted* test — fewest of the
        // mutated file's lines — first, then [`select_args`] lifts any learned
        // `(file, operator)` killer ahead of that. Breadth fills the no-history
        // gap; history dominates once a killer is known.
        let ordered = self.coverage_ids(mutant, only);
        // With the plugin the killer comes from its result file, so stdout is
        // never captured for it.
        let capture_killer = (self.smart_order || self.learn_killer) && !self.plugin;
        let mut ids = Vec::new();
        let (capture, sole) = match select_args(
            ordered.as_deref(),
            self.smart_order,
            capture_killer,
            &self.kill_order,
            key_file,
            key_op,
        ) {
            Selection::Ids { mut args, capture } => {
                // Recording forces capture (we parse the failing nodeids from the
                // `-rfE` summary); add `-rfE` if smart-order selection didn't.
                let capture = capture || self.record_kill_sets;
                if capture && !args.iter().any(|a| a == "-rfE") {
                    args.push("-rfE".to_string());
                }
                let sole = (!capture && args.len() == 1).then(|| args[0].clone());
                ids = args.iter().filter(|a| *a != "-rfE").cloned().collect();
                for a in &args {
                    cmd.arg(mirror.id_into_mirror(a));
                }
                (capture, sole)
            }
            Selection::Sweep => {
                cmd.arg(&mirror.tests);
                // No coverage selection, but recording still needs the failure
                // summary from the whole-suite sweep.
                if self.record_kill_sets {
                    cmd.arg("-rfE");
                    (true, None)
                } else {
                    (false, None)
                }
            }
        };
        configure_mirror_cmd(&mut cmd, mirror, self.private_home)?;
        if let Some(bytes) = self.mem_cap {
            super::memory::cap_memory(&mut cmd, bytes);
        }
        if let Some(path) = &result {
            cmd.env("PYTHONPATH", plugin_pythonpath(mirror)?);
            cmd.env(RESULT_ENV, path);
        }
        // Per-mutant pytest output is noise on the terminal (each killed
        // mutant would stream `FAILED … / 1 failed`, reading as breakage
        // when it's mutants dying as intended). Discard it — except when
        // capturing to learn the killer's node id from the `-rfE` summary.
        // stderr is always discarded.
        // `--keep-output` sends what would be discarded to a temp file
        // instead (one file description, so the streams interleave).
        let log = if self.keep_output {
            Some(tempfile::NamedTempFile::new().context("creating the run's output log")?)
        } else {
            None
        };
        let to_log = |log: &Option<tempfile::NamedTempFile>| -> Result<Stdio> {
            Ok(match log {
                Some(f) => f.as_file().try_clone()?.into(),
                None => Stdio::null(),
            })
        };
        let stdout_cfg = if capture {
            Stdio::piped()
        } else {
            to_log(&log)?
        };
        cmd.stdout(stdout_cfg).stderr(to_log(&log)?);
        super::log_command(&mutant.id, &cmd);
        Ok(MutantCommand {
            cmd,
            ids,
            sole,
            result,
            log,
        })
    }

    /// Record this mutant's full kill-set (the covering tests that failed) into
    /// the shared sink for the engine to write out. Only called under
    /// `--record-kill-sets`, where `-x` is dropped, so every failure is seen —
    /// the mutant's `K(m)`. The failures come from the reporter plugin's result
    /// when it loaded, else from the `-rfE` summary in the (always captured)
    /// stdout. The verdict
    /// is derived the same way [`classify_run`] derives it, so the recorded
    /// `status` matches the report; `kill_set` is populated only on a real kill.
    pub(super) fn record_kill_set(
        &self,
        mutant: &Arc<Mutant>,
        waited: &(Option<ExitStatus>, Option<String>),
        reported: Option<&RunResult>,
        import_broke: bool,
        key_file: &str,
        key_op: &'static str,
    ) {
        let (status, output) = waited;
        let (verdict, kill_set) = match status {
            Some(s) => match classify_exit(TestTool::Pytest, s.code()) {
                ExitVerdict::Survived => ("survived", Vec::new()),
                ExitVerdict::Killed => {
                    let mut ids = match reported {
                        Some(r) => r.failures.clone(),
                        None => output
                            .as_deref()
                            .map(crate::kill_order::parse_all_failed)
                            .unwrap_or_default(),
                    };
                    // Dedupe preserving first-seen order: a parametrized test can
                    // list the same nodeid once per failing param, but the
                    // kill-set is a set of tests.
                    let mut seen = std::collections::HashSet::new();
                    ids.retain(|id| seen.insert(id.clone()));
                    ("killed", ids)
                }
                // Broken import: collection failed before any test ran, so
                // there is no failing node id to record.
                ExitVerdict::Anomaly(PYTEST_USAGE_ERROR | PYTEST_INTERNAL_ERROR)
                    if import_broke =>
                {
                    ("killed", Vec::new())
                }
                ExitVerdict::Anomaly(_) => ("error", Vec::new()),
            },
            None => ("timed_out", Vec::new()),
        };
        lock_recover(&self.kill_set_sink).push(super::kill_sets::KillSetRecord {
            mutant_id: mutant.id.clone(),
            file: key_file.to_string(),
            operator: key_op.to_string(),
            line: mutant.line,
            status: verdict,
            kill_set,
        });
    }

    /// Re-run the mutant's exact selection with `--collect-only`, capturing
    /// stdout and stderr together, and report whether a selected module failed
    /// to collect ([`is_collection_failure`]) or project code raised while
    /// pytest configured itself ([`is_project_config_error`]; on pytest 9.2+
    /// that happens before the reporter plugin loads). Called only after an
    /// exit-3 or exit-4 run, with the mutant still applied in `mirror`.
    ///
    /// Output goes to a temp file rather than a pipe: both streams
    /// share one file description (so their writes interleave instead of
    /// clobbering each other), and with no pipe there is no drain to deadlock
    /// on or grandchild holding a write end. Any failure to probe — spawn
    /// error, timeout, unreadable output — answers `false`, leaving the run an
    /// anomaly exactly as before this probe existed.
    fn probe_collection_failure(
        &self,
        mirror: &super::Mirror,
        mutant: &Mutant,
        key_file: &str,
        key_op: &'static str,
    ) -> bool {
        let probe = || -> Result<bool> {
            let MutantCommand {
                mut cmd, result, ..
            } = self.build_mutant_command(mirror, mutant, key_file, key_op, None)?;
            let _cleanup = result.map(ResultFile);
            cmd.arg("--collect-only");
            let log = tempfile::NamedTempFile::new().context("creating collection probe log")?;
            cmd.stdout(log.as_file().try_clone()?)
                .stderr(log.as_file().try_clone()?);
            let child = cmd.spawn().context("spawning collection probe")?;
            let (status, _) = wait_draining_stdout(child, self.timeout, kill_group)?;
            if status.is_none() {
                return Ok(false); // timed out — no evidence either way
            }
            let out = std::fs::read(log.path()).context("reading collection probe log")?;
            let out = String::from_utf8_lossy(&out);
            Ok(is_collection_failure(&out) || is_project_config_error(&out, &mirror.root))
        };
        probe().unwrap_or(false)
    }

    /// Turn a completed (or timed-out) test run into a `MutantOutcome`. On a
    /// real kill, names the killer on the outcome: parsed from captured output
    /// (also recorded for the next run's ordering), or — when `sole` is the one
    /// selected test and it *failed* (exit 1) — that test. Anomalous exits
    /// become `error` (excluded from the score).
    ///
    /// `reported` is the reporter plugin's result for the run, when it loaded;
    /// its first failed test names the killer ahead of any stdout parsing.
    ///
    /// `import_broke` says whether an exit-4 run failed because the mutant
    /// broke a selected module's (or a conftest's) import — from `reported`, or
    /// [`Self::probe_collection_failure`] without it. pytest then reports a
    /// usage error (node ids can't resolve) rather than exit 2, and that is a
    /// kill, not an anomaly. Likewise an exit-3 run where a `-p` plugin
    /// imported the broken package (pytest 9.2+).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn classify_run(
        &self,
        mutant: &Arc<Mutant>,
        waited: (Option<ExitStatus>, Option<String>),
        reported: Option<&RunResult>,
        import_broke: bool,
        sole: Option<String>,
        key_file: &str,
        key_op: &'static str,
    ) -> MutantOutcome {
        match waited {
            (Some(status), output) => match classify_exit(TestTool::Pytest, status.code()) {
                ExitVerdict::Survived => MutantOutcome::survived(mutant.clone()),
                // A real kill (test failed, or a mutant that broke import so
                // pytest couldn't collect). When capturing, learn which test
                // did it and record it for next time's ordering.
                ExitVerdict::Killed => {
                    let killer = reported
                        .and_then(RunResult::killer)
                        .map(|id| self.learn_killer_id(id.to_string(), key_file, key_op))
                        .or_else(|| {
                            output.and_then(|out| self.record_killer(&out, key_file, key_op))
                        })
                        // Exit 2 (collection error) or a signal has no killing
                        // *test* to name, so the sole id is used on exit 1 only.
                        .or_else(|| sole.filter(|_| status.code() == Some(1)));
                    MutantOutcome::killed_by(mutant.clone(), killer).with_killer_output(
                        reported
                            .filter(|_| self.keep_output)
                            .and_then(|r| r.killer_output.clone()),
                    )
                }
                // The mutant broke a selected module's import: no killer test
                // to record (collection failed before any test ran).
                ExitVerdict::Anomaly(PYTEST_USAGE_ERROR | PYTEST_INTERNAL_ERROR)
                    if import_broke =>
                {
                    MutantOutcome::killed(mutant.clone())
                }
                // Not a verdict — surface as Error, excluded from the score
                // denominator so a stale node id can't manufacture a fake kill.
                ExitVerdict::Anomaly(code) => {
                    MutantOutcome::error(mutant.clone(), anomaly_message(TestTool::Pytest, code))
                }
            },
            (None, _) => MutantOutcome::timed_out_in(
                mutant.clone(),
                reported.and_then(|r| r.unfinished.clone()),
            ),
        }
    }
}

/// Timing for one run: `wall` from spawn to exit, plus the reporter plugin's
/// test time when it loaded.
pub(super) fn run_timing(wall: Duration, reported: Option<&RunResult>) -> Timing {
    Timing {
        duration_ms: u64::try_from(wall.as_millis()).unwrap_or(u64::MAX),
        test_ms: reported.map(|r| (r.test_secs * 1000.0).round() as u64),
    }
}

/// A per-mutant command ready to spawn, from [`PytestRunner::build_mutant_command`].
struct MutantCommand {
    cmd: Command,
    /// The selected node ids, in the order the run passes them; empty for a
    /// whole-suite sweep.
    ids: Vec<String>,
    /// The one selected node id, when exactly one test was selected.
    sole: Option<String>,
    /// Where the reporter plugin writes this run's result (plugin on).
    result: Option<PathBuf>,
    /// `--keep-output`: the run's stderr, and its stdout unless captured.
    log: Option<tempfile::NamedTempFile>,
}

/// A per-run reporter result file, deleted when dropped so a long run doesn't
/// accumulate one file per mutant in the worker's plugin directory.
struct ResultFile(PathBuf);

impl ResultFile {
    fn read(&self, mirror: &super::Mirror) -> Option<RunResult> {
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
fn read_reported(
    mirror: &super::Mirror,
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
fn run_output(
    captured: Option<String>,
    log: Option<&tempfile::NamedTempFile>,
    mirror: &super::Mirror,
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
fn next_result_path(dir: &std::path::Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(
        "result-{}.jsonl",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// The mirror's PYTHONPATH with the reporter plugin's directory appended, so
/// `-p _fermut_reporter` resolves without installing anything in the target
/// venv. Appended last: the module name is fermut-specific and must not change
/// how any project import resolves.
fn plugin_pythonpath(mirror: &super::Mirror) -> Result<std::ffi::OsString> {
    let base = mirror_pythonpath(mirror)?;
    let mut paths: Vec<PathBuf> = std::env::split_paths(&base).collect();
    paths.push(mirror.plugin_dir.clone());
    std::env::join_paths(paths).context("joining PYTHONPATH")
}

/// Whether to capture the per-mutant pytest stdout to learn the killing test.
/// Only worth it when something consumes the killer — smart ordering or the
/// killer-keyed cache (`learn`) — AND more than one test was selected: with a
/// single selected test the killer is that test (no parse needed), and with
/// zero there's nothing to name, so the pipe + read + `-rfE` are pure
/// overhead. Kept pure so the wiring is tested.
#[must_use]
fn should_capture(learn: bool, selected_len: usize) -> bool {
    learn && selected_len > 1
}

/// Per-mutant test selection: either coverage-selected node ids or the
/// whole-tests-dir sweep. Returned by [`select_args`] so the caller keeps the
/// sweep path as an `OsStr` (no lossy conversion) while the id wiring stays pure
/// and testable.
enum Selection {
    /// Positional args to append after the base flags: the (reordered) node
    /// ids, plus `-rfE` when `capture` is set so the summary names the killer.
    Ids { args: Vec<String>, capture: bool },
    /// No coverage selection → run the whole tests dir. Never captures.
    Sweep,
}

/// Decide the per-mutant selection. Pure — no mirror, no spawn — so the arg
/// wiring (smart reordering, the `-rfE` capture flag, and the sweep fallback)
/// is unit-tested without launching pytest. `ids` is the coverage selection;
/// `None` or empty falls back to [`Selection::Sweep`]. `capture_killer` asks
/// for the killer from stdout (smart ordering or the killer-keyed cache want
/// it, and the reporter plugin isn't supplying it).
#[must_use]
fn select_args(
    ids: Option<&[String]>,
    smart_order: bool,
    capture_killer: bool,
    kill_order: &crate::kill_order::KillOrder,
    key_file: &str,
    key_op: &str,
) -> Selection {
    match ids {
        Some(ids) if !ids.is_empty() => {
            let ordered = modules_last(if smart_order {
                kill_order.order(ids, key_file, key_op)
            } else {
                ids.to_vec()
            });
            let capture = should_capture(capture_killer, ordered.len());
            let mut args = ordered;
            if capture {
                // `-rfE` prints a `FAILED`/`ERROR <nodeid>` summary line so a
                // kill tells us *which* test did it — a mutant can die by a
                // failed assertion or a raised error, so accept either.
                args.push("-rfE".to_string());
            }
            Selection::Ids { args, capture }
        }
        _ => Selection::Sweep,
    }
}

/// Put whole test modules (import-time coverage ids, no `::`) after every node
/// id, and drop node ids inside a module that is selected whole. pytest 8.4
/// collects a module twice when its node ids straddle another module's path
/// argument; a one-shot parametrize iterator (click's `chain(...)`) is empty the
/// second time, so those ids are "not found" and the run exits 4. Modules first
/// is no better: pytest then silently drops some of the node ids that follow.
fn modules_last(ids: Vec<String>) -> Vec<String> {
    let (modules, nodes): (Vec<String>, Vec<String>) =
        ids.into_iter().partition(|id| !id.contains("::"));
    let mut out: Vec<String> = nodes
        .into_iter()
        .filter(|id| {
            id.split_once("::")
                .is_none_or(|(file, _)| !modules.iter().any(|m| m == file))
        })
        .collect();
    out.extend(modules);
    out
}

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
fn wait_draining_stdout_extending(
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

impl PytestRunner {
    /// One mutant run: the coverage selection, or only the tests in `only`
    /// (a cached survivor re-checked against new or changed tests). A run
    /// still making progress at its deadline gets more time, once (see
    /// [`super::stall`]).
    fn run_selected(&self, mutant: &Arc<Mutant>, only: Option<&[&str]>) -> Result<MutantOutcome> {
        // A run that timed out after its deadline was extended, with the
        // extended budget.
        let mut stall = None;
        // The ordered ids of a run a failing test killed, confirmed below once
        // the patch is reverted.
        let mut killed_by: Option<Vec<String>> = None;
        let outcome = run_patched(
            &self.tests,
            self.isolation,
            self.python.as_deref(),
            mutant,
            |mirror| {
                let (key_file, key_op) = self.kill_key(mutant);
                let MutantCommand {
                    mut cmd,
                    ids,
                    sole,
                    result,
                    log,
                } = self.build_mutant_command(mirror, mutant, &key_file, key_op, only)?;
                let result = result.map(ResultFile);
                let started = Instant::now();
                let spawned = std::time::SystemTime::now();
                let child = cmd.spawn().context("spawning test runner")?;
                let watch = super::memory::watch(child.id(), self.mem_cap);
                // The reporter writes line by line, so the result file says
                // at the deadline whether the run is hung or only slow.
                let stall_now = || {
                    let r = result.as_ref()?.read(mirror)?;
                    Some(super::stall::Stall::new(
                        r.unfinished_since,
                        std::time::SystemTime::now(),
                        r.began.len(),
                        ids.len(),
                    ))
                };
                let mut extended = None;
                let extend = || {
                    let total = stall_now()?.extended_budget(self.timeout, self.timeout_ceiling)?;
                    tracing::debug!(
                        mutant = %mutant.id,
                        budget_secs = total.as_secs(),
                        "out of time while still making progress; extending the deadline"
                    );
                    extended = Some(total);
                    Some(total.saturating_sub(started.elapsed()))
                };
                let (status, output) =
                    wait_draining_stdout_extending(child, self.timeout, extend, kill_group)?;
                drop(watch);
                let waited = (status, output.map(|o| mirror.text_from_mirror(&o)));
                let wall = started.elapsed();
                let reported = read_reported(mirror, result.as_ref(), waited.0.is_some());
                if waited.0.is_none() {
                    // Stopped at the extended deadline, not when the kill returned.
                    stall = extended.zip(reported.as_ref()).map(|(total, r)| {
                        let s = super::stall::Stall::new(
                            r.unfinished_since,
                            spawned + total,
                            r.began.len(),
                            ids.len(),
                        );
                        (s, total)
                    });
                }
                let captured = waited.1.clone().filter(|_| self.keep_output);
                // Exit 4 is ambiguous under node-id selection (see `exit.rs`). The
                // reporter plugin saw whether test code failed to import; without
                // its result (plugin off or failed to load) the mutant is still
                // applied here, so re-collect once to tell a broken import (kill)
                // from a stale node id (anomaly). Rare path: the common exits never
                // pay for it.
                // Exit 3 is the same story on pytest 9.2+ when a `-p` plugin
                // imports the broken package: it fails before the reporter
                // loads, so only the probe can tell (see `is_project_config_error`).
                let code = waited.0.and_then(|s| s.code());
                let import_broke = match code {
                    Some(PYTEST_USAGE_ERROR) => match &reported {
                        Some(r) => r.import_broke(),
                        None => self.probe_collection_failure(mirror, mutant, &key_file, key_op),
                    },
                    Some(PYTEST_INTERNAL_ERROR) => {
                        reported.as_ref().is_some_and(RunResult::import_broke)
                            || self.probe_collection_failure(mirror, mutant, &key_file, key_op)
                    }
                    _ => false,
                };
                if self.record_kill_sets {
                    self.record_kill_set(
                        mutant,
                        &waited,
                        reported.as_ref(),
                        import_broke,
                        &key_file,
                        key_op,
                    );
                }
                let outcome = self
                    .classify_run(
                        mutant,
                        waited,
                        reported.as_ref(),
                        import_broke,
                        sole,
                        &key_file,
                        key_op,
                    )
                    .with_timing(run_timing(wall, reported.as_ref()));
                let outcome = match outcome {
                    MutantOutcome::Error { .. } if self.keep_output => {
                        outcome.with_output(run_output(captured, log.as_ref(), mirror))
                    }
                    o => o,
                };
                // pytest exit 1: a selected test failed. A broken import or a
                // timeout is the mutant's however the tests behave.
                if code == Some(1) && !import_broke && !ids.is_empty() {
                    killed_by = Some(ids);
                }
                Ok(outcome)
            },
        )?;
        match (killed_by, outcome) {
            // The kill's failure text is what the error is about.
            (Some(ids), MutantOutcome::Killed { killer_output, .. }) if !self.confirms(&ids) => {
                Ok(MutantOutcome::error(
                    mutant.clone(),
                    format!(
                        "killed, but the same tests fail with no mutant applied \
                         (an order-dependent or broken test): {}",
                        ids.join(" ")
                    ),
                )
                .with_output(killer_output))
            }
            (_, outcome) => Ok(match stall {
                // Still slow at the extended deadline: too slow to decide.
                Some((s, total)) => s.settle(mutant, outcome, total),
                None => outcome,
            }),
        }
    }

    /// Whether `ids`, run in this order, pass with no mutant applied. A kill
    /// whose tests fail anyway says nothing about the mutant: the baseline
    /// only proved the whole suite passes in its own order, and a test that
    /// needs an earlier test's setup fails in a narrower selection
    /// (agent-library: 3 of 386 kills). Schemata confirms its kills the same
    /// way (`Schema::confirm`). Cached per id list; most kills share a few.
    /// A re-check that doesn't run the tests (spawn error, timeout, any exit
    /// but 1) keeps the kill, and so does one that fails only once: a flaky
    /// test can fail it under load (apb, `--jobs 14`), so a second failure is
    /// needed before the kill becomes an error.
    fn confirms(&self, ids: &[String]) -> bool {
        if let Some(&ok) = lock_recover(&self.confirmed).get(ids) {
            return ok;
        }
        let failure = self
            .no_mutant_failure(ids)
            .and_then(|_| self.no_mutant_failure(ids));
        if let Some(tail) = &failure {
            tracing::warn!(
                "these tests fail with no mutant applied, run in this order: {}; \
                 the mutants they kill are reported as errors. Run them on their own \
                 to find the test that depends on another. The run's last lines:\n{tail}",
                ids.join(" ")
            );
        }
        let ok = failure.is_none();
        lock_recover(&self.confirmed).insert(ids.to_vec(), ok);
        ok
    }

    /// Run `ids` in this order with no mutant applied: the tail of the output
    /// when they failed (exit 1), `None` otherwise. Only exit 1 says the tests
    /// failed; 4, 5, 2 and 3 never ran them, and a spawn error or timeout is
    /// no evidence either.
    fn no_mutant_failure(&self, ids: &[String]) -> Option<String> {
        super::with_worker_mirror(
            &self.tests,
            self.isolation,
            self.python.as_deref(),
            |mirror| {
                let mut cmd = self.framework_command();
                cmd.arg("--tb=short").arg("-q").arg("-x");
                if let Some(seed) = self.hypothesis_seed {
                    cmd.arg(format!("--hypothesis-seed={seed}"));
                }
                cmd.args(&self.extra_args);
                single_worker(&mut cmd, self.exe, &self.extra_args);
                cmd.args(ids.iter().map(|id| mirror.id_into_mirror(id)));
                configure_mirror_cmd(&mut cmd, mirror, self.private_home)?;
                let log = tempfile::NamedTempFile::new().context("creating kill check log")?;
                cmd.stdout(log.as_file().try_clone()?)
                    .stderr(log.as_file().try_clone()?);
                let child = cmd.spawn().context("spawning kill confirmation")?;
                let (status, _) = wait_draining_stdout(child, self.timeout, kill_group)?;
                if !status.is_some_and(|s| s.code() == Some(1)) {
                    return Ok(None);
                }
                let out = std::fs::read(log.path()).unwrap_or_default();
                Ok(Some(super::tail_lines(
                    &mirror.text_from_mirror(&String::from_utf8_lossy(&out)),
                    15,
                )))
            },
        )
        .unwrap_or(None)
    }
}

impl Runner for PytestRunner {
    fn baseline_deselection(&self) -> Option<super::Deselection> {
        lock_recover(&self.deselection).clone()
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    fn set_memory_cap(&mut self, bytes: u64) {
        self.mem_cap = Some(bytes);
    }

    fn set_baseline_timeout(&mut self, timeout: Duration) {
        self.baseline_timeout = timeout;
    }

    fn set_baseline_ids(&mut self, ids: Vec<String>) {
        self.baseline_ids = Some(ids);
    }

    fn take_kill_records(&self) -> Vec<crate::kill_order::KillRecord> {
        std::mem::take(&mut *lock_recover(&self.kill_sink))
    }

    fn take_kill_sets(&self) -> Vec<super::kill_sets::KillSetRecord> {
        std::mem::take(&mut *lock_recover(&self.kill_set_sink))
    }

    fn run(&self, mutant: &Arc<Mutant>) -> Result<MutantOutcome> {
        self.run_selected(mutant, None)
    }

    fn run_tests(&self, mutant: &Arc<Mutant>, tests: &[String]) -> Result<Option<MutantOutcome>> {
        let tests: Vec<&str> = tests.iter().map(String::as_str).collect();
        self.run_selected(mutant, Some(&tests)).map(Some)
    }

    fn audit(&self, mutant: &Arc<Mutant>, killer: &str) -> Result<Option<MutantOutcome>> {
        // Same command as a real run, but selecting only the recorded killer.
        // No exit-4 probe: an audit that can't even resolve the node id is a
        // disagreement either way, and the engine then re-runs the mutant fully.
        run_patched(
            &self.tests,
            self.isolation,
            self.python.as_deref(),
            mutant,
            |mirror| {
                let (key_file, key_op) = self.kill_key(mutant);
                let MutantCommand {
                    mut cmd,
                    sole,
                    result,
                    ..
                } =
                    self.build_mutant_command(mirror, mutant, &key_file, key_op, Some(&[killer]))?;
                let result = result.map(ResultFile);
                let started = Instant::now();
                let child = cmd.spawn().context("spawning audit run")?;
                let watch = super::memory::watch(child.id(), self.mem_cap);
                let (status, output) = wait_draining_stdout(child, self.timeout, kill_group)?;
                drop(watch);
                let waited = (status, output.map(|o| mirror.text_from_mirror(&o)));
                let wall = started.elapsed();
                let reported = read_reported(mirror, result.as_ref(), waited.0.is_some());
                Ok(self
                    .classify_run(
                        mutant,
                        waited,
                        reported.as_ref(),
                        false,
                        sole,
                        &key_file,
                        key_op,
                    )
                    .with_timing(run_timing(wall, reported.as_ref())))
            },
        )
        .map(Some)
    }

    fn baseline(&self) -> Result<BaselineStatus> {
        // Build a dedicated mirror (no patch applied) and run the FULL test
        // suite once. No `-x`: we want pytest's complete failure summary, not
        // just the first failure, so the abort message is diagnosable. The
        // wall-clock cap is `--baseline-timeout` (separate from the per-mutant
        // `--timeout`, which sizes a coverage-selected subset) so a hung suite
        // can't stall the whole run forever.
        let mirror = build_baseline_mirror(&self.tests, self.isolation, self.python.as_deref())?;
        let before = Pristine::take(&mirror.root, &mirror.project_root);
        let mut cmd = self.framework_command();
        cmd.arg("--tb=line").arg("-q");
        if let Some(seed) = self.hypothesis_seed {
            cmd.arg(format!("--hypothesis-seed={seed}"));
        }
        for arg in &self.extra_args {
            cmd.arg(arg);
        }
        match self.baseline_ids.as_deref().filter(|ids| fits_argv(ids)) {
            Some(ids) => {
                cmd.args(ids.iter().map(|id| mirror.id_into_mirror(id)));
            }
            None => {
                if self.baseline_ids.is_some() {
                    tracing::warn!(
                        "too many selected tests to pass on the command line; the \
                         baseline runs the whole suite instead"
                    );
                }
                cmd.arg(&mirror.tests);
            }
        }
        // Same environment as a mutant run (incl. the mirror's pytest temp
        // root): a baseline that's only green under the global root would
        // vouch for a suite the mutant runs then fail (typer wraps tmp paths).
        configure_mirror_cmd(&mut cmd, &mirror, self.private_home)?;
        // The reporter lists what pytest deselected and ran, so mutants only
        // covered by deselected tests can skip as `selection` instead of
        // exiting 5 ("no tests collected").
        let result = self
            .plugin
            .then(|| ResultFile(next_result_path(&mirror.plugin_dir)));
        if let Some(file) = &result {
            cmd.arg("-p").arg(REPORTER_MODULE);
            cmd.env("PYTHONPATH", plugin_pythonpath(&mirror)?);
            cmd.env(RESULT_ENV, &file.0);
        }
        let status = run_baseline_with_timeout(cmd, self.baseline_timeout)?;
        if matches!(status, BaselineStatus::Passed { .. }) {
            record_clean_run(&mirror.project_root, &before);
            *lock_recover(&self.deselection) =
                result
                    .and_then(|f| f.read(&mirror))
                    .map(|r| super::Deselection {
                        deselected: r.deselected.into_iter().collect(),
                        ran: r.began.into_iter().collect(),
                    });
        }
        Ok(status)
    }
}

/// Command-line budget for baseline node ids, well under the OS limit
/// (Windows: 32K chars for the whole command; macOS: 1 MiB `ARG_MAX`
/// shared with the environment).
const ARGV_BUDGET: usize = if cfg!(windows) { 16 * 1024 } else { 256 * 1024 };

/// Whether `ids` fit [`ARGV_BUDGET`] as separate arguments.
fn fits_argv(ids: &[String]) -> bool {
    ids.iter().map(|id| id.len() + 1).sum::<usize>() <= ARGV_BUDGET
}

/// Whether the test interpreter can `import <module>` (a pytest plugin's
/// flags are unrecognized arguments without it). A probe that can't even
/// spawn answers `true`: keep the flag and let the pytest run report the real
/// interpreter problem.
pub(crate) fn importable(python: Option<&Path>, module: &str) -> bool {
    Command::new(super::python::interpreter(python))
        .args(["-c", &format!("import {module}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_or(true, |s| s.success())
}

/// Base command that launches the framework. With a configured interpreter
/// we go through `<python> -m <exe>` so the run uses *that* interpreter's
/// framework (and its venv's installed packages) with no reliance on `PATH`.
/// Without one we keep spawning a bare `<exe>` console script from PATH.
///
/// rstest is a native binary with no importable `rstest` module, so
/// `-m rstest` can't work: use the `rstest` next to the interpreter (the
/// venv's `bin/`/`Scripts/`) when present, else the one on PATH. The venv's
/// rstest gets `--python` too: it otherwise looks for a `.venv` in its cwd,
/// and the mirror it runs in has none, so without an activated venv it finds
/// no interpreter at all.
///
/// Programs are resolved against `PATH` here (see
/// [`super::python::absolute_program`]): the run happens from the mirror.
pub(crate) fn framework_command(python: Option<&Path>, exe: &str) -> Command {
    use super::python::absolute_program;
    if exe == "rstest" {
        let beside = python.and_then(Path::parent).map(|d| {
            d.join("rstest")
                .with_extension(std::env::consts::EXE_EXTENSION)
        });
        return match (beside.filter(|p| p.is_file()), python) {
            (Some(p), Some(py)) => {
                let mut cmd = Command::new(p);
                cmd.arg("--python").arg(absolute_program(py));
                cmd
            }
            _ => Command::new(absolute_program(Path::new("rstest"))),
        };
    }
    match python {
        Some(py) => {
            let mut cmd = Command::new(absolute_program(py));
            cmd.arg("-m").arg(exe);
            cmd
        }
        None => Command::new(absolute_program(Path::new(exe))),
    }
}

/// One rstest worker per mutant run. rstest defaults to a pool of one
/// worker per core (`-n auto`), each collecting the suite, but fermut
/// already runs a mutant per core: agent-library ran ~200 interpreters at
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
mod tests {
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
        let (status, _) =
            wait_draining_stdout(spawn(&["fail", "slow"]), timeout, kill_group).unwrap();
        let killer_first = status.expect("killer-first must exit, not time out");
        assert!(
            !killer_first.success(),
            "killer-first is a kill (non-zero exit)"
        );

        // Killer last → the slow test runs first and blows the timeout before the
        // killer is ever reached → TIMED_OUT. Same set, opposite verdict.
        let (status, _) =
            wait_draining_stdout(spawn(&["slow", "fail"]), timeout, kill_group).unwrap();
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
}
