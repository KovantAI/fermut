//! Test runner trait, runner selection ([`build`]), and baseline plumbing.
//!
//! A `Runner` takes a `Mutant`, applies the source patch in an isolated
//! mirror of the project, invokes a Python test framework against the mirror,
//! and returns the outcome.
//!
//! Mirrors are built **once per worker thread** and reused across every
//! mutant that thread processes. Per mutant we only splice the patched file
//! and revert it after the test exits, instead of recopying the whole tree.
//! That turns N copies of the project (one per mutant) into N_jobs copies
//! (one per rayon worker). The mirror lives in `mirror`, the environment
//! every spawned suite gets in `env`.

mod env;
pub(crate) mod exit;
pub mod kill_sets;
pub(crate) mod memory;
mod mirror;
pub(crate) mod pristine;
pub(crate) mod process;
pub(crate) mod process_group;
pub mod pytest;
pub(crate) mod pytest_result;
pub mod python;
#[cfg(unix)]
pub mod schema;
pub(crate) mod stall;
pub mod unittest;

pub use python::{interpreter, resolve_python, resolve_tool};

pub(crate) use env::*;
pub(crate) use mirror::*;
pub use mirror::{kept_mirrors, time_mirror_build};

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::config::{Config, RunnerKind};
use crate::mutator::Mutant;
use crate::report::MutantOutcome;
use crate::sync::lock_recover;

pub trait Runner: Send + Sync {
    /// Takes `&Arc<Mutant>` so the outcome it returns embeds the mutant by a
    /// refcount bump, not a deep copy. Helpers that only read the mutant still
    /// take `&Mutant` and are called via deref coercion.
    fn run(&self, mutant: &std::sync::Arc<Mutant>) -> Result<MutantOutcome>;

    /// Run the *unmutated* test suite once and report whether it is green.
    ///
    /// A red or erroring suite makes every covered mutant exit non-zero, which
    /// the per-mutant logic counts as "killed" — inflating the mutation score
    /// toward 100% while proving nothing. The engine calls this before any
    /// mutation and aborts on [`BaselineStatus::Failed`].
    fn baseline(&self) -> Result<BaselineStatus>;

    /// Called once with every collected mutant, before any `run`. Default
    /// no-op; the schemata runner keeps them to build its schema from.
    fn prepare(&self, _mutants: &[std::sync::Arc<Mutant>]) -> Result<()> {
        Ok(())
    }

    /// The tests the last green [`baseline`](Self::baseline) deselected
    /// (`--deselect`, `-k`, `-m` among the pytest args), so the engine can
    /// narrow coverage selection to what pytest actually runs. Default `None`:
    /// not known.
    fn baseline_deselection(&self) -> Option<Deselection> {
        None
    }

    /// The limits the engine sizes after [`build`] (see [`RunLimits`]).
    /// Default `None`, for test doubles that never time out or select tests:
    /// the engine's limits are then ignored.
    fn limits_mut(&mut self) -> Option<&mut RunLimits> {
        None
    }

    /// Drain the kills learned this run (which test killed which
    /// `(file, operator)`), for the engine to fold into the smart-ordering
    /// sidecar. Default empty — only the pytest runner learns them, and only
    /// when smart ordering is on.
    fn take_kill_records(&self) -> Vec<crate::kill_order::KillRecord> {
        Vec::new()
    }

    /// Drain the per-mutant kill-sets recorded this run, for the engine to write
    /// out when `--record-kill-sets` is set. Default empty — only the pytest
    /// runner records them, and only when the flag is on.
    fn take_kill_sets(&self) -> Vec<kill_sets::KillSetRecord> {
        Vec::new()
    }

    /// Drain the tests seen to flake this run (failed, then passed when
    /// re-run unchanged), for the engine to fold into [`crate::flaky`].
    /// Default empty.
    fn take_flakes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Run `mutant` against only `tests`: a cached survivor re-checked against
    /// the covering tests that are new or changed since its verdict.
    /// `Ok(None)` when the runner can't select tests (the default), in which
    /// case the engine runs the mutant fully.
    fn run_tests(
        &self,
        _mutant: &std::sync::Arc<Mutant>,
        _tests: &[String],
    ) -> Result<Option<MutantOutcome>> {
        Ok(None)
    }

    /// Re-run `mutant` against only the test `killer` that a cached verdict
    /// says killed it — the killer-keyed cache's sampled audit. `Ok(None)`
    /// when the runner can't select a single test (the default), in which case
    /// the cached kill is left as is.
    fn audit(
        &self,
        _mutant: &std::sync::Arc<Mutant>,
        _killer: &str,
    ) -> Result<Option<MutantOutcome>> {
        Ok(None)
    }
}

