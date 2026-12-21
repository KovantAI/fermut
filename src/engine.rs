//! Top-level orchestration.
//!
//! Pipeline: **collect mutations → build filter chain → hash source files
//! once → parallel evaluate (filter chain → cache lookup → runner → cache
//! insert) → save cache → return `Report`**. Parallelism is rayon-driven; the
//! cache is shared via `Mutex<Cache>` (cheap because reads dominate).

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::ast_hash::{self, ScopeMap};
use crate::cache::Cache;
use crate::config::{CacheScope, Config, CoverageConfig};
use crate::cov_identity::CovIdentity;
use crate::equiv::{EquivPipeline, EquivVerdict};
use crate::filter::{self, Filter};
use crate::history::HistoryEntry;
use crate::mutator::{self, Mutant};
use crate::report::{MutantOutcome, Report};
use crate::runner::{self, Runner};
use crate::sync::lock_recover;
use crate::test_tree::TestTree;

mod audit;
mod budget;
mod identity;
pub mod probe;

use audit::{audit_inferred, audit_killer_hits};
use budget::{budgeted_timeout_secs, compute_test_deadline, memory_cap_bytes, preflight_baseline};
use identity::{
    compute_killer_scope, compute_mutant_scope, compute_scope_prefix, deselection_key,
    mutant_identity_hash, survivor_basis, survivor_delta,
};

/// Filter name recorded on mutants left untested when `--max-time` runs out.
/// Callers (the PR gate, `skipped_by_filter`) match on this to tell a
/// budget-truncated run apart from a coverage/shard skip.
pub const TIME_BUDGET_FILTER: &str = "time-budget";

/// Reorder `mutants` in place, highest-value first, for a budgeted run.
///
/// Drop mutants from operators the run didn't ask for: experimental, parity,
/// and those outside the operator profile. They're the catalogue, not the
/// run's universe, so they stay out of the report rather than landing as
/// `skipped` and inflating `total` (a default run counted ~108k parity skips).
fn retain_requested_ops(mutants: &mut Vec<Arc<Mutant>>, cfg: &Config) {
    let gates: [Box<dyn Filter>; 3] = [
        Box::new(filter::experimental::ExperimentalFilter::new(
            cfg.experimental,
        )),
        Box::new(filter::parity::ParityFilter::new(cfg.parity)),
        Box::new(filter::profile::ProfileFilter::from_config(cfg)),
    ];
    mutants.retain(|m| gates.iter().all(|f| f.admits(m).unwrap_or(true)));
}

/// v1 value signal: a mutant is "covered" when the coverage context maps it to
/// at least one test. Covered mutants sort ahead of uncovered ones so the
/// budget is spent on mutants that can actually be reached — an uncovered
/// mutant would be coverage-skipped regardless. `sort_by_cached_key` is stable,
/// so generation order is preserved within each tier and the ordering is fully
/// deterministic. With no coverage context every mutant tiers equal and the
/// order is unchanged.
///
/// Note: the worker pool (`par_iter`) splits the slice across threads, so this
/// biases *start* order rather than strictly serializing covered-before-
/// uncovered. In practice uncovered mutants are cheap coverage-skips that drain
/// fast, so the expensive budget still lands on covered mutants; the ordering
/// makes that the common case, not a hard guarantee.
fn order_by_value(mutants: &mut [Arc<Mutant>], cfg: &Config) {
    let Some(cov) = cfg.coverage.contexts.as_ref() else {
        return;
    };
    // key 0 = covered (run first), 1 = uncovered. `sort_by_cached_key` computes
    // the coverage lookup once per mutant (O(n)) rather than the O(n log n)
    // lookups a bare `sort_by_key` comparator would run.
    mutants.sort_by_cached_key(|m| u8::from(cov.tests_for_mutant(m).is_none_or(<[_]>::is_empty)));
}

/// Top-level orchestration: parse → mutate → filter chain → pytest → report.
///
/// Returns the final `Report` plus the `HistoryEntry` that was built for
/// this run (when `cfg.history` is on). The entry is returned regardless
/// of whether the on-disk append succeeded so callers — the regression
/// gate, the markdown trend block — can reason about *this* run without
/// reloading the history file. If append fails the file still lacks the
/// entry, but the in-memory `Some(entry)` keeps gate decisions correct
/// in the exact CI environments (read-only FS, full disk) where
/// `--fail-on-regression` is most likely the hard gate.
pub fn run(cfg: &Config) -> Result<(Report, Option<HistoryEntry>)> {
    let started = Instant::now();
    info!(path = %cfg.source_root.display(), "collecting mutations");
    // Wrap each mutant in an `Arc` once, here, so the per-mutant testing loop
    // (and the outcomes it embeds them in) shares them by refcount instead of
    // deep-copying the four heap fields on every outcome construction, cache
    // insert, and cache-hit lookup. Nothing mutates a `Mutant` after collection
    // — only the Vec is reordered — so the shared `Arc` needs no interior mut.
    let mut mutants: Vec<Arc<Mutant>> =
        mutator::collect_from_tree(&cfg.source_root, &cfg.exclude, &cfg.ignore_patterns)
            .with_context(|| format!("collecting mutations under {}", cfg.source_root.display()))?
            .into_iter()
            .map(Arc::new)
            .collect();
    info!(count = mutants.len(), "mutations generated");
    retain_requested_ops(&mut mutants, cfg);

    // `--sample` scales only the TESTING phase: every mutant above was still
    // generated, and the `ty` pre-filter (below) still type-checks the whole
    // universe. That work is a fixed floor under every run, so wall-clock does
    // NOT shrink by the sample ratio — sizing a shard by `1/ratio` overshoots.
    if let Some(ratio) = cfg.sample_ratio {
        info!(
            ratio,
            generated = mutants.len(),
            "sampling the testing phase only — generation and the ty pre-filter still \
             cover all {} mutants, a fixed cost the ratio does not reduce",
            mutants.len()
        );
    }

    // With a testing-phase budget, evaluate the highest-value mutants first so
    // the ones that survive the deadline are the least informative. v1 signal:
    // covered mutants (a coverage-selected test can actually reach them) ahead
    // of uncovered ones, which the coverage filter would skip anyway. Stable so
    // generation order is preserved within each tier — and left untouched
    // entirely when no budget is set, so non-budgeted runs are byte-identical.
    if cfg.exec.max_time_secs.is_some() {
        order_by_value(&mut mutants, cfg);
    }

    // Everything read-only for the testing phase: filter chain, runner, cache,
    // per-file artifacts, equiv pipeline, deadline — plus the baseline check.
    let state = prepare(cfg, &mutants)?;
    let cfg = state.narrowed.as_ref().unwrap_or(cfg);

    let ctx = EvalCtx {
        cfg,
        filters: &state.filters,
        runner: state.runner.as_ref(),
        cache: &state.cache,
        file_hashes: &state.files.hashes,
        scope_maps: &state.files.scope_maps,
        cov_identity: state.files.cov.as_ref(),
        root: &state.files.root,
        scope_prefix: &state.scope_prefix,
        test_tree: &state.test_tree,
        equiv: state.equiv.as_ref(),
        file_sources: &state.files.sources,
        deadline: state.deadline,
        stats: &state.stats,
        killer_hits: &state.killer_hits,
        flaky: &state.flaky,
    };
    let (mut outcomes, inferred) = if cfg.only_dominators {
        evaluate_with_dominators(cfg, &ctx, &mutants)?
    } else {
        (evaluate_all(cfg, &ctx, &mutants)?, Vec::new())
    };
    audit_killer_hits(cfg, &ctx, &mutants, &mut outcomes)?;
    let audit_failures = audit_inferred(cfg, &ctx, &mutants, &mut outcomes, inferred)?;
    save_flakes(cfg, &ctx);
    crate::ledger::apply(
        &cfg.sidecars.ledger_path,
        &state.files.root,
        &mut outcomes,
        true,
    )?;

    let (mut report, entry) = persist(
        cfg,
        started,
        state.runner.as_ref(),
        &state.cache,
        &state.stats,
        state.deadline,
        outcomes,
    );
    report.inferred_audit_failures = audit_failures;
    Ok((report, entry))
}

