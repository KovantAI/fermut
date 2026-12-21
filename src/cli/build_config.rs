//! Merge CLI arguments with the loaded config file into a runtime `Config`.
//!
//! Precedence: **CLI explicit value > config-file value > built-in default**.
//! Each list (`ops`, `skip_ops`) merges independently — a CLI `--ops`
//! overrides the file's `ops` but leaves the file's `skip_ops` intact, and
//! vice versa.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::RunConfigArgs;
use crate::config::{
    CacheScope, Config, ConfigSource, IsolationMode, LoadedConfig, MemoryCap, OperatorProfile,
    RunnerKind,
};
use crate::filter;
use crate::filter::coverage::CoverageContexts;
use crate::mutator::Operator;

use super::merge::parse_shard_spec;

pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Default wall-clock cap for the baseline (full-suite) run. Generous because
/// the whole suite runs once; raise with `--baseline-timeout` for big suites.
pub(super) const DEFAULT_BASELINE_TIMEOUT_SECS: u64 = 300;

/// Resolve smart test ordering from the CLI force-off/force-on flags and the
/// config value. Pure so the precedence is unit-tested.
///
/// Precedence: `--no-smart-order` wins; then `--smart-order` /
/// `smart_order = true` force it on; otherwise it defaults on.
///
/// A per-mutant timeout does **not** disable ordering. Ordering only permutes
/// the coverage-selected set, and under pytest `-x` that can convert a
/// `killed`↔`timed_out` outcome — but *never* produce or remove a `survived`
/// one (a failing test still fails whenever it runs; a timeout merely relabels
/// the kill). fermut's score counts `timed_out` as detected, identical to
/// `killed` (see [`crate::report::Counts`]), so the mutation score and the
/// `--fail-on-regression` gate (score + survivor ids) are order-invariant with
/// or without a timeout. Killer-first ordering only changes speed — and helps
/// *most* under a timeout, by reaching the kill before the deadline instead of
/// burning it on slow non-killer tests.
fn resolve_smart_order(cli_no: bool, cli_yes: bool, file: Option<bool>) -> bool {
    if cli_no {
        false
    } else if cli_yes {
        true
    } else {
        file.unwrap_or(true)
    }
}

