//! Command-line interface: clap parser + dispatch.
//!
//! - `build_config` — merges CLI args with the loaded config file into a
//!   runtime `Config`. Pure function, easy to test.
//! - `subcmd` — one handler per `Cmd` variant. `Cli::run` is a thin dispatch
//!   match: every arm is a single delegation to the variant's handler, either
//!   directly (`subcmd::show::run(args)`) or through the pure `Args → Opts`
//!   conversion (`run(args.into())`). No arm carries command logic itself —
//!   destructuring, path resolution, and profile parsing live in the handlers
//!   (e.g. `subcmd::init::run`, `subcmd::clean::run`, `merge::run`).

pub(crate) mod build_config;
mod merge;
#[cfg(test)]
mod schema;
mod subcmd;
pub(crate) mod watch;

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use crate::report::ReportFormat;

use subcmd::{
    autofix::autofix,
    baseline::baseline,
    coverage::coverage,
    dashboard::dashboard,
    doctor::doctor,
    explain::explain,
    mcp::serve as mcp_serve,
    migrate::{migrate, MigrateSource},
    next::next,
    pr_comment::pr_comment,
    score::score,
    suggest::suggest,
    trend::{trend, TrendGroupBy, TrendScale},
};

/// `--version`: semver + git SHA, then the pinned ruff tag (build.rs).
/// `-V` prints the first line only.
pub(crate) const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("FERMUT_GIT_SHA"),
    ")\nruff parser: ",
    env!("FERMUT_RUFF_TAG"),
    "\nembedded ty: ",
    embedded_ty!(),
);

#[cfg(feature = "embedded-ty")]
macro_rules! embedded_ty {
    () => {
        env!("FERMUT_RUFF_TAG")
    };
}
#[cfg(not(feature = "embedded-ty"))]
macro_rules! embedded_ty {
    () => {
        "off (subprocess ty only)"
    };
}
use embedded_ty;

#[derive(Parser, Debug)]
#[command(
    name = "fermut",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FERMUT_GIT_SHA"), ")"),
    long_version = LONG_VERSION,
    about = "Rust-powered, ty-aware mutation testing for Python"
)]
pub struct Cli {
    /// Increase log verbosity. `-v` enables DEBUG, `-vv` enables TRACE.
    #[arg(short = 'v', long, global = true, action = ArgAction::Count)]
    verbose: u8,

    /// Suppress all non-error logs. Wins over `-v`.
    #[arg(short = 'q', long, global = true)]
    quiet: bool,

    /// Read this config file instead of searching for `fermut.toml` or
    /// `[tool.fermut]`. Any file name works; a `pyproject.toml` needs a
    /// `[tool.fermut]` table. Paths in the file are relative to its directory.
    // `fermut migrate` has its own `--config` (the file to translate). Same
    // arg id, so clap keeps that one there.
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

impl Cli {
    /// Convert verbosity flags to a `tracing` `EnvFilter`. Honors `RUST_LOG`
    /// when present, falls back to a sensible per-flag default otherwise.
    pub fn tracing_filter(&self) -> EnvFilter {
        if let Ok(env) = std::env::var("RUST_LOG") {
            return EnvFilter::new(env);
        }
        let directive = if self.quiet {
            "fermut=error"
        } else {
            match self.verbose {
                0 => "fermut=info",
                1 => "fermut=debug",
                _ => "fermut=trace",
            }
        };
        EnvFilter::new(directive)
    }
}

/// Args common to every subcommand that needs to compute the filter chain.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct FilterArgs {
    /// Restrict to these operators (comma-separated names, e.g. `arith-op-swap,boundary-shift`).
    #[arg(long, value_delimiter = ',')]
    pub ops: Option<Vec<String>>,

    /// Drop these operators (comma-separated). Wins over `--ops`.
    #[arg(long, value_delimiter = ',')]
    pub skip_ops: Option<Vec<String>>,

    /// Restrict mutations to lines changed vs base ref. Defaults to `main`.
    #[arg(long, num_args = 0..=1, default_missing_value = "main", conflicts_with_all = ["since", "no_diff_only"])]
    pub diff_only: Option<String>,

    /// Restrict mutations to lines touched since a commit or date. The
    /// value can be a git ref (`abc123`, `v1.2.0`, `HEAD~10`, `main`) or a
    /// date string git understands (`2025-12-01`, `'1 week ago'`).
    /// Includes uncommitted edits. Mutually exclusive with `--diff-only`.
    #[arg(long, value_name = "SPEC", conflicts_with = "no_diff_only")]
    pub since: Option<String>,

    /// Disable diff filtering even when `diff_only`/`since` is set in the
    /// config file. Use this from a nightly workflow to force a full sweep
    /// against a `pr-gate`-shaped config.
    #[arg(long, conflicts_with_all = ["diff_only", "since"])]
    pub no_diff_only: bool,

    /// Coverage data with per-test contexts: a `.coverage` SQLite DB or a
    /// `coverage json --show-contexts` export. Drops mutants on lines no test
    /// executes. Without the flag, `.coverage` at the project root is
    /// auto-discovered; a bare `--coverage` means `coverage.json`.
    #[arg(long, num_args = 0..=1, default_missing_value = "coverage.json", conflicts_with = "no_coverage")]
    pub coverage: Option<PathBuf>,

    /// Disable the coverage filter even when `coverage` is set in the
    /// config file. Mirrors `--no-diff-only` for nightly-sweep workflows.
    #[arg(long, conflicts_with = "coverage")]
    pub no_coverage: bool,

    /// Only use these tests: a file with one pytest node id per line
    /// (`<abs test file>::<name>`, or relative to the project root). Mutants
    /// that only unselected tests cover are skipped as `selection`. Requires
    /// coverage; the run isn't recorded in history (its score isn't
    /// comparable). `pytest --fermut` passes the session's selection here.
    #[arg(long, value_name = "FILE", conflicts_with = "no_coverage")]
    pub select_tests: Option<PathBuf>,

