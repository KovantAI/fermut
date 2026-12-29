//! Resolved configuration + on-disk TOML schema + walk-up loader.
//!
//! - `Config` (this file) — runtime struct. The engine and filters consume it.
//! - `file` — TOML schema (`FileConfig`, `[tool.fermut]` in `pyproject.toml`).
//! - `loader` — discovers a config file by walking the source path's ancestors
//!   and parses it.

pub mod file;
pub mod loader;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use crate::coverage::CoverageContexts;
use crate::mutator::custom::CustomOps;
use crate::mutator::Operator;

pub(crate) use loader::{explicit_config, use_config_file};
pub use loader::{ConfigSource, LoadedConfig};

/// Resolved, ready-to-use configuration. The CLI builds one of these by
/// merging `FileConfig` (TOML) with command-line arguments.
#[derive(Debug, Clone)]
pub struct Config {
    /// What is mutated or, with several roots, the nearest directory holding
    /// them all (see `source_roots`): it anchors the project root, coverage,
    /// git and the relative paths.
    pub source_root: PathBuf,
    /// The trees to mutate below `source_root` when several were given. Empty:
    /// all of `source_root`. Read it through [`Config::roots`].
    pub source_roots: Vec<PathBuf>,
    /// The test trees or files; empty: the default. Read them through
    /// [`Config::tests_paths`].
    pub tests: Vec<PathBuf>,
    pub jobs: Option<usize>,
    /// How mutants execute: runner, interpreter, isolation, timeouts, memory;
    /// see [`ExecConfig`].
    pub exec: ExecConfig,
    pub ty_filter: bool,
    pub ruff_filter: bool,
    /// Trivial Compiler Equivalence pre-filter. When on, each mutant is
    /// `compile()`d against its original and dropped (never tested) when the
    /// code-object signatures are byte-identical — a proof of equivalence.
    /// Off by default (adds a `compile()` subprocess per surviving-the-cheaper-
    /// filters mutant); enable with `--tce` or `tce = true`.
    pub tce: bool,
    pub experimental: bool,
    /// Mutate Django/Alembic migration files (skipped by default).
    pub mutate_migrations: bool,
    /// Include parity operators (expr→None, positional/element drop, string
    /// case-swap) — for cross-tool comparison only, never a default score.
    pub parity: bool,
    /// ROR / logical operator set (`--operators`). See [`OperatorProfile`].
    pub operator_profile: OperatorProfile,
    pub ops_allow: Option<HashSet<Operator>>,
    pub ops_deny: HashSet<Operator>,
    /// `[[overrides]]`: per-path operator settings that replace the three
    /// above for the files they match.
    pub overrides: PathOverrides,
    pub diff_base: Option<String>,
    pub since: Option<String>,
    /// Coverage data the run selects tests with; see [`CoverageConfig`].
    pub coverage: CoverageConfig,
    pub hypothesis_seed: Option<u64>,
    pub pytest_args: Vec<String>,
    /// Cache, history, and the other `.fermut/` sidecars; see [`SidecarConfig`].
    pub sidecars: SidecarConfig,
    /// Smart test ordering: when on (and coverage is available), the
    /// coverage-selected tests for a mutant are reordered so the most targeted
    /// test runs first, letting pytest's `-x` short-circuit sooner. Two layers:
    /// a cold-start breadth prior (fewest of the mutated file's lines covered),
    /// then any historically-killing test (per `(file, operator)`) lifted ahead
    /// of it. Advisory — only permutes the selected set, so it never changes a
    /// verdict, only speed. Default on; disable with `--no-smart-order` /
    /// `smart_order = false`.
    pub smart_order: bool,
    /// Load fermut's reporter plugin (`-p _fermut_reporter`) into each
    /// per-mutant pytest/rstest run and read its structured result: whether a
    /// test module or conftest failed to import (an exit-4 kill) and which test
    /// killed the mutant. Verdict-neutral — the exit code still decides the
    /// verdict, and without a result the runner falls back to exit-code and
    /// stdout parsing. Default on; disable with `--no-pytest-plugin` /
    /// `pytest_plugin = false`.
    pub pytest_plugin: bool,
    pub sample_ratio: Option<f64>,
    pub sample_seed: Option<u64>,
    pub shard: Option<(u32, u32)>,
    /// `--mutants-from`: a (merged) report whose unresolved mutants
    /// (`shard`/`time-budget` placeholders) are the only ones this run tests.
    pub mutants_from: Option<PathBuf>,
    /// `fermut run --mutant`/`--status`: test only these mutants; every other
    /// one is skipped as `unselected`. Selected mutants bypass the cache lookup
    /// (an explicit re-run must run) and the run records no history.
    pub select: Option<Selection>,
    /// Glob passed to `unittest discover -p` (the `Unittest` runner only). The
    /// unittest default `test*.py` misses the `*_test.py` convention; set this
    /// to match a project's layout. A pattern that collects zero tests makes
    /// the baseline vacuously "pass", so the runner errors on zero-collection
    /// rather than silently reporting every mutant as surviving. Ignored by the
    /// pytest/rstest runners. `None` = the unittest default `test*.py`.
    pub unittest_pattern: Option<String>,
    /// `unittest discover -t`, absolute. `None` = the tests dir. Unittest only.
    pub unittest_top_level: Option<PathBuf>,
    /// Working directory of the unittest runner, absolute. `None` = the
    /// project root. Unittest only.
    pub unittest_cwd: Option<PathBuf>,
    /// Run the equivalent-mutant detector on `Survived` outcomes. Provably-
    /// equivalent mutants are remapped to `Equivalent` and excluded from the
    /// score denominator. Disable with `--no-equiv-detect`.
    pub equiv_detect: bool,
    /// Minimum mutation score (0.0–100.0). When set, exit status is driven
    /// by `score >= fail_under` instead of the default "any survivor fails".
    pub fail_under: Option<f64>,
    /// `stryker_thresholds`: score colour bands in the `--stryker` report.
    pub stryker_thresholds: StrykerThresholds,
    /// The only files to mutate, before `exclude`. Empty = every file.
    pub include: IncludePaths,
    /// Glob patterns matched against paths relative to `source_root` during
    /// mutation collection. `build_config` has already added each glob
    /// rebased from the project root and the configured `source_root`. Matching files and directories are pruned before
    /// parsing, so they never produce mutants. Empty = no exclusions.
    pub exclude: Vec<String>,
    /// Regexes matched against each source line; mutants on a matching line
    /// are dropped at collection. Empty = none.
    pub ignore_patterns: Vec<String>,
    /// The project's own operators (`custom_ops`). `None` = none configured.
    pub custom_ops: Option<CustomOps>,
    /// Experiment hook: when `Some(path)`, the pytest runner drops `-x` and
    /// records, per mutant, the FULL set of covering tests that fail (the
    /// mutant's kill-set `K(m)`), writing one JSON object per mutant to `path`
    /// as JSONL. Off by default — recording drops the `-x` short-circuit, so a
    /// killed mutant runs *every* selected test instead of stopping at the
    /// first, which is markedly slower. Needed to measure higher-order /
    /// subsuming-mutant structure (an SSHOM is defined by kill-set containment),
    /// which fermut's normal Killed/Survived verdict discards. Pair with
    /// `--no-cache`: a cache hit skips the run and records no kill-set. Set via
    /// `--record-kill-sets`.
    pub record_kill_sets: Option<PathBuf>,
    /// `--gradual`: test in path order, then re-run the oldest verdicts with
    /// what is left of `max_time_secs`.
    pub gradual: bool,
    /// `--only-dominators`: run dominators, infer the kills they imply. See
    /// [`crate::subsume::DominatorPlan`].
    pub only_dominators: bool,
    /// Fraction of inferred kills re-verified (`--audit-inferred`).
    pub inferred_audit_rate: f64,
}