/// Merge the parsed `run` CLI args (`cli_path` positional + the flattened
/// [`RunConfigArgs`]) with the loaded config file into a runtime `Config`.
///
/// `cli_path` is `None` only when no path was given; then the config's
/// `source_root` applies. Any explicit path — `.` included — is the mutation
/// root, so `exclude` globs written relative to the project root match.
pub(crate) fn build_config(
    cli_path: impl Into<Option<PathBuf>>,
    args: RunConfigArgs,
) -> Result<Config> {
    let cli_path: Option<PathBuf> = cli_path.into();
    let RunConfigArgs {
        tests: cli_tests,
        jobs: cli_jobs,
        timeout: cli_timeout,
        no_ty_filter: cli_no_ty_filter,
        ruff_filter: cli_ruff_filter,
        tce: cli_tce,
        hypothesis_seed: cli_hypothesis_seed,
        pytest_args: cli_pytest_args,
        no_cache: cli_no_cache,
        cache_path: cli_cache_path,
        cache_audit_rate: cli_cache_audit_rate,
        no_cache_audit: cli_no_cache_audit,
        no_history: cli_no_history,
        history_path: cli_history_path,
        sample: cli_sample,
        sample_seed: cli_sample_seed,
        shard: cli_shard,
        mutants_from: cli_mutants_from,
        runner: cli_runner,
        python: cli_python,
        isolation: cli_isolation,
        no_equiv_detect: cli_no_equiv_detect,
        cache_scope: cli_cache_scope,
        fail_under: cli_fail_under,
        no_verify_baseline: cli_no_verify_baseline,
        no_private_home: cli_no_private_home,
        keep_output: cli_keep_output,
        baseline_timeout: cli_baseline_timeout,
        no_smart_order: cli_no_smart_order,
        smart_order: cli_smart_order,
        no_pytest_plugin: cli_no_pytest_plugin,
        schemata: cli_schemata,
        no_schemata: cli_no_schemata,
        max_time: cli_max_time,
        timeout_factor: cli_timeout_factor,
        no_timeout_factor: cli_no_timeout_factor,
        max_memory: cli_max_memory,
        no_max_memory: cli_no_max_memory,
        baseline_secs: cli_baseline_secs,
        record_kill_sets: cli_record_kill_sets,
        only_dominators,
        audit_inferred,
        filter: f,
    } = args;
    if cli_record_kill_sets.is_some() {
        warn!("`--record-kill-sets` is experimental: its output format may change");
    }

    let loaded = LoadedConfig::load(cli_path.as_deref().unwrap_or(Path::new(".")))?;
    let file = &loaded.file;

    if loaded.source != ConfigSource::None {
        info!(
            base = %loaded.base_dir.display(),
            source = ?loaded.source,
            "loaded fermut config"
        );
    }

    let source_root = cli_path.unwrap_or_else(|| {
        file.source_root
            .clone()
            .map(|p| loaded.resolve_path(p))
            .unwrap_or_else(|| PathBuf::from("."))
    });
    // Mirror::build → find_project_root walks parents looking for a
    // project marker (`runner::is_project_root`). With a relative `source_root` or `tests`
    // the walk's empty PathBuf can match a sibling marker in cwd and yield
    // an empty project_root, breaking the mirror copy. Absolutize both so
    // the walk always anchors on a real directory.
    let source_root = absolutize(source_root);
    // `.fermut/` sidecars (cache + history) share one anchor — the project
    // root (`history::resolve_root`: nearest project marker, else an
    // existing `.fermut/`, else the target dir; a file target resolves to its
    // parent). Co-locating them means `fermut run src/` and a bare
    // `fermut trend` agree, and the documented default `.fermut/cache.json`
    // (and the `actions/cache` CI key) actually points at where the cache
    // lands instead of `src/.fermut/`.
    let artifact_root = crate::history::resolve_root(&source_root);
    let tests = cli_tests
        .or_else(|| file.tests.clone().map(|p| loaded.resolve_path(p)))
        .map(absolutize);

    let jobs = cli_jobs.or(file.jobs);

    // CLI flag presence overrides config-on; otherwise config wins.
    let ty_filter = if cli_no_ty_filter {
        false
    } else {
        file.ty_filter.unwrap_or(true)
    };
    let ruff_filter = cli_ruff_filter || file.ruff_filter.unwrap_or(false);
    let tce = cli_tce || file.tce.unwrap_or(false);
    let experimental = f.experimental || file.experimental.unwrap_or(false);
    let mutate_migrations = f.mutate_migrations || file.mutate_migrations.unwrap_or(false);
    let parity = f.parity || file.parity.unwrap_or(false);
    if matches!(f.operators, Some(crate::cli::OperatorProfileCli::Default)) {
        warn!("{}", crate::config::DEPRECATED_DEFAULT_PROFILE);
    }
    // A CLI flag beats `[[overrides]]` for its key, as it beats the file.
    let cli_sets = (f.operators.is_some(), f.ops.is_some(), f.skip_ops.is_some());
    let operator_profile = f
        .operators
        .map(Into::into)
        .or(file.operators)
        .unwrap_or_default();

    let ops_allow = merge_op_list(f.ops, &file.ops)?;
    let ops_deny = merge_op_list(f.skip_ops, &file.skip_ops)?.unwrap_or_default();

    let (diff_base, since) = if f.no_diff_only {
        (None, None)
    } else {
        match (f.diff_only, f.since) {
            // A CLI scope replaces the config's (CLI > config), so
            // `--since HEAD` works on a pr-gate config's `diff_only = "main"`.
            // clap already rejects both flags together.
            (Some(base), _) => (Some(base), None),
            (None, Some(spec)) => (None, Some(spec)),
            (None, None) => {
                if file.diff_only.is_some() && file.since.is_some() {
                    return Err(anyhow::anyhow!(
                        "config sets both `diff_only` and `since`; they are mutually exclusive"
                    ));
                }
                (file.diff_only.clone(), file.since.clone())
            }
        }
    };
    // Inferred kills are for full nightly sweeps. A diff-scoped run is the PR
    // gate, which must score observed verdicts only — refuse even when the
    // scope came from the config file, where clap's conflict can't see it.
    if only_dominators && (diff_base.is_some() || since.is_some()) {
        anyhow::bail!(
            "`--only-dominators` can't be combined with `--diff-only`/`--since` \
             (from the CLI or config): a diff-scoped run must score observed verdicts"
        );
    }
    if only_dominators {
        warn!("`--only-dominators` is experimental: some kills are inferred, not run");
    }

    let cov = resolve_coverage(
        CoverageFlags {
            coverage: f.coverage,
            no_coverage: f.no_coverage,
            select_tests: f.select_tests,
            python: cli_python.clone(),
        },
        &loaded,
        &source_root,
        tests.as_deref(),
    )?;

    let hypothesis_seed = cli_hypothesis_seed.or(file.hypothesis_seed);
    let pytest_args = if !cli_pytest_args.is_empty() {
        cli_pytest_args
    } else {
        file.pytest_args.clone().unwrap_or_default()
    };

    let ch = resolve_cache_history(
        CacheFlags {
            no_cache: cli_no_cache,
            cache_path: cli_cache_path,
            cache_audit_rate: cli_cache_audit_rate,
            no_cache_audit: cli_no_cache_audit,
            no_history: cli_no_history,
            history_path: cli_history_path,
            cache_scope: cli_cache_scope.map(Into::into),
        },
        &loaded,
        &artifact_root,
        cov.unselected.is_some(),
        cov.stale_kept,
    )?;

    // Smart test ordering is verdict-neutral even with a per-mutant timeout:
    // reordering only permutes the selected set, so it can flip
    // `killed`↔`timed_out` (both count as *detected* in the score) but never
    // produce or remove a `survived` one. The mutation score and the
    // `--fail-on-regression` gate are therefore order-invariant, so an explicit
    // timeout does *not* disable ordering — `--no-smart-order` /
    // `smart_order = false` remain the only off switches. The sidecar lives
    // beside cache/history.
    let smart_order = resolve_smart_order(cli_no_smart_order, cli_smart_order, file.smart_order);
    let pytest_plugin = !cli_no_pytest_plugin && file.pytest_plugin.unwrap_or(true);

    let sample_ratio = cli_sample.or(file.sample);
    let sample_seed = cli_sample_seed.or(file.sample_seed);
    let shard = match cli_shard {
        Some(s) => Some(s),
        None => file
            .shard
            .as_deref()
            .map(parse_shard_spec)
            .transpose()
            .map_err(anyhow::Error::msg)?,
    };
    let fail_under = cli_fail_under.or(file.fail_under);
    if let Some(v) = fail_under {
        if !(0.0..=100.0).contains(&v) {
            return Err(anyhow::anyhow!(
                "`--fail-under` must be between 0.0 and 100.0, got {v}"
            ));
        }
    }

    // CLI `--exclude` (when present) overrides file `exclude`. Validate now
    // so a bad glob surfaces at config-load time, not deep in the walk.
    let exclude = if !f.exclude.is_empty() {
        f.exclude
    } else {
        file.exclude.clone().unwrap_or_default()
    };
    for pat in &exclude {
        globset::Glob::new(pat).with_context(|| format!("invalid exclude glob: {pat:?}"))?;
    }
    let configured_root = file.source_root.clone().map(|p| loaded.resolve_path(p));
    let anchors: Vec<&Path> = std::iter::once(loaded.base_dir.as_path())
        .chain(configured_root.as_deref())
        .collect();
    let exclude = rebase_excludes(exclude, &source_root, &anchors);
    let overrides = resolve_overrides(
        file.overrides.as_deref().unwrap_or_default(),
        &anchors,
        cli_sets,
        (operator_profile, &ops_allow, &ops_deny),
    )?;
    let ignore_patterns = file.ignore_patterns.clone().unwrap_or_default();
    for pat in &ignore_patterns {
        regex::Regex::new(pat)
            .with_context(|| format!("invalid ignore_patterns regex: {pat:?}"))?;
    }
    let equiv_detect = if cli_no_equiv_detect {
        false
    } else {
        file.equiv_detect.unwrap_or(true)
    };
    let run = resolve_runner(
        RunnerFlags {
            timeout: cli_timeout,
            runner: cli_runner.map(Into::into),
            schemata: cli_schemata,
            no_schemata: cli_no_schemata,
            python: cli_python,
            isolation: cli_isolation.map(Into::into),
            no_verify_baseline: cli_no_verify_baseline,
            no_private_home: cli_no_private_home,
            keep_output: cli_keep_output,
            baseline_timeout: cli_baseline_timeout,
            max_time: cli_max_time,
            baseline_secs: cli_baseline_secs,
            timeout_factor: cli_timeout_factor,
            no_timeout_factor: cli_no_timeout_factor,
            max_memory: cli_max_memory,
            no_max_memory: cli_no_max_memory,
        },
        &loaded,
        &source_root,
    )?;

    Ok(Config {
        source_root,
        tests,
        jobs,
        timeout_secs: run.timeout_secs,
        timeout_explicit: run.timeout_explicit,
        ty_filter,
        ruff_filter,
        tce,
        experimental,
        mutate_migrations,
        parity,
        operator_profile,
        ops_allow,
        ops_deny,
        overrides,
        diff_base,
        since,
        coverage_path: cov.path,
        coverage: cov.contexts,
        coverage_unselected: cov.unselected,
        coverage_note: cov.note,
        hypothesis_seed,
        pytest_args,
        cache: ch.cache,
        cache_path: ch.cache_path,
        cache_audit_rate: ch.cache_audit_rate,
        smart_order,
        pytest_plugin,
        schemata: run.schemata,
        kill_order_path: ch.kill_order_path,
        dominators_path: ch.dominators_path,
        ledger_path: ch.ledger_path,
        history: ch.history,
        history_path: ch.history_path,
        sample_ratio,
        sample_seed,
        shard,
        mutants_from: cli_mutants_from,
        select: None,
        runner: run.runner,
        python: run.python,
        unittest_pattern: file.unittest_pattern.clone(),
        unittest_top_level: file
            .unittest_top_level
            .clone()
            .map(|p| loaded.resolve_path(p)),
        unittest_cwd: file.unittest_cwd.clone().map(|p| loaded.resolve_path(p)),
        isolation: run.isolation,
        equiv_detect,
        cache_scope: ch.cache_scope,
        fail_under,
        exclude,
        ignore_patterns,
        verify_baseline: run.verify_baseline,
        private_home: run.private_home,
        keep_output: run.keep_output,
        baseline_timeout_secs: run.baseline_timeout_secs,
        max_time_secs: run.max_time_secs,
        timeout_factor: run.timeout_factor,
        baseline_secs: run.baseline_secs,
        max_memory: run.max_memory,
        record_kill_sets: cli_record_kill_sets.map(absolutize),
        only_dominators,
        inferred_audit_rate: audit_inferred.unwrap_or(crate::config::DEFAULT_CACHE_AUDIT_RATE),
    })
}