    /// Include experimental operators (exception swaps, loop iteration).
    #[arg(long)]
    pub experimental: bool,

    /// Mutate schema migrations too: Django `migrations/0001_*.py` and
    /// Alembic `versions/*.py`. Skipped by default (`migrations` in the
    /// summary): their survivors aren't logic gaps. Also `mutate_migrations`.
    #[arg(long)]
    pub mutate_migrations: bool,

    /// Include parity operators (expr→None, positional/element drop, string
    /// case-swap). These exist to broaden overlap with other mutation tools
    /// (mutmut) for cross-tool comparison, NOT for normal scoring — they are
    /// very noisy. Off by default.
    #[arg(long)]
    pub parity: bool,

    /// ROR / logical operator set. `minimal` (default): per ordering compare
    /// and truth-position `and`/`or`, only the 3 mutants no other mutant
    /// subsumes (e.g. `<` → `<=`, `!=`, `False`). `classic`: the swaps fermut
    /// used before 0.7 (`<` → `<=`, `>`, `>=`; `and` ↔ `or`). `full`: both.
    /// See the operator-profiles reference.
    #[arg(long, value_enum, value_name = "PROFILE")]
    pub operators: Option<OperatorProfileCli>,

    /// Mutate only files matching these globs. Repeatable. Relative to the
    /// source root or the project root; `--exclude` still applies. Example:
    /// `--include 'src/api/**'`.
    #[arg(long = "include", value_name = "GLOB")]
    pub include: Vec<String>,

    /// Exclude paths from mutation collection. Repeatable. Patterns are
    /// globs matched against paths relative to the source root. Examples:
    /// `--exclude 'alembic/**' --exclude 'tests/integration/**'`.
    #[arg(long = "exclude", value_name = "GLOB")]
    pub exclude: Vec<String>,
}