/// `--only-dominators` (see [`crate::subsume::DominatorPlan`]): run the
/// mutants the dominator store can't vouch for, infer the kills a dominator
/// kill implies, then run whatever couldn't be inferred. Returns the outcomes
/// in `mutants` order plus the inferred kills, for [`audit_inferred`].
fn evaluate_with_dominators(
    cfg: &Config,
    ctx: &EvalCtx,
    mutants: &[Arc<Mutant>],
) -> Result<(Vec<MutantOutcome>, Vec<KillerHit>)> {
    let files: std::collections::BTreeSet<&Path> =
        mutants.iter().map(|m| m.file.as_path()).collect();
    let plan = crate::subsume::DominatorPlan::load(&cfg.sidecars.dominators_path, files)?;
    let (first, deferred): (Vec<usize>, Vec<usize>) =
        (0..mutants.len()).partition(|&i| plan.runs_first(&mutants[i]));
    info!(
        run_first = first.len(),
        deferred = deferred.len(),
        fresh_files = plan.fresh_files(),
        "--only-dominators: running dominators and unvouched mutants first"
    );

    let mut slots: Vec<Option<MutantOutcome>> = vec![None; mutants.len()];
    let pick =
        |idx: &[usize]| -> Vec<Arc<Mutant>> { idx.iter().map(|&i| mutants[i].clone()).collect() };
    for (&i, o) in first.iter().zip(evaluate_all(cfg, ctx, &pick(&first))?) {
        slots[i] = Some(o);
    }

    // Observed kills only: an inferred kill never seeds another inference.
    let killed: HashMap<String, String> = slots
        .iter()
        .flatten()
        .filter_map(|o| match o {
            MutantOutcome::Killed {
                mutant,
                killer: Some(t),
                inferred_from: None,
                ..
            } => Some((mutant.id.clone(), t.clone())),
            _ => None,
        })
        .collect();
    let killed: HashMap<&str, &str> = killed
        .iter()
        .map(|(m, t)| (m.as_str(), t.as_str()))
        .collect();

    // Deferred mutants still pass through the filter chain: a mutant the
    // chain would skip is skipped, never inferred.
    let pool = build_pool(cfg.jobs)?;
    let prechecked: Vec<Option<MutantOutcome>> = pool.install(|| {
        deferred
            .par_iter()
            .map(|&i| precheck(ctx, &mutants[i]))
            .collect()
    });
    let mut inferred = Vec::new();
    let mut second = Vec::new();
    for (&i, skip) in deferred.iter().zip(prechecked) {
        let m = &mutants[i];
        if let Some(skip) = skip {
            slots[i] = Some(skip);
        } else if let Some((rep, t)) = plan.infer(m, &killed) {
            slots[i] = Some(MutantOutcome::killed_inferred(m.clone(), t.clone(), rep));
            inferred.push(KillerHit {
                mutant: m.clone(),
                killer: t,
            });
        } else {
            second.push(i);
        }
    }
    info!(
        inferred = inferred.len(),
        rerun = second.len(),
        "--only-dominators: inferred kills; running the rest"
    );
    for (&i, o) in second
        .iter()
        .zip(evaluate_all_with(cfg, &pick(&second), |m| {
            evaluate_admitted(ctx, m)
        })?)
    {
        slots[i] = Some(o);
    }
    Ok((
        slots
            .into_iter()
            .map(|o| o.expect("every mutant gets an outcome"))
            .collect(),
        inferred,
    ))
}

/// Read-only state assembled before the testing phase and borrowed by every
/// mutant's [`evaluate`]. Owned here (not in [`run`]) so [`prepare`] can build
/// it in one place; [`EvalCtx`] holds borrows into it.
struct RunState {
    filters: Vec<Box<dyn Filter>>,
    runner: Box<dyn Runner>,
    cache: Mutex<Cache>,
    files: FileArtifacts,
    equiv: Option<EquivPipeline>,
    scope_prefix: String,
    test_tree: TestTree,
    deadline: Option<Instant>,
    stats: CacheStats,
    killer_hits: Mutex<Vec<KillerHit>>,
    /// Tests known to flake (see [`crate::flaky`]).
    flaky: crate::flaky::Flaky,
    /// The run's config narrowed to the tests the baseline's pytest kept
    /// ([`narrow_to_baseline`]); the rest of the run reads it in place of the
    /// caller's.
    narrowed: Option<Config>,
}