/// CLI inputs to [`resolve_coverage`].
struct CoverageFlags {
    coverage: Option<PathBuf>,
    no_coverage: bool,
    select_tests: Option<PathBuf>,
    /// `--python`, for the incremental refresh.
    python: Option<PathBuf>,
}

/// Coverage this run selects tests with, and how it got there.
struct ResolvedCoverage {
    path: Option<PathBuf>,
    contexts: Option<Arc<CoverageContexts>>,
    /// Full contexts behind a `--select-tests` narrowing.
    unselected: Option<Arc<CoverageContexts>>,
    note: Option<String>,
    /// An explicit DB kept despite being stale: its line numbers may no longer
    /// match the source, so the `coverage` cache mode can't trust them.
    stale_kept: bool,
}

/// Resolve the coverage file (explicit vs auto-discovered), apply the
/// freshness guard, load it, and narrow it to `--select-tests`.
fn resolve_coverage(
    cli: CoverageFlags,
    loaded: &LoadedConfig,
    source_root: &Path,
    tests: Option<&Path>,
) -> Result<ResolvedCoverage> {
    let file = &loaded.file;
    let project_root =
        crate::runner::find_project_root(source_root).unwrap_or_else(|| source_root.to_path_buf());
    // Resolve the coverage file and remember whether it was *explicitly* wired
    // (CLI/config) or *auto-discovered*. The provenance decides how we react to
    // a stale file below: an explicit path is the user's choice (warn, obey),
    // an auto-discovered one is opportunistic (decline rather than silently
    // narrow test sets with outdated data).
    let from_config = cli.coverage.is_none() && file.coverage.is_some();
    let explicit_coverage = cli
        .coverage
        .or_else(|| file.coverage.clone().map(|p| loaded.resolve_path(p)));
    let (path, auto) = if cli.no_coverage {
        (None, false)
    } else if let Some(p) = explicit_coverage {
        // `fermut init` writes `coverage = ".coverage"`: the DB auto-discovery
        // would find anyway. Manage it the same way (refresh when stale), or
        // every init'd project silently keeps coverage from before its newest
        // tests. A CLI `--coverage`, or any other path, stays the user's choice.
        let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
        let default_db = from_config
            && discover_coverage_db(&project_root).is_some_and(|d| canon(&d) == canon(&p));
        (Some(p), default_db)
    } else {
        // Nothing wired explicitly: fall back to coverage.py's canonical
        // `.coverage` SQLite DB at the project root if one is present. fermut
        // reads it directly, so a plain `pytest --cov-context=test` is enough —
        // no config edit and no `coverage json` export needed.
        match discover_coverage_db(&project_root) {
            Some(p) => (Some(p), true),
            None => (None, false),
        }
    };

    let mut cov = ResolvedCoverage {
        path,
        contexts: None,
        unselected: None,
        note: None,
        stale_kept: false,
    };
    check_coverage_freshness(
        &mut cov,
        auto,
        source_root,
        tests,
        &project_root,
        cli.python,
    );

    cov.contexts = match &cov.path {
        Some(p) => Some(CoverageContexts::from_path(p, source_root, &project_root)?),
        None => None,
    };
    // `--select-tests` narrows `coverage` to the allowlist; the full contexts
    // stay behind for the coverage filter (see `filter::coverage::select`).
    if let Some(list) = &cli.select_tests {
        match cov.contexts.take() {
            Some(full) => {
                cov.contexts = Some(narrow_to_selection(list, &full)?);
                cov.unselected = Some(full);
            }
            None => warn!(
                "--select-tests needs coverage data to map tests to lines; ignoring it, \
                 mutants run against the full suite"
            ),
        }
    }
    Ok(cov)
}