/// Limits a runner applies, built from the config and resized by the engine
/// between [`build`] and the run: the baseline's in two phases (before it
/// runs), the mutants' after it (they derive from its wall time and RSS).
#[derive(Clone, Debug, Default)]
pub struct RunLimits {
    /// Per-mutant timeout; the `--timeout-factor` budget replaces it.
    pub timeout: Duration,
    /// Per-mutant memory cap in bytes (see [`memory`]), sized after the
    /// baseline so the baseline itself runs uncapped.
    pub mem_cap: Option<u64>,
    /// The [`Runner::baseline`] run's timeout; the capped sizing probe under
    /// `--no-verify-baseline` lowers it for one run.
    pub baseline_timeout: Duration,
    /// Run the baseline on only these coverage node ids: the tests covering a
    /// `--mutant`/`--status` selection. `None` → the whole suite. A runner
    /// that can't select tests (unittest) ignores it.
    pub baseline_ids: Option<Vec<String>>,
}

/// What a baseline run's pytest deselected, and the tests it ran, by
/// coverage node id.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Deselection {
    pub deselected: std::collections::BTreeSet<String>,
    pub ran: std::collections::BTreeSet<String>,
}

/// Result of the pre-flight baseline run (the unmutated suite).
#[derive(Debug)]
pub enum BaselineStatus {
    /// The suite exited 0 — safe to proceed with mutation. `wall` is how long
    /// the test process ran (mirror setup excluded); it sizes `--timeout-factor`.
    Passed { wall: Duration },
    /// The suite failed/errored. `output` is the tail of pytest's combined
    /// stdout/stderr, for surfacing in the abort message.
    Failed { output: String },
    /// The suite outran the baseline timeout and was killed. `output` explains
    /// and carries the tail, like `Failed`.
    TimedOut { output: String },
}

impl std::fmt::Display for BaselineStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BaselineStatus::Passed { .. } => "passed",
            BaselineStatus::Failed { .. } => "failed",
            BaselineStatus::TimedOut { .. } => "timed out",
        })
    }
}