/// [`Config::coverage`]: the coverage DB and its per-test contexts.
#[derive(Debug, Clone)]
pub struct CoverageConfig {
    pub path: Option<PathBuf>,
    /// Parsed per-line test contexts from `coverage.json`. When present, the
    /// pytest runner narrows the invocation to the listed test ids per mutant
    /// and the coverage filter skips mutants whose line has no context.
    pub contexts: Option<Arc<CoverageContexts>>,
    /// The full, un-narrowed contexts when `--select-tests` narrowed
    /// [`Self::contexts`] to an allowlist; `None` otherwise. Only the coverage
    /// filter reads it (an uncovered line stays a `coverage` skip); everything
    /// else follows the narrowed `coverage`.
    pub unselected: Option<Arc<CoverageContexts>>,
    /// Set when an auto-discovered coverage DB was stale and dropped; repeated
    /// next to the summary so a slow, low-scoring run explains itself.
    pub note: Option<String>,
}

/// [`Config::sidecars`]: cache, history, kill-order, dominators, ledger.
#[derive(Debug, Clone)]
pub struct SidecarConfig {
    pub cache: bool,
    pub cache_path: PathBuf,
    /// Fraction (0.0–1.0) of killer-keyed cache hits re-run each run against
    /// just the recorded killing test, to catch flaky or order-dependent kills
    /// (at least one hit is audited whenever any occur and the rate is > 0). A
    /// disagreement drops the entry and re-runs the mutant fully. Full hits
    /// are re-run in full at a fifth of the rate (no minimum). `0.0`
    /// disables the audit. Default [`DEFAULT_CACHE_AUDIT_RATE`]; set via
    /// `--cache-audit-rate` / `--no-cache-audit` / `cache_audit_rate`.
    pub cache_audit_rate: f64,
    /// Cache-key granularity for source-file identity. `File` (default) keys
    /// each cache entry on the AST-hash of the whole file, so any structural
    /// edit anywhere in the file invalidates every mutant in it. `Scope`
    /// keys on the file's prelude plus the enclosing top-level def/class
    /// body, so edits inside one function don't bust mutants in sibling
    /// functions. `Scope` is opt-in because it assumes a mutant's test
    /// outcome depends only on its enclosing scope plus the prelude — not
    /// sound when tests reach into siblings via indirect calls.
    pub cache_scope: CacheScope,
    /// When true, each `fermut run` appends a summary line to `history_path`.
    /// Disable with `--no-history` or `history = false` in the config file.
    pub history: bool,
    pub history_path: PathBuf,
    /// Path to the advisory kill-order sidecar (`.fermut/kill-order.json`).
    pub kill_order_path: PathBuf,
    /// Dominator store written by `fermut subsume` (`.fermut/dominators.json`).
    /// Read after a run to add `dominator_score` to the summary while fresh.
    pub dominators_path: PathBuf,
    /// Mutant ledger (`.fermut/ledger.toml`), applied to the outcomes after
    /// the run; see [`crate::ledger`].
    pub ledger_path: PathBuf,
}