/// Freshness guard: a `.coverage` older than the source/tests it claims to
/// describe narrows each mutant's test set from stale data — mutants on
/// newly-added or edited lines get wrongly skipped (false survivors / vacuous
/// 100%). Detect it by content (fingerprint sidecar) or mtime, and act on
/// provenance: refresh or drop an `auto` DB, warn and keep an explicit one.
fn check_coverage_freshness(
    cov: &mut ResolvedCoverage,
    auto: bool,
    source_root: &Path,
    tests: Option<&Path>,
    project_root: &Path,
    python: Option<PathBuf>,
) {
    let Some(p) = cov.path.clone() else { return };
    // `fermut coverage` keys its sidecar on the same project root `run`
    // uses, so the content check and the refresh below agree.
    let cov_path = p.parent().unwrap_or(project_root).to_path_buf();
    let cov_base = project_root.to_path_buf();
    let tests_dir = tests.map_or_else(
        || crate::config::default_tests_dir(source_root),
        Path::to_path_buf,
    );
    // Check and refresh the tree the DB measures, not this run's PATH: a
    // run on one file would otherwise see every other file as deleted and
    // refresh with `--cov=<file>`, purging the other files' coverage.
    // Older sidecars don't record it; a file PATH falls back to its dir.
    // A recorded tree that doesn't contain this run's PATH says nothing
    // about it: check the PATH instead, which reads as stale, and the
    // refresh then rebuilds fully over the new tree.
    let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
    let cov_source = crate::cli::subcmd::coverage::recorded_source(&p, &cov_base)
        .filter(|r| canon(source_root).starts_with(canon(r)))
        .unwrap_or_else(|| match source_root.parent() {
            Some(dir) if source_root.is_file() => dir.to_path_buf(),
            _ => source_root.to_path_buf(),
        });
    let by_content =
        || crate::cli::subcmd::coverage::content_staleness(&p, &cov_source, &tests_dir, &cov_base);
    let mut content = by_content();
    // An auto-discovered DB that `fermut coverage` manages refreshes
    // incrementally in seconds; dropping it instead runs every mutant
    // against the whole suite and scores uncovered lines as survivors.
    if let (true, Some(Some(changed))) = (auto, &content) {
        info!(
            "coverage {} is stale ({} changed); refreshing it incrementally",
            p.display(),
            changed.display()
        );
        let refreshed =
            crate::cli::subcmd::coverage::coverage(crate::cli::subcmd::coverage::CoverageArgs {
                path: cov_path,
                source: Some(cov_source.clone()),
                tests: Some(tests_dir.clone()),
                full: false,
                output: Some(p.clone()),
                python,
                pytest_args: Vec::new(),
                runner: None,
                subprocess: false,
            });
        match refreshed {
            Ok(_) => content = by_content(),
            Err(e) => warn!("refreshing coverage {} failed: {e:#}", p.display()),
        }
    }
    let newer =
        content.unwrap_or_else(|| newer_source_than_coverage(&p, source_root, tests, project_root));
    let Some(newer) = newer else { return };
    if auto {
        warn!(
            "ignoring auto-discovered coverage {} — it is older than e.g. {} \
             (and possibly other sources/tests). Using stale coverage would \
             wrongly skip mutants on changed lines, so this run proceeds \
             without coverage selection. Refresh it with \
             `COVERAGE_CORE=ctrace pytest --cov={src} --cov-context=test` (or `fermut coverage`).",
            p.display(),
            newer.display(),
            src = source_root.display(),
        );
        cov.note = Some(format!(
            "this run ignored stale coverage {} ({} changed), so every mutant ran \
             the whole suite and uncovered lines scored as survivors; run \
             `fermut coverage` and re-run",
            p.display(),
            newer.display(),
        ));
        cov.path = None;
    } else {
        // Test edits leave source line numbers alone, and the
        // `coverage` cache mode leaves tests to the test fingerprint.
        cov.stale_kept = !canon(&newer).starts_with(canon(&tests_dir));
        // Also on stderr after the summary, which `-q` doesn't hide.
        cov.note = Some(format!(
            "coverage {} is older than {}, so survivors on changed lines may be \
             false; run `fermut coverage` and re-run",
            p.display(),
            newer.display(),
        ));
        warn!(
            "coverage {} looks stale — it is older than e.g. {} (and possibly \
             other sources/tests). Survivors on changed lines may be false, and \
             the cache keys on whole files this run; regenerate before trusting results: \
             `COVERAGE_CORE=ctrace pytest --cov={src} --cov-context=test` (or `fermut coverage`).",
            p.display(),
            newer.display(),
            src = source_root.display(),
        );
    }
}