/// Config-shaping args for `run` — everything that feeds [`build_config`] into
/// a runtime `Config`. Grouped into a `#[command(flatten)]` struct so the `Run`
/// variant and `build_config` pass one value instead of ~26 positional args.
/// The report/gate flags (annotate, format, json, gate thresholds, …) stay on
/// the variant because the `run` arm consumes them directly.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct RunConfigArgs {
    /// Test directory passed to pytest. Defaults to `<path>/tests` (beside a
    /// file `<path>`), else the project root's `tests/`. Repeat for several
    /// (pytest and rstest runners).
    #[arg(long, value_name = "PATH")]
    pub tests: Vec<PathBuf>,

    /// Parallel worker count. Defaults to logical CPU count.
    #[arg(long)]
    pub jobs: Option<usize>,

    /// Per-mutant pytest timeout, in seconds. Set explicitly, it also caps
    /// `--timeout-factor` budgets, extensions included.
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Skip the ty pre-filter stage.
    #[arg(long)]
    pub no_ty_filter: bool,

    /// Enable the ruff lint pre-filter. Requires `ruff` on PATH.
    #[arg(long)]
    pub ruff_filter: bool,

    /// Enable the TCE (bytecode-equivalence) pre-filter. Drops mutants that
    /// `compile()` to a byte-identical code object — provably equivalent, so
    /// never worth a test run. Requires `python3` (or `FERMUT_PYTHON`).
    #[arg(long)]
    pub tce: bool,

    /// Pin the Hypothesis seed across every mutant run for determinism.
    /// Passes `--hypothesis-seed=<N>` to pytest. Without this, Hypothesis
    /// tests can mask or fabricate survivors via random example draws.
    #[arg(long)]
    pub hypothesis_seed: Option<u64>,

    /// Extra arguments forwarded to pytest. Repeatable.
    /// Example: `--pytest-arg "-k" --pytest-arg "myfilter"`.
    #[arg(long = "pytest-arg", value_name = "ARG")]
    pub pytest_args: Vec<String>,

    /// Disable the result cache (`.fermut/cache.json`).
    #[arg(long)]
    pub no_cache: bool,

    /// Custom path for the result cache file.
    #[arg(long)]
    pub cache_path: Option<PathBuf>,

    /// Fraction (0.0–1.0) of killer-keyed cache hits to re-verify each run.
    /// A cached kill by test `T` is reused across edits to *other* tests; the
    /// audit re-runs a sample of those against `T` alone and re-tests any
    /// that no longer die (flaky or order-dependent kills). At least one hit
    /// is audited when any occur. Full hits are re-run in full at a fifth of
    /// the rate (no minimum). Default 0.05. Also `cache_audit_rate`.
    #[arg(long, value_name = "RATE", value_parser = build_config::parse_audit_rate)]
    pub cache_audit_rate: Option<f64>,

    /// Disable the cache audits (same as `--cache-audit-rate 0`), e.g.
    /// for deterministic benchmarking.
    #[arg(long, conflicts_with = "cache_audit_rate")]
    pub no_cache_audit: bool,

    /// Disable the run-history log (`.fermut/history.jsonl`).
    /// History is what `fermut trend` reads.
    #[arg(long)]
    pub no_history: bool,

    /// Custom path for the run-history log.
    #[arg(long)]
    pub history_path: Option<PathBuf>,

    /// Test only this fraction of mutants (0.0–1.0). Deterministic for a
    /// fixed `--sample-seed`. Useful for fast feedback on huge repos.
    #[arg(long, value_name = "RATIO")]
    pub sample: Option<f64>,

    /// Seed for `--sample` selection. Defaults to 0.
    #[arg(long, value_name = "N")]
    pub sample_seed: Option<u64>,

    /// Distributed execution: process only the i-th of n disjoint slices.
    /// Format `i/n`, both 1-based. Run all n in parallel (CI matrix,
    /// separate hosts), then `fermut merge` the JSON reports.
    #[arg(long, value_name = "I/N", value_parser = merge::parse_shard_spec)]
    pub shard: Option<(u32, u32)>,

    /// Leftover wave: test only the mutants a (merged) JSON report left
    /// unresolved, i.e. `skipped/time-budget` (a shard hit `--max-time`) or a
    /// `shard` placeholder. Every other mutant is a `shard` placeholder in
    /// this run's report, so `fermut merge` combines it with the report it
    /// came from.
    #[arg(long, value_name = "REPORT")]
    pub mutants_from: Option<PathBuf>,

    /// Test runner. `pytest` (default), `rstest` (pytest-compatible
    /// drop-in), or `unittest`.
    #[arg(long, value_enum)]
    pub runner: Option<RunnerCli>,

    /// Python interpreter (path) or virtualenv (dir) to run pytest with.
    /// fermut invokes `<python> -m pytest`, so it uses that interpreter's
    /// pytest with no reliance on PATH — useful in restricted sandboxes/CI
    /// that won't let you activate a venv. When omitted, fermut
    /// auto-discovers an active venv or a nearby `.venv`, else falls back
    /// to a bare `pytest` on PATH.
    #[arg(long, value_name = "PATH")]
    pub python: Option<PathBuf>,

    /// Per-worker mirror isolation scheme.
    /// `auto` (default) picks reflink/clonefile when supported else copy.
    /// `hardlink` is fastest but shares inodes — unsafe if tests write
    /// back into the source tree. `copy` is the original behavior.
    #[arg(long, value_enum)]
    pub isolation: Option<IsolationCli>,

    /// Disable the equivalent-mutant detector. By default, survivors are
    /// post-processed by an AST-pattern + CPython-bytecode check; mutants
    /// proven equivalent are excluded from the score.
    #[arg(long)]
    pub no_equiv_detect: bool,

    /// Cache-key granularity for source identity.
    /// `coverage` (default) keys each mutant on the functions and methods
    /// its covering tests ran, in any file, plus every file's import-time
    /// code: editing a function re-runs only the mutants whose tests run
    /// it. Without coverage it acts as `file`.
    /// `file` keys on the AST hash of the mutant's whole file — any edit
    /// there invalidates every mutant in it; edits to other files don't.
    /// `scope` keys on the file prelude + the enclosing top-level def/class
    /// body; it can return stale verdicts when a test for one function
    /// indirectly calls another.
    #[arg(long, value_enum)]
    pub cache_scope: Option<CacheScopeCli>,

    /// Fail the run only when the mutation score is below this percentage
    /// (0.0–100.0). A score exactly equal to the threshold passes.
    /// Without it, any survivor exits 1.
    #[arg(long, value_name = "SCORE")]
    pub fail_under: Option<f64>,

    /// Skip the pre-flight check that the unmutated suite passes. fermut
    /// runs your full test suite once before mutating; a red or erroring
    /// suite makes every covered mutant look killed and inflates the
    /// score. Pass this only when you've already confirmed the suite is
    /// green (e.g. CI ran it in a prior step).
    #[arg(long)]
    pub no_verify_baseline: bool,

    /// Run tests with your real `HOME`. By default every worker (and every
    /// schemata fork) gets a private, empty `HOME`, so tests that write
    /// under `~` don't race each other or touch your home. Use this when the
    /// suite needs real home state: `~/.gitconfig`, credentials, caches.
    #[arg(long)]
    pub no_private_home: bool,

    /// Keep the end of each killing test's failure (`killer_output`) and of
    /// each errored run's pytest output (`output`) in the JSON report, to
    /// check a kill or an error by hand. Off by default: test output can hold
    /// secrets, and CI uploads the report. Never stored in the cache, so pair
    /// it with `--no-cache` to see output for every mutant.
    #[arg(long)]
    pub keep_output: bool,

    /// Wall-clock cap (seconds) for the baseline run. The baseline runs
    /// the whole suite once, so this is separate from `--timeout` (which
    /// bounds a single mutant). Default 300. Raise it for large suites; a
    /// suite that exceeds it is killed and the run aborts.
    #[arg(long, value_name = "SECS")]
    pub baseline_timeout: Option<u64>,

    /// Disable smart test ordering. By default, when coverage selects
    /// multiple tests for a mutant, fermut runs the most targeted one first
    /// so pytest's `-x` short-circuits sooner: the cold-start breadth prior
    /// (covering the fewest of the mutated file's lines) sets the order, and
    /// any test that historically killed this file+operator is lifted ahead
    /// of it (kill history in `.fermut/kill-order.json`). Ordering only
    /// permutes the selected set, so it never changes the mutation score —
    /// under `--timeout` it can flip a `timed_out` into a `killed`, but both
    /// count as detected, so the score and the `--fail-on-regression` gate
    /// stay order-invariant. Killer-first ordering helps most *with* a
    /// timeout, by reaching the kill before the deadline. Disabling it only
    /// affects speed. Also settable via `smart_order = false`.
    #[arg(long)]
    pub no_smart_order: bool,

    /// Force smart test ordering on (over `smart_order = false` in config).
    /// Conflicts with `--no-smart-order`.
    #[arg(long, conflicts_with = "no_smart_order")]
    pub smart_order: bool,

    /// Don't load fermut's reporter plugin into per-mutant pytest runs. By
    /// default each run gets `-p _fermut_reporter` (injected via PYTHONPATH;
    /// nothing is installed in your venv), which reports whether a test module
    /// or conftest failed to import and which test killed the mutant. Without
    /// it fermut infers both from the exit code and pytest's output. Also
    /// settable via `pytest_plugin = false`.
    #[arg(long)]
    pub no_pytest_plugin: bool,

    /// Turn schemata mode off: start a fresh pytest per mutant instead of
    /// forking one that already imported and collected the suite. Schemata is
    /// on by default with the pytest and rstest runners on Unix; it builds every
    /// function-body mutant into one schema up front, and anything it can't
    /// serve safely (module/class level, code that ran during import or
    /// collection, a test that crashes or fails in a fork) runs the normal way.
    /// Same verdicts by design. Also settable via `schemata = false`.
    #[arg(long)]
    pub no_schemata: bool,

    /// Require schemata mode (over `schemata = false` in config): an error,
    /// not a silent fallback, when the runner or platform can't fork one.
    /// Conflicts with `--no-schemata`.
    #[arg(long, conflicts_with = "no_schemata")]
    pub schemata: bool,

    /// Wall-clock ceiling (seconds) on the per-mutant testing phase. When
    /// set, mutants are evaluated highest-value first (covered mutants
    /// before uncovered) and, once the deadline passes, every mutant not
    /// yet started is recorded as `skipped` (filter `time-budget`) instead
    /// of run; mutants already in flight finish. Gives a PR gate a
    /// predictable ceiling — a time cap beats a mutant cap for CI trust.
    /// Bounds only the testing phase: baseline verification, generation,
    /// and the ty pre-filter are separate fixed costs it does not cover.
    #[arg(long, value_name = "SECS")]
    pub max_time: Option<u64>,

    /// Build a whole-project result over several `--max-time` runs. Untested
    /// mutants run one folder at a time, in path order; cached verdicts are
    /// reported as they are. Once nothing is untested, the time left re-runs
    /// the oldest verdicts. Progress: `fermut cache stats`.
    #[arg(long, conflicts_with_all = ["no_cache", "only_dominators", "record_kill_sets"])]
    pub gradual: bool,

    /// Size each mutant's timeout from the baseline run instead of using the
    /// flat `--timeout`: `FACTOR × baseline wall + 5 s`, capped at an explicit
    /// `--timeout`, else at `--baseline-timeout`. Hung mutants then stop in
    /// seconds. Needs the baseline, or `--baseline-secs` with
    /// `--no-verify-baseline`. A run still making progress at the deadline is
    /// given more time, once. Default 3; at least 2, or 0 for the flat
    /// `--timeout`.
    #[arg(long, value_name = "FACTOR")]
    pub timeout_factor: Option<f64>,

    /// Use the flat `--timeout` for every mutant. Same as `--timeout-factor 0`.
    #[arg(long, conflicts_with = "timeout_factor")]
    pub no_timeout_factor: bool,

    /// Cap each mutant's memory (Linux, macOS, Windows), e.g. `512M`, `4G`; `0` for off. A
    /// mutant past it fails with `MemoryError` and counts as killed. Default:
    /// 4 × the baseline's peak memory, at least 2 GiB. Also `max_memory` in
    /// config.
    #[arg(long, value_name = "SIZE", value_parser = crate::runner::memory::parse_size)]
    pub max_memory: Option<u64>,

    /// Don't cap mutant memory.
    #[arg(long, conflicts_with = "max_memory")]
    pub no_max_memory: bool,

    /// Wall time of a green whole-suite run you already did (seconds). When
    /// fermut's baseline is skipped it stands in for it when sizing
    /// `--timeout-factor` timeouts (on by default); ignored when the factor
    /// is off (`--timeout-factor 0` / `--no-timeout-factor`).
    /// `pytest --fermut` passes its session time through the env var.
    #[arg(long, value_name = "SECS", env = "FERMUT_BASELINE_SECS")]
    pub baseline_secs: Option<f64>,

    // `[experimental]` and `<PATH>` are --help text, not links or HTML.
    #[allow(rustdoc::broken_intra_doc_links, rustdoc::invalid_html_tags)]
    /// [experimental] Record each mutant's full kill-set (the covering tests that
    /// fail) to <PATH> as JSONL. Drops pytest's `-x`, so a killed mutant runs
    /// every selected test instead of stopping at the first — markedly slower.
    /// Captures the kill-set containment structure that fermut's normal
    /// Killed/Survived verdict discards, needed to study subsuming / higher-order
    /// mutants. Pytest/rstest runner only. Pair with `--no-cache`, or a cache hit
    /// skips the run and records nothing for that mutant.
    #[arg(long, value_name = "PATH")]
    pub record_kill_sets: Option<PathBuf>,

    #[allow(rustdoc::broken_intra_doc_links)]
    /// [experimental] Run only the dominator mutants from
    /// `.fermut/dominators.json` (see `fermut subsume`), plus anything new,
    /// changed, or not killed when recorded. A remaining mutant is counted
    /// killed, without running, when a dominator of it was killed this run by
    /// a test in its recorded kill-set. Inferred kills are reported apart
    /// (`inferred_killed`, `observed_score`). For full nightly sweeps; refused
    /// with `--diff-only`/`--since`, so a PR gate never scores on inference.
    #[arg(long, conflicts_with_all = ["diff_only", "since", "record_kill_sets"])]
    pub only_dominators: bool,

    /// Fraction (0.0–1.0) of inferred kills re-run against their killing test
    /// under `--only-dominators`. Any that doesn't die fails the run: the
    /// recorded kill-sets are stale. At least one is audited when any are
    /// inferred. Default 0.05.
    #[arg(
        long,
        value_name = "RATE",
        value_parser = build_config::parse_audit_rate,
        requires = "only_dominators"
    )]
    pub audit_inferred: Option<f64>,

    #[command(flatten)]
    pub filter: FilterArgs,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Generate mutants, run pytest against each, report killed/survived.
    Run(subcmd::run::RunArgs),

    #[allow(rustdoc::broken_intra_doc_links)]
    /// [experimental] Higher-order-mutant experiment (Phase 1): find strongly-subsuming
    /// second-order mutants.
    ///
    /// Consumes a `run --record-kill-sets` JSONL, pairs killed FOMs whose
    /// kill-sets overlap, runs each 2nd-order mutant, and reports which are
    /// SSHOMs (killed only by tests that kill both constituents) — the
    /// fewer-but-stronger mutants. Pytest/rstest + `--coverage` required.
    Hom(subcmd::hom::HomArgs),

    /// Derive dominator mutants from a `run --record-kill-sets` JSONL.
    ///
    /// Groups killed mutants with identical kill-sets, keeps the ⊆-minimal
    /// classes (killing those kills every killed mutant), and writes the class
    /// map to `.fermut/dominators.json`. Prints the reduction and the dominator
    /// score. While the mutated files are unchanged, `run` adds
    /// `dominator_score` to its JSON summary from that file.
    Subsume(subcmd::subsume::SubsumeArgs),

    /// Edit the mutant ledger (`.fermut/ledger.toml`): mark mutants
    /// equivalent or accepted by key, keeping them out of the score without
    /// touching the source.
    Ledger(subcmd::ledger::LedgerArgs),

    /// Inspect and trim the result cache (`.fermut/cache.json`) without
    /// running tests: `stats`, `prune` orphan entries, `why` a mutant hits
    /// or misses. Pass the same flags as the `run` whose cache it is.
    Cache(subcmd::cache::CacheArgs),

    /// Enumerate mutations without running tests.
    ///
    /// By default the same pre-test filters as `run` apply (ty type-check,
    /// coverage, diff scope), so the list reflects what `run` would actually
    /// test. Pass `--no-ty-filter` to see the raw generated catalogue before
    /// the ty pre-filter drops type-invalid candidates.
    List(subcmd::list::ListArgs),

    /// Run a Model Context Protocol server over stdio.
    ///
    /// Exposes fermut to a coding agent (Claude Code, Cursor, …) as native
    /// MCP tools — `fermut_run`, `fermut_next`, `fermut_score`,
    /// `fermut_list_survivors` — instead of the agent shelling out and
    /// parsing CLI output. Speaks newline-delimited JSON-RPC 2.0 on
    /// stdin/stdout; stdout is the protocol channel, so logs go to stderr.
    /// Launched by an MCP client, not run interactively.
    Mcp,

    /// Print shell completion script to stdout (`bash`, `zsh`, `fish`, `powershell`, `elvish`).
    /// Example: `fermut completions zsh > ~/.zfunc/_fermut`.
    Completions(subcmd::completions::CompletionsArgs),

    /// Detect project layout and emit a starter `fermut.toml`.
    ///
    /// Walks up from PATH to find the project root (pyproject.toml,
    /// setup.cfg, pytest.ini, tox.ini, setup.py or .git), detects the source/tests directories and which tools
    /// are on PATH (pytest, unittest, ty), and writes a config tuned to
    /// the repo size. Optionally drops a PR-gate GitHub Actions workflow.
    Init(subcmd::init::InitArgs),

    /// Visualize the mutation-score history (`.fermut/history.jsonl`).
    ///
    /// Each `fermut run` appends one entry; `trend` prints a table of the
    /// most recent ones together with an ASCII sparkline and per-run
    /// deltas. Disable history capture with `--no-history` on `run`.
    Trend(subcmd::trend::TrendArgs),

    /// Emit the agent reward signal for the latest run: score, delta vs a
    /// baseline run, and the new-survivor / newly-killed mutant-id sets.
    ///
    /// Reads `.fermut/history.jsonl` and compares the most recent entry
    /// against an earlier branch-comparable one. Built for an agent's
    /// post-iteration check — "did this iteration help?" — so JSON is the
    /// default format. The `regressed` flag is true when the score dropped
    /// or a previously-killed mutant came back.
    Score(subcmd::score::ScoreArgs),

    /// Write a Shields endpoint badge (JSON) for the mutation score.
    ///
    /// Reads the score from `.fermut/last.json` (or `--report`), or takes
    /// it from `--score`. Colour: brightgreen ≥90, green ≥80, yellow ≥70,
    /// red below; a run that scored nothing shows a grey `N/A`.
    Badge(subcmd::badge::BadgeArgs),

    /// Write a diagnostic report to attach to a bug report.
    ///
    /// One Markdown document: `--version`, the environment (Python, test
    /// packages), the effective config, `doctor`'s checks, the files in
    /// `.fermut/` and the last run's summary. It holds paths and command
    /// lines: read it before posting.
    BugReport(subcmd::bug_report::BugReportArgs),

    /// Entry points for editor/agent hooks (the Claude Code plugin's Stop
    /// hook). Not for direct use.
    #[command(hide = true, subcommand)]
    Hook(subcmd::hook::HookCmd),

    /// Generate a self-contained HTML dashboard combining the trend log
    /// with the latest run's survivor drill-down. The page is a single
    /// file with inline CSS and SVG — no JavaScript, no external assets.
    /// Pair with `--report <run.json>` (from `fermut run --json`) to
    /// embed per-survivor source diffs.
    Dashboard(subcmd::dashboard::DashboardArgs),

    /// Diagnose environment + config: report which tools are present,
    /// whether the config is well-formed, and whether common gotchas
    /// (missing coverage contexts, unpinned Hypothesis seed, etc.) apply.
    /// Exits non-zero when any check fails (or any check warns with
    /// `--strict`).
    Doctor(subcmd::doctor::DoctorArgs),

    /// Day-one baseline: line coverage vs mutation score, and the gap
    /// between them. Sanity-checks the environment, builds coverage, runs a
    /// fast sampled mutation pass over covered code, and prints a graded
    /// verdict plus the worst files. Run this first; `next` to act on it.
    Baseline(subcmd::baseline::BaselineArgs),

    /// Wipe the `.fermut/` cache directory under PATH.
    Clean(subcmd::clean::CleanArgs),

    /// Install the fermut agent skill (`fermut-mutation-testing`) bundled
    /// with this binary, so it matches its flags and subcommands.
    ///
    /// Writes `.claude/skills/` in the current directory by default (commit
    /// it to share with the team). A skill already installed with different
    /// contents is left alone (exit 1) unless `--force`. Needs no interpreter.
    InstallSkills(subcmd::install_skills::InstallSkillsArgs),

    /// Generate or refresh the `.coverage` database used for per-mutant test
    /// selection — the one command to run after you touch your tests.
    ///
    /// With no `.coverage` yet, runs the full suite under coverage. With one
    /// present, runs only the test files changed since it was written and
    /// appends them in (purging their stale contexts first), so adding a test
    /// costs that file's runtime, not the whole suite. fermut reads the
    /// `.coverage` SQLite directly — no `coverage json` export needed.
    Coverage(subcmd::coverage::CoverageArgs),

    /// Merge multiple JSON reports (typically from shard runs) into one.
    Merge(merge::MergeArgs),

    /// Post a Markdown report to a pull request as a sticky comment.
    ///
    /// Edits the previous fermut comment in place on subsequent runs so a
    /// PR doesn't accumulate one comment per CI run. Discovery is based on
    /// the `<!-- fermut:report -->` marker that `fermut --markdown` writes
    /// at the top of every report. Requires `gh` on `PATH` (preinstalled
    /// on GitHub Actions runners; otherwise <https://cli.github.com>).
    PrComment(subcmd::pr_comment::PrCommentArgs),

    /// Translate a mutmut or cosmic-ray config into a starter `[tool.fermut]`,
    /// and (for mutmut) rewrite `# pragma: no mutate` markers to `# fermut: ignore`.
    ///
    /// The translator is intentionally narrow — mutmut and cosmic-ray both
    /// have knobs without a fermut equivalent (celery, pre/post-mutation
    /// hooks, `dict_synonyms`, interceptors). Anything that can't be mapped
    /// is printed under "manual review" so nothing is silently dropped.
    Migrate(subcmd::migrate::MigrateArgs),

    /// Inspect mutants from a prior JSON report (`.fermut/last.json` by
    /// default). `fermut results` is an alias, after `mutmut results`.
    #[command(visible_alias = "results")]
    Show(subcmd::show::ShowArgs),

    /// Rank surviving mutants by which one to fix next.
    ///
    /// Reads the same JSON report as `show`/`explain`, groups survivors into
    /// `(file, operator)` clusters, and ranks them by expected reward per
    /// test: cluster size first (one test often kills the whole pattern),
    /// then kill-ease, with an estimated score gain per cluster. Built for
    /// an agent picking its next target, so JSON is the default format.
    Next(subcmd::next::NextArgs),

    /// Explain why one mutant likely survived and propose a killing test.
    ///
    /// Reads the same JSON report as `show`, then layers heuristic signal:
    /// surrounding source context, enclosing `def`/`class`, an
    /// operator-specific hint, optional coverage and test-grep lookups, and
    /// a pytest skeleton tailored to the mutation. With `--llm`, also calls
    /// Anthropic Messages API for a richer prose explanation + a generated
    /// killing test.
    Explain(subcmd::explain::ExplainArgs),

    /// Generate a killing test for survivors, then verify it before keeping.
    ///
    /// Like `suggest`, but closes the loop: for each survivor it generates a
    /// test, appends it to the discovered test file, and checks that the
    /// suite stays green *and* the mutant now dies. Tests that fail either
    /// check are reverted, so only proven, ready-to-commit tests land. JSON
    /// is the default format for agent consumers. Requires `ANTHROPIC_API_KEY`
    /// (or `FERMUT_LLM_MOCK=1`) plus a working test runner.
    Autofix(subcmd::autofix::AutofixArgs),

    /// Generate a killing pytest test for surviving mutants via Anthropic.
    ///
    /// Reads the same JSON report as `show`/`explain`, builds a prompt from
    /// the mutation, surrounding source, the enclosing `def`/`class`, and a
    /// few existing tests sampled from `--tests` for style mimicry, then
    /// prints the generated pytest function. With `--out` or `--apply` the
    /// test is appended to a file instead.
    Suggest(subcmd::suggest::SuggestArgs),
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub(crate) enum Format {
    Human,
    Json,
}