/// [`Config::exec`]: runner, schemata, interpreter, isolation, timeouts, memory cap.
#[derive(Debug, Clone)]
pub struct ExecConfig {
    pub runner: RunnerKind,
    /// Schemata mode for the pytest runner: build every
    /// function-body mutant into one schema up front, then run each by forking
    /// a pytest process that has already imported and collected the suite,
    /// instead of spawning pytest per mutant. Verdict-equivalent by design;
    /// any mutant it can't serve safely runs the normal way. Pytest runner on
    /// Unix only; on by default there. `--no-schemata` / `schemata = false`.
    pub schemata: bool,
    /// Resolved Python interpreter to run pytest with (`<python> -m pytest`),
    /// or `None` to spawn a bare `pytest` from `PATH`. Set via `--python` /
    /// the `python` config key, or auto-discovered from an active venv / a
    /// `.venv` near the source root. See [`crate::util::venv::resolve_python`].
    pub python: Option<PathBuf>,
    pub isolation: IsolationMode,
    pub timeout_secs: u64,
    /// `timeout_secs` came from `--timeout` or the config file, not the
    /// default. An explicit timeout hard-caps every per-mutant budget; the
    /// default only applies when no baseline sizes the budget (see
    /// [`Config::timeout_ceiling_secs`]).
    pub timeout_explicit: bool,
    /// Wall-clock cap (seconds) for the [`Self::verify_baseline`] run. Separate from
    /// `timeout_secs` (which bounds a single mutant's coverage-selected subset)
    /// because the baseline runs the entire suite. A hung suite is killed past
    /// this so it can't stall the whole run. Set via `--baseline-timeout`.
    pub baseline_timeout_secs: u64,
    /// Per-mutant timeout budget: when `Some(f)` and the baseline ran, each
    /// mutant gets `min(ceiling, f × baseline wall + floor)` (see
    /// [`Config::timeout_ceiling_secs`]) instead of
    /// the flat `timeout_secs`. A mutant only runs a subset of the suite, so
    /// the whole-suite baseline bounds an honest run; hung mutants then die in
    /// seconds rather than at `timeout_secs`. On by default
    /// ([`DEFAULT_TIMEOUT_FACTOR`]); `--timeout-factor 0` turns it off. A mutant
    /// that only makes the suite many times slower becomes `timed_out`
    /// (detected) instead of `survived`.
    pub timeout_factor: Option<f64>,
    /// Wall time (seconds) of a green whole-suite run the caller already did,
    /// e.g. the `pytest --fermut` session. Sizes the `timeout_factor` budget
    /// when fermut skips its own baseline (`--no-verify-baseline`); a baseline
    /// fermut runs itself wins. Set via `--baseline-secs`.
    pub baseline_secs: Option<f64>,
    /// Optional wall-clock ceiling (seconds) on the per-mutant **testing
    /// phase**. When set, mutants are evaluated highest-value first (covered
    /// mutants ahead of uncovered ones) and, once the deadline passes, every
    /// mutant not yet started is recorded as `skipped` with filter
    /// `time-budget` rather than run. In-flight mutants finish. Bounds only the
    /// testing phase — baseline verification, generation, and the ty pre-filter
    /// are separate fixed costs the budget does not cover. `None` = run the
    /// whole catalogue. Set via `--max-time`.
    pub max_time_secs: Option<u64>,
    /// Per-mutant memory cap (Linux; see `runner::memory`). Set via
    /// `--max-memory` / `--no-max-memory` / `max_memory`.
    pub max_memory: MemoryCap,
    /// Run the unmutated test suite once before mutating and abort if it
    /// isn't green. A red suite makes every covered mutant exit non-zero and
    /// be counted "killed", inflating the score toward 100%. Default on;
    /// disable with `--no-verify-baseline` or `verify_baseline = false`.
    pub verify_baseline: bool,
    /// Run every test process with a private, empty `HOME` (and `XDG_*`
    /// dirs) per worker and per schemata child, so tests writing under `~`
    /// can't race across workers or touch the user's real home. Default on;
    /// `--no-private-home` / `private_home = false` keeps the real home.
    pub private_home: bool,
    /// Keep the tail of a kill's failure text (`killer_output`) and of an
    /// errored run's output (`output`) in the report. Off by default (test
    /// output can hold secrets); never cached.
    pub keep_output: bool,
}