/// Per-run cache counters, reported in the post-run summary. Atomics so the
/// parallel `evaluate` workers bump them without a lock.
#[derive(Default)]
struct CacheStats {
    /// Lookups served by the full `(file_hash, scope)` key.
    full_hits: AtomicUsize,
    /// Lookups served by the killer-scoped fallback.
    killer_hits: AtomicUsize,
    /// Lookups that found nothing usable and ran the mutant.
    misses: AtomicUsize,
    /// Killer hits re-run against their killer by the audit.
    audited: AtomicUsize,
    /// Audited killer hits whose kill didn't reproduce (entry dropped).
    dropped: AtomicUsize,
    /// Cached survivors re-checked against only their new or changed tests.
    delta_hits: AtomicUsize,
    /// Tests those re-checks ran, and the covering tests a full run would have.
    delta_tests: AtomicUsize,
    delta_full_tests: AtomicUsize,
    /// Delta survivors also run against every covering test, and those where
    /// that full run detected the mutant.
    delta_audited: AtomicUsize,
    delta_disagreed: AtomicUsize,
    /// The first delta survivor of a run is always audited.
    delta_first_audit_done: std::sync::atomic::AtomicBool,
    /// Full hits re-run in full by [`audit::audit_full_hit`], and those whose
    /// fresh verdict detected the mutant when the cached one didn't, or the
    /// reverse.
    full_audited: AtomicUsize,
    full_disagreed: AtomicUsize,
    /// Fresh kills by a known-flaky test re-checked against it alone, and
    /// those that didn't happen again (the mutant was then re-run).
    flaky_rechecked: AtomicUsize,
    flaky_unreproduced: AtomicUsize,
    /// Every mutant this run tests was a cache hit when the run started: the
    /// full-hit audit is off ([`audit::picks_full_hit`]).
    fully_cached: bool,
    /// Picks the full hits to audit; random per run, so each run checks a
    /// different sample.
    audit_seed: std::collections::hash_map::RandomState,
}

/// A mutant served from the cache by its killer scope, queued for the
/// post-evaluation sampled audit.
struct KillerHit {
    mutant: Arc<Mutant>,
    killer: String,
}

/// Build the filter chain and runner, verify the baseline suite is green, then
/// derive the per-file artifacts, cache, equiv pipeline, and testing-phase
/// deadline. Everything the per-mutant loop reads, in one place.
fn prepare(cfg: &Config, mutants: &[Arc<Mutant>]) -> Result<RunState> {
    let mut runner = runner::build(cfg);

    // One read + at most one parse per unique file, deriving the cache-key
    // hash (always), the scope map (only in `scope` cache mode), and the source
    // for the equiv detector (only when it's on). Narrowing (below) changes
    // none of these, nor the scope prefix.
    let mut files = analyze_unique_files(
        mutants,
        matches!(cfg.sidecars.cache_scope, CacheScope::Scope),
        cfg.equiv_detect,
    );
    files.root = crate::history::resolve_root(&cfg.source_root);
    if let (true, CacheScope::Coverage, Some(ctx)) = (
        cfg.sidecars.cache,
        cfg.sidecars.cache_scope,
        &cfg.coverage.contexts,
    ) {
        files.cov = Some(CovIdentity::build(
            ctx,
            &cfg.tests_path(),
            files.hashes.keys().map(PathBuf::as_path),
        ));
    }
    // `--mutant`/`--status`: resolved here because keys need the project
    // root; every chain this run builds starts with the selection.
    let selected = match &cfg.select {
        Some(sel) => {
            let ids = Arc::new(filter::select::resolve(
                sel,
                &select_candidates(mutants, &files),
            )?);
            info!(selected = ids.len(), "testing only the selected mutants");
            Some(ids)
        }
        None => None,
    };
    let chain = |c: &Config| -> Result<Vec<Box<dyn Filter>>> {
        let mut chain = filter::build_chain(c)?;
        if let Some(ids) = &selected {
            chain.insert(0, Box::new(filter::select::SelectFilter::new(ids.clone())));
        }
        Ok(chain)
    };
    let mut filters = chain(cfg)?;
    let scope_prefix = compute_scope_prefix(cfg);
    // Walked and hashed once; each mutant's test fingerprint folds from it.
    let test_tree = TestTree::walk(&cfg.tests_path());
    let cache = if cfg.sidecars.cache {
        let mut c = Cache::load(&cfg.sidecars.cache_path);
        c.relativize_keys(&files.root);
        Mutex::new(c)
    } else {
        Mutex::new(Cache::default())
    };
    // Only the mutants that will actually run: a warm watch iteration with a
    // handful of misses then spawns them instead of starting a template.
    let uncached = |cfg: &Config, filters: &[Box<dyn Filter>]| -> Vec<Arc<Mutant>> {
        let cache = lock_recover(&cache);
        prepare_candidates(filters, mutants)
            .into_iter()
            .filter(|m| !is_cached(cfg, &cache, &files, &scope_prefix, &test_tree, m))
            .collect()
    };
    // The last baseline's deselection, when nothing that decides it changed:
    // the narrowing the baseline would reproduce, without running it.
    let dkey = deselection_key(cfg, &scope_prefix, &test_tree);
    let saved = lock_recover(&cache)
        .deselection(&dkey)
        .and_then(|d| narrow_to_baseline(cfg, d));
    let mut to_run = match &saved {
        Some(n) => uncached(n, &chain(n)?),
        None => uncached(cfg, &filters),
    };

    // Nothing will run: the baseline would only guard runs that don't happen.
    let own_baseline = if to_run.is_empty() {
        if cfg.exec.verify_baseline && !mutants.is_empty() {
            info!("every mutant is cached or filtered: skipping the baseline");
        }
        None
    } else {
        if let Some(ids) = selection_baseline_ids(cfg, &to_run) {
            info!(
                tests = ids.len(),
                "baseline runs only the tests covering the selected mutants"
            );
            if let Some(l) = runner.limits_mut() {
                l.baseline_ids = Some(ids);
            }
        }
        preflight_baseline(cfg, runner.as_mut(), mutants)?
    };
    let narrowed = if own_baseline.is_some() {
        let d = runner.baseline_deselection();
        // A selection's baseline saw only part of the suite: its deselection
        // would replace the whole suite's.
        if let Some(d) = d
            .as_ref()
            .filter(|d| cfg.sidecars.cache && cfg.select.is_none() && !d.deselected.is_empty())
        {
            lock_recover(&cache).remember_deselection(dkey, d.clone());
        }
        let narrowed = d.and_then(|d| narrow_to_baseline(cfg, &d));
        if let Some(n) = &narrowed {
            to_run = uncached(n, &chain(n)?);
        }
        narrowed
    } else {
        saved
    };
    if let Some(n) = &narrowed {
        filters = chain(n)?;
        runner = runner::build(n);
    }
    let cfg = narrowed.as_ref().unwrap_or(cfg);
    if let Some(bytes) = memory_cap_bytes(
        cfg.exec.max_memory,
        own_baseline.and_then(|_| runner::memory::children_peak_rss()),
    ) {
        info!(
            cap_mib = bytes >> 20,
            "per-mutant memory cap (--max-memory)"
        );
        if let Some(l) = runner.limits_mut() {
            l.mem_cap = Some(bytes);
        }
    }
    let baseline_wall =
        own_baseline.or_else(|| cfg.exec.baseline_secs.map(Duration::from_secs_f64));
    // Only the runner sees the budget. The cache scope and history hash keep
    // the configured `timeout_secs` + factor: the budget moves a little every
    // run and would otherwise miss the cache every time.
    if let Some(secs) = budgeted_timeout_secs(cfg, baseline_wall) {
        if let Some(l) = runner.limits_mut() {
            l.timeout = Duration::from_secs(secs);
        }
    }
    runner.prepare(&to_run)?;
    let equiv = if cfg.equiv_detect {
        Some(EquivPipeline::default_pipeline())
    } else {
        None
    };

    // Testing-phase wall-clock ceiling. Computed here — after baseline
    // verification and the source-hash pass — so the budget covers the
    // per-mutant testing phase only, matching the flag's documented scope.
    let deadline = compute_test_deadline(cfg);

    Ok(RunState {
        filters,
        runner,
        cache,
        files,
        equiv,
        scope_prefix,
        test_tree,
        deadline,
        stats: CacheStats {
            fully_cached: to_run.is_empty(),
            ..CacheStats::default()
        },
        killer_hits: Mutex::new(Vec::new()),
        flaky: crate::flaky::Flaky::load(&crate::flaky::path_beside(&cfg.sidecars.kill_order_path)),
        narrowed,
    })
}