/// Define a clap `ValueEnum` CLI enum plus its `From` conversion to the
/// runtime type, one arm per variant. Collapses the def+impl boilerplate that
/// every CLI-facing enum otherwise repeats. Per-variant attrs (e.g.
/// `#[value(alias = "…")]`) are forwarded.
macro_rules! cli_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident => $target:ty {
            $( $(#[$vmeta:meta])* $variant:ident => $tvariant:ident ),+ $(,)?
        }
    ) => {
        #[derive(Copy, Clone, Debug, ValueEnum)]
        $(#[$meta])*
        $vis enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl From<$name> for $target {
            fn from(v: $name) -> Self {
                match v {
                    $( $name::$variant => <$target>::$tvariant ),+
                }
            }
        }
    };
}

/// The report layer keeps its own `ReportFormat` (used by `Report::print` and
/// `merge`, independent of the CLI), so map the shared `Format` into it.
impl From<Format> for ReportFormat {
    fn from(f: Format) -> Self {
        match f {
            Format::Human => ReportFormat::Human,
            Format::Json => ReportFormat::Json,
        }
    }
}

cli_enum! {
    pub(crate) enum TrendScaleCli => TrendScale { Fixed => Fixed, Auto => Auto }
}

cli_enum! {
    pub(crate) enum TrendGroupByCli => TrendGroupBy { File => File, Project => Project }
}

cli_enum! {
    pub(crate) enum RunnerCli => crate::config::RunnerKind {
        Pytest => Pytest,
        Rstest => Rstest,
        Unittest => Unittest,
    }
}

cli_enum! {
    pub(crate) enum MigrateSourceCli => MigrateSource {
        Mutmut => Mutmut,
        #[value(alias = "cosmic_ray")]
        CosmicRay => CosmicRay,
    }
}

cli_enum! {
    pub(crate) enum IsolationCli => crate::config::IsolationMode {
        Auto => Auto,
        Copy => Copy,
        Hardlink => Hardlink,
        Reflink => Reflink,
    }
}

cli_enum! {
    pub(crate) enum OperatorProfileCli => crate::config::OperatorProfile {
        Classic => Classic,
        Minimal => Minimal,
        /// Deprecated name of `classic`; `build_config` warns.
        #[value(hide = true)]
        Default => Classic,
        Full => Full,
        #[value(hide = true)]
        RorAll => RorAll,
    }
}

cli_enum! {
    pub(crate) enum CacheScopeCli => crate::config::CacheScope {
        Coverage => Coverage,
        File => File,
        Scope => Scope,
    }
}

/// The current working directory as the project root, falling back to `.`
/// when the process has no readable cwd. The one place this I/O lives: handlers
/// call it and pass the result into the (pure) `Args → Opts` conversion, so the
/// conversion stays deterministic and unit-testable. Do not inline
/// `std::env::current_dir()` at a call site — thread it through here.
pub(crate) fn current_project_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// `--tests` when given, else `<project_root>/tests` when that directory
/// exists. clap's `default_missing_value` only covers a bare `--tests`; an
/// omitted flag would otherwise mean no style samples and no apply target.
pub(crate) fn tests_or_default(tests: Option<PathBuf>, project_root: &Path) -> Option<PathBuf> {
    tests.or_else(|| {
        let dir = project_root.join("tests");
        dir.is_dir().then_some(dir)
    })
}

/// `.fermut/last.json` under `path`'s project root — `run` always writes the
/// report here, and report-reading subcommands default to it.
pub(crate) fn last_report_path(path: &Path) -> PathBuf {
    crate::util::root::resolve_root(path)
        .join(".fermut")
        .join("last.json")
}

/// Resolve the optional `[REPORT] [TARGET]` positionals. A lone first arg
/// that isn't a report (no `.json` extension, not an existing file) is the
/// target, so `fermut show 3` reads `.fermut/last.json` like `mutmut show`.
pub(crate) fn report_and_target(
    first: Option<PathBuf>,
    target: Option<String>,
) -> (PathBuf, Option<String>) {
    match first {
        Some(p)
            if target.is_some() || p.is_file() || p.extension().is_some_and(|e| e == "json") =>
        {
            (p, target)
        }
        Some(p) => (
            last_report_path(&current_project_root()),
            Some(p.to_string_lossy().into_owned()),
        ),
        None => (last_report_path(&current_project_root()), target),
    }
}

impl Cli {
    pub fn run(self) -> Result<()> {
        if let Some(path) = &self.config {
            if !matches!(self.cmd, Cmd::Migrate(_)) {
                crate::config::use_config_file(path)?;
            }
        }
        match self.cmd {
            Cmd::Run(args) => subcmd::run::run(args.into()),
            Cmd::Show(args) => subcmd::show::run(args),
            Cmd::Next(args) => next(args.into()),
            Cmd::Explain(args) => explain((args, current_project_root()).into()),
            Cmd::Autofix(args) => autofix(args.into()),
            Cmd::Suggest(args) => suggest((args, current_project_root()).into()),
            Cmd::Mcp => mcp_serve(),
            Cmd::Completions(args) => subcmd::completions::run(args, Cli::command()),
            Cmd::Trend(args) => trend(args.into()),
            Cmd::Score(args) => score(args),
            Cmd::Badge(args) => subcmd::badge::run(args),
            Cmd::BugReport(args) => subcmd::bug_report::run(args),
            Cmd::Hook(cmd) => subcmd::hook::run(cmd),
            Cmd::Dashboard(args) => dashboard(args),
            Cmd::Doctor(args) => doctor(args),
            Cmd::Baseline(args) => baseline(args),
            Cmd::PrComment(args) => pr_comment(args),
            Cmd::Init(args) => subcmd::init::run(args),
            Cmd::Migrate(args) => migrate(args.into()),
            Cmd::Coverage(args) => coverage(args).map(|_| ()),
            Cmd::Clean(args) => subcmd::clean::run(args),
            Cmd::InstallSkills(args) => subcmd::install_skills::run(args),
            Cmd::Merge(args) => merge::run(args),
            Cmd::List(args) => subcmd::list::run(args),
            Cmd::Hom(args) => subcmd::hom::run(args),
            Cmd::Subsume(args) => subcmd::subsume::run(args),
            Cmd::Ledger(args) => subcmd::ledger::run(args),
            Cmd::Cache(args) => subcmd::cache::run(args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_tests_defaults_to_existing_tests_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(tests_or_default(None, tmp.path()), None, "no tests/ → None");
        std::fs::create_dir(tmp.path().join("tests")).unwrap();
        assert_eq!(
            tests_or_default(None, tmp.path()),
            Some(tmp.path().join("tests"))
        );
        let explicit = PathBuf::from("spec");
        assert_eq!(
            tests_or_default(Some(explicit.clone()), tmp.path()),
            Some(explicit)
        );
    }

    #[test]
    fn long_version_names_ruff_pin() {
        // build.rs parses the tag out of Cargo.toml; a reformatted
        // dependency line would silently print "unknown".
        assert!(LONG_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert_ne!(env!("FERMUT_RUFF_TAG"), "unknown");
        assert!(LONG_VERSION.contains(&format!("ruff parser: {}", env!("FERMUT_RUFF_TAG"))));
    }

    #[test]
    fn report_positional_falls_back_to_last_json() {
        let last = last_report_path(&current_project_root());
        let p = |s: &str| Some(PathBuf::from(s));
        // Lone non-report arg is the selector.
        assert_eq!(
            report_and_target(p("3"), None),
            (last.clone(), Some("3".into()))
        );
        assert_eq!(report_and_target(None, None), (last, None));
        // `.json` or two positionals keep the explicit report.
        assert_eq!(
            report_and_target(p("r.json"), None),
            (PathBuf::from("r.json"), None)
        );
        assert_eq!(
            report_and_target(p("r"), Some("3".into())),
            (PathBuf::from("r"), Some("3".into()))
        );
        assert!(Cli::try_parse_from(["fermut", "results"]).is_ok());
        assert!(Cli::try_parse_from(["fermut", "explain"]).is_err());
    }

    #[test]
    fn no_fail_and_gate_flags_are_mutually_exclusive_in_the_parser() {
        use clap::Parser;
        // clap rejects --no-fail alongside a gate flag, so gate_failed can never
        // be set under --no-fail — the runtime guard is belt-and-suspenders.
        assert!(Cli::try_parse_from(["fermut", "run", "--no-fail", "--fail-under", "50"]).is_err());
        assert!(
            Cli::try_parse_from(["fermut", "run", "--no-fail", "--fail-on-regression", "5"])
                .is_err()
        );
        // --no-fail alone parses fine.
        assert!(Cli::try_parse_from(["fermut", "run", "--no-fail"]).is_ok());
    }

    #[test]
    fn gradual_refuses_modes_without_a_growing_cache() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            let mut v = vec!["fermut", "run", ".", "--gradual"];
            v.extend_from_slice(args);
            Cli::try_parse_from(v)
        };
        assert!(parse(&["--max-time", "60"]).is_ok());
        for bad in [
            &["--no-cache"][..],
            &["--watch"],
            &["--only-dominators"],
            &["--record-kill-sets", "k.jsonl"],
            &["--status", "survived"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_dominators_refuses_diff_scope_and_audit_needs_it() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            let mut v = vec!["fermut", "run", "."];
            v.extend_from_slice(args);
            Cli::try_parse_from(v)
        };
        assert!(parse(&["--only-dominators"]).is_ok());
        assert!(parse(&["--only-dominators", "--diff-only"]).is_err());
        assert!(parse(&["--only-dominators", "--since", "HEAD~1"]).is_err());
        assert!(parse(&["--only-dominators", "--record-kill-sets", "k.jsonl"]).is_err());
        assert!(parse(&["--audit-inferred", "0.1"]).is_err());
        assert!(parse(&["--only-dominators", "--audit-inferred", "0.1"]).is_ok());
        assert!(parse(&["--only-dominators", "--audit-inferred", "2"]).is_err());
    }

    #[test]
    fn cache_audit_rate_is_a_fraction_and_conflicts_with_no_cache_audit() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            let mut v = vec!["fermut", "run", "."];
            v.extend_from_slice(args);
            Cli::try_parse_from(v)
        };
        assert!(parse(&["--cache-audit-rate", "0"]).is_ok());
        assert!(parse(&["--cache-audit-rate", "0.25"]).is_ok());
        assert!(parse(&["--cache-audit-rate", "1"]).is_ok());
        assert!(parse(&["--cache-audit-rate", "1.5"]).is_err());
        assert!(parse(&["--cache-audit-rate", "-0.1"]).is_err());
        assert!(parse(&["--cache-audit-rate", "NaN"]).is_err());
        assert!(parse(&["--cache-audit-rate", "lots"]).is_err());
        assert!(parse(&["--no-cache-audit"]).is_ok());
        assert!(parse(&["--no-cache-audit", "--cache-audit-rate", "0.5"]).is_err());
    }

    #[test]
    fn explicit_dot_path_is_distinguishable_from_an_omitted_one() {
        use clap::Parser;
        // `run .` is the cwd, not "use source_root": CI passing `.` got the
        // config's `src` root and every `src/...` exclude glob missed.
        let path = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().cmd {
            Cmd::Run(a) => a.paths,
            _ => unreachable!(),
        };
        assert!(path(&["fermut", "run"]).is_empty());
        assert_eq!(path(&["fermut", "run", "."]), [PathBuf::from(".")]);
        assert_eq!(
            path(&["fermut", "run", "src", "--jobs", "2", "lib"]),
            [PathBuf::from("src"), PathBuf::from("lib")]
        );
    }

    #[test]
    fn smart_order_and_no_smart_order_are_mutually_exclusive_in_the_parser() {
        use clap::Parser;
        // The force-on and force-off knobs contradict, so clap must reject both
        // together — otherwise the resolution order in build_config would decide
        // silently.
        assert!(
            Cli::try_parse_from(["fermut", "run", ".", "--smart-order", "--no-smart-order"])
                .is_err()
        );
        // Either alone parses fine.
        assert!(Cli::try_parse_from(["fermut", "run", ".", "--smart-order"]).is_ok());
        assert!(Cli::try_parse_from(["fermut", "run", ".", "--no-smart-order"]).is_ok());
    }

    #[test]
    fn verbosity_flags_pick_the_log_directive() {
        use clap::Parser;
        if std::env::var_os("RUST_LOG").is_some() {
            return; // RUST_LOG overrides the flags by design.
        }
        let directive = |argv: &[&str]| {
            Cli::try_parse_from(argv)
                .unwrap()
                .tracing_filter()
                .to_string()
        };
        assert_eq!(directive(&["fermut", "run"]), "fermut=info");
        assert_eq!(directive(&["fermut", "-v", "run"]), "fermut=debug");
        assert_eq!(directive(&["fermut", "-vvv", "run"]), "fermut=trace");
        assert_eq!(directive(&["fermut", "-q", "-v", "run"]), "fermut=error");
    }

    #[test]
    fn format_maps_onto_report_format() {
        assert!(matches!(
            ReportFormat::from(Format::Json),
            ReportFormat::Json
        ));
        assert!(matches!(
            ReportFormat::from(Format::Human),
            ReportFormat::Human
        ));
    }
}