/// `--mutant`/`--status` diagnostics, set once per run by [`build`]: log each
/// test command ([`log_command`]). ponytail: process-wide, not per runner;
/// one run per process.
static SHOW_COMMANDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this run logs its test commands (a `--mutant`/`--status` run).
pub(crate) fn show_commands() -> bool {
    SHOW_COMMANDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Log, for a selected run, the command fermut is about to spawn and the
/// environment it sets (`NAME=value`) or removes (`-NAME`) on top of its
/// own: enough to rerun it by hand in the mirror. `what` names the run.
pub(crate) fn log_command(what: &str, cmd: &std::process::Command) {
    if !show_commands() {
        return;
    }
    let argv: Vec<_> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(std::ffi::OsStr::to_string_lossy)
        .collect();
    let env: Vec<String> = cmd
        .get_envs()
        .map(|(k, v)| match v {
            Some(v) => format!("{}={}", k.to_string_lossy(), v.to_string_lossy()),
            None => format!("-{}", k.to_string_lossy()),
        })
        .collect();
    tracing::info!(
        cwd = ?cmd.get_current_dir().unwrap_or(Path::new(".")),
        ?argv,
        env = env.join(" "),
        "test command for {what}"
    );
}

/// Keep the last `max_lines` lines of `s`, prefixing an elision marker when
/// truncated. Used to bound baseline-failure output in the abort message.
pub(crate) fn tail_lines(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= max_lines {
        return s.trim_end().to_string();
    }
    let kept = &lines[lines.len() - max_lines..];
    format!(
        "… ({} earlier lines elided)\n{}",
        lines.len() - max_lines,
        kept.join("\n")
    )
}

/// Spawn `cmd` for a baseline run, capping wall-clock at `timeout`.
///
/// Child stdout/stderr are redirected to temp files (not OS pipes) so a large
/// suite can't deadlock on a full pipe buffer, and so the tail is still
/// readable after a timeout kill. `cmd` must already be configured with its
/// process group via [`with_new_process_group`] so the kill reaches children.
pub(crate) fn run_baseline_with_timeout(
    mut cmd: std::process::Command,
    timeout: Duration,
) -> Result<BaselineStatus> {
    use std::time::Instant;
    use wait_timeout::ChildExt;

    let out_file = tempfile::NamedTempFile::new().context("creating baseline stdout buffer")?;
    let err_file = tempfile::NamedTempFile::new().context("creating baseline stderr buffer")?;
    cmd.stdout(
        out_file
            .reopen()
            .context("reopening baseline stdout buffer")?,
    );
    cmd.stderr(
        err_file
            .reopen()
            .context("reopening baseline stderr buffer")?,
    );
    // Same staleness guard as the per-mutant run: don't write `.pyc` into the
    // mirror during the baseline pass.
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    sanitize_python_env(&mut cmd);

    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The test runner binary isn't on PATH. A bare `No such file or
            // directory (os error 2)` here is the classic first-run faceplant
            // (forgot to activate the venv, pytest not installed). Name the
            // program and point at the preflight.
            let prog = cmd.get_program().to_string_lossy().into_owned();
            anyhow::bail!(
                "could not start the test runner: `{prog}` was not found on PATH.\n\n\
                 Install it and activate your virtualenv if you use one, or pass \
                 `--python /path/to/venv`, then verify with `fermut doctor`:\n  \
                 pytest  → `pip install pytest pytest-cov`\n  \
                 unittest → ensure `python` is on PATH\n\n\
                 More: {}",
                crate::TROUBLESHOOTING_URL
            );
        }
        Err(e) => return Err(e).context("spawning baseline test process"),
    };
    // No cap on the baseline, but Windows measures its peak this way (the
    // auto `--max-memory` cap is sized from it); elsewhere a no-op.
    let _measure = memory::watch(child.id(), None);

    let read_tail = || -> String {
        let mut s = std::fs::read_to_string(out_file.path()).unwrap_or_default();
        s.push_str(&std::fs::read_to_string(err_file.path()).unwrap_or_default());
        tail_lines(&s, 40)
    };

    match child
        .wait_timeout(timeout)
        .context("waiting on baseline run")?
    {
        Some(status) if status.success() => Ok(BaselineStatus::Passed {
            wall: started.elapsed(),
        }),
        Some(_) => Ok(BaselineStatus::Failed {
            output: read_tail(),
        }),
        None => {
            process_group::kill_group(&mut child);
            let _ = child.wait();
            Ok(BaselineStatus::TimedOut {
                output: format!(
                    "baseline suite exceeded --baseline-timeout ({}s) and was killed after \
                     {}s — raise --baseline-timeout if your suite legitimately runs longer, \
                     or fix a hanging test.\n{}",
                    timeout.as_secs(),
                    started.elapsed().as_secs(),
                    read_tail()
                ),
            })
        }
    }
}

/// The pytest runner's config for `exe` (`pytest`, or `rstest`: a
/// pytest-CLI-compatible drop-in that reuses the pytest runner wholesale).
fn pytest_config(cfg: &Config, exe: &'static str) -> pytest::PytestConfig {
    let tests = cfg.tests_path();
    let timeout = Duration::from_secs(cfg.exec.timeout_secs);
    let baseline_timeout = Duration::from_secs(cfg.exec.baseline_timeout_secs);
    // Smart ordering: load the kill-order history once (immutable, shared for
    // no-lock ordering) and a fresh sink the runner appends kills to. When off,
    // the history is empty (ordering no-ops) and no kills are recorded.
    let kill_order = std::sync::Arc::new(if cfg.smart_order {
        crate::kill_order::KillOrder::load(&cfg.sidecars.kill_order_path)
    } else {
        crate::kill_order::KillOrder::default()
    });
    let kill_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    // Kill-set recording (the higher-order-mutant experiment): a shared sink the
    // runner appends per-mutant kill-sets to, drained by the engine afterward.
    // Empty and unused unless `--record-kill-sets` is set.
    let record_kill_sets = cfg.record_kill_sets.is_some();
    let kill_set_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let key_base = cfg.source_root.clone();
    // `--select-tests`: verify only the tests mutants will run against — a
    // broken test outside the selection must not abort a narrowed run.
    let baseline_ids = cfg
        .coverage
        .unselected
        .as_ref()
        .and(cfg.coverage.contexts.as_ref())
        .map(|narrowed| {
            let mut ids: Vec<String> = narrowed.test_ids().cloned().collect();
            ids.sort();
            ids
        });
    pytest::PytestConfig {
        tests,
        timeout,
        baseline_timeout,
        timeout_ceiling: Duration::from_secs(cfg.timeout_ceiling_secs()),
        hypothesis_seed: cfg.hypothesis_seed,
        extra_args: cfg.pytest_args.clone(),
        private_home: cfg.exec.private_home,
        isolation: cfg.exec.isolation,
        coverage: cfg.coverage.contexts.clone(),
        python: if exe == "rstest" {
            python::rstest_interpreter(cfg.exec.python.as_deref())
        } else {
            cfg.exec.python.clone()
        },
        exe,
        smart_order: cfg.smart_order,
        kill_order,
        kill_sink,
        record_kill_sets,
        kill_set_sink,
        // Only coverage-selected runs can name a killer the cache can use.
        learn_killer: cfg.sidecars.cache && cfg.coverage.contexts.is_some(),
        key_base,
        plugin: cfg.pytest_plugin,
        baseline_ids,
        keep_output: cfg.exec.keep_output,
    }
}