/// [`ExecConfig::max_memory`]: how big a mutant's process may grow before it
/// fails with `MemoryError` (scored killed).
/// The mutants a `--mutant`/`--status` run tests. Resolved against the
/// mutants generated this run (see [`crate::filter::select::resolve`]).
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// `--mutant` selectors: an exact id or def-relative key, a glob over
    /// either, else a substring of either or of `describe()`. Each must match.
    pub selectors: Vec<String>,
    /// Keys ([`crate::mutator::Mutant::relative_key`]) `--status` picked from
    /// the last report. One that no longer exists is counted and warned about,
    /// not an error.
    pub ids: HashSet<String>,
    /// `--keep-mirror`: leave every mirror the run builds on disk.
    pub keep_mirror: bool,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum MemoryCap {
    /// Sized from the baseline's peak RSS; off when fermut ran no baseline.
    #[default]
    Auto,
    Off,
    Bytes(u64),
}

/// Default for [`SidecarConfig::cache_audit_rate`].
pub const DEFAULT_CACHE_AUDIT_RATE: f64 = 0.05;

/// Default wall-clock cap for the baseline (full-suite) run. Generous because
/// the whole suite runs once; raise with `--baseline-timeout` for big suites.
pub const DEFAULT_BASELINE_TIMEOUT_SECS: u64 = 300;

/// Default `--timeout-factor`. On schemata runs it cut wall time 1.2–3.4× on
/// repos with hung mutants and flipped only 2 slow survivors (more-itertools)
/// to timed out across 6 repos (benchmarks/schemata/results/tf/).
pub const DEFAULT_TIMEOUT_FACTOR: f64 = 3.0;

/// Cache-key granularity for source-file identity. See `SidecarConfig::cache_scope`.
/// Warning for the pre-0.7 profile name `default`, which now means `classic`.
pub const DEPRECATED_DEFAULT_PROFILE: &str = "operator profile `default` is deprecated: it is now \
     called `classic` (the operators fermut used before 0.7). `minimal` is the default now; \
     use `classic` to keep the old operators or drop the setting to use `minimal`";