/// Narrow `full` to the `--select-tests` allowlist in `list`. An empty
/// narrowing is an error, not a vacuous green run.
fn narrow_to_selection(list: &Path, full: &CoverageContexts) -> Result<Arc<CoverageContexts>> {
    let selected = crate::filter::coverage::read_selection(list, full.node_root())?;
    info!(
        tests = selected.len(),
        "narrowing test selection to --select-tests"
    );
    let narrowed = full.select(&selected);
    // An empty narrowing skips every mutant as `selection` and the
    // run scores N/A — a green gate that tested nothing. Refuse it.
    if narrowed.test_ids().next().is_none() {
        anyhow::bail!(
            "--select-tests {}: per the coverage data (node root {}), none of \
             its {} test(s) execute the code under mutation, so no mutant \
             would be tested. Select tests that exercise it, or refresh \
             coverage (`fermut coverage`). If they do exercise it and \
             coverage is fresh, fermut mis-mapped the node ids: please \
             report it at {}",
            list.display(),
            full.node_root().display(),
            selected.len(),
            crate::ISSUES_URL,
        );
    }
    Ok(narrowed)
}

/// CLI inputs to [`resolve_cache_history`].
struct CacheFlags {
    no_cache: bool,
    cache_path: Option<PathBuf>,
    cache_audit_rate: Option<f64>,
    no_cache_audit: bool,
    no_history: bool,
    history_path: Option<PathBuf>,
    cache_scope: Option<CacheScope>,
}

/// Cache, history, and the other `.fermut/` sidecar settings.
struct CacheHistory {
    cache: bool,
    cache_path: PathBuf,
    cache_audit_rate: f64,
    cache_scope: CacheScope,
    history: bool,
    history_path: PathBuf,
    kill_order_path: PathBuf,
    dominators_path: PathBuf,
    ledger_path: PathBuf,
}

/// Resolve the cache (path, audit rate, scope), history, and sidecar paths.
/// Defaults land under `artifact_root/.fermut/`. `narrowed` (`--select-tests`)
/// turns history off; `stale_kept` coverage downgrades the `coverage` scope.
fn resolve_cache_history(
    cli: CacheFlags,
    loaded: &LoadedConfig,
    artifact_root: &Path,
    narrowed: bool,
    stale_kept: bool,
) -> Result<CacheHistory> {
    let file = &loaded.file;
    let cache = if cli.no_cache {
        false
    } else {
        file.cache.unwrap_or(true)
    };
    let cache_path = cli
        .cache_path
        .or_else(|| file.cache_path.clone().map(|p| loaded.resolve_path(p)))
        .unwrap_or_else(|| crate::cache::default_cache_path(artifact_root));

    let cache_audit_rate = if cli.no_cache_audit {
        0.0
    } else {
        match cli.cache_audit_rate {
            Some(r) => r,
            None => file
                .cache_audit_rate
                .map(check_audit_rate)
                .transpose()
                .map_err(|e| anyhow::anyhow!("cache_audit_rate: {e}"))?
                .unwrap_or(crate::config::DEFAULT_CACHE_AUDIT_RATE),
        }
    };
    let cache_scope = match cli.cache_scope.or(file.cache_scope).unwrap_or_default() {
        CacheScope::Coverage if stale_kept => CacheScope::File,
        scope => scope,
    };

    let history = if cli.no_history {
        false
    } else if narrowed {
        // A score against a test subset isn't comparable with full runs;
        // recording it would corrupt the trend baseline.
        info!("not recording history: --select-tests narrows the test set");
        false
    } else {
        file.history.unwrap_or(true)
    };
    let history_path = cli
        .history_path
        .or_else(|| file.history_path.clone().map(|p| loaded.resolve_path(p)))
        .unwrap_or_else(|| crate::history::default_history_path(artifact_root));

    let kill_order_path = file
        .kill_order_path
        .clone()
        .map(|p| loaded.resolve_path(p))
        .unwrap_or_else(|| crate::kill_order::default_kill_order_path(artifact_root));

    Ok(CacheHistory {
        cache,
        cache_path,
        cache_audit_rate,
        cache_scope,
        history,
        history_path,
        kill_order_path,
        dominators_path: crate::subsume::default_dominators_path(artifact_root),
        ledger_path: crate::ledger::default_ledger_path(artifact_root),
    })
}