/// The schemata runner `fermut hom` probes higher-order mutants on, when
/// schemata is on for a pytest-compatible runner.
#[cfg(unix)]
pub(crate) fn schema_runner(cfg: &Config) -> Option<schema::SchemaRunner<pytest::PytestRunner>> {
    let exe = match cfg.exec.runner {
        RunnerKind::Pytest => "pytest",
        RunnerKind::Rstest => "rstest",
        RunnerKind::Unittest => return None,
    };
    cfg.exec
        .schemata
        .then(|| schema::SchemaRunner::new(pytest::PytestRunner::new(pytest_config(cfg, exe))))
}

/// Pick the configured runner.
pub fn build(cfg: &Config) -> Box<dyn Runner> {
    SHOW_COMMANDS.store(cfg.select.is_some(), std::sync::atomic::Ordering::Relaxed);
    if cfg.select.as_ref().is_some_and(|s| s.keep_mirror) {
        lock_recover(&mirror::KEPT_MIRRORS).get_or_insert_with(Vec::new);
    }
    let tests = cfg.tests_path();
    let timeout = Duration::from_secs(cfg.exec.timeout_secs);
    let baseline_timeout = Duration::from_secs(cfg.exec.baseline_timeout_secs);
    let isolation = cfg.exec.isolation;
    let pytest_config = |exe| pytest_config(cfg, exe);
    let pytest_compatible = |exe: &'static str| -> Box<dyn Runner> {
        Box::new(pytest::PytestRunner::new(pytest_config(exe)))
    };
    match cfg.exec.runner {
        #[cfg(unix)]
        RunnerKind::Pytest if cfg.exec.schemata => {
            let inner = pytest::PytestRunner::new(pytest_config("pytest"));
            Box::new(schema::SchemaRunner::new(inner))
        }
        #[cfg(unix)]
        RunnerKind::Rstest if cfg.exec.schemata => {
            let inner = pytest::PytestRunner::new(pytest_config("rstest"));
            Box::new(schema::SchemaRunner::new(inner))
        }
        RunnerKind::Pytest => pytest_compatible("pytest"),
        RunnerKind::Rstest => pytest_compatible("rstest"),
        RunnerKind::Unittest => {
            let inner = unittest::UnittestRunner::new(
                tests,
                timeout,
                baseline_timeout,
                isolation,
                cfg.exec.private_home,
                // Resolve the interpreter once: the configured `--python` when
                // set, else a PATH-probed `python3`/`python`. `unittest` has no
                // console script, so it's always `<interp> -m unittest`.
                interpreter(cfg.exec.python.as_deref()),
                unittest::Discovery {
                    pattern: cfg.unittest_pattern.clone(),
                    top_level: cfg.unittest_top_level.clone(),
                    cwd: cfg.unittest_cwd.clone(),
                },
            );
            #[cfg(unix)]
            if cfg.exec.schemata {
                return Box::new(schema::SchemaRunner::new(inner));
            }
            Box::new(inner)
        }
    }
}

/// Files that mark a Python project root: pytest's own rootdir set plus
/// `setup.py`. Apps without a `pyproject.toml` (Django, older packages) still
/// carry one of these, so the walk doesn't climb into an unrelated ancestor.
const ROOT_MARKERS: &[&str] = &[
    "pyproject.toml",
    "setup.cfg",
    "pytest.ini",
    ".pytest.ini",
    "tox.ini",
    "setup.py",
];

/// Whether `p` is a project root: it holds a [`ROOT_MARKERS`] file or `.git`
/// (a file in worktrees/submodules, hence `exists`). `.git` caps the walk at
/// the repo boundary when no marker sits inside it.
pub(crate) fn is_project_root(p: &Path) -> bool {
    ROOT_MARKERS.iter().any(|m| p.join(m).exists()) || p.join(".git").exists()
}

pub(crate) fn find_project_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|p| is_project_root(p))
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests;
