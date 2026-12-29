//! Merge CLI arguments with the loaded config file into a runtime `Config`.
//!
//! Precedence: **CLI explicit value > config-file value > built-in default**.
//! Each list (`ops`, `skip_ops`) merges independently — a CLI `--ops`
//! overrides the file's `ops` but leaves the file's `skip_ops` intact, and
//! vice versa.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::RunConfigArgs;
use crate::config::{
    CacheScope, Config, ConfigSource, ExecConfig, IsolationMode, LoadedConfig, MemoryCap,
    OperatorProfile, RunnerKind, SidecarConfig,
};
use crate::filter;
use crate::mutator::custom::CustomOps;
use crate::mutator::Operator;
use crate::runner::python;
use crate::util::absolutize;

use super::merge::parse_shard_spec;

mod coverage;
use coverage::{resolve_coverage, CoverageFlags};

pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 30;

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

/// Merge the parsed `run` CLI args (`PATH` positionals + the flattened
/// [`RunConfigArgs`]) with the loaded config file into a runtime `Config`.
///
/// `cli_paths` is empty only when no path was given; then the config's
/// `source_root` applies. Any explicit path — `.` included — is the mutation
/// root, so `exclude` globs written relative to the project root match.
#[expect(
    clippy::too_many_lines,
    reason = "predates the limit; split it when next changing it"
)]
pub(crate) fn build_config(
    cli_paths: impl IntoIterator<Item = PathBuf>,
    args: RunConfigArgs,
) -> Result<Config> {
    let cli_paths: Vec<PathBuf> = cli_paths.into_iter().map(|p| absolutize(&p)).collect();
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
        gradual,
        only_dominators,
        audit_inferred,
        filter: f,
    } = args;
    if cli_record_kill_sets.is_some() {
        warn!("`--record-kill-sets` is experimental: its output format may change");
    }

    let loaded = LoadedConfig::load(
        &crate::util::root::common_ancestor(&cli_paths).unwrap_or_else(|| PathBuf::from(".")),
    )?;
    let file = &loaded.file;

    if loaded.source != ConfigSource::None {
        info!(
            base = %loaded.base_dir.display(),
            source = ?loaded.source,
            "loaded fermut config"
        );
    }

    let configured_roots = loaded.source_roots();
    let given = [
        cli_paths,
        configured_roots.clone(),
        vec![PathBuf::from(".")],
    ]
    .into_iter()
    .find(|paths| !paths.is_empty())
    .unwrap_or_default();
    // Mirror::build → find_project_root walks parents looking for a
    // project marker (`util::is_project_root`). With a relative `source_root` or `tests`
    // the walk's empty PathBuf can match a sibling marker in cwd and yield
    // an empty project_root, breaking the mirror copy. Absolutize both so
    // the walk always anchors on a real directory.
    let (source_root, source_roots) = crate::util::root::resolve_source_roots(given)?;
    // Workers copy the project; without one that would be whatever directory
    // two unrelated paths happen to share, up to `/`.
    anyhow::ensure!(
        source_roots.is_empty()
            || loaded.source != ConfigSource::None
            || crate::util::project_root(&source_root).is_some()
            || std::env::current_dir().is_ok_and(|cwd| source_root.starts_with(cwd)),
        "the source roots have no project in common (nearest shared directory: {}); \
         run fermut once per project",
        source_root.display()
    );
    // `.fermut/` sidecars (cache + history) share one anchor — the project
    // root (`crate::util::root::resolve_root`: nearest project marker, else an
    // existing `.fermut/`, else the target dir; a file target resolves to its
    // parent). Co-locating them means `fermut run src/` and a bare
    // `fermut trend` agree, and the documented default `.fermut/cache.json`
    // (and the `actions/cache` CI key) actually points at where the cache
    // lands instead of `src/.fermut/`.
    let artifact_root = crate::util::root::resolve_root(&source_root);
    let tests = if cli_tests.is_empty() {
        loaded.tests()
    } else {
        cli_tests
    };
    let tests = crate::util::root::resolve_tests(&tests, &source_root)?;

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

    let custom_ops = file.custom_ops.clone().unwrap_or_default();
    CustomOps::validate(&custom_ops)?;
    let ops_allow = merge_op_list(f.ops, &file.ops, &custom_ops)?;
    let ops_deny = merge_op_list(f.skip_ops, &file.skip_ops, &custom_ops)?.unwrap_or_default();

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

    let (coverage, stale_kept) = resolve_coverage(
        CoverageFlags {
            coverage: f.coverage,
            no_coverage: f.no_coverage,
            select_tests: f.select_tests,
            python: cli_python.clone(),
        },
        &loaded,
        &source_root,
        &tests,
    )?;

    let hypothesis_seed = cli_hypothesis_seed.or(file.hypothesis_seed);
    let pytest_args = if !cli_pytest_args.is_empty() {
        cli_pytest_args
    } else {
        file.pytest_args.clone().unwrap_or_default()
    };

    let sidecars = resolve_cache_history(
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
        coverage.unselected.is_some(),
        stale_kept,
    )?;

    if gradual && !sidecars.cache {
        anyhow::bail!(
            "`--gradual` adds runs up in the cache, which `cache = false` in the \
             config turns off"
        );
    }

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
    let anchors: Vec<&Path> = std::iter::once(loaded.base_dir.as_path())
        .chain(configured_roots.iter().map(PathBuf::as_path))
        // A `--config` file can live outside the project root (`ci/pr.toml`);
        // globs written from the root must match there too.
        .chain(crate::config::explicit_config().map(|_| artifact_root.as_path()))
        .collect();
    // Several `PATH`s: globs relative to any of them work, as with one.
    let exclude_anchors: Vec<&Path> = anchors
        .iter()
        .copied()
        .chain(source_roots.iter().map(PathBuf::as_path))
        .collect();
    let exclude = rebase_excludes(exclude, &source_root, &exclude_anchors);
    // CLI `--include` replaces the file's list. Only it is also relative to a
    // `PATH`: config globs must select the same files whatever `PATH` is run.
    let include = if f.include.is_empty() {
        resolve_include(file.include.clone().unwrap_or_default(), &anchors)?
    } else {
        let mut anchors = exclude_anchors;
        // One `PATH`: it is `source_root`, and `source_roots` is empty.
        anchors.push(&source_root);
        resolve_include(f.include, &anchors)?
    };
    let overrides = resolve_overrides(
        file.overrides.as_deref().unwrap_or_default(),
        &anchors,
        cli_sets,
        (operator_profile, &ops_allow, &ops_deny),
        &custom_ops,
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
    let exec = resolve_runner(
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
    anyhow::ensure!(
        tests.len() < 2 || exec.runner != RunnerKind::Unittest,
        "the unittest runner takes one `tests` path (`unittest discover -s`), got {}; \
         point it at a directory above them, or use `runner = \"pytest\"`",
        tests.len()
    );

    let custom_ops = (!custom_ops.is_empty()).then(|| CustomOps {
        targets: custom_ops,
        python: python::absolute_program(&python::runner_interpreter(
            exec.runner,
            exec.python.as_deref(),
        )),
        cwd: artifact_root,
    });

    Ok(Config {
        source_root,
        source_roots,
        tests,
        jobs,
        exec,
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
        coverage,
        hypothesis_seed,
        pytest_args,
        sidecars,
        smart_order,
        pytest_plugin,
        sample_ratio,
        sample_seed,
        shard,
        mutants_from: cli_mutants_from,
        select: None,
        unittest_pattern: file.unittest_pattern.clone(),
        unittest_top_level: file
            .unittest_top_level
            .clone()
            .map(|p| loaded.resolve_path(p)),
        unittest_cwd: file.unittest_cwd.clone().map(|p| loaded.resolve_path(p)),
        equiv_detect,
        fail_under,
        stryker_thresholds: file.stryker_thresholds.unwrap_or_default().validated()?,
        include,
        exclude,
        ignore_patterns,
        custom_ops,
        record_kill_sets: cli_record_kill_sets.map(|p| absolutize(&p)),
        gradual,
        only_dominators,
        inferred_audit_rate: audit_inferred.unwrap_or(crate::config::DEFAULT_CACHE_AUDIT_RATE),
    })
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

/// Resolve the cache (path, audit rate, scope), history, and sidecar paths.
/// Defaults land under `artifact_root/.fermut/`. `narrowed` (`--select-tests`)
/// turns history off; `stale_kept` coverage downgrades the `coverage` scope.
fn resolve_cache_history(
    cli: CacheFlags,
    loaded: &LoadedConfig,
    artifact_root: &Path,
    narrowed: bool,
    stale_kept: bool,
) -> Result<SidecarConfig> {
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

    Ok(SidecarConfig {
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

/// Resolve runner, schemata, interpreter, isolation, timeouts, and memory cap.
fn resolve_runner(
    cli: RunnerFlags,
    loaded: &LoadedConfig,
    source_root: &Path,
) -> Result<ExecConfig> {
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
        crate::util::venv::resolve_python(source_root, explicit.as_deref())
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
        .unwrap_or(crate::config::DEFAULT_BASELINE_TIMEOUT_SECS);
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

    Ok(ExecConfig {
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

fn parse_isolation_env(s: String) -> Option<IsolationMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(IsolationMode::Auto),
        "copy" => Some(IsolationMode::Copy),
        "hardlink" => Some(IsolationMode::Hardlink),
        "reflink" => Some(IsolationMode::Reflink),
        _ => None,
    }
}

fn canonical_roots(anchors: &[&Path]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = anchors
        .iter()
        .map(|a| a.canonicalize().unwrap_or_else(|_| a.to_path_buf()))
        .collect();
    roots.dedup();
    roots
}

fn resolve_include(paths: Vec<String>, anchors: &[&Path]) -> Result<crate::config::IncludePaths> {
    let mut b = globset::GlobSetBuilder::new();
    for p in &paths {
        // `src/api/` means the directory; no path ends in a slash.
        let glob = p.trim_end_matches('/');
        b.add(globset::Glob::new(glob).with_context(|| format!("invalid include glob: {p:?}"))?);
    }
    Ok(crate::config::IncludePaths {
        roots: canonical_roots(anchors),
        globs: b.build().context("compiling include globs")?,
        paths,
    })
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
    custom_ops: &BTreeMap<String, String>,
) -> Result<crate::config::PathOverrides> {
    let mut out = crate::config::PathOverrides {
        roots: canonical_roots(anchors),
        entries: Vec::new(),
    };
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
                Some(_) if !cli_ops => merge_op_list(None, &o.ops, custom_ops)?,
                _ => global.1.clone(),
            },
            ops_deny: match &o.skip_ops {
                Some(_) if !cli_skip => {
                    merge_op_list(None, &o.skip_ops, custom_ops)?.unwrap_or_default()
                }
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
///
/// A `custom:` name must be in `custom_ops`, so a typo is an error too.
fn merge_op_list(
    cli: Option<Vec<String>>,
    file: &Option<Vec<String>>,
    custom_ops: &BTreeMap<String, String>,
) -> Result<Option<HashSet<Operator>>> {
    let list: Vec<String> = match (cli, file) {
        (Some(list), _) => list.into_iter().filter(|s| !s.trim().is_empty()).collect(),
        (None, Some(list)) => list.clone(),
        (None, None) => return Ok(None),
    };
    if list.is_empty() {
        return Ok(None);
    }
    let ops = filter::parse_op_names(&list)?;
    for op in &ops {
        if let Operator::Custom(op) = op {
            anyhow::ensure!(
                custom_ops.contains_key(op.bare()),
                "unknown operator: custom:{0} (`{0}` isn't in the config's `custom_ops`)",
                op.bare()
            );
        }
    }
    Ok(Some(ops))
}

#[cfg(test)]
mod tests;