/// CLI inputs to [`resolve_runner`].
struct RunnerFlags {
    timeout: Option<u64>,
    runner: Option<RunnerKind>,
    schemata: bool,
    no_schemata: bool,
    python: Option<PathBuf>,
    isolation: Option<IsolationMode>,
    no_verify_baseline: bool,
    no_private_home: bool,
    keep_output: bool,
    baseline_timeout: Option<u64>,
    max_time: Option<u64>,
    baseline_secs: Option<f64>,
    timeout_factor: Option<f64>,
    no_timeout_factor: bool,
    max_memory: Option<u64>,
    no_max_memory: bool,
}

/// How mutants are executed: runner, schemata, interpreter, isolation,
/// timeouts, and memory cap.
struct RunnerSettings {
    timeout_secs: u64,
    timeout_explicit: bool,
    runner: RunnerKind,
    schemata: bool,
    python: Option<PathBuf>,
    isolation: IsolationMode,
    verify_baseline: bool,
    private_home: bool,
    keep_output: bool,
    baseline_timeout_secs: u64,
    max_time_secs: Option<u64>,
    timeout_factor: Option<f64>,
    baseline_secs: Option<f64>,
    max_memory: MemoryCap,
}

/// Resolve runner, schemata, interpreter, isolation, timeouts, and memory cap.
fn resolve_runner(
    cli: RunnerFlags,
    loaded: &LoadedConfig,
    source_root: &Path,
) -> Result<RunnerSettings> {
    let file = &loaded.file;
    let timeout_explicit = cli.timeout.or(file.timeout);
    let timeout_secs = timeout_explicit.unwrap_or(DEFAULT_TIMEOUT_SECS);

    let runner = cli.runner.or(file.runner).unwrap_or_default();
    let schemata = resolve_schemata(cli.no_schemata, cli.schemata, file.schemata, runner)?;
    // Resolve the pytest interpreter: explicit `--python` / config `python`
    // (relative values anchored at the config base dir) is authoritative;
    // otherwise auto-discover a venv near the source root. `None` keeps the
    // historical bare-`pytest`-on-PATH behavior.
    let python = {
        let explicit = cli
            .python
            .or_else(|| file.python.clone().map(|p| loaded.resolve_path(p)));
        crate::runner::resolve_python(source_root, explicit.as_deref())
    };
    let isolation = cli
        .isolation
        .or_else(|| {
            std::env::var("FERMUT_ISOLATION")
                .ok()
                .and_then(parse_isolation_env)
        })
        .or(file.isolation)
        .unwrap_or_default();
    // CLI flag presence forces off; otherwise config wins, defaulting on.
    let verify_baseline = if cli.no_verify_baseline {
        false
    } else {
        file.verify_baseline.unwrap_or(true)
    };
    let private_home = !cli.no_private_home && file.private_home.unwrap_or(true);
    let keep_output = cli.keep_output || file.keep_output.unwrap_or(false);
    let baseline_timeout_secs = cli
        .baseline_timeout
        .or(file.baseline_timeout)
        .unwrap_or(DEFAULT_BASELINE_TIMEOUT_SECS);
    let max_time_secs = cli.max_time.or(file.max_time);
    if let Some(s) = cli.baseline_secs {
        anyhow::ensure!(
            s.is_finite() && s >= 0.0,
            "--baseline-secs must be a non-negative number of seconds (got {s})"
        );
    }
    // On by default; `0` turns it off (flat `--timeout`).
    let explicit_factor = if cli.no_timeout_factor {
        Some(0.0)
    } else {
        cli.timeout_factor.or(file.timeout_factor)
    };
    let timeout_factor = match explicit_factor {
        Some(0.0) => None,
        Some(f) => Some(f),
        None => Some(crate::config::DEFAULT_TIMEOUT_FACTOR),
    };
    if let Some(f) = timeout_factor {
        anyhow::ensure!(
            f.is_finite() && f >= 2.0,
            "timeout factor must be at least 2, or 0 to turn it off (got {f}): a mutant \
             can rerun the whole suite (unittest, or pytest without coverage) beside other \
             workers, so a tighter budget times out real survivors and scores them detected"
        );
    }

    let max_memory = resolve_max_memory(
        cli.no_max_memory,
        cli.max_memory,
        file.max_memory.as_deref(),
    )?;

    Ok(RunnerSettings {
        timeout_secs,
        timeout_explicit: timeout_explicit.is_some(),
        runner,
        schemata,
        python,
        isolation,
        verify_baseline,
        private_home,
        keep_output,
        baseline_timeout_secs,
        max_time_secs,
        timeout_factor,
        baseline_secs: cli.baseline_secs,
        max_memory,
    })
}