/// `cfg` narrowed the way `--select-tests` narrows it, to the tests a green
/// baseline ran, when its pytest deselected some (`--deselect`, `-k`, `-m` in
/// the pytest args or `addopts`). A mutant only deselected tests cover then
/// skips as `selection` instead of exiting 5 ("no tests collected"). `None`
/// when nothing was deselected, there's no coverage to narrow, or
/// `--select-tests` already narrowed it.
fn narrow_to_baseline(cfg: &Config, d: &runner::Deselection) -> Option<Config> {
    if d.deselected.is_empty() || cfg.coverage.unselected.is_some() {
        return None;
    }
    let full = cfg.coverage.contexts.clone()?;
    info!(
        deselected = d.deselected.len(),
        "pytest deselected tests in the baseline; mutants only they cover are skipped \
         as `selection`"
    );
    Some(Config {
        coverage: CoverageConfig {
            contexts: Some(full.deselect(&d.deselected, &d.ran)),
            unselected: Some(full),
            ..cfg.clone().coverage
        },
        ..cfg.clone()
    })
}

/// The tests a `--mutant`/`--status` baseline runs: every test covering a
/// mutant that will run. A red test elsewhere can't touch these mutants, and a
/// kill by a red selected test is caught by the no-mutant kill confirmation.
/// `None` (the whole suite) without a selection or coverage, or when a mutant
/// has no covering tests (it runs the whole suite).
fn selection_baseline_ids(cfg: &Config, to_run: &[Arc<Mutant>]) -> Option<Vec<String>> {
    cfg.select.as_ref()?;
    let cov = cfg.coverage.contexts.as_ref()?;
    let mut ids = std::collections::BTreeSet::new();
    for m in to_run {
        ids.extend(cov.tests_for_mutant(m)?.iter().cloned());
    }
    Some(ids.into_iter().collect())
}

/// The mutants worth handing `Runner::prepare`: those the cheap filters
/// admit (sample, coverage, …) and no costly filter already remembers
/// rejecting. `--schemata` builds every prepared mutant into its schema, and
/// most never run. [`prepare`] also drops cache hits; the costly filters drop
/// a few more later, and those just sit in the schema unused. A filter error
/// admits, as in [`precheck`].
fn prepare_candidates(filters: &[Box<dyn Filter>], mutants: &[Arc<Mutant>]) -> Vec<Arc<Mutant>> {
    mutants
        .iter()
        .filter(|m| {
            filters.iter().all(|f| {
                if f.costly() {
                    f.cached_verdict(m) != Some(false)
                } else {
                    f.admits(m).unwrap_or(true)
                }
            })
        })
        .cloned()
        .collect()
}

/// Every mutant generated this run, in the forms a `--mutant` selector may
/// name it.
fn select_candidates(
    mutants: &[Arc<Mutant>],
    files: &FileArtifacts,
) -> Vec<filter::select::Candidate> {
    mutants
        .iter()
        .map(|m| filter::select::Candidate {
            id: m.id.clone(),
            rel: m.relative_id(&files.root),
            key: m.relative_key(&files.root),
            abs_key: m.key.clone(),
            describe: m.describe(),
        })
        .collect()
}

/// Whether [`evaluate_admitted`] would serve `mutant` from the cache (a full
/// or killer hit) without running it. Never for a `--mutant`/`--status` run:
/// an explicit re-run must run.
fn is_cached(
    cfg: &Config,
    cache: &Cache,
    files: &FileArtifacts,
    scope_prefix: &str,
    test_tree: &TestTree,
    mutant: &Mutant,
) -> bool {
    if cfg.select.is_some() {
        return false;
    }
    let Some(hash) = mutant_identity_hash(
        cfg,
        mutant,
        &files.hashes,
        &files.scope_maps,
        files.cov.as_ref(),
    ) else {
        return false;
    };
    let scope = compute_mutant_scope(scope_prefix, cfg, test_tree, mutant);
    let key = mutant.relative_key(&files.root);
    cache.lookup_entry(&key, &hash, &scope).is_some()
        || cache
            .lookup_killer(&key, &hash, |t| {
                compute_killer_scope(scope_prefix, cfg, test_tree, mutant, t)
            })
            .is_some()
}