/// Which ROR / logical operator set to test (see `mutator::region`). Set via
/// `--operators` / `operators = "..."`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum OperatorProfile {
    /// The historical catalogue (the default before 0.7): `and`↔`or` and the
    /// 3 compare swaps per ordering op, no region-model operators. The config
    /// value `"default"` still parses to this, with a deprecation warning (see
    /// `config::file`).
    Classic,
    /// The default. The region-model minimal set: per ordering compare and
    /// 2-operand truth-position `and`/`or`, only the 3 dominator mutants.
    /// About the same count as `classic`, but none is trivially killed.
    #[default]
    Minimal,
    /// `classic` plus the minimal-set operators. For experiments.
    Full,
    /// `full` plus every remaining region-model form (all 7 per ordering
    /// compare). Only for the subsumption gate; not documented as a profile.
    RorAll,
}

impl OperatorProfile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Minimal => "minimal",
            Self::Full => "full",
            Self::RorAll => "ror-all",
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CacheScope {
    /// The code each covering test ran, from the coverage DB; `File` without
    /// coverage. See `cov_identity`.
    #[default]
    Coverage,
    File,
    Scope,
}

/// What `fermut coverage` measures with (`coverage_runner`, `--runner`).
/// `auto`: rstest when the project's venv has it or `runner = "rstest"`,
/// else pytest. rstest's pool keeps per-test contexts; pytest must run
/// coverage in one process.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CoverageRunner {
    #[default]
    Auto,
    Pytest,
    Rstest,
}

/// `stryker_thresholds = { high = 80, low = 60 }`: the score bands a
/// `--stryker` report's viewer colours by (green at `high` and above, red
/// below `low`). Display only, never a gate: that's `fail_under`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StrykerThresholds {
    pub high: u8,
    pub low: u8,
}

impl Default for StrykerThresholds {
    /// Stryker's own defaults.
    fn default() -> Self {
        Self { high: 80, low: 60 }
    }
}

impl StrykerThresholds {
    pub fn validated(self) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.low <= self.high && self.high <= 100,
            "`stryker_thresholds` needs 0 <= low <= high <= 100, got low {} high {}",
            self.low,
            self.high
        );
        Ok(self)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RunnerKind {
    #[default]
    Pytest,
    /// pytest-CLI-compatible drop-in; driven by the same runner as `Pytest`.
    Rstest,
    Unittest,
}

/// How per-worker mirrors are populated from the project tree.
///
/// `Auto` picks the cheapest scheme the filesystem actually supports —
/// reflink/clonefile when available, otherwise a plain copy. `Hardlink`
/// trades safety for speed: it shares inodes with the source tree, so a
/// test that writes back into the mirror would mutate the original. We
/// always unlink the patched file before writing it, so the patched file
/// itself is safe; the risk is only for tests that mutate *other* files.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum IsolationMode {
    #[default]
    Auto,
    Copy,
    Hardlink,
    Reflink,
}

impl std::fmt::Display for CacheScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CacheScope::Coverage => "coverage",
            CacheScope::File => "file",
            CacheScope::Scope => "scope",
        })
    }
}

impl std::fmt::Display for RunnerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RunnerKind::Pytest => "pytest",
            RunnerKind::Rstest => "rstest",
            RunnerKind::Unittest => "unittest",
        })
    }
}

impl std::fmt::Display for IsolationMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            IsolationMode::Auto => "auto",
            IsolationMode::Copy => "copy",
            IsolationMode::Hardlink => "hardlink",
            IsolationMode::Reflink => "reflink",
        })
    }
}

/// One resolved `[[overrides]]` entry: the full operator settings for files
/// its `paths` match. Keys the entry left out hold the global value, so the
/// first matching entry decides alone.
#[derive(Debug, Clone)]
pub struct PathOverride {
    pub paths: Vec<String>,
    pub globs: globset::GlobSet,
    pub operator_profile: OperatorProfile,
    pub ops_allow: Option<HashSet<Operator>>,
    pub ops_deny: HashSet<Operator>,
}

/// The `[[overrides]]` entries, in file order, and the roots their globs are
/// relative to (the config's directory and the configured `source_root`).
#[derive(Debug, Clone, Default)]
pub struct PathOverrides {
    pub roots: Vec<PathBuf>,
    pub entries: Vec<PathOverride>,
}

impl PathOverrides {
    /// The first entry matching `file` (absolute), if any.
    pub fn get(&self, file: &Path) -> Option<&PathOverride> {
        self.entries.iter().find(|o| {
            self.roots
                .iter()
                .any(|r| file.strip_prefix(r).is_ok_and(|rel| o.globs.is_match(rel)))
        })
    }
}