/// `--no-max-memory` > `--max-memory` > `max_memory` > auto; a size of 0 is off.
/// An explicit cap on a platform that can't enforce it warns.
fn resolve_max_memory(cli_no: bool, cli: Option<u64>, file: Option<&str>) -> Result<MemoryCap> {
    let explicit = match (cli_no, cli, file) {
        (true, ..) => Some(0),
        (_, Some(b), _) => Some(b),
        (_, _, Some(s)) => Some(
            crate::runner::memory::parse_size(s)
                .map_err(|e| anyhow::anyhow!("max_memory in config: {e}"))?,
        ),
        _ => None,
    };
    Ok(match explicit {
        None => MemoryCap::Auto,
        Some(0) => MemoryCap::Off,
        Some(b) => {
            if !crate::runner::memory::ENFORCED {
                warn!("--max-memory isn't enforced on this platform; mutants run uncapped");
            }
            MemoryCap::Bytes(b)
        }
    })
}

/// Schemata is on by default wherever it can run (unittest: opt-in only, as a
/// fork saves it too little to be worth the risk). `--no-schemata` /
/// `schemata = false` turn it off; `--schemata` / `schemata = true` demand it,
/// so an unsupported runner or platform is an error rather than a silent
/// normal run.
fn resolve_schemata(
    cli_no: bool,
    cli_yes: bool,
    file: Option<bool>,
    runner: RunnerKind,
) -> Result<bool> {
    let requested = if cli_no {
        Some(false)
    } else if cli_yes {
        Some(true)
    } else {
        file
    };
    match requested {
        Some(false) => Ok(false),
        Some(true) => check_schemata(runner).map(|()| true),
        None => Ok(matches!(runner, RunnerKind::Pytest | RunnerKind::Rstest)
            && check_schemata(runner).is_ok()),
    }
}

/// Schemata forks a warm test process (pytest, rstest's vendored pytest, or
/// unittest), and `fork` only exists on Unix.
fn check_schemata(_runner: RunnerKind) -> Result<()> {
    if !cfg!(unix) {
        anyhow::bail!("`--schemata` needs fork(), which this platform doesn't have");
    }
    Ok(())
}

/// Clap value parser for `--cache-audit-rate`: a fraction in `[0, 1]`.
pub(crate) fn parse_audit_rate(s: &str) -> Result<f64, String> {
    let r: f64 = s.parse().map_err(|_| format!("`{s}` is not a number"))?;
    check_audit_rate(r)
}

/// A killer-hit audit rate must be a finite fraction in `[0, 1]`.
fn check_audit_rate(r: f64) -> Result<f64, String> {
    if (0.0..=1.0).contains(&r) {
        Ok(r)
    } else {
        Err(format!("audit rate must be between 0 and 1, got {r}"))
    }
}

/// Make `p` absolute. Prefer `canonicalize` so symlinks resolve to a real
/// directory; fall back to `cwd.join(p)` for paths that don't exist yet.
/// `exclude` globs are written relative to the project root (`src/gen/**`)
/// or to the configured `source_root` (`gen/**`); both are in use. The walk
/// matches paths relative to `root` only, so add each glob rebased from every
/// anchor onto `root`, keeping it as written too. Whichever root a run walks
/// — `source_root`, or an explicit path — both forms then match.
fn rebase_excludes(globs: Vec<String>, root: &Path, anchors: &[&Path]) -> Vec<String> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let root = canon(root);
    let mut out = Vec::new();
    for g in globs {
        for a in anchors.iter().map(|a| canon(a)) {
            if let Ok(below) = a.strip_prefix(&root) {
                // Anchor at or under the walk root: prefix the glob with it.
                if !below.as_os_str().is_empty() {
                    out.push(format!("{}/{g}", slash(below)));
                }
            } else if let Ok(above) = root.strip_prefix(&a) {
                // Walk root under the anchor: drop the leading segment, if
                // the glob names it; otherwise it can't match inside `root`.
                if let Some(rest) = g.strip_prefix(&format!("{}/", slash(above))) {
                    out.push(rest.to_string());
                }
            }
        }
        out.push(g);
    }
    out.sort();
    out.dedup();
    out
}

fn absolutize(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        return p;
    }
    if let Ok(c) = std::fs::canonicalize(&p) {
        return c;
    }
    std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
}

/// Auto-discover coverage.py's canonical `.coverage` SQLite DB at the project
/// root when no coverage path was wired. Returns it only when the file exists
/// *and* sniffs as a real SQLite DB — guarding against a stray/empty `.coverage`
/// that isn't a coverage database. Verifying it actually carries per-test
/// contexts is left to `from_path`, which errors with the regeneration recipe.
pub(crate) fn discover_coverage_db(project_root: &Path) -> Option<PathBuf> {
    let candidate = project_root.join(".coverage");
    if !candidate.is_file() {
        return None;
    }
    match filter::coverage::db::is_sqlite(&candidate) {
        Ok(true) => {
            info!(
                "auto-discovered coverage DB at {} (no `coverage` key set)",
                candidate.display()
            );
            Some(candidate)
        }
        _ => None,
    }
}

/// One file that makes coverage `coverage` stale, or `None` when it is fresh.
/// By content when `fermut coverage` left a fingerprint sidecar (a checkout
/// restoring identical bytes isn't a change), else by mtime.
pub(crate) fn stale_coverage_witness(
    coverage: &Path,
    source_root: &Path,
    tests: Option<&Path>,
    project_root: &Path,
    base_dir: &Path,
) -> Option<PathBuf> {
    let tests_dir = tests.map_or_else(
        || crate::config::default_tests_dir(source_root),
        Path::to_path_buf,
    );
    crate::cli::subcmd::coverage::content_staleness(coverage, source_root, &tests_dir, base_dir)
        .unwrap_or_else(|| newer_source_than_coverage(coverage, source_root, tests, project_root))
}