/// Fold the tests seen to flake this run (by the runner and by the engine's
/// own re-checks) into `.fermut/flaky.json`, and log the re-checks. Advisory:
/// a failed write only forfeits the next run's re-checks.
fn save_flakes(cfg: &Config, ctx: &EvalCtx) {
    ctx.flaky.add(ctx.runner.take_flakes());
    let path = crate::flaky::path_beside(&cfg.sidecars.kill_order_path);
    if let Err(e) = ctx.flaky.save(&path) {
        warn!(path = %path.display(), error = %e, "failed to save flaky tests");
    }
    let rechecked = ctx.stats.flaky_rechecked.load(Ordering::Relaxed);
    if rechecked > 0 {
        let unreproduced = ctx.stats.flaky_unreproduced.load(Ordering::Relaxed);
        info!(
            rechecked,
            unreproduced,
            "flaky killers: {rechecked} kills re-checked, {unreproduced} didn't happen again"
        );
    }
}

/// Post-testing wrap-up: warn on a budget-truncated run, report cache
/// integrity, fold learned kills into the kill-order sidecar, then build the
/// [`Report`] and (optionally) append the history entry the trend/gate read.
fn persist(
    cfg: &Config,
    started: Instant,
    runner: &dyn Runner,
    cache: &Mutex<Cache>,
    stats: &CacheStats,
    deadline: Option<Instant>,
    outcomes: Vec<MutantOutcome>,
) -> (Report, Option<HistoryEntry>) {
    // Surface the budget cutoff so a partial run reads as partial, not as a
    // clean pass over the whole catalogue. Mirrors the `--sample` floor note:
    // the skipped mutants are excluded from the score denominator, so without
    // this line a time-boxed run looks indistinguishable from a full one.
    if deadline.is_some() {
        let budget_skipped = outcomes
            .iter()
            .filter(|o| matches!(o, MutantOutcome::Skipped { filter, .. } if filter == TIME_BUDGET_FILTER))
            .count();
        if budget_skipped > 0 {
            warn!(
                budget_skipped,
                max_time_secs = cfg.exec.max_time_secs,
                "--max-time budget exhausted: {budget_skipped} mutant(s) not tested \
                 (recorded as skipped/`{TIME_BUDGET_FILTER}`, excluded from the score)"
            );
        }
    }

    summarize_integrity(cfg, cache, stats);

    // Smart ordering: fold the kills learned this run into the kill-order
    // sidecar so the next run puts proven killers first. Advisory — a write
    // failure just forfeits the speedup, never the run.
    if cfg.smart_order {
        let records = runner.take_kill_records();
        if !records.is_empty() {
            let mut ko = crate::kill_order::KillOrder::load(&cfg.sidecars.kill_order_path);
            ko.apply(&records);
            if let Err(e) = ko.save(&cfg.sidecars.kill_order_path) {
                warn!(path = %cfg.sidecars.kill_order_path.display(), error = %e, "failed to save kill-order");
            }
        }
    }

    // Kill-set recording (higher-order-mutant experiment): drain the per-mutant
    // kill-sets the runner captured and write them as JSONL. Observational — a
    // write failure warns but never sinks the run.
    if let Some(path) = &cfg.record_kill_sets {
        let records = runner.take_kill_sets();
        match crate::runner::kill_sets::write_jsonl(path, &records) {
            Ok(()) => info!(
                path = %path.display(),
                count = records.len(),
                "wrote per-mutant kill-sets"
            ),
            Err(e) => warn!(path = %path.display(), error = %e, "failed to write kill-sets"),
        }
    }

    let mut report = Report::new(outcomes);
    report.shard = cfg
        .shard
        .map(|(index, total)| crate::report::Shard { index, total });
    report.dominator_score = dominator_score(cfg, &report.outcomes);
    report.config_hash = Some(crate::history::universe_hash(cfg));
    report.duration_ms = u64::try_from(started.elapsed().as_millis()).ok();
    report.coverage_selection = Some(cfg.coverage.contexts.is_some());
    report.env = Some(crate::report::env::RunEnv::capture(cfg));
    // Observational, like history: a git failure warns, never sinks the run.
    match crate::filter::diff::anchor(cfg)
        .map(|c| c.and_then(|c| crate::report::suppressions::added(&c, &cfg.source_root)))
    {
        Some(Ok(s)) => report.suppressions = s,
        Some(Err(e)) => warn!(error = %e, "could not list suppressions the diff adds"),
        None => {}
    }

    let entry = if cfg.sidecars.history {
        let hash = crate::history::config_hash(cfg);
        let entry =
            HistoryEntry::from_report(&report, &cfg.source_root, report.duration_ms, Some(hash));
        if let Err(e) = crate::history::append(&cfg.sidecars.history_path, &entry) {
            // Never let history-log IO sink the run — `fermut run` already
            // has a final report; trend tracking is observational. The
            // entry still flows back to the caller so the regression gate
            // and trend block compare against the run that actually
            // happened, not against whatever the file happens to hold.
            warn!(path = %cfg.sidecars.history_path.display(), error = %e, "failed to append history entry");
        }
        Some(entry)
    } else {
        None
    };

    (report, entry)
}

/// Dominator score from `.fermut/dominators.json`, when one exists and still
/// describes this run. Advisory: a missing store is silent, a stale or broken
/// one logs why at debug/warn level and leaves the score out.
fn dominator_score(cfg: &Config, outcomes: &[MutantOutcome]) -> Option<f64> {
    let store = match crate::subsume::DominatorStore::load(&cfg.sidecars.dominators_path) {
        Ok(Some(store)) => store,
        Ok(None) => return None,
        Err(e) => {
            warn!(path = %cfg.sidecars.dominators_path.display(), error = %e, "ignoring dominator store");
            return None;
        }
    };
    match crate::subsume::report_dominator_score(&store, outcomes) {
        Ok(score) => score,
        Err(reason) => {
            debug!(path = %cfg.sidecars.dominators_path.display(), %reason, "dominator store is stale; no dominator_score");
            None
        }
    }
}

/// Parallel evaluate: build the worker pool and progress bar, then fan out
/// `evaluate` over every mutant. `ctx` carries the read-only per-run state.
fn evaluate_all(
    cfg: &Config,
    ctx: &EvalCtx,
    mutants: &[Arc<Mutant>],
) -> Result<Vec<MutantOutcome>> {
    evaluate_all_with(cfg, mutants, |m| evaluate(ctx, m))
}

