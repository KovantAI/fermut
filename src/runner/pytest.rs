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
    /// Tests seen to flake this run (see [`Runner::take_flakes`]).
    flakes: Mutex<Vec<String>>,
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
            flakes: Mutex::new(Vec::new()),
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
        let failure = self.no_mutant_failure(ids).and_then(|first| {
            let again = self.no_mutant_failure(ids);
            if again.is_none() {
                // Failed, then passed unchanged: whatever failed flakes.
                lock_recover(&self.flakes).extend(crate::kill_order::parse_all_failed(&first));
            }
            again
        });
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

    fn take_flakes(&self) -> Vec<String> {
        std::mem::take(&mut *lock_recover(&self.flakes))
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

/// The schemata runner's view of this runner.
#[cfg(unix)]
mod schemata {
    use super::*;
    use crate::runner::python::pytest_interpreter;
    use crate::runner::schema::{SchemaEnv, SchemaInner, Served};
    use crate::runner::Mirror;
    use std::ffi::OsString;

    impl SchemaInner for PytestRunner {
        fn schema_env(&self) -> SchemaEnv {
            SchemaEnv {
                tests: self.tests.clone(),
                isolation: self.isolation,
                python: pytest_interpreter(self.python.as_deref()),
                private_home: self.private_home,
                mem_cap: self.mem_cap,
                baseline_timeout: self.baseline_timeout,
                rstest: self.exe == "rstest",
            }
        }

        fn timeout(&self) -> Duration {
            self.timeout
        }

        fn timeout_ceiling(&self) -> Duration {
            self.timeout_ceiling
        }

        fn serve_args(&self, mirror: &Mirror, schema_json: &Path) -> Vec<OsString> {
            let mut args: Vec<OsString> = vec![
                "serve".into(),
                mirror.root.clone().into(),
                schema_json.into(),
                "--tb=no".into(),
                "-q".into(),
            ];
            if let Some(seed) = self.hypothesis_seed {
                args.push(format!("--hypothesis-seed={seed}").into());
            }
            args.extend(self.extra_args.iter().map(Into::into));
            args.push(mirror.tests.clone().into());
            args
        }

        fn selection(&self, mutant: &Arc<Mutant>, only: Option<&str>) -> Option<Vec<String>> {
            let (key_file, key_op) = self.kill_key(mutant);
            self.coverage_ids(mutant, only.as_ref().map(std::slice::from_ref))
                .map(|ids| {
                    if self.smart_order {
                        self.kill_order.order(&ids, &key_file, key_op)
                    } else {
                        ids
                    }
                })
        }

        fn natural_selection(&self, mutant: &Arc<Mutant>) -> Option<Vec<String>> {
            let ctx = self.coverage.as_ref().filter(|_| self.smart_order)?;
            ctx.tests_for_mutant(mutant).map(<[String]>::to_vec)
        }

        /// A failing test (1) or one interrupting the run (2).
        fn killed(&self, status: ExitStatus) -> bool {
            matches!(status.code(), Some(1 | 2))
        }

        fn served_outcome(
            &self,
            mutant: &Arc<Mutant>,
            served: &Served,
            record: bool,
        ) -> MutantOutcome {
            let (key_file, key_op) = self.kill_key(mutant);
            let waited = (served.status, None);
            if record && self.record_kill_sets {
                self.record_kill_set(
                    mutant,
                    &waited,
                    Some(&served.result),
                    false,
                    &key_file,
                    key_op,
                );
            }
            self.classify_run(
                mutant,
                waited,
                Some(&served.result),
                false,
                None,
                &key_file,
                key_op,
            )
            .with_timing(run_timing(served.wall, Some(&served.result)))
        }

        fn record_all(&self) -> bool {
            self.record_kill_sets
        }
    }
}

#[cfg(test)]
mod tests;