/// Freshness check for a coverage file: return the first `.py` whose mtime is
/// newer than the coverage file's, i.e. code that changed after the coverage
/// was recorded and would therefore be described by stale test-context data.
/// `None` means the coverage is at least as new as every source/test file
/// (fresh), or that mtimes couldn't be read (be permissive — never block a run
/// on a stat failure).
///
/// Which trees are scanned depends on whether a `tests` dir is known:
///  - `tests` given → `source_root` plus `tests` (a nested tests dir is folded
///    into the `source_root` walk to avoid double-stating).
///  - `tests` unknown → the whole `project_root`, so a newly-added test
///    *anywhere* (the primary staleness case) is still caught rather than
///    silently missed. Vendored/cache dirs are pruned so this stays a cheap
///    stat walk instead of a venv/site-packages crawl.
///
/// The returned path is just *an* offending file for the warning message, not
/// necessarily the newest — the walk short-circuits on the first one found.
pub(crate) fn newer_source_than_coverage(
    coverage: &Path,
    source_root: &Path,
    tests: Option<&Path>,
    project_root: &Path,
) -> Option<PathBuf> {
    let cov_mtime = std::fs::metadata(coverage).ok()?.modified().ok()?;
    let mut roots: Vec<&Path> = Vec::new();
    match tests {
        Some(t) => {
            roots.push(source_root);
            // Skip a tests dir nested under source_root — walking source_root
            // already covers it, and double-walking is wasted stats.
            if !t.starts_with(source_root) {
                roots.push(t);
            }
        }
        // No configured tests dir: scan the whole project so a new test file
        // located outside source_root still trips the guard.
        None => roots.push(project_root),
    }
    for root in roots {
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| !is_pruned_dir(e))
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "py") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(mtime) = meta.modified() else { continue };
            if mtime > cov_mtime {
                return Some(path.to_path_buf());
            }
        }
    }
    None
}

/// Directories never worth scanning for freshness: version control, virtual
/// envs, vendored deps, and tool caches. Pruning them keeps the project-root
/// walk cheap and stops a stale dependency `.py` from spuriously tripping the
/// guard. Only prunes directories — files always pass through.
fn is_pruned_dir(entry: &walkdir::DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    entry.file_name().to_str().is_some_and(|n| {
        crate::util::is_pruned_dir_name(n) || matches!(n, "venv" | "node_modules" | "site-packages")
    })
}

fn parse_isolation_env(s: String) -> Option<IsolationMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(IsolationMode::Auto),
        "copy" => Some(IsolationMode::Copy),
        "hardlink" => Some(IsolationMode::Hardlink),
        "reflink" => Some(IsolationMode::Reflink),
        _ => None,
    }
}

/// Resolve `[[overrides]]`: validate globs and fill each entry's unset keys
/// (and keys a CLI flag set, `cli_sets` = operators/ops/skip_ops) from the
/// global values, so the first match decides alone.
fn resolve_overrides(
    entries: &[crate::config::file::FileOverride],
    anchors: &[&Path],
    cli_sets: (bool, bool, bool),
    global: (
        OperatorProfile,
        &Option<HashSet<Operator>>,
        &HashSet<Operator>,
    ),
) -> Result<crate::config::PathOverrides> {
    let mut out = crate::config::PathOverrides {
        roots: anchors
            .iter()
            .map(|a| a.canonicalize().unwrap_or_else(|_| a.to_path_buf()))
            .collect(),
        entries: Vec::new(),
    };
    out.roots.dedup();
    for (i, o) in entries.iter().enumerate() {
        anyhow::ensure!(
            !o.paths.is_empty(),
            "[[overrides]] entry {} has no `paths`",
            i + 1
        );
        let mut b = globset::GlobSetBuilder::new();
        for p in &o.paths {
            b.add(globset::Glob::new(p).with_context(|| format!("invalid overrides glob: {p:?}"))?);
        }
        let (cli_profile, cli_ops, cli_skip) = cli_sets;
        out.entries.push(crate::config::PathOverride {
            paths: o.paths.clone(),
            globs: b.build().context("compiling overrides globs")?,
            operator_profile: o.operators.filter(|_| !cli_profile).unwrap_or(global.0),
            ops_allow: match &o.ops {
                Some(_) if !cli_ops => merge_op_list(None, &o.ops)?,
                _ => global.1.clone(),
            },
            ops_deny: match &o.skip_ops {
                Some(_) if !cli_skip => merge_op_list(None, &o.skip_ops)?.unwrap_or_default(),
                _ => global.2.clone(),
            },
        });
    }
    Ok(out)
}

/// CLI list (when present) overrides file list. Empty CLI list = no allowlist.
///
/// Under `value_delimiter = ','`, clap turns `--ops ""` into `vec![""]`, not
/// `vec![]`. Filter blanks before the empty-check so `--ops ""` clears the
/// list (intended escape hatch) instead of erroring on an unknown operator.
fn merge_op_list(
    cli: Option<Vec<String>>,
    file: &Option<Vec<String>>,
) -> Result<Option<HashSet<Operator>>> {
    if let Some(list) = cli {
        let cleaned: Vec<String> = list.into_iter().filter(|s| !s.trim().is_empty()).collect();
        if cleaned.is_empty() {
            return Ok(None);
        }
        return Ok(Some(filter::parse_op_names(&cleaned)?));
    }
    if let Some(list) = file {
        if list.is_empty() {
            return Ok(None);
        }
        return Ok(Some(filter::parse_op_names(list)?));
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