/// [`evaluate_all`] with a custom per-mutant step: parallel, in input order,
/// with the progress bar.
fn evaluate_all_with(
    cfg: &Config,
    mutants: &[Arc<Mutant>],
    step: impl Fn(&Arc<Mutant>) -> MutantOutcome + Sync,
) -> Result<Vec<MutantOutcome>> {
    let progress = make_progress_bar(mutants.len() as u64);
    let pool = build_pool(cfg.jobs)?;
    let outcomes: Vec<MutantOutcome> = pool.install(|| {
        // One mutant per rayon task: a default split hands each thread a
        // contiguous range it runs to the end, unstealable. Mutant cost is
        // clumpy (skips are free, a file's survivors slow), so one heavy
        // range left a single worker grinding alone — `--select-tests` on
        // pyjwt spent 78 of 128 s with one pytest running. Per-item tasks
        // cost nothing next to a ~300 ms pytest spawn.
        mutants
            .par_iter()
            .with_max_len(1)
            .map(|m| {
                let outcome = step(m);
                if let Some(pb) = &progress {
                    pb.inc(1);
                }
                outcome
            })
            .collect()
    });
    if let Some(pb) = &progress {
        pb.finish_and_clear();
    }
    Ok(outcomes)
}

/// Persist the cache and log a one-line end-of-run integrity summary so users
/// (and CI log scrapers) see the outcome without grepping every `warn!` line.
/// A non-zero `dropped_on_load` is the signal that someone fed us a tampered
/// or stale cache. No-op when caching is disabled.
fn summarize_integrity(cfg: &Config, cache: &Mutex<Cache>, stats: &CacheStats) {
    if !cfg.sidecars.cache {
        return;
    }
    let guard = lock_recover(cache);
    let dropped = guard.dropped_on_load();
    let entries = guard.len();
    if let Err(e) = guard.save(&cfg.sidecars.cache_path) {
        warn!(path = %cfg.sidecars.cache_path.display(), error = %e, "failed to save cache");
    }
    let full = stats.full_hits.load(Ordering::Relaxed);
    let killer = stats.killer_hits.load(Ordering::Relaxed);
    let audited = stats.audited.load(Ordering::Relaxed);
    let audit_dropped = stats.dropped.load(Ordering::Relaxed);
    let misses = stats.misses.load(Ordering::Relaxed);
    let deltas = stats.delta_hits.load(Ordering::Relaxed);
    let delta_tests = stats.delta_tests.load(Ordering::Relaxed);
    let delta_full = stats.delta_full_tests.load(Ordering::Relaxed);
    let delta_audited = stats.delta_audited.load(Ordering::Relaxed);
    let delta_disagreed = stats.delta_disagreed.load(Ordering::Relaxed);
    let full_audited = stats.full_audited.load(Ordering::Relaxed);
    let full_disagreed = stats.full_disagreed.load(Ordering::Relaxed);
    info!(
        entries,
        dropped_on_load = dropped,
        full_hits = full,
        full_audited,
        full_disagreed,
        killer_hits = killer,
        audited,
        audit_dropped,
        survivor_deltas = deltas,
        delta_tests,
        delta_full_tests = delta_full,
        delta_audited,
        delta_disagreed,
        misses,
        "cache: {full} full hits ({full_audited} audited, {full_disagreed} \
         disagreed), {killer} killer hits, {audited} audited \
         ({audit_dropped} dropped), {deltas} survivor deltas ({delta_tests} of \
         {delta_full} tests run, {delta_audited} audited, {delta_disagreed} \
         disagreed), {misses} misses"
    );
}

/// Read-only, per-run context shared by every `evaluate` call. Built once
/// before the per-mutant fan-out (only `mutant` varies across calls), so the
/// hot loop passes one reference instead of ten identical arguments.
struct EvalCtx<'a> {
    cfg: &'a Config,
    filters: &'a [Box<dyn Filter>],
    runner: &'a dyn Runner,
    cache: &'a Mutex<Cache>,
    file_hashes: &'a HashMap<PathBuf, String>,
    scope_maps: &'a HashMap<PathBuf, ScopeMap>,
    /// Per-test executed-code digests for the `coverage` cache mode.
    cov_identity: Option<&'a CovIdentity>,
    /// Project root, for [`Mutant::relative_key`].
    root: &'a Path,
    scope_prefix: &'a str,
    test_tree: &'a TestTree,
    equiv: Option<&'a EquivPipeline>,
    file_sources: &'a HashMap<PathBuf, String>,
    /// Testing-phase wall-clock ceiling. Identical for every mutant in the
    /// run; a mutant reaching `evaluate` past it is a cheap `time-budget` skip.
    deadline: Option<Instant>,
    stats: &'a CacheStats,
    /// Killer hits served this run, for [`audit_killer_hits`].
    killer_hits: &'a Mutex<Vec<KillerHit>>,
    /// Tests known to flake: a fresh kill by one is re-checked
    /// ([`audit::reproduce_flaky_kill`]).
    flaky: &'a crate::flaky::Flaky,
}

fn evaluate(ctx: &EvalCtx, mutant: &Arc<Mutant>) -> MutantOutcome {
    precheck(ctx, mutant).unwrap_or_else(|| evaluate_admitted(ctx, mutant))
}

/// The time budget and the filter chain: `Some(skipped)` when `mutant` must
/// not be tested, `None` when it is admitted.
fn precheck(ctx: &EvalCtx, mutant: &Arc<Mutant>) -> Option<MutantOutcome> {
    // Testing-phase budget: past the deadline every remaining mutant is a
    // `time-budget` skip, so the wall-clock ceiling holds. The cheap filters
    // still run first: a mutant another shard owns, or no test covers, was
    // never going to be tested, and calling it `time-budget` makes merge count
    // it as untested work for a leftover wave. The costly ones (ty, the
    // dominant per-mutant cost) are what the budget skips. In-flight mutants
    // that passed this check already run to completion.
    let out_of_time = ctx.deadline.is_some_and(|d| Instant::now() >= d);
    let budget_skip = || Some(MutantOutcome::skipped(mutant.clone(), TIME_BUDGET_FILTER));

    // Filter chain first — skip decisions depend on current filter config,
    // so we can't satisfy them from cache.
    for f in ctx.filters {
        if out_of_time && f.costly() {
            return budget_skip();
        }
        match f.admits(mutant) {
            Ok(true) => continue,
            Ok(false) => return Some(MutantOutcome::skipped(mutant.clone(), f.name())),
            Err(e) => {
                warn!(filter = f.name(), error = %e, "filter errored; admitting mutant");
            }
        }
    }
    if out_of_time {
        return budget_skip();
    }
    None
}