/// The resolved `include` globs and the roots they are relative to, as in
/// [`PathOverrides`].
#[derive(Debug, Clone, Default)]
pub struct IncludePaths {
    pub roots: Vec<PathBuf>,
    pub paths: Vec<String>,
    pub globs: globset::GlobSet,
}

impl IncludePaths {
    /// Whether `file` (absolute) may be mutated. A glob naming a directory
    /// covers everything below it, as in `exclude`.
    pub fn allows(&self, file: &Path) -> bool {
        self.paths.is_empty()
            || self.roots.iter().any(|r| {
                file.strip_prefix(r).is_ok_and(|rel| {
                    rel.ancestors()
                        .any(|p| !p.as_os_str().is_empty() && self.globs.is_match(p))
                })
            })
    }
}

impl Config {
    /// The trees to mutate.
    pub fn roots(&self) -> &[PathBuf] {
        if self.source_roots.is_empty() {
            std::slice::from_ref(&self.source_root)
        } else {
            &self.source_roots
        }
    }

    /// Every mutation candidate under [`Config::roots`].
    pub fn collect_mutants(&self) -> anyhow::Result<Vec<crate::mutator::Mutant>> {
        let mutants = crate::mutator::collect_from_roots(
            self.roots(),
            &self.source_root,
            |f| self.include.allows(f),
            &self.exclude,
            &self.ignore_patterns,
            self.custom_ops.as_ref(),
        )?;
        // A typo here would otherwise look like a clean run.
        if mutants.is_empty() && !self.include.paths.is_empty() {
            eprintln!(
                "warning: no mutants in the files `include` allows ({})",
                self.include.paths.join(", ")
            );
        }
        Ok(mutants)
    }

    /// The test trees or files the runner gets; never empty.
    pub fn tests_paths(&self) -> Vec<PathBuf> {
        crate::util::root::tests_or_default(&self.tests, &self.source_root)
    }

    /// The most a mutant run may take, extension included: an explicit
    /// `--timeout`, else the whole suite's `--baseline-timeout` (a mutant runs
    /// a subset of the suite).
    pub fn timeout_ceiling_secs(&self) -> u64 {
        if self.exec.timeout_explicit {
            self.exec.timeout_secs
        } else {
            self.exec.baseline_timeout_secs.max(self.exec.timeout_secs)
        }
    }

    /// [`Self::timeout_ceiling_secs`] for `config_hash` and the cache scope.
    /// `None` at the default, which isn't fed so default runs keep their
    /// history and cache.
    pub(crate) fn hashed_timeout_ceiling(&self) -> Option<u64> {
        Some(self.timeout_ceiling_secs()).filter(|s| *s != DEFAULT_BASELINE_TIMEOUT_SECS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_display_matches_config_spelling() {
        assert_eq!(CacheScope::Coverage.to_string(), "coverage");
        assert_eq!(CacheScope::File.to_string(), "file");
        assert_eq!(CacheScope::Scope.to_string(), "scope");
        assert_eq!(RunnerKind::Pytest.to_string(), "pytest");
        assert_eq!(RunnerKind::Rstest.to_string(), "rstest");
        assert_eq!(RunnerKind::Unittest.to_string(), "unittest");
        assert_eq!(IsolationMode::Auto.to_string(), "auto");
        assert_eq!(IsolationMode::Copy.to_string(), "copy");
        assert_eq!(IsolationMode::Hardlink.to_string(), "hardlink");
        assert_eq!(IsolationMode::Reflink.to_string(), "reflink");
    }

    #[test]
    fn display_names_match_cli_spellings() {
        assert_eq!(CacheScope::Coverage.to_string(), "coverage");
        assert_eq!(CacheScope::File.to_string(), "file");
        assert_eq!(CacheScope::Scope.to_string(), "scope");
        assert_eq!(RunnerKind::Pytest.to_string(), "pytest");
        assert_eq!(RunnerKind::Rstest.to_string(), "rstest");
        assert_eq!(RunnerKind::Unittest.to_string(), "unittest");
        assert_eq!(IsolationMode::Auto.to_string(), "auto");
        assert_eq!(IsolationMode::Copy.to_string(), "copy");
        assert_eq!(IsolationMode::Hardlink.to_string(), "hardlink");
        assert_eq!(IsolationMode::Reflink.to_string(), "reflink");
    }
}
