//! Merge CLI arguments with the loaded config file into a runtime `Config`.
//!
//! Precedence: **CLI explicit value > config-file value > built-in default**.
//! Each list (`ops`, `skip_ops`) merges independently — a CLI `--ops`
//! overrides the file's `ops` but leaves the file's `skip_ops` intact, and
//! vice versa.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::RunConfigArgs;
use crate::config::{
    CacheScope, Config, ConfigSource, IsolationMode, LoadedConfig, MemoryCap, OperatorProfile,
    RunnerKind,
};
use crate::filter;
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
    let cli_runner: Option<RunnerKind> = cli_runner.map(Into::into);
    if cli_record_kill_sets.is_some() {
        warn!("`--record-kill-sets` is experimental: its output format may change");
    }
    let cli_isolation: Option<IsolationMode> = cli_isolation.map(Into::into);
    let cli_cache_scope: Option<CacheScope> = cli_cache_scope.map(Into::into);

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
    let timeout_explicit = cli_timeout.or(file.timeout);
    let timeout_secs = timeout_explicit.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let timeout_explicit = timeout_explicit.is_some();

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

    let project_root =
        crate::runner::find_project_root(&source_root).unwrap_or_else(|| source_root.clone());
    // Resolve the coverage file and remember whether it was *explicitly* wired
    // (CLI/config) or *auto-discovered*. The provenance decides how we react to
    // a stale file below: an explicit path is the user's choice (warn, obey),
    // an auto-discovered one is opportunistic (decline rather than silently
    // narrow test sets with outdated data).
    let from_config = f.coverage.is_none() && file.coverage.is_some();
    let explicit_coverage = f
        .coverage
        .or_else(|| file.coverage.clone().map(|p| loaded.resolve_path(p)));
    let (mut coverage_path, coverage_auto) = if f.no_coverage {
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

    // Freshness guard: a `.coverage` older than the source/tests it claims to
    // describe narrows each mutant's test set from stale data — mutants on
    // newly-added or edited lines get wrongly skipped (false survivors / vacuous
    // 100%). Detect it by content (fingerprint sidecar) or mtime, and act on
    // provenance.
    let mut coverage_note = None;
    // An explicit DB kept despite being stale: its line numbers may no longer
    // match the source, so the `coverage` cache mode can't trust them.
    let mut stale_kept = false;
    if let Some(p) = coverage_path.clone() {
        // `fermut coverage` keys its sidecar on the same project root `run`
        // uses, so the content check and the refresh below agree.
        let cov_path = p.parent().unwrap_or(&project_root).to_path_buf();
        let cov_base = project_root.clone();
        let tests_dir = tests
            .clone()
            .unwrap_or_else(|| crate::config::default_tests_dir(&source_root));
        // Check and refresh the tree the DB measures, not this run's PATH: a
        // run on one file would otherwise see every other file as deleted and
        // refresh with `--cov=<file>`, purging the other files' coverage.
        // Older sidecars don't record it; a file PATH falls back to its dir.
        // A recorded tree that doesn't contain this run's PATH says nothing
        // about it: check the PATH instead, which reads as stale, and the
        // refresh then rebuilds fully over the new tree.
        let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
        let cov_source = crate::cli::subcmd::coverage::recorded_source(&p, &cov_base)
            .filter(|r| canon(&source_root).starts_with(canon(r)))
            .unwrap_or_else(|| match source_root.parent() {
                Some(dir) if source_root.is_file() => dir.to_path_buf(),
                _ => source_root.clone(),
            });
        let by_content = || {
            crate::cli::subcmd::coverage::content_staleness(&p, &cov_source, &tests_dir, &cov_base)
        };
        let mut content = by_content();
        // An auto-discovered DB that `fermut coverage` manages refreshes
        // incrementally in seconds; dropping it instead runs every mutant
        // against the whole suite and scores uncovered lines as survivors.
        if let (true, Some(Some(changed))) = (coverage_auto, &content) {
            info!(
                "coverage {} is stale ({} changed); refreshing it incrementally",
                p.display(),
                changed.display()
            );
            let refreshed = crate::cli::subcmd::coverage::coverage(
                crate::cli::subcmd::coverage::CoverageArgs {
                    path: cov_path.clone(),
                    source: Some(cov_source.clone()),
                    tests: Some(tests_dir.clone()),
                    full: false,
                    output: Some(p.clone()),
                    python: cli_python.clone(),
                    pytest_args: Vec::new(),
                    runner: None,
                    subprocess: false,
                },
            );
            match refreshed {
                Ok(_) => content = by_content(),
                Err(e) => warn!("refreshing coverage {} failed: {e:#}", p.display()),
            }
        }
        let newer = content.unwrap_or_else(|| {
            newer_source_than_coverage(&p, &source_root, tests.as_deref(), &project_root)
        });
        if let Some(newer) = newer {
            if coverage_auto {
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
                coverage_note = Some(format!(
                    "this run ignored stale coverage {} ({} changed), so every mutant ran \
                     the whole suite and uncovered lines scored as survivors; run \
                     `fermut coverage` and re-run",
                    p.display(),
                    newer.display(),
                ));
                coverage_path = None;
            } else {
                // Test edits leave source line numbers alone, and the
                // `coverage` cache mode leaves tests to the test fingerprint.
                let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
                stale_kept = !canon(&newer).starts_with(canon(&tests_dir));
                // Also on stderr after the summary, which `-q` doesn't hide.
                coverage_note = Some(format!(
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
    }

    let mut coverage = match &coverage_path {
        Some(p) => Some(crate::filter::coverage::CoverageContexts::from_path(
            p,
            &source_root,
            &project_root,
        )?),
        None => None,
    };
    // `--select-tests` narrows `coverage` to the allowlist; the full contexts
    // stay behind for the coverage filter (see `filter::coverage::select`).
    let mut coverage_unselected = None;
    if let Some(list) = &f.select_tests {
        match coverage.take() {
            Some(full) => {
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
                coverage = Some(narrowed);
                coverage_unselected = Some(full);
            }
            None => warn!(
                "--select-tests needs coverage data to map tests to lines; ignoring it, \
                 mutants run against the full suite"
            ),
        }
    }

    let hypothesis_seed = cli_hypothesis_seed.or(file.hypothesis_seed);
    let pytest_args = if !cli_pytest_args.is_empty() {
        cli_pytest_args
    } else {
        file.pytest_args.clone().unwrap_or_default()
    };

    let cache = if cli_no_cache {
        false
    } else {
        file.cache.unwrap_or(true)
    };
    let cache_path = cli_cache_path
        .or_else(|| file.cache_path.clone().map(|p| loaded.resolve_path(p)))
        .unwrap_or_else(|| crate::cache::default_cache_path(&artifact_root));

    let cache_audit_rate = if cli_no_cache_audit {
        0.0
    } else {
        match cli_cache_audit_rate {
            Some(r) => r,
            None => file
                .cache_audit_rate
                .map(check_audit_rate)
                .transpose()
                .map_err(|e| anyhow::anyhow!("cache_audit_rate: {e}"))?
                .unwrap_or(crate::config::DEFAULT_CACHE_AUDIT_RATE),
        }
    };

    let history = if cli_no_history {
        false
    } else if coverage_unselected.is_some() {
        // A score against a test subset isn't comparable with full runs;
        // recording it would corrupt the trend baseline.
        info!("not recording history: --select-tests narrows the test set");
        false
    } else {
        file.history.unwrap_or(true)
    };
    let history_path = cli_history_path
        .or_else(|| file.history_path.clone().map(|p| loaded.resolve_path(p)))
        .unwrap_or_else(|| crate::history::default_history_path(&artifact_root));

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
    let kill_order_path = file
        .kill_order_path
        .clone()
        .map(|p| loaded.resolve_path(p))
        .unwrap_or_else(|| crate::kill_order::default_kill_order_path(&artifact_root));
    let dominators_path = crate::subsume::default_dominators_path(&artifact_root);
    let ledger_path = crate::ledger::default_ledger_path(&artifact_root);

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
    let runner = cli_runner.or(file.runner).unwrap_or_default();
    let schemata = resolve_schemata(cli_no_schemata, cli_schemata, file.schemata, runner)?;
    // Resolve the pytest interpreter: explicit `--python` / config `python`
    // (relative values anchored at the config base dir) is authoritative;
    // otherwise auto-discover a venv near the source root. `None` keeps the
    // historical bare-`pytest`-on-PATH behavior.
    let python = {
        let explicit = cli_python.or_else(|| file.python.clone().map(|p| loaded.resolve_path(p)));
        crate::runner::resolve_python(&source_root, explicit.as_deref())
    };
    let isolation = cli_isolation
        .or_else(|| {
            std::env::var("FERMUT_ISOLATION")
                .ok()
                .and_then(parse_isolation_env)
        })
        .or(file.isolation)
        .unwrap_or_default();
    let equiv_detect = if cli_no_equiv_detect {
        false
    } else {
        file.equiv_detect.unwrap_or(true)
    };
    let cache_scope = match cli_cache_scope.or(file.cache_scope).unwrap_or_default() {
        CacheScope::Coverage if stale_kept => CacheScope::File,
        scope => scope,
    };
    // CLI flag presence forces off; otherwise config wins, defaulting on.
    let verify_baseline = if cli_no_verify_baseline {
        false
    } else {
        file.verify_baseline.unwrap_or(true)
    };
    let private_home = !cli_no_private_home && file.private_home.unwrap_or(true);
    let keep_output = cli_keep_output || file.keep_output.unwrap_or(false);
    let baseline_timeout_secs = cli_baseline_timeout
        .or(file.baseline_timeout)
        .unwrap_or(DEFAULT_BASELINE_TIMEOUT_SECS);
    let max_time_secs = cli_max_time.or(file.max_time);
    if let Some(s) = cli_baseline_secs {
        anyhow::ensure!(
            s.is_finite() && s >= 0.0,
            "--baseline-secs must be a non-negative number of seconds (got {s})"
        );
    }
    // On by default; `0` turns it off (flat `--timeout`).
    let explicit_factor = if cli_no_timeout_factor {
        Some(0.0)
    } else {
        cli_timeout_factor.or(file.timeout_factor)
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
        cli_no_max_memory,
        cli_max_memory,
        file.max_memory.as_deref(),
    )?;

    Ok(Config {
        source_root,
        tests,
        jobs,
        timeout_secs,
        timeout_explicit,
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
        coverage_path,
        coverage,
        coverage_unselected,
        coverage_note,
        hypothesis_seed,
        pytest_args,
        cache,
        cache_path,
        cache_audit_rate,
        smart_order,
        pytest_plugin,
        schemata,
        kill_order_path,
        dominators_path,
        ledger_path,
        history,
        history_path,
        sample_ratio,
        sample_seed,
        shard,
        mutants_from: cli_mutants_from,
        select: None,
        runner,
        python,
        unittest_pattern: file.unittest_pattern.clone(),
        unittest_top_level: file
            .unittest_top_level
            .clone()
            .map(|p| loaded.resolve_path(p)),
        unittest_cwd: file.unittest_cwd.clone().map(|p| loaded.resolve_path(p)),
        isolation,
        equiv_detect,
        cache_scope,
        fail_under,
        exclude,
        ignore_patterns,
        verify_baseline,
        private_home,
        keep_output,
        baseline_timeout_secs,
        max_time_secs,
        timeout_factor,
        baseline_secs: cli_baseline_secs,
        max_memory,
        record_kill_sets: cli_record_kill_sets.map(absolutize),
        only_dominators,
        inferred_audit_rate: audit_inferred.unwrap_or(crate::config::DEFAULT_CACHE_AUDIT_RATE),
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
    match filter::coverage::is_sqlite(&candidate) {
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
mod tests {
    use super::*;
    use crate::cli::FilterArgs;

    fn empty_filter() -> FilterArgs {
        FilterArgs {
            ops: None,
            skip_ops: None,
            diff_only: None,
            since: None,
            no_diff_only: false,
            coverage: None,
            no_coverage: false,
            select_tests: None,
            experimental: false,
            mutate_migrations: false,
            parity: false,
            operators: None,
            exclude: Vec::new(),
        }
    }

    #[test]
    fn discover_coverage_db_finds_sqlite_at_root() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        // Minimal real SQLite DB (rusqlite writes the magic header on create).
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("CREATE TABLE coverage_schema (version integer)", [])
            .unwrap();
        drop(conn);
        assert_eq!(discover_coverage_db(tmp.path()), Some(db));
    }

    #[test]
    fn discover_coverage_db_ignores_non_sqlite_file() {
        // A stray `.coverage` that isn't a SQLite DB must not be picked up.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".coverage"), "not a database").unwrap();
        assert_eq!(discover_coverage_db(tmp.path()), None);
    }

    #[test]
    fn discover_coverage_db_none_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(discover_coverage_db(tmp.path()), None);
    }

    /// Stamp `path`'s mtime to `epoch_secs` so freshness tests are deterministic
    /// regardless of filesystem timestamp resolution.
    fn set_mtime(path: &Path, epoch_secs: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(epoch_secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn freshness_none_when_coverage_newer_than_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let py = src.join("a.py");
        std::fs::write(&py, "x = 1\n").unwrap();
        let cov = tmp.path().join(".coverage");
        std::fs::write(&cov, "db").unwrap();
        set_mtime(&py, 1000);
        set_mtime(&cov, 2000); // coverage recorded after the source → fresh
        assert_eq!(newer_source_than_coverage(&cov, &src, None, &src), None);
    }

    #[test]
    fn freshness_flags_source_edited_after_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let py = src.join("a.py");
        std::fs::write(&py, "x = 1\n").unwrap();
        let cov = tmp.path().join(".coverage");
        std::fs::write(&cov, "db").unwrap();
        set_mtime(&cov, 1000);
        set_mtime(&py, 2000); // source edited after coverage → stale
        assert_eq!(newer_source_than_coverage(&cov, &src, None, &src), Some(py));
    }

    #[test]
    fn freshness_flags_new_test_after_coverage() {
        // A test added after coverage was recorded isn't reflected in the
        // contexts → its would-be kills become false survivors. Detected via
        // the separate tests dir.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tests = tmp.path().join("tests");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&tests).unwrap();
        let s = src.join("a.py");
        std::fs::write(&s, "x = 1\n").unwrap();
        let cov = tmp.path().join(".coverage");
        std::fs::write(&cov, "db").unwrap();
        set_mtime(&s, 500);
        set_mtime(&cov, 1000);
        let t = tests.join("test_a.py");
        std::fs::write(&t, "def test(): pass\n").unwrap();
        set_mtime(&t, 2000); // new test after coverage → stale
        assert_eq!(
            newer_source_than_coverage(&cov, &src, Some(&tests), &src),
            Some(t)
        );
    }

    #[test]
    fn freshness_flags_new_test_via_project_root_when_tests_unset() {
        // No configured tests dir: a test added anywhere under the project after
        // coverage was recorded must still be caught by walking project_root.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tests = tmp.path().join("tests");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&tests).unwrap();
        let s = src.join("a.py");
        std::fs::write(&s, "x = 1\n").unwrap();
        let cov = tmp.path().join(".coverage");
        std::fs::write(&cov, "db").unwrap();
        set_mtime(&s, 500);
        set_mtime(&cov, 1000);
        let t = tests.join("test_a.py");
        std::fs::write(&t, "def test(): pass\n").unwrap();
        set_mtime(&t, 2000); // new test after coverage, tests dir unknown → stale
        assert_eq!(
            newer_source_than_coverage(&cov, &src, None, tmp.path()),
            Some(t)
        );
    }

    #[test]
    fn freshness_prunes_vendored_dirs() {
        // A newer `.py` inside a pruned dir (e.g. .venv/site-packages) must not
        // trip the guard — those are dependencies, not the code under test.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let venv = tmp.path().join(".venv");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&venv).unwrap();
        let s = src.join("a.py");
        std::fs::write(&s, "x = 1\n").unwrap();
        let cov = tmp.path().join(".coverage");
        std::fs::write(&cov, "db").unwrap();
        set_mtime(&s, 500);
        set_mtime(&cov, 1000);
        let dep = venv.join("dep.py");
        std::fs::write(&dep, "y = 2\n").unwrap();
        set_mtime(&dep, 2000); // newer, but vendored → pruned
        assert_eq!(
            newer_source_than_coverage(&cov, &src, None, tmp.path()),
            None
        );
    }

    #[test]
    fn freshness_ignores_non_python_files() {
        // A newer README/data file must not trip the guard — only `.py` counts.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let py = src.join("a.py");
        std::fs::write(&py, "x = 1\n").unwrap();
        let cov = tmp.path().join(".coverage");
        std::fs::write(&cov, "db").unwrap();
        set_mtime(&py, 500);
        set_mtime(&cov, 1000);
        let readme = src.join("notes.md");
        std::fs::write(&readme, "hi\n").unwrap();
        set_mtime(&readme, 2000); // newer, but not .py → ignored
        assert_eq!(newer_source_than_coverage(&cov, &src, None, &src), None);
    }

    /// A `RunConfigArgs` with every flag defaulted off/none, carrying the
    /// given `filter`. Tests tweak individual fields before calling.
    fn run_args(filter: FilterArgs) -> RunConfigArgs {
        RunConfigArgs {
            tests: None,
            jobs: None,
            timeout: None,
            no_ty_filter: false,
            ruff_filter: false,
            tce: false,
            hypothesis_seed: None,
            pytest_args: Vec::new(),
            no_cache: false,
            cache_path: None,
            no_history: false,
            history_path: None,
            sample: None,
            sample_seed: None,
            shard: None,
            mutants_from: None,
            runner: None,
            python: None,
            isolation: None,
            no_equiv_detect: false,
            cache_scope: None,
            fail_under: None,
            no_verify_baseline: false,
            no_private_home: false,
            keep_output: false,
            baseline_timeout: None,
            no_smart_order: false,
            smart_order: false,
            no_pytest_plugin: false,
            schemata: false,
            no_schemata: false,
            max_time: None,
            timeout_factor: None,
            no_timeout_factor: false,
            max_memory: None,
            no_max_memory: false,
            baseline_secs: None,
            record_kill_sets: None,
            only_dominators: false,
            audit_inferred: None,
            cache_audit_rate: None,
            no_cache_audit: false,
            filter,
        }
    }

    fn call(cli_path: PathBuf, cli_fail_under: Option<f64>) -> Result<Config> {
        call_with_filter(cli_path, cli_fail_under, empty_filter())
    }

    fn call_with_filter(
        cli_path: PathBuf,
        cli_fail_under: Option<f64>,
        filter: FilterArgs,
    ) -> Result<Config> {
        let mut args = run_args(filter);
        args.fail_under = cli_fail_under;
        build_config(cli_path, args)
    }

    #[test]
    fn cache_and_history_co_locate_at_project_root() {
        // Run targets a `src/` subdir but the project root (pyproject.toml) is
        // one level up. Both cache and history must anchor at the project root
        // `.fermut/`, not under `src/` — otherwise the cache and history
        // diverge and the documented `actions/cache` key misses.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();

        let cfg = call(src.clone(), None).unwrap();
        let dot = root.join(".fermut");
        assert_eq!(cfg.cache_path, dot.join("cache.json"));
        assert_eq!(cfg.history_path, dot.join("history.jsonl"));
        assert!(
            !cfg.cache_path.starts_with(&src),
            "cache must anchor at the project root, not under src/"
        );
    }

    #[test]
    fn file_target_anchors_cache_and_history_in_parent_dir() {
        // Regression: a single-file target set source_root to the file, so
        // the default cache/history paths became `file.py/.fermut/...` and
        // mkdir failed at save time — silently disabling the cache.
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("mod.py");
        std::fs::write(&file, "x = 1\n").unwrap();
        let cfg = call(file.clone(), None).unwrap();
        let parent_dot = tmp.path().join(".fermut");
        assert_eq!(cfg.cache_path, parent_dot.join("cache.json"));
        assert_eq!(cfg.history_path, parent_dot.join("history.jsonl"));
        // Sanity: the bogus file-as-dir path is not used.
        assert!(!cfg.cache_path.starts_with(&file));
    }

    #[test]
    fn dir_target_anchors_cache_under_the_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = call(tmp.path().to_path_buf(), None).unwrap();
        assert_eq!(
            cfg.cache_path,
            tmp.path().join(".fermut").join("cache.json")
        );
    }

    #[test]
    fn fail_under_cli_overrides_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "fail_under = 50.0\n").unwrap();
        let cfg = call(tmp.path().to_path_buf(), Some(90.0)).unwrap();
        assert_eq!(cfg.fail_under, Some(90.0));
    }

    #[test]
    fn fail_under_file_used_when_cli_absent() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "fail_under = 75.0\n").unwrap();
        let cfg = call(tmp.path().to_path_buf(), None).unwrap();
        assert_eq!(cfg.fail_under, Some(75.0));
    }

    #[test]
    fn fail_under_none_when_neither_set() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = call(tmp.path().to_path_buf(), None).unwrap();
        assert_eq!(cfg.fail_under, None);
    }

    #[test]
    fn fail_under_rejects_value_above_100() {
        let tmp = tempfile::tempdir().unwrap();
        let err = call(tmp.path().to_path_buf(), Some(150.0)).unwrap_err();
        assert!(
            err.to_string().contains("between 0.0 and 100.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fail_under_rejects_negative_value() {
        let tmp = tempfile::tempdir().unwrap();
        let err = call(tmp.path().to_path_buf(), Some(-1.0)).unwrap_err();
        assert!(
            err.to_string().contains("between 0.0 and 100.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fail_under_rejects_out_of_range_from_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "fail_under = 101.0\n").unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(
            err.to_string().contains("between 0.0 and 100.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn exclude_from_file_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "exclude = [\"alembic/**\", \"tests/integration/**\"]\n",
        )
        .unwrap();
        let cfg = call(tmp.path().to_path_buf(), None).unwrap();
        assert_eq!(
            cfg.exclude,
            vec!["alembic/**".to_string(), "tests/integration/**".to_string()]
        );
    }

    #[test]
    fn exclude_cli_overrides_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "exclude = [\"a/**\"]\n").unwrap();
        let mut f = empty_filter();
        f.exclude = vec!["b/**".to_string()];
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.exclude, vec!["b/**".to_string()]);
    }

    #[test]
    fn exclude_invalid_glob_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "exclude = [\"[bad\"]\n").unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(
            err.to_string().contains("invalid exclude glob"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn no_diff_only_clears_config_diff_base() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "diff_only = \"origin/main\"\n",
        )
        .unwrap();
        let mut f = empty_filter();
        f.no_diff_only = true;
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert!(cfg.diff_base.is_none(), "diff_base = {:?}", cfg.diff_base);
        assert!(cfg.since.is_none());
    }

    #[test]
    fn select_tests_narrows_coverage_and_disables_history() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let src = root.join("m.py");
        std::fs::write(&src, "x = 1\ny = 2\n").unwrap();
        let cov = root.join("coverage.json");
        let doc = serde_json::json!({"files": {src.to_str().unwrap(): {"contexts": {
            "1": ["tests/test_a.py::t|run"],
            "2": ["tests/test_b.py::t|run"],
        }}}});
        std::fs::write(&cov, doc.to_string()).unwrap();
        let sel = root.join("sel.txt");
        std::fs::write(&sel, "tests/test_a.py::t\n").unwrap();
        let mut f = empty_filter();
        f.coverage = Some(cov);
        f.select_tests = Some(sel);
        let cfg = call_with_filter(root.clone(), None, f).unwrap();
        assert!(!cfg.history, "a narrowed run must not record history");
        let full = cfg
            .coverage_unselected
            .as_ref()
            .expect("full contexts kept");
        let narrowed = cfg.coverage.as_ref().unwrap();
        assert!(full.tests_for(&src, 2).is_some());
        assert!(narrowed.tests_for(&src, 2).is_none());
        assert!(narrowed.tests_for(&src, 1).is_some());
    }

    #[test]
    fn select_tests_covering_nothing_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let src = root.join("m.py");
        std::fs::write(&src, "x = 1\n").unwrap();
        let cov = root.join("coverage.json");
        let doc = serde_json::json!({"files": {src.to_str().unwrap(): {"contexts": {
            "1": ["tests/test_a.py::t|run"],
        }}}});
        std::fs::write(&cov, doc.to_string()).unwrap();
        let sel = root.join("sel.txt");
        std::fs::write(&sel, "tests/test_other.py::t\n").unwrap();
        let mut f = empty_filter();
        f.coverage = Some(cov);
        f.select_tests = Some(sel);
        let err = call_with_filter(root, None, f).unwrap_err().to_string();
        assert!(err.contains("no mutant would be tested"), "{err}");
        assert!(err.contains(crate::ISSUES_URL), "{err}");
    }

    #[test]
    fn cli_since_overrides_config_diff_only() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "diff_only = \"main\"\n").unwrap();
        let mut f = empty_filter();
        f.since = Some("HEAD".into());
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.since.as_deref(), Some("HEAD"));
        assert!(cfg.diff_base.is_none());
    }

    #[test]
    fn no_diff_only_clears_config_since() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "since = \"HEAD~10\"\n").unwrap();
        let mut f = empty_filter();
        f.no_diff_only = true;
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert!(cfg.since.is_none());
        assert!(cfg.diff_base.is_none());
    }

    #[test]
    fn no_coverage_clears_config_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "coverage = \"coverage.json\"\n",
        )
        .unwrap();
        let mut f = empty_filter();
        f.no_coverage = true;
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert!(cfg.coverage_path.is_none());
        assert!(cfg.coverage.is_none());
    }

    #[test]
    fn schemata_is_on_wherever_it_can_run_unless_turned_off() {
        let (py, rs, ut) = (RunnerKind::Pytest, RunnerKind::Rstest, RunnerKind::Unittest);
        let on = |no, yes, file, runner| resolve_schemata(no, yes, file, runner).ok();
        // Default: on with pytest and rstest on Unix, quietly off elsewhere.
        assert_eq!(on(false, false, None, py), Some(cfg!(unix)));
        assert_eq!(on(false, false, None, rs), Some(cfg!(unix)));
        assert_eq!(on(false, false, None, ut), Some(false));
        // unittest is opt-in: off by default, on when asked for.
        assert_eq!(on(false, true, None, rs), cfg!(unix).then_some(true));
        assert_eq!(on(false, true, None, ut), cfg!(unix).then_some(true));
        assert_eq!(on(false, false, Some(true), ut), cfg!(unix).then_some(true));
        // Off wins over config and is fine with any runner.
        assert_eq!(on(true, false, Some(true), py), Some(false));
        assert_eq!(on(false, false, Some(false), py), Some(false));
        assert_eq!(on(true, false, None, ut), Some(false));
        // Asked for explicitly: an unsupported platform is an error, not a
        // fallback.
        assert_eq!(on(false, true, Some(false), py), cfg!(unix).then_some(true));
    }

    #[test]
    fn resolve_smart_order_precedence() {
        // (cli_no, cli_yes, file) -> on. A timeout is deliberately absent from
        // the signature: ordering is verdict-neutral even under a timeout (it
        // only flips killed↔timed_out, both detected), so a timeout must never
        // enter the decision. This is the guard for finding #1 — the old code
        // auto-disabled the default under an explicit timeout.
        let cases = [
            // Default on when nothing forces it.
            ((false, false, None), true),
            // Config value honored.
            ((false, false, Some(false)), false),
            ((false, false, Some(true)), true),
            // `--no-smart-order` wins over everything.
            ((true, false, None), false),
            ((true, false, Some(true)), false),
            // `--smart-order` forces on over a config-off.
            ((false, true, Some(false)), true),
            ((false, true, None), true),
        ];
        for ((cli_no, cli_yes, file), want) in cases {
            assert_eq!(
                resolve_smart_order(cli_no, cli_yes, file),
                want,
                "resolve_smart_order({cli_no}, {cli_yes}, {file:?})"
            );
        }
    }

    #[test]
    fn resolve_overrides_takes_each_key_unless_its_cli_flag_is_set() {
        use crate::config::{file::FileOverride, OperatorProfile};
        let entry = FileOverride {
            paths: vec!["legacy/**".into()],
            operators: Some(OperatorProfile::Classic),
            ops: Some(vec!["bool-op-swap".into()]),
            skip_ops: Some(vec!["number-shift".into()]),
        };
        let allow = Some(HashSet::from([Operator::ArithOpSwap]));
        let deny = HashSet::from([Operator::CompareOpSwap]);
        let resolve = |cli| {
            resolve_overrides(
                std::slice::from_ref(&entry),
                &[],
                cli,
                (OperatorProfile::Minimal, &allow, &deny),
            )
            .unwrap()
            .entries
            .remove(0)
        };
        let own = resolve((false, false, false));
        assert_eq!(own.operator_profile, OperatorProfile::Classic);
        assert_eq!(own.ops_allow, Some(HashSet::from([Operator::BoolOpSwap])));
        assert_eq!(own.ops_deny, HashSet::from([Operator::NumberShift]));
        let cli = resolve((true, true, true));
        assert_eq!(cli.operator_profile, OperatorProfile::Minimal);
        assert_eq!(cli.ops_allow, allow);
        assert_eq!(cli.ops_deny, deny);
    }

    #[test]
    fn overrides_scope_operators_by_path_and_cli_flags_beat_them() {
        use crate::filter::Filter;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "skip_ops = [\"arith-op-swap\"]\n\
             [[overrides]]\npaths = [\"legacy/**\"]\nskip_ops = [\"number-shift\"]\n\
             [[overrides]]\npaths = [\"legacy/**\", \"gen/**\"]\nops = [\"bool-op-swap\"]\n",
        )
        .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cfg = call(tmp.path().to_path_buf(), None).unwrap();
        let admits = |file: &str, op| {
            let mut m = crate::mutator::visitor::collect(Path::new("t.py"), "x = a + 1\n")
                .unwrap()
                .remove(0);
            m.file = root.join(file);
            m.operator = op;
            crate::filter::operator::OperatorFilter::new(
                cfg.ops_allow.clone(),
                cfg.ops_deny.clone(),
            )
            .with_overrides(cfg.overrides.clone())
            .admits(&m)
            .unwrap()
        };
        // First match wins, whole: legacy/ uses only the first entry's lists.
        assert!(admits("legacy/a.py", Operator::ArithOpSwap));
        assert!(!admits("legacy/a.py", Operator::NumberShift));
        assert!(admits("gen/a.py", Operator::BoolOpSwap));
        assert!(!admits("gen/a.py", Operator::NumberShift));
        // Elsewhere the global lists apply.
        assert!(!admits("core/a.py", Operator::ArithOpSwap));
        assert!(admits("core/a.py", Operator::NumberShift));
        assert_ne!(
            crate::history::config_hash(&cfg),
            crate::history::config_hash(&Config {
                overrides: Default::default(),
                ..cfg.clone()
            }),
            "overrides scope the history hash"
        );

        // `--skip-ops` replaces the override's skip_ops too.
        let mut f = empty_filter();
        f.skip_ops = Some(vec!["number-shift".into()]);
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.overrides.entries[0].ops_deny, cfg.ops_deny);

        std::fs::write(
            tmp.path().join("fermut.toml"),
            "[[overrides]]\npaths = [\"[\"]\n",
        )
        .unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid overrides glob"),
            "{err:#}"
        );
    }

    #[test]
    fn smart_order_defaults_on() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert!(cfg.smart_order, "smart ordering is on by default");
        assert!(cfg.kill_order_path.ends_with(".fermut/kill-order.json"));
    }

    #[test]
    fn kill_order_path_from_config_resolves_against_config_dir() {
        // A relative `kill_order_path` in config resolves against the config
        // dir, not left hardcoded to `.fermut/kill-order.json`. Guards the
        // sidecar-path knob against regressing back to a fixed location.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "kill_order_path = \"artifacts/ko.json\"\n",
        )
        .unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        // `resolve_path` canonicalizes (on macOS `/var` → `/private/var`), so
        // compare the tail + absoluteness rather than the exact temp prefix.
        assert!(cfg.kill_order_path.is_absolute());
        assert!(
            cfg.kill_order_path.ends_with("artifacts/ko.json"),
            "kill_order_path {:?} should resolve under the config dir",
            cfg.kill_order_path
        );
    }

    #[test]
    fn only_dominators_refuses_a_diff_scope_from_config() {
        // clap's conflict can't see `diff_only` in the config file; the PR-gate
        // refusal must still hold.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "diff_only = \"main\"\n").unwrap();
        let mut args = run_args(empty_filter());
        args.only_dominators = true;
        let err = build_config(tmp.path().to_path_buf(), args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--only-dominators"), "{err}");
    }

    #[test]
    fn operator_profile_from_config_and_cli_override() {
        use crate::config::OperatorProfile;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert_eq!(
            cfg.operator_profile,
            OperatorProfile::Minimal,
            "minimal is the default"
        );

        std::fs::write(tmp.path().join("fermut.toml"), "operators = \"classic\"\n").unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert_eq!(cfg.operator_profile, OperatorProfile::Classic);

        let f = FilterArgs {
            operators: Some(crate::cli::OperatorProfileCli::Full),
            ..empty_filter()
        };
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.operator_profile, OperatorProfile::Full, "CLI wins");
    }

    #[test]
    fn deprecated_default_profile_name_means_classic() {
        use crate::config::OperatorProfile;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "operators = \"default\"\n").unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert_eq!(
            cfg.operator_profile,
            OperatorProfile::Classic,
            "config file"
        );

        let f = FilterArgs {
            operators: Some(crate::cli::OperatorProfileCli::Default),
            ..empty_filter()
        };
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.operator_profile, OperatorProfile::Classic, "CLI");

        std::fs::write(tmp.path().join("fermut.toml"), "operators = \"bogus\"\n").unwrap();
        assert!(call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).is_err());
    }

    #[test]
    fn timeout_factor_from_config_and_rejects_below_two() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "timeout_factor = 3.0\n").unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert_eq!(cfg.timeout_factor, Some(3.0));
        let mut args = run_args(empty_filter());
        args.timeout_factor = Some(1.5);
        let err = build_config(tmp.path().to_path_buf(), args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least 2"), "{err}");

        // Default is on; 0 turns it off, from the flag or from config.
        let none = tempfile::tempdir().unwrap();
        let cfg = call_with_filter(none.path().to_path_buf(), None, empty_filter()).unwrap();
        assert_eq!(
            cfg.timeout_factor,
            Some(crate::config::DEFAULT_TIMEOUT_FACTOR)
        );
        let mut args = run_args(empty_filter());
        args.timeout_factor = Some(0.0);
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert_eq!(cfg.timeout_factor, None);
        std::fs::write(none.path().join("fermut.toml"), "timeout_factor = 0\n").unwrap();
        let cfg = call_with_filter(none.path().to_path_buf(), None, empty_filter()).unwrap();
        assert_eq!(cfg.timeout_factor, None);

        let mut args = run_args(empty_filter());
        args.baseline_secs = Some(1.5);
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert_eq!(cfg.baseline_secs, Some(1.5));
        let mut args = run_args(empty_filter());
        args.baseline_secs = Some(-1.0);
        assert!(build_config(tmp.path().to_path_buf(), args).is_err());
    }

    /// What `f` logged on this thread.
    use crate::util::logged;

    #[test]
    fn max_memory_flag_beats_config_and_zero_is_off() {
        assert_eq!(
            resolve_max_memory(false, None, None).unwrap(),
            MemoryCap::Auto
        );
        assert_eq!(
            resolve_max_memory(false, None, Some("0")).unwrap(),
            MemoryCap::Off
        );
        assert_eq!(
            resolve_max_memory(false, None, Some("1G")).unwrap(),
            MemoryCap::Bytes(1 << 30)
        );
        assert_eq!(
            resolve_max_memory(false, Some(5), Some("1G")).unwrap(),
            MemoryCap::Bytes(5)
        );
        assert_eq!(
            resolve_max_memory(true, None, Some("1G")).unwrap(),
            MemoryCap::Off
        );
        assert!(resolve_max_memory(false, None, Some("big")).is_err());
    }

    #[test]
    fn max_memory_reads_the_config_file_and_rejects_a_bad_size() {
        let tmp = tempfile::tempdir().unwrap();
        let toml = tmp.path().join("fermut.toml");
        std::fs::write(&toml, "max_memory = \"1G\"\n").unwrap();
        let cfg = call(tmp.path().to_path_buf(), None).unwrap();
        assert_eq!(cfg.max_memory, MemoryCap::Bytes(1 << 30));

        std::fs::write(&toml, "max_memory = \"big\"\n").unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(
            err.to_string().contains("max_memory in config"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn the_timeout_factor_defaults_on_unless_turned_off() {
        let tmp = tempfile::tempdir().unwrap();
        let factor = |toml: &str, tweak: &dyn Fn(&mut RunConfigArgs)| {
            std::fs::write(tmp.path().join("fermut.toml"), toml).unwrap();
            let mut args = run_args(empty_filter());
            tweak(&mut args);
            build_config(tmp.path().to_path_buf(), args)
                .unwrap()
                .timeout_factor
        };
        assert_eq!(factor("", &|_| ()), Some(3.0));
        assert_eq!(factor("", &|a| a.no_timeout_factor = true), None);
        assert_eq!(factor("timeout_factor = 0\n", &|_| ()), None);
        assert_eq!(factor("schemata = false\n", &|_| ()), Some(3.0));
        assert_eq!(factor("timeout_factor = 5\n", &|_| ()), Some(5.0));
    }

    #[test]
    fn smart_order_config_false_disables() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "smart_order = false\n").unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert!(!cfg.smart_order);
    }

    #[test]
    fn cli_no_smart_order_overrides_config_on() {
        // Config says on; the CLI flag must win and turn it off.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "smart_order = true\n").unwrap();
        let mut args = run_args(empty_filter());
        args.no_smart_order = true;
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert!(!cfg.smart_order, "--no-smart-order wins over config on");
    }

    #[test]
    fn pytest_plugin_defaults_on_and_both_switches_disable_it() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = build_config(tmp.path().to_path_buf(), run_args(empty_filter())).unwrap();
        assert!(cfg.pytest_plugin, "the reporter plugin is on by default");

        let mut args = run_args(empty_filter());
        args.no_pytest_plugin = true;
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert!(!cfg.pytest_plugin, "--no-pytest-plugin disables it");

        std::fs::write(tmp.path().join("fermut.toml"), "pytest_plugin = false\n").unwrap();
        let cfg = build_config(tmp.path().to_path_buf(), run_args(empty_filter())).unwrap();
        assert!(!cfg.pytest_plugin, "pytest_plugin = false disables it");
    }

    #[test]
    fn explicit_config_timeout_keeps_default_smart_order_on() {
        // Finding #1 regression guard: a per-mutant timeout does NOT disable
        // smart ordering. Ordering only flips killed↔timed_out (both detected in
        // the score), never producing or removing a survivor, so the score and
        // the regression gate stay order-invariant — and killer-first ordering
        // helps *most* under a timeout. An explicit `timeout` in config must
        // leave the default-on ordering on.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "timeout = 30\n").unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert!(
            cfg.smart_order,
            "an explicit timeout must NOT disable default-on smart ordering"
        );
    }

    #[test]
    fn explicit_smart_order_true_survives_timeout() {
        // Config `smart_order = true` alongside a timeout stays on (as does the
        // default — see the sibling test; a timeout never disables ordering).
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "smart_order = true\ntimeout = 30\n",
        )
        .unwrap();
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
        assert!(
            cfg.smart_order,
            "explicit smart_order = true must survive an explicit timeout"
        );
    }

    #[test]
    fn explicit_cli_timeout_keeps_smart_order_on() {
        // Finding #1 guard via the CLI `--timeout`, no config at all: a timeout
        // must not disable default-on ordering (order-invariant score).
        let tmp = tempfile::tempdir().unwrap();
        let mut args = run_args(empty_filter());
        args.timeout = Some(5); // explicit per-mutant timeout
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert!(
            cfg.smart_order,
            "--timeout must NOT disable default-on smart ordering"
        );
    }

    #[test]
    fn cli_smart_order_forces_on_over_config_off_with_timeout() {
        // `--smart-order` forces ordering on over a config `smart_order = false`,
        // timeout present or not. (The timeout itself never disables ordering.)
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "smart_order = false\n").unwrap();
        let mut args = run_args(empty_filter());
        args.timeout = Some(5);
        args.smart_order = true; // forces on over config-off
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert!(
            cfg.smart_order,
            "--smart-order must force ordering on over config smart_order = false"
        );
    }

    #[test]
    fn ops_empty_string_clears_allowlist() {
        // Under value_delimiter = ',', `--ops ""` becomes vec![""], not vec![].
        // Empty strings must short-circuit the same way an empty Vec does.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "ops = [\"arith-op-swap\"]\n",
        )
        .unwrap();
        let mut f = empty_filter();
        f.ops = Some(vec![String::new()]);
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert!(
            cfg.ops_allow.is_none(),
            "expected cleared allowlist, got {:?}",
            cfg.ops_allow
        );
    }

    #[test]
    fn fail_under_accepts_boundary_values() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            call(tmp.path().to_path_buf(), Some(0.0))
                .unwrap()
                .fail_under,
            Some(0.0)
        );
        assert_eq!(
            call(tmp.path().to_path_buf(), Some(100.0))
                .unwrap()
                .fail_under,
            Some(100.0)
        );
    }

    #[test]
    fn cli_diff_only_overrides_config_since() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "since = \"HEAD~1\"\n").unwrap();
        let mut f = empty_filter();
        f.diff_only = Some("main".into());
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.diff_base.as_deref(), Some("main"));
        assert!(cfg.since.is_none());
    }

    #[test]
    fn config_with_both_diff_only_and_since_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "diff_only = \"main\"\nsince = \"HEAD~1\"\n",
        )
        .unwrap();
        let err = call(tmp.path().to_path_buf(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn stale_auto_discovered_coverage_is_ignored_with_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let db = root.join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("CREATE TABLE coverage_schema (version integer)", [])
            .unwrap();
        drop(conn);
        set_mtime(&db, 1000);
        let src = root.join("m.py");
        std::fs::write(&src, "x = 1\n").unwrap();
        set_mtime(&src, 2000);
        let mut cfg = None;
        let log = logged(|| cfg = Some(call(root.clone(), None).unwrap()));
        assert!(log.contains("ignoring auto-discovered coverage"), "{log}");
        let cfg = cfg.unwrap();
        assert!(cfg.coverage_path.is_none());
        assert!(cfg.coverage.is_none());
    }

    #[test]
    fn select_tests_without_coverage_warns_and_runs_full_suite() {
        let tmp = tempfile::tempdir().unwrap();
        let sel = tmp.path().join("sel.txt");
        std::fs::write(&sel, "tests/test_a.py::t\n").unwrap();
        let mut f = empty_filter();
        f.select_tests = Some(sel);
        let mut cfg = None;
        let log =
            logged(|| cfg = Some(call_with_filter(tmp.path().to_path_buf(), None, f).unwrap()));
        assert!(log.contains("--select-tests needs coverage data"), "{log}");
        let cfg = cfg.unwrap();
        assert!(cfg.coverage.is_none() && cfg.coverage_unselected.is_none());
    }

    #[test]
    fn no_cache_audit_and_cli_shard_are_taken_verbatim() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "shard = \"2/3\"\n").unwrap();
        let mut args = run_args(empty_filter());
        args.no_cache_audit = true;
        args.cache_audit_rate = Some(0.5);
        args.shard = Some((1, 4));
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert_eq!(cfg.cache_audit_rate, 0.0);
        assert_eq!(cfg.shard, Some((1, 4)), "CLI shard beats config");
    }

    #[test]
    fn excludes_match_from_project_root_and_source_root_alike() {
        let tmp = tempfile::tempdir().unwrap();
        let (proj, src) = (tmp.path(), tmp.path().join("src"));
        std::fs::create_dir(&src).unwrap();
        let globs = || vec!["src/skills/**".to_string(), "generated/**".to_string()];
        // Walking `source_root`: the project-relative glob loses its `src/`.
        assert_eq!(
            rebase_excludes(globs(), &src, &[proj, &src]),
            ["generated/**", "skills/**", "src/skills/**"]
        );
        // Walking the project root: the source-relative glob gains `src/`.
        // A glob's form is unknown, so each is rebased from both anchors;
        // `src/src/skills/**` is the harmless no-match leftover.
        assert_eq!(
            rebase_excludes(globs(), proj, &[proj, &src]),
            [
                "generated/**",
                "src/generated/**",
                "src/skills/**",
                "src/src/skills/**"
            ]
        );
    }

    #[test]
    fn absolutize_anchors_missing_relative_paths_at_cwd() {
        let rel = PathBuf::from("fermut-no-such-dir/x");
        assert_eq!(
            absolutize(rel.clone()),
            std::env::current_dir().unwrap().join(rel)
        );
        // `/abs/p` is drive-relative on Windows, so anchor on a real absolute path.
        let abs = std::env::temp_dir().join("abs/p");
        assert_eq!(absolutize(abs.clone()), abs);
    }

    #[test]
    fn isolation_env_parses_case_insensitively() {
        let p = |s: &str| parse_isolation_env(s.to_string());
        assert_eq!(p(" Auto "), Some(IsolationMode::Auto));
        assert_eq!(p("copy"), Some(IsolationMode::Copy));
        assert_eq!(p("HARDLINK"), Some(IsolationMode::Hardlink));
        assert_eq!(p("reflink"), Some(IsolationMode::Reflink));
        assert_eq!(p("symlink"), None);
    }

    #[test]
    fn merge_op_list_cli_beats_file_and_empty_file_list_is_none() {
        let file = Some(vec!["arith-op-swap".to_string()]);
        let got = merge_op_list(Some(vec!["number-shift".into(), " ".into()]), &file)
            .unwrap()
            .unwrap();
        assert_eq!(got, HashSet::from([Operator::NumberShift]));
        assert!(merge_op_list(None, &Some(vec![])).unwrap().is_none());
        assert!(merge_op_list(Some(vec!["bogus".into()]), &None).is_err());
    }

    #[test]
    fn cli_diff_only_sets_base_and_config_both_scopes_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mut f = empty_filter();
        f.diff_only = Some("main".into());
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.diff_base.as_deref(), Some("main"));
        assert!(cfg.since.is_none());

        std::fs::write(
            tmp.path().join("fermut.toml"),
            "diff_only = \"main\"\nsince = \"HEAD~1\"\n",
        )
        .unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn stale_auto_discovered_coverage_is_declined() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        let py = root.join("a.py");
        std::fs::write(&py, "x = 1\n").unwrap();
        let db = root.join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("CREATE TABLE coverage_schema (version integer)", [])
            .unwrap();
        drop(conn);
        set_mtime(&db, 1000);
        set_mtime(&py, 2000);
        let mut out = None;
        let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
        let cfg = out.unwrap();
        assert!(cfg.coverage_path.is_none());
        assert!(cfg.coverage.is_none());
        assert!(log.contains("ignoring auto-discovered coverage"), "{log}");
        let note = cfg.coverage_note.expect("dropped coverage leaves a note");
        assert!(
            note.contains("a.py") && note.contains("fermut coverage"),
            "{note}"
        );
    }

    /// A project with `m.py` + `tests/test_m.py` and an auto-discoverable
    /// `.coverage` carrying `schema`, fingerprinted as of now, then `m.py`
    /// edited so content says stale while mtime is left in the DB's favour.
    fn sidecar_stale_project(schema: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/test_m.py"), "def test(): pass\n").unwrap();
        let src = root.join("m.py");
        std::fs::write(&src, "x = 1\n").unwrap();
        let db = root.join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(schema).unwrap();
        drop(conn);
        crate::cli::subcmd::coverage::seed_fingerprints(&db, &root.join("tests"), &root, &root);
        std::fs::write(&src, "x = 2\n").unwrap();
        set_mtime(&src, 1000);
        set_mtime(&db, 2000);
        (tmp, root)
    }

    #[test]
    fn content_stale_auto_coverage_is_refreshed_and_kept() {
        // No test covers m.py, so the incremental refresh needs no pytest: it
        // just advances the baseline, and the DB is fresh again.
        let (_tmp, root) = sidecar_stale_project(
            "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'tests/test_m.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
        );
        let mut out = None;
        let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
        assert!(log.contains("refreshing it incrementally"), "{log}");
        assert!(!log.contains("ignoring auto-discovered coverage"), "{log}");
        let cfg = out.unwrap();
        assert_eq!(cfg.coverage_path, Some(root.join(".coverage")));
        assert!(cfg.coverage_note.is_none());
    }

    #[test]
    fn stale_explicit_coverage_is_kept_but_cache_keys_on_files() {
        // Its line numbers may be off after the edit, so the `coverage`
        // cache mode can't map them to the code each test ran.
        let (_tmp, root) = sidecar_stale_project(
            "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'm.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
        );
        let mut filter = empty_filter();
        filter.coverage = Some(root.join(".coverage"));
        let mut out = None;
        let log = logged(|| out = Some(call_with_filter(root.clone(), None, filter).unwrap()));
        assert!(log.contains("looks stale"), "{log}");
        let cfg = out.unwrap();
        assert_eq!(cfg.coverage_path, Some(root.join(".coverage")));
        assert_eq!(cfg.cache_scope, CacheScope::File);
        // Shown after the summary too, where `-q` doesn't hide it.
        assert!(cfg.coverage_note.unwrap().contains("fermut coverage"));
    }

    #[test]
    fn config_default_coverage_db_is_refreshed_like_auto() {
        // What `fermut init` writes. Same project as the auto test above.
        let (_tmp, root) = sidecar_stale_project(
            "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'tests/test_m.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
        );
        std::fs::write(root.join("fermut.toml"), "coverage = \".coverage\"\n").unwrap();
        let mut out = None;
        let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
        assert!(log.contains("refreshing it incrementally"), "{log}");
        let cfg = out.unwrap();
        assert_eq!(cfg.coverage_path, Some(root.join(".coverage")));
        assert!(cfg.coverage_note.is_none());
    }

    #[test]
    fn coverage_stale_only_by_a_test_edit_keeps_the_coverage_cache_scope() {
        // Source line numbers still match, and test edits are the test
        // fingerprint's job: an edited test mustn't re-key every mutant.
        let (_tmp, root) = sidecar_stale_project(
            "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'm.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
        );
        std::fs::write(root.join("m.py"), "x = 1\n").unwrap();
        std::fs::write(root.join("tests/test_m.py"), "def test(): assert 1\n").unwrap();
        std::fs::write(root.join("fermut.toml"), "coverage = \".coverage\"\n").unwrap();
        let mut out = None;
        let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
        assert!(log.contains("test_m.py"), "{log}");
        assert_eq!(out.unwrap().cache_scope, CacheScope::Coverage);
    }

    #[test]
    fn failed_refresh_of_stale_auto_coverage_drops_it_with_a_note() {
        // No `file` table: the incremental plan can't read coverers and errors.
        let (_tmp, root) = sidecar_stale_project("CREATE TABLE coverage_schema (version integer);");
        let mut out = None;
        let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
        assert!(log.contains("refreshing coverage"), "{log}");
        assert!(log.contains("failed"), "{log}");
        assert!(log.contains("ignoring auto-discovered coverage"), "{log}");
        let cfg = out.unwrap();
        assert!(cfg.coverage_path.is_none());
        let note = cfg.coverage_note.expect("dropped coverage leaves a note");
        assert!(note.contains("m.py"), "{note}");
    }

    #[test]
    fn shard_from_cli_beats_config_and_bad_config_shard_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let toml = tmp.path().join("fermut.toml");
        std::fs::write(&toml, "shard = \"2/3\"\n").unwrap();
        assert_eq!(
            call(tmp.path().to_path_buf(), None).unwrap().shard,
            Some((2, 3))
        );
        let mut args = run_args(empty_filter());
        args.shard = Some((1, 2));
        assert_eq!(
            build_config(tmp.path().to_path_buf(), args).unwrap().shard,
            Some((1, 2))
        );
        std::fs::write(&toml, "shard = \"4/3\"\n").unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(err.to_string().contains("out of range"), "{err}");
    }

    #[test]
    fn invalid_ignore_pattern_regex_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "ignore_patterns = [\"(unclosed\"]\n",
        )
        .unwrap();
        let err = call(tmp.path().to_path_buf(), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid ignore_patterns regex"),
            "{err:#}"
        );
    }

    #[test]
    fn no_cache_audit_zeroes_the_rate() {
        let tmp = tempfile::tempdir().unwrap();
        let mut args = run_args(empty_filter());
        args.no_cache_audit = true;
        args.cache_audit_rate = Some(0.5);
        let cfg = build_config(tmp.path().to_path_buf(), args).unwrap();
        assert_eq!(cfg.cache_audit_rate, 0.0);
    }

    #[test]
    fn op_lists_from_cli_and_empty_file_list() {
        let tmp = tempfile::tempdir().unwrap();
        let mut f = empty_filter();
        f.ops = Some(vec!["arith-op-swap".into()]);
        let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
        assert_eq!(cfg.ops_allow, Some(HashSet::from([Operator::ArithOpSwap])));
        assert_eq!(merge_op_list(None, &Some(Vec::new())).unwrap(), None);
        assert_eq!(merge_op_list(None, &None).unwrap(), None);
        assert!(merge_op_list(Some(vec!["no-such-op".into()]), &None).is_err());
    }

    #[test]
    fn parse_isolation_env_is_case_and_space_insensitive() {
        assert_eq!(
            parse_isolation_env(" Auto ".into()),
            Some(IsolationMode::Auto)
        );
        assert_eq!(
            parse_isolation_env("COPY".into()),
            Some(IsolationMode::Copy)
        );
        assert_eq!(
            parse_isolation_env("hardlink".into()),
            Some(IsolationMode::Hardlink)
        );
        assert_eq!(
            parse_isolation_env("reflink".into()),
            Some(IsolationMode::Reflink)
        );
        assert_eq!(parse_isolation_env("bogus".into()), None);
    }
}