/// Cache lookup, then a real run, for a mutant the filter chain admitted.
fn evaluate_admitted(ctx: &EvalCtx, mutant: &Arc<Mutant>) -> MutantOutcome {
    let scope = compute_mutant_scope(ctx.scope_prefix, ctx.cfg, ctx.test_tree, mutant);
    let identity_hash = mutant_identity_hash(
        ctx.cfg,
        mutant,
        ctx.file_hashes,
        ctx.scope_maps,
        ctx.cov_identity,
    );
    let key = mutant.relative_key(ctx.root);

    // A `--mutant`/`--status` run skips the lookup but still records.
    if let Some(hash) = identity_hash.as_ref().filter(|_| ctx.cfg.select.is_none()) {
        let cached = lock_recover(ctx.cache).lookup_entry(&key, hash, &scope);
        if let Some((cached, checked)) = cached {
            // The key survives edits that move the mutant (see `Mutant::key`),
            // so the stored outcome may carry an old line and range: report
            // the mutant as it is now, and classify against today's source.
            let cached = cached.rebind(mutant.clone());
            ctx.stats.full_hits.fetch_add(1, Ordering::Relaxed);
            // Translate the cached verdict against the current detector
            // setting before returning. The cache stores the post-equiv
            // outcome and an `equiv_checked` marker, so the common warm path
            // is a pure Survived↔Equivalent flip (no pipeline, no CPython
            // subprocess). `remap_cached_outcome` only pays the classify cost
            // once — for a `Survived` cached by a detector-off run — and
            // rewrites the entry so the next warm run skips it. Lets
            // `--no-equiv-detect` toggle take effect without busting the
            // cache. Detector rule changes are *not* covered — those need a
            // scope-prefix bump.
            let (outcome, rewrite) =
                remap_cached_outcome(cached, checked, ctx.equiv, ctx.file_sources);
            if audit::picks_full_hit(ctx, &key) {
                if let Some(fresh) =
                    audit::audit_full_hit(ctx, mutant, &outcome, &key, hash, &scope)
                {
                    return fresh;
                }
            }
            if let Some(new_checked) = rewrite {
                // Only a `Survived` is ever rewritten, so no killer scope.
                lock_recover(ctx.cache).insert_checked(
                    key.clone(),
                    hash.clone(),
                    scope.clone(),
                    outcome.clone(),
                    new_checked,
                    None,
                    survivor_basis(ctx.scope_prefix, ctx.cfg, ctx.test_tree, mutant),
                );
            }
            return outcome;
        }
        // Full key missed (typically: some covering test file changed). A
        // cached kill survives if the test that killed it is unchanged and
        // still covers the mutant — an edit elsewhere can't un-kill it. The
        // entry keeps its old `scope`, so the next run takes this path again
        // until the mutant is re-run.
        let killer_hit = lock_recover(ctx.cache).lookup_killer(&key, hash, |t| {
            compute_killer_scope(ctx.scope_prefix, ctx.cfg, ctx.test_tree, mutant, t)
        });
        if let Some((outcome, killer)) = killer_hit {
            ctx.stats.killer_hits.fetch_add(1, Ordering::Relaxed);
            lock_recover(ctx.killer_hits).push(KillerHit {
                mutant: mutant.clone(),
                killer,
            });
            return outcome.rebind(mutant.clone());
        }
        // A cached survivor whose covering tests changed: every test it
        // passed before still passes, so run only the new or changed ones.
        if let Some(outcome) = survivor_delta(ctx, mutant, &key, hash, &scope) {
            return outcome;
        }
        ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
    }

    run_and_cache(ctx, mutant, key, scope, identity_hash)
}

/// Run `mutant` for real, remap it through the equiv detector, and cache the
/// verdict under `(identity_hash, scope)` — plus the killer scope when the
/// runner named the killing test.
fn run_and_cache(
    ctx: &EvalCtx,
    mutant: &Arc<Mutant>,
    key: String,
    scope: String,
    identity_hash: Option<String>,
) -> MutantOutcome {
    let outcome = ctx
        .runner
        .run(mutant)
        .unwrap_or_else(|e| MutantOutcome::error(mutant.clone(), e.to_string()));
    let outcome = audit::reproduce_flaky_kill(ctx, mutant, outcome);
    record(ctx, mutant, key, scope, identity_hash, outcome)
}

/// Remap a fresh `outcome` through the equiv detector and cache it under
/// `(key, identity_hash, scope)`, with the killer scope for a kill and the
/// survivor basis for a survivor.
fn record(
    ctx: &EvalCtx,
    mutant: &Arc<Mutant>,
    key: String,
    scope: String,
    identity_hash: Option<String>,
    outcome: MutantOutcome,
) -> MutantOutcome {
    let outcome = maybe_remap_equivalent(outcome, ctx.equiv, ctx.file_sources);

    if let Some(hash) = identity_hash {
        let killer_scope = outcome.killer().and_then(|t| {
            compute_killer_scope(ctx.scope_prefix, ctx.cfg, ctx.test_tree, mutant, t)
        });
        let basis = matches!(
            outcome,
            MutantOutcome::Survived { .. } | MutantOutcome::Equivalent { .. }
        )
        .then(|| survivor_basis(ctx.scope_prefix, ctx.cfg, ctx.test_tree, mutant))
        .flatten();
        // A detector-on run classified any surviving mutant just above, so
        // the stored outcome is already post-equiv — mark it checked so warm
        // runs never re-classify it. A detector-off run leaves it unchecked.
        lock_recover(ctx.cache).insert_checked(
            key,
            hash,
            scope,
            outcome.clone(),
            ctx.equiv.is_some(),
            killer_scope,
            basis,
        );
    }

    outcome
}

/// Translate cached outcomes against the current detector setting.
///
/// - Detector enabled + cached `Survived` proved equivalent → `Equivalent`.
/// - Detector disabled + cached `Equivalent` → demoted back to `Survived`.
///   Required so toggling `--no-equiv-detect` mid-cache reflects the user's
///   intent; the original verdict was a derivation, not a runner observation.
/// - All other shapes pass through.
///
/// `LikelyEquivalent` verdicts are *not* auto-applied — they need a human
/// to inspect and add an inline-ignore marker.
fn maybe_remap_equivalent(
    outcome: MutantOutcome,
    equiv: Option<&EquivPipeline>,
    file_sources: &HashMap<PathBuf, String>,
) -> MutantOutcome {
    let Some(pipeline) = equiv else {
        if let MutantOutcome::Equivalent { mutant, .. } = outcome {
            return MutantOutcome::survived(mutant);
        }
        return outcome;
    };
    classify_survivor(pipeline, outcome, file_sources)
}

/// Run the equivalence pipeline on a `Survived` outcome, promoting it to
/// `Equivalent` only on a `ProvablyEquivalent` verdict. Non-`Survived`
/// outcomes pass through untouched. This is the one place that calls
/// `pipeline.classify` — and thus the only place that can spawn the CPython
/// bytecode probe — so keeping its callers on the cold path (fresh run, or a
/// one-time reclassify of a detector-off cache entry) is what makes the warm
/// cache free of subprocess churn.
fn classify_survivor(
    pipeline: &EquivPipeline,
    outcome: MutantOutcome,
    file_sources: &HashMap<PathBuf, String>,
) -> MutantOutcome {
    let MutantOutcome::Survived { mutant, .. } = &outcome else {
        return outcome;
    };
    let Some(source) = file_sources.get(&mutant.file) else {
        return outcome;
    };
    match pipeline.classify(mutant, source) {
        EquivVerdict::ProvablyEquivalent {
            reason,
            source: src,
        } => MutantOutcome::equivalent(mutant.clone(), reason, src),
        _ => outcome,
    }
}

/// Translate a *cached* outcome against the current detector setting, using
/// the entry's `equiv_checked` marker to avoid re-running the pipeline.
///
/// Returns the outcome to report, plus `Some(new_equiv_checked)` when the
/// cache entry should be rewritten (and `None` when it should be left as-is).
///
/// - Detector off: demote a cached `Equivalent` back to `Survived`, pass
///   everything else. Never rewrites — the stored verdict stays valid for the
///   next detector-on run.
/// - Detector on, entry already `equiv_checked`: pure flip. A cached
///   `Survived` stays `Survived`, a cached `Equivalent` stays `Equivalent`.
///   No `classify` call, no subprocess — this is the hot warm-cache path.
/// - Detector on, cached `Survived` *not* yet checked (written by a
///   detector-off run, or a pre-marker fermut version): classify once, then
///   rewrite the entry marked checked so subsequent warm runs skip the probe.
fn remap_cached_outcome(
    outcome: MutantOutcome,
    equiv_checked: bool,
    equiv: Option<&EquivPipeline>,
    file_sources: &HashMap<PathBuf, String>,
) -> (MutantOutcome, Option<bool>) {
    let Some(pipeline) = equiv else {
        if let MutantOutcome::Equivalent { mutant, .. } = outcome {
            return (MutantOutcome::survived(mutant), None);
        }
        return (outcome, None);
    };
    if equiv_checked || !matches!(outcome, MutantOutcome::Survived { .. }) {
        return (outcome, None);
    }
    (
        classify_survivor(pipeline, outcome, file_sources),
        Some(true),
    )
}

/// Per-file artifacts for a run, keyed by source path. Built in one pass by
/// [`analyze_unique_files`].
#[derive(Default)]
struct FileArtifacts {
    /// Cache-key AST hash for every unique file (byte fallback on parse/utf-8
    /// failure). Always populated.
    hashes: HashMap<PathBuf, String>,
    /// Scope maps for the `scope` cache mode. Empty otherwise; files that fail
    /// to parse are absent (consumers fall back to the file hash).
    scope_maps: HashMap<PathBuf, ScopeMap>,
    /// Source text for the equiv detector, so classification doesn't re-read
    /// the file per mutant. Empty when equiv detection is off.
    sources: HashMap<PathBuf, String>,
    /// `coverage` cache mode with a coverage DB; `None` otherwise.
    cov: Option<CovIdentity>,
    /// Project root; cache keys are relative to it.
    root: PathBuf,
}

/// Read + parse each unique mutated file exactly once, deriving every per-file
/// artifact the run needs. Replaces three separate passes (`hash_unique_files`,
/// `build_scope_maps`, `load_unique_files`) that each re-read and re-parsed the
/// same files — 2–3× the IO and parse work. `want_scope`/`want_source` gate the
/// optional artifacts so a run that needs neither pays only for the hash.
fn analyze_unique_files(
    mutants: &[Arc<Mutant>],
    want_scope: bool,
    want_source: bool,
) -> FileArtifacts {
    let mut hashes = HashMap::new();
    let mut scope_maps = HashMap::new();
    let mut sources = HashMap::new();
    for m in mutants {
        if hashes.contains_key(&m.file) {
            continue;
        }
        let analysis = match ast_hash::analyze_file(&m.file, want_scope, want_source) {
            Ok(a) => a,
            Err(e) => {
                warn!(file = %m.file.display(), error = %e, "source read failed; cache disabled for this file");
                continue;
            }
        };
        hashes.insert(m.file.clone(), analysis.ast_hash);
        if want_scope {
            match analysis.scope_map {
                Some(map) => {
                    scope_maps.insert(m.file.clone(), map);
                }
                None => {
                    warn!(file = %m.file.display(), "scope-map parse failed; falling back to file hash for this file");
                }
            }
        }
        if want_source {
            match analysis.source {
                Some(s) => {
                    sources.insert(m.file.clone(), s);
                }
                None => {
                    warn!(file = %m.file.display(), "source not utf-8; equiv detector disabled for this file");
                }
            }
        }
    }
    FileArtifacts {
        hashes,
        scope_maps,
        sources,
        cov: None,
        root: PathBuf::new(),
    }
}

fn make_progress_bar(total: u64) -> Option<ProgressBar> {
    if !std::io::stderr().is_terminal() {
        return None;
    }
    let pb = ProgressBar::new(total);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.cyan} [{elapsed_precise}] [{bar:30.cyan/blue}] {pos}/{len} mutants",
        )
        .unwrap()
        .progress_chars("=>-"),
    );
    pb.set_draw_target(indicatif::ProgressDrawTarget::stderr());
    Some(pb)
}

/// Worker-thread stack size. rayon workers default to 2 MiB (vs the main
/// thread's 8 MiB), so recursive AST work — ruff's source-order walk and the
/// equivalent-mutant detector re-parsing a deeply-nested expression — can
/// overflow a worker stack on real-world files (e.g. more-itertools) while the
/// main-thread collection pass succeeds. Match the main thread at 8 MiB.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

fn build_pool(jobs: Option<usize>) -> Result<rayon::ThreadPool> {
    let mut builder = rayon::ThreadPoolBuilder::new();
    if let Some(j) = jobs {
        builder = builder.num_threads(j);
    }
    builder
        .stack_size(WORKER_STACK_BYTES)
        .thread_name(|i| format!("fermut-{i}"))
        .build()
        .context("building rayon pool")
}

#[cfg(test)]
mod tests;
