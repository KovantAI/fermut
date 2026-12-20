//! Top-level orchestration.
//!
//! Pipeline: **collect mutations → build filter chain → hash source files
//! once → parallel evaluate (filter chain → cache lookup → runner → cache
//! insert) → save cache → return `Report`**. Parallelism is rayon-driven; the
//! cache is shared via `Mutex<Cache>` (cheap because reads dominate).

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::ast_hash::{self, ScopeMap};
use crate::cache::{Cache, SurvivorBasis};
use crate::config::{CacheScope, Config, MemoryCap, RunnerKind};
use crate::cov_identity::CovIdentity;
use crate::equiv::{EquivPipeline, EquivVerdict};
use crate::filter::{self, Filter};
use crate::history::HistoryEntry;
use crate::mutator::{self, Mutant};
use crate::report::{MutantOutcome, Report};
use crate::runner::{self, Runner};
use crate::sync::lock_recover;
use crate::test_tree::TestTree;

pub mod probe;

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
    let Some(cov) = cfg.coverage.as_ref() else {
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
    if cfg.max_time_secs.is_some() {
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
    };
    let (mut outcomes, inferred) = if cfg.only_dominators {
        evaluate_with_dominators(cfg, &ctx, &mutants)?
    } else {
        (evaluate_all(cfg, &ctx, &mutants)?, Vec::new())
    };
    audit_killer_hits(cfg, &ctx, &mutants, &mut outcomes)?;
    let audit_failures = audit_inferred(cfg, &ctx, &mutants, &mut outcomes, inferred)?;
    crate::ledger::apply(&cfg.ledger_path, &state.files.root, &mut outcomes, true)?;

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
    let plan = crate::subsume::DominatorPlan::load(&cfg.dominators_path, files)?;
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

/// Re-run a sample of inferred kills against their killing test alone. A kill
/// that doesn't reproduce means the recorded kill-sets no longer describe the
/// suite (an edited test, a flaky one): the mutant is re-run fully, its real
/// outcome replaces the inferred one, and the failure is counted so `fermut
/// run` exits non-zero. Returns the number of failures.
fn audit_inferred(
    cfg: &Config,
    ctx: &EvalCtx,
    mutants: &[Arc<Mutant>],
    outcomes: &mut [MutantOutcome],
    inferred: Vec<KillerHit>,
) -> Result<usize> {
    let picked = sample_for_audit(inferred, cfg.inferred_audit_rate);
    if picked.is_empty() {
        return Ok(0);
    }
    if ctx.deadline.is_some_and(|d| Instant::now() >= d) {
        warn!(
            pending = picked.len(),
            "inferred-kill audit skipped: --max-time budget exhausted"
        );
        return Ok(0);
    }
    let pool = build_pool(cfg.jobs)?;
    let failed: Vec<MutantOutcome> = pool.install(|| {
        picked
            .par_iter()
            .filter_map(|hit| {
                let verdict = match ctx.runner.audit(&hit.mutant, &hit.killer) {
                    // The runner can't audit (unittest): nothing to compare.
                    Ok(None) => return None,
                    Ok(Some(v)) => v,
                    Err(e) => MutantOutcome::error(hit.mutant.clone(), e.to_string()),
                };
                if matches!(verdict, MutantOutcome::Killed { .. }) {
                    return None;
                }
                warn!(
                    mutant = %hit.mutant.id,
                    file = %hit.mutant.file.display(),
                    line = hit.mutant.line,
                    killer = %hit.killer,
                    audit = verdict.status_label(),
                    "inferred kill did not reproduce against its killing test; \
                     re-running the mutant (re-record kill-sets and re-run `fermut subsume`)"
                );
                Some(evaluate_admitted(ctx, &hit.mutant))
            })
            .collect()
    });
    let n = failed.len();
    for outcome in failed {
        if let Some(i) = mutants.iter().position(|m| m.id == outcome.mutant().id) {
            outcomes[i] = outcome;
        }
    }
    info!(audited = picked.len(), failed = n, "inferred-kill audit");
    Ok(n)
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
        matches!(cfg.cache_scope, CacheScope::Scope),
        cfg.equiv_detect,
    );
    files.root = crate::history::resolve_root(&cfg.source_root);
    if let (true, CacheScope::Coverage, Some(ctx)) = (cfg.cache, cfg.cache_scope, &cfg.coverage) {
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
    let cache = if cfg.cache {
        let mut c = Cache::load(&cfg.cache_path);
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
        if cfg.verify_baseline && !mutants.is_empty() {
            info!("every mutant is cached or filtered: skipping the baseline");
        }
        None
    } else {
        if let Some(ids) = selection_baseline_ids(cfg, &to_run) {
            info!(
                tests = ids.len(),
                "baseline runs only the tests covering the selected mutants"
            );
            runner.set_baseline_ids(ids);
        }
        preflight_baseline(cfg, runner.as_mut(), mutants)?
    };
    let narrowed = if own_baseline.is_some() {
        let d = runner.baseline_deselection();
        // A selection's baseline saw only part of the suite: its deselection
        // would replace the whole suite's.
        if let Some(d) = d
            .as_ref()
            .filter(|d| cfg.cache && cfg.select.is_none() && !d.deselected.is_empty())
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
        cfg.max_memory,
        own_baseline.and_then(|_| runner::memory::children_peak_rss()),
    ) {
        info!(
            cap_mib = bytes >> 20,
            "per-mutant memory cap (--max-memory)"
        );
        runner.set_memory_cap(bytes);
    }
    let baseline_wall = own_baseline.or_else(|| cfg.baseline_secs.map(Duration::from_secs_f64));
    // Only the runner sees the budget. The cache scope and history hash keep
    // the configured `timeout_secs` + factor: the budget moves a little every
    // run and would otherwise miss the cache every time.
    if let Some(secs) = budgeted_timeout_secs(cfg, baseline_wall) {
        runner.set_timeout(Duration::from_secs(secs));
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
        stats: CacheStats::default(),
        killer_hits: Mutex::new(Vec::new()),
        narrowed,
    })
}

/// Fingerprint of what decides the baseline's deselection: the pytest args
/// and run shape (`scope_prefix`), the tests tree, `PYTEST_ADDOPTS`, and every
/// pytest config file and `conftest.py` in the tests root's ancestors (where
/// pytest looks for `addopts` and root conftests).
fn deselection_key(cfg: &Config, scope_prefix: &str, test_tree: &TestTree) -> String {
    const CONFIGS: &[&str] = &[
        "pyproject.toml",
        "pytest.ini",
        ".pytest.ini",
        "setup.cfg",
        "tox.ini",
        "conftest.py",
    ];
    let mut h = Sha256::new();
    h.update(scope_prefix.as_bytes());
    h.update(b"|tests=");
    h.update(test_tree.whole().as_bytes());
    h.update(b"|addopts=");
    h.update(
        std::env::var("PYTEST_ADDOPTS")
            .unwrap_or_default()
            .as_bytes(),
    );
    let tests = cfg.tests_path();
    let tests = tests.canonicalize().unwrap_or(tests);
    for dir in tests.ancestors().skip(1) {
        for name in CONFIGS {
            let path = dir.join(name);
            if let Ok(body) = std::fs::read(&path) {
                h.update(b"|");
                h.update(path.as_os_str().as_encoded_bytes());
                h.update(b"=");
                h.update(Sha256::digest(&body));
            }
        }
    }
    hex::encode(h.finalize())
}

/// `cfg` narrowed the way `--select-tests` narrows it, to the tests a green
/// baseline ran, when its pytest deselected some (`--deselect`, `-k`, `-m` in
/// the pytest args or `addopts`). A mutant only deselected tests cover then
/// skips as `selection` instead of exiting 5 ("no tests collected"). `None`
/// when nothing was deselected, there's no coverage to narrow, or
/// `--select-tests` already narrowed it.
fn narrow_to_baseline(cfg: &Config, d: &runner::Deselection) -> Option<Config> {
    if d.deselected.is_empty() || cfg.coverage_unselected.is_some() {
        return None;
    }
    let full = cfg.coverage.clone()?;
    info!(
        deselected = d.deselected.len(),
        "pytest deselected tests in the baseline; mutants only they cover are skipped \
         as `selection`"
    );
    Some(Config {
        coverage: Some(full.deselect(&d.deselected, &d.ran)),
        coverage_unselected: Some(full),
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
    let cov = cfg.coverage.as_ref()?;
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
                max_time_secs = cfg.max_time_secs,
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
            let mut ko = crate::kill_order::KillOrder::load(&cfg.kill_order_path);
            ko.apply(&records);
            if let Err(e) = ko.save(&cfg.kill_order_path) {
                warn!(path = %cfg.kill_order_path.display(), error = %e, "failed to save kill-order");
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
    report.coverage_selection = Some(cfg.coverage.is_some());
    report.env = Some(crate::report::env::RunEnv::capture(cfg));
    // Observational, like history: a git failure warns, never sinks the run.
    match crate::filter::diff::anchor(cfg)
        .map(|c| c.and_then(|c| crate::report::suppressions::added(&c, &cfg.source_root)))
    {
        Some(Ok(s)) => report.suppressions = s,
        Some(Err(e)) => warn!(error = %e, "could not list suppressions the diff adds"),
        None => {}
    }

    let entry = if cfg.history {
        let hash = crate::history::config_hash(cfg);
        let entry =
            HistoryEntry::from_report(&report, &cfg.source_root, report.duration_ms, Some(hash));
        if let Err(e) = crate::history::append(&cfg.history_path, &entry) {
            // Never let history-log IO sink the run — `fermut run` already
            // has a final report; trend tracking is observational. The
            // entry still flows back to the caller so the regression gate
            // and trend block compare against the run that actually
            // happened, not against whatever the file happens to hold.
            warn!(path = %cfg.history_path.display(), error = %e, "failed to append history entry");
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
    let store = match crate::subsume::DominatorStore::load(&cfg.dominators_path) {
        Ok(Some(store)) => store,
        Ok(None) => return None,
        Err(e) => {
            warn!(path = %cfg.dominators_path.display(), error = %e, "ignoring dominator store");
            return None;
        }
    };
    match crate::subsume::report_dominator_score(&store, outcomes) {
        Ok(score) => score,
        Err(reason) => {
            debug!(path = %cfg.dominators_path.display(), %reason, "dominator store is stale; no dominator_score");
            None
        }
    }
}

/// Pre-flight: confirm the unmutated suite is green before spending time
/// mutating. A red suite makes every covered mutant exit non-zero, which the
/// runner counts as "killed" — yielding a confidently-wrong score near 100%.
/// No-op when there's nothing to mutate or the user opted out.
/// Returns how long the green suite's test process ran (`None` when the
/// baseline didn't run). Under `--no-verify-baseline` it runs the capped
/// [`probe_baseline`] instead, which never fails the run.
fn preflight_baseline(
    cfg: &Config,
    runner: &mut dyn Runner,
    mutants: &[Arc<Mutant>],
) -> Result<Option<Duration>> {
    if mutants.is_empty() {
        return Ok(None);
    }
    if !cfg.verify_baseline {
        return probe_baseline(cfg, runner);
    }
    info!("verifying baseline: running the unmutated test suite");
    match runner.baseline()? {
        runner::BaselineStatus::Passed { wall } => {
            info!("baseline suite is green");
            Ok(Some(wall))
        }
        runner::BaselineStatus::Failed { output } | runner::BaselineStatus::TimedOut { output } => {
            Err(anyhow::anyhow!(
                "baseline test suite is not green — aborting before mutation.\n\n\
             A failing or erroring suite makes every covered mutant exit \
             non-zero, which fermut counts as \"killed\", producing a \
             falsely high mutation score. Fix the suite (run your tests \
             until they pass) or, if you accept the risk, re-run with \
             --no-verify-baseline.\n\n\
             If the same tests pass when you run them yourself, fermut's \
             copy of the project broke them: please report it at {}. The \
             copy leaves out gitignored directories and gitignored files \
             outside Python packages, so a test that reads one of those \
             fails only here.{}\n\n\
             Common causes: {}\n\n\
             --- test output (tail) ---\n{output}",
                crate::ISSUES_URL,
                if cfg.private_home {
                    "\n\nfermut runs tests with a private, empty HOME, so a suite \
                 that reads ~/.gitconfig, credentials or caches under your \
                 home fails here; --no-private-home (private_home = false) \
                 keeps your real home."
                } else {
                    ""
                },
                crate::TROUBLESHOOTING_URL,
            ))
        }
    }
}

/// The unmutated suite, run only to size the `--timeout-factor` budget when
/// verification is off (`--no-verify-baseline`, as in the GitHub Action). The
/// budget is capped at `--timeout`, so it only tightens for a suite under
/// [`probe_cap`]; the run is stopped there and the mutants keep the flat
/// `--timeout`, as they did before the probe existed. A red suite only warns:
/// verification was turned off. Skipped when `--baseline-secs` already gives
/// the time or no factor is set.
fn probe_baseline(cfg: &Config, runner: &mut dyn Runner) -> Result<Option<Duration>> {
    let Some(cap) = cfg
        .timeout_factor
        .filter(|_| cfg.baseline_secs.is_none())
        .and_then(|f| probe_cap(cfg.timeout_secs, f))
    else {
        return Ok(None);
    };
    info!(
        cap_secs = format!("{:.1}", cap.as_secs_f64()),
        "sizing per-mutant timeouts: running the unmutated suite (capped, --no-verify-baseline)"
    );
    runner.set_baseline_timeout(cap);
    let status = runner.baseline()?;
    runner.set_baseline_timeout(Duration::from_secs(cfg.baseline_timeout_secs));
    Ok(match status {
        runner::BaselineStatus::Passed { wall } => Some(wall),
        runner::BaselineStatus::TimedOut { .. } => {
            info!(
                timeout_secs = cfg.timeout_secs,
                "the suite runs longer than {:.1}s, so --timeout-factor can't tighten \
                 the per-mutant timeout: keeping --timeout",
                cap.as_secs_f64()
            );
            None
        }
        runner::BaselineStatus::Failed { output } => {
            warn!(
                "the unmutated suite is not green (--no-verify-baseline): keeping the flat \
                 --timeout. A red suite scores mutants killed that nothing detects.\n\
                 --- test output (tail) ---\n{output}"
            );
            None
        }
    })
}

/// Longest suite the `--timeout-factor` budget can still tighten:
/// `factor × wall + floor < timeout` ⇔ `wall < (timeout − floor) / factor`.
/// `None` below a second: not worth a run.
fn probe_cap(timeout_secs: u64, factor: f64) -> Option<Duration> {
    let secs = (timeout_secs as f64 - BUDGET_FLOOR_SECS) / factor;
    (secs >= 1.0).then(|| Duration::from_secs_f64(secs))
}

/// Fixed part of the `--timeout-factor` budget: interpreter start, imports and
/// collection that a tiny suite's wall time barely reflects, plus slack for
/// running beside other workers. ponytail: a constant (PIT and Stryker use
/// 4–5 s too); make it configurable if a project needs more.
const BUDGET_FLOOR_SECS: f64 = 5.0;

/// Per-mutant timeout under `--timeout-factor`: `factor × baseline + floor`,
/// rounded up to whole seconds and never above `ceiling`
/// ([`Config::timeout_ceiling_secs`]: an explicit `--timeout`, else
/// `--baseline-timeout`; the default `--timeout` doesn't cut a budget the
/// baseline says a full re-run needs).
/// The baseline ran the whole suite alone; a mutant may rerun all of it beside
/// other workers, hence the factor floor of 2 in `build_config`.
fn budget_timeout_secs(ceiling: u64, factor: f64, baseline: Duration) -> u64 {
    let budget = (factor * baseline.as_secs_f64() + BUDGET_FLOOR_SECS).ceil() as u64;
    budget.min(ceiling)
}

/// The `--timeout-factor` budget for the runner. `None` without a factor or a
/// baseline wall time to scale.
fn budgeted_timeout_secs(cfg: &Config, baseline_wall: Option<Duration>) -> Option<u64> {
    let (Some(factor), Some(wall)) = (cfg.timeout_factor, baseline_wall) else {
        return None;
    };
    let secs = budget_timeout_secs(cfg.timeout_ceiling_secs(), factor, wall);
    info!(
        baseline_secs = format!("{:.1}", wall.as_secs_f64()),
        timeout_secs = secs,
        "per-mutant timeout sized from the baseline (--timeout-factor)"
    );
    Some(secs)
}

/// The per-mutant memory cap, if any. Auto needs `peak`, the baseline's peak
/// RSS — only measured on Linux, after a baseline fermut ran itself.
fn memory_cap_bytes(cap: MemoryCap, peak: Option<u64>) -> Option<u64> {
    match cap {
        MemoryCap::Off => None,
        MemoryCap::Bytes(b) => Some(b),
        MemoryCap::Auto => peak.map(runner::memory::auto_cap),
    }
}

/// Testing-phase wall-clock ceiling from `--max-time`. `None` when unset.
/// Called after baseline verification and the source-hash pass so the budget
/// covers the per-mutant testing phase only, matching the flag's scope.
fn compute_test_deadline(cfg: &Config) -> Option<Instant> {
    cfg.max_time_secs
        .map(|secs| Instant::now() + Duration::from_secs(secs))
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
    if !cfg.cache {
        return;
    }
    let guard = lock_recover(cache);
    let dropped = guard.dropped_on_load();
    let entries = guard.len();
    if let Err(e) = guard.save(&cfg.cache_path) {
        warn!(path = %cfg.cache_path.display(), error = %e, "failed to save cache");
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
    info!(
        entries,
        dropped_on_load = dropped,
        full_hits = full,
        killer_hits = killer,
        audited,
        audit_dropped,
        survivor_deltas = deltas,
        delta_tests,
        delta_full_tests = delta_full,
        delta_audited,
        delta_disagreed,
        misses,
        "cache: {full} full hits, {killer} killer hits, {audited} audited \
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

/// The covering tests a survivor's verdict rests on (see
/// [`SurvivorBasis`]), when they are known precisely: coverage contexts name
/// them and every one's file can be fingerprinted (the same conditions as
/// [`scoped_test_fingerprint`]). `None` otherwise — no delta then.
fn survivor_basis(
    prefix: &str,
    cfg: &Config,
    tree: &TestTree,
    mutant: &Mutant,
) -> Option<SurvivorBasis> {
    let cov = cfg.coverage.as_ref()?;
    let ids = cov.tests_for_mutant(mutant)?;
    let mut files = std::collections::BTreeMap::new();
    for id in ids {
        let unit = crate::cache::test_unit(id);
        if !files.contains_key(unit) {
            let fp = scoped_test_fingerprint(
                cfg,
                tree,
                cov.node_root(),
                std::slice::from_ref(id),
                true,
            )?;
            files.insert(unit.to_string(), fp);
        }
    }
    Some(SurvivorBasis {
        prefix: prefix.to_string(),
        tests: ids.iter().cloned().collect(),
        files,
    })
}

/// Seed for the survivor-delta audit sample (see [`survivor_delta`]).
const DELTA_AUDIT_SEED: u64 = 0xde17_a5ed;

/// Re-check a cached survivor against only the covering tests that are new or
/// changed since its verdict. `None` when there is no usable cached survivor,
/// the run shape changed, or the runner can't select tests: the caller then
/// runs the mutant fully.
///
/// A survivor passed every covering test; an unchanged test still passes and a
/// removed one can't kill it. The delta runs new tests without the old ones
/// before them, so an order-dependent kill can be missed: a deterministic
/// sample (`--cache-audit-rate`, and the first delta of each run) also runs
/// against every covering test, and that verdict stands.
fn survivor_delta(
    ctx: &EvalCtx,
    mutant: &Arc<Mutant>,
    key: &str,
    hash: &str,
    scope: &str,
) -> Option<MutantOutcome> {
    // Recording needs every covering test's verdict, not a subset.
    if ctx.cfg.record_kill_sets.is_some() {
        return None;
    }
    let (cached, checked, old) = lock_recover(ctx.cache).lookup_survivor(key, hash)?;
    let current = survivor_basis(ctx.scope_prefix, ctx.cfg, ctx.test_tree, mutant)?;
    if current.prefix != old.prefix {
        return None;
    }
    let delta = current.delta_from(&old);
    let full = current.tests.len();

    if delta.is_empty() {
        // Covering tests only went away: everything left already passed.
        let cached = cached.rebind(mutant.clone());
        let (outcome, rewrite) = remap_cached_outcome(cached, checked, ctx.equiv, ctx.file_sources);
        ctx.stats.delta_hits.fetch_add(1, Ordering::Relaxed);
        ctx.stats
            .delta_full_tests
            .fetch_add(full, Ordering::Relaxed);
        lock_recover(ctx.cache).insert_checked(
            key.to_string(),
            hash.to_string(),
            scope.to_string(),
            outcome.clone(),
            rewrite.unwrap_or(checked),
            None,
            Some(current),
        );
        return Some(outcome);
    }

    let ran = match ctx.runner.run_tests(mutant, &delta) {
        Ok(Some(o)) if !matches!(o, MutantOutcome::Error { .. }) => o,
        _ => return None,
    };
    ctx.stats.delta_hits.fetch_add(1, Ordering::Relaxed);
    ctx.stats
        .delta_tests
        .fetch_add(delta.len(), Ordering::Relaxed);
    ctx.stats
        .delta_full_tests
        .fetch_add(full, Ordering::Relaxed);

    let rate = ctx.cfg.cache_audit_rate;
    let audit = matches!(ran, MutantOutcome::Survived { .. })
        && rate > 0.0
        && (!ctx
            .stats
            .delta_first_audit_done
            .swap(true, Ordering::Relaxed)
            || crate::filter::sample::score(DELTA_AUDIT_SEED, key) < rate);
    let ran = if audit {
        ctx.stats.delta_audited.fetch_add(1, Ordering::Relaxed);
        match ctx.runner.run(mutant) {
            Ok(full_run) if !matches!(full_run, MutantOutcome::Error { .. }) => {
                if matches!(
                    full_run,
                    MutantOutcome::Killed { .. } | MutantOutcome::TimedOut { .. }
                ) {
                    ctx.stats.delta_disagreed.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        mutant = %mutant.id,
                        new_tests = ?delta,
                        "cache audit: a survivor re-checked against only its new tests \
                         survived, but the full covering set detects it (order-dependent \
                         tests?); using the full run"
                    );
                }
                full_run
            }
            _ => ran,
        }
    } else {
        ran
    };
    Some(record(
        ctx,
        mutant,
        key.to_string(),
        scope.to_string(),
        Some(hash.to_string()),
        ran,
    ))
}

/// Re-verify a random sample of this run's killer hits by re-running each
/// mutant against only its recorded killer. Trusting a killer hit skips the
/// run entirely, so this is the safety net for kills that won't reproduce on
/// their own — a flaky test, or one that failed only because of state an
/// earlier test in the same `-x` run left behind. Samples
/// `ceil(rate × hits)` (at least one) hits; each disagreement drops the
/// cache entry, warns with the test and mutant, and re-runs the mutant fully,
/// replacing its outcome. Skipped when the rate is 0, no hits occurred, or
/// the `--max-time` budget is already spent.
fn audit_killer_hits(
    cfg: &Config,
    ctx: &EvalCtx,
    mutants: &[Arc<Mutant>],
    outcomes: &mut [MutantOutcome],
) -> Result<()> {
    let hits = std::mem::take(&mut *lock_recover(ctx.killer_hits));
    let picked = sample_for_audit(hits, cfg.cache_audit_rate);
    if picked.is_empty() {
        return Ok(());
    }
    if ctx.deadline.is_some_and(|d| Instant::now() >= d) {
        info!(
            pending = picked.len(),
            "cache audit skipped: --max-time budget exhausted"
        );
        return Ok(());
    }
    let pool = build_pool(cfg.jobs)?;
    let reruns: Vec<(usize, MutantOutcome)> = pool.install(|| {
        picked
            .par_iter()
            .filter_map(|hit| audit_one(ctx, hit))
            .filter_map(|outcome| {
                let id = &outcome.mutant().id;
                mutants
                    .iter()
                    .position(|m| &m.id == id)
                    .map(|i| (i, outcome))
            })
            .collect()
    });
    for (i, outcome) in reruns {
        outcomes[i] = outcome;
    }
    Ok(())
}

/// Audit one killer hit. `None` when the kill reproduced (or the runner can't
/// audit); otherwise the mutant's fresh full-run outcome.
fn audit_one(ctx: &EvalCtx, hit: &KillerHit) -> Option<MutantOutcome> {
    let verdict = match ctx.runner.audit(&hit.mutant, &hit.killer) {
        Ok(None) => return None,
        Ok(Some(v)) => v,
        Err(e) => MutantOutcome::error(hit.mutant.clone(), e.to_string()),
    };
    ctx.stats.audited.fetch_add(1, Ordering::Relaxed);
    if matches!(verdict, MutantOutcome::Killed { .. }) {
        return None;
    }
    ctx.stats.dropped.fetch_add(1, Ordering::Relaxed);
    warn!(
        mutant = %hit.mutant.id,
        file = %hit.mutant.file.display(),
        line = hit.mutant.line,
        killer = %hit.killer,
        audit = verdict.status_label(),
        "cache audit: cached kill did not reproduce against its killer alone \
         (flaky or order-dependent test?); re-running the mutant"
    );
    let key = hit.mutant.relative_key(ctx.root);
    lock_recover(ctx.cache).remove(&key);
    let scope = compute_mutant_scope(ctx.scope_prefix, ctx.cfg, ctx.test_tree, &hit.mutant);
    let identity_hash = mutant_identity_hash(
        ctx.cfg,
        &hit.mutant,
        ctx.file_hashes,
        ctx.scope_maps,
        ctx.cov_identity,
    );
    Some(run_and_cache(ctx, &hit.mutant, key, scope, identity_hash))
}

/// Pick `ceil(rate × n)` of `hits` (at least one when `rate > 0`) uniformly at
/// random. Uses the process-random `RandomState` hasher as the shuffle key, so
/// each run audits a different sample without a `rand` dependency.
fn sample_for_audit(mut hits: Vec<KillerHit>, rate: f64) -> Vec<KillerHit> {
    if rate <= 0.0 || hits.is_empty() {
        return Vec::new();
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let k = ((rate * hits.len() as f64).ceil() as usize).clamp(1, hits.len());
    let seed = std::collections::hash_map::RandomState::new();
    hits.sort_by_cached_key(|h| std::hash::BuildHasher::hash_one(&seed, &h.mutant.id));
    hits.truncate(k);
    hits
}

/// The cache-key file-identity hash for `mutant`. In `CacheScope::Scope`
/// mode this is the per-enclosing-scope composite; otherwise it's the
/// file-AST hash. Returns `None` when no hash is available for the file
/// (e.g., I/O error during the eager hash pass) so the caller skips the
/// cache for that mutant.
fn mutant_identity_hash(
    cfg: &Config,
    mutant: &Mutant,
    file_hashes: &HashMap<PathBuf, String>,
    scope_maps: &HashMap<PathBuf, ScopeMap>,
    cov: Option<&CovIdentity>,
) -> Option<String> {
    if let (Some(cov), Some(ctx)) = (cov, &cfg.coverage) {
        if let Some(h) = cov.hash_for(ctx, mutant) {
            return Some(h);
        }
    }
    if matches!(cfg.cache_scope, CacheScope::Scope) {
        if let Some(map) = scope_maps.get(&mutant.file) {
            return Some(map.scope_hash_for(mutant.range));
        }
    }
    file_hashes.get(&mutant.file).cloned()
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

/// Hash run-wide settings that affect outcomes without changing source bytes.
/// Mixed into every cached entry's scope so cache hits require the same shape.
fn compute_scope_prefix(cfg: &Config) -> String {
    let mut h = Sha256::new();
    // v8 also folds in the private-home setting (backlog #57) and the pinned
    // `PYTHONHASHSEED` (`runner::hash_seed`):
    // entries from random-seed runs carry order-dependent verdicts.
    //
    // v8: `|python=` hashes the interpreter actually used, by identity
    // (`interpreter_identity`), not the configured path's spelling — the same
    // venv reached via `$VIRTUAL_ENV`, `PATH` or `x/../.venv` keyed three
    // different caches that evicted each other. A venv inside the project is
    // identified relative to it, so another checkout shares the cache.
    //
    // v7: `Killed` entries also carry a killer scope (see
    // `compute_killer_scope`) and the runner names the killing test.
    //
    // v6: the test-suite fingerprint moved out of the prefix and into each
    // mutant's scope (see `compute_mutant_scope`), scoped to the tests that
    // cover the mutant, so an edit to an unrelated test keeps its verdict.
    //
    // v5: folds in the resolved Python interpreter (`|python=` below) — a
    // different interpreter (or its venv's package set) can flip a mutant's
    // verdict, so a `--python` change must not reuse another interpreter's
    // cached outcomes.
    //
    // v3: cache-scope mode now affects how the file-identity hash is
    // computed. Mix the mode into the scope prefix so a `file`-mode entry
    // can't satisfy a `scope`-mode lookup (and vice versa) — the two modes
    // produce different identity hashes for the same source.
    h.update(b"v8");
    h.update(b"|cache_scope=");
    h.update(format!("{:?}", cfg.cache_scope).as_bytes());
    h.update(b"|runner=");
    // Schemata shares the pytest tag: its verdicts match a normal run's, and
    // a cache built either way serves the other.
    h.update(runner_cache_tag(cfg.runner).as_bytes());
    h.update(b"|python=");
    let used = crate::runner::python::run_interpreter(cfg);
    h.update(
        crate::runner::python::interpreter_identity(
            &used,
            &crate::history::resolve_root(&cfg.source_root),
        )
        .as_bytes(),
    );
    h.update(b"|timeout=");
    h.update(cfg.timeout_secs.to_le_bytes());
    // A budgeted timeout can turn a slow survivor into a timeout, so the
    // factor (not the per-run budget, which moves with the baseline) scopes
    // the verdicts. Fed only when set: existing entries keep their scope.
    if let Some(f) = cfg.timeout_factor {
        h.update(b"|timeout_factor=");
        h.update(f.to_le_bytes());
    }
    // An explicit cap can turn a survivor into a kill; the auto cap is sized
    // so it only turns a timeout into one (both detected), so it isn't fed.
    if let MemoryCap::Bytes(b) = cfg.max_memory {
        h.update(b"|max_memory=");
        h.update(b.to_le_bytes());
    }
    h.update(b"|hseed=");
    if let Some(s) = cfg.hypothesis_seed {
        h.update(s.to_le_bytes());
    } else {
        h.update(b"none");
    }
    h.update(b"|pyhashseed=");
    h.update(crate::runner::hash_seed().as_bytes());
    // A shared real home let tests race across workers (false kills).
    h.update(if cfg.private_home {
        &b"|home=private"[..]
    } else {
        &b"|home=real"[..]
    });
    h.update(b"|args=");
    for a in &cfg.pytest_args {
        h.update(b"|");
        h.update(a.as_bytes());
    }
    // Which tests unittest discovers and where it runs them. Fed only when
    // set, so existing entries keep their scope.
    if let Some(p) = &cfg.unittest_pattern {
        h.update(b"|ut_pattern=");
        h.update(p.as_bytes());
    }
    for (tag, dir) in [
        (&b"|ut_top="[..], &cfg.unittest_top_level),
        (&b"|ut_cwd="[..], &cfg.unittest_cwd),
    ] {
        if let Some(d) = dir {
            h.update(tag);
            h.update(d.as_os_str().as_encoded_bytes());
        }
    }
    h.update(b"|cov=");
    h.update(if cfg.coverage.is_some() {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    hex::encode(h.finalize())
}

/// Stable cache tag for `RunnerKind`. Hard-coded so renaming a variant
/// is a deliberate cache-busting change, not a silent one.
fn runner_cache_tag(kind: RunnerKind) -> &'static str {
    match kind {
        RunnerKind::Pytest => "pytest",
        RunnerKind::Rstest => "rstest",
        RunnerKind::Unittest => "unittest",
    }
}

/// Per-mutant final scope: prefix + sorted selected test ids (when
/// coverage-driven selection is on) + a fingerprint of the tests that run
/// against the mutant.
///
/// A mutant's outcome depends on the tests as much as on its source: editing a
/// test (without touching the source AST) can turn a survivor into a kill, and
/// without the fingerprint an agent's "add the killing test, re-run" loop would
/// keep reading the stale verdict. When the covering tests are known precisely,
/// only their files (plus conftest chain and shared support files, see
/// [`TestTree::scoped`]) are fingerprinted, so editing an unrelated test keeps
/// the verdict. Otherwise the whole tree is — any test edit invalidates. The
/// covering id set itself is folded in too, so a new test that starts covering
/// the line changes the key even when no existing file changed.
fn compute_mutant_scope(prefix: &str, cfg: &Config, tree: &TestTree, mutant: &Mutant) -> String {
    let mut h = Sha256::new();
    h.update(prefix.as_bytes());
    let covering = cfg
        .coverage
        .as_ref()
        .and_then(|ctx| ctx.tests_for_mutant(mutant).map(|ids| (ctx, ids)));
    if let Some((_, tests)) = covering {
        let mut sorted: Vec<&String> = tests.iter().collect();
        sorted.sort();
        for t in sorted {
            h.update(b"|");
            h.update(t.as_bytes());
        }
    }
    let scoped = covering
        .and_then(|(ctx, ids)| scoped_test_fingerprint(cfg, tree, ctx.node_root(), ids, false));
    match scoped {
        Some(fp) => {
            h.update(b"|tests:scoped=");
            h.update(fp.as_bytes());
        }
        None => {
            h.update(b"|tests:tree=");
            h.update(tree.whole().as_bytes());
        }
    }
    hex::encode(h.finalize())
}

/// Killer scope for `mutant` killed by test `killer`: the run-shape prefix,
/// the killer's node id, and the scoped fingerprint of just the killer's test
/// (its source, the non-test statements around it, its conftest chain and
/// shared support files; see [`TestTree::scoped`]). A cached kill stays valid
/// while this is unchanged, whatever happens to the other covering tests,
/// including ones in the killer's file. `None` — no killer-keyed reuse — when
/// `killer` no longer covers the mutant (deleted, renamed, or a refreshed
/// coverage DB that doesn't reach the line) or its file can't be fingerprinted
/// precisely (see [`scoped_test_fingerprint`]).
fn compute_killer_scope(
    prefix: &str,
    cfg: &Config,
    tree: &TestTree,
    mutant: &Mutant,
    killer: &str,
) -> Option<String> {
    let ctx = cfg.coverage.as_ref()?;
    let ids = ctx.tests_for_mutant(mutant)?;
    let killer_id = ids.iter().find(|t| *t == killer)?;
    let fp = scoped_test_fingerprint(
        cfg,
        tree,
        ctx.node_root(),
        std::slice::from_ref(killer_id),
        true,
    )?;
    let mut h = Sha256::new();
    h.update(prefix.as_bytes());
    // v2: the fingerprint narrows the killer's file to the killer's test.
    h.update(b"|killer:v2=");
    h.update(killer.as_bytes());
    h.update(b"|tests:scoped=");
    h.update(fp.as_bytes());
    Some(hex::encode(h.finalize()))
}

/// Fingerprint of only the test files behind `ids`, or `None` when the set of
/// tests that run against the mutant isn't known precisely and the caller must
/// fall back to the whole tree:
///
/// - `unittest` runner — it ignores coverage selection and runs the full suite;
/// - empty selection — the runner then sweeps the whole tests dir;
/// - a covering file outside the tests tree, or one the walk didn't hash.
///
/// `by_test` narrows each file to the tests in `ids` (see [`TestTree::scoped`]).
fn scoped_test_fingerprint(
    cfg: &Config,
    tree: &TestTree,
    node_root: &Path,
    ids: &[String],
    by_test: bool,
) -> Option<String> {
    if matches!(cfg.runner, RunnerKind::Unittest) || ids.is_empty() {
        return None;
    }
    let abs: Vec<PathBuf> = ids
        .iter()
        .map(|id| node_root.join(crate::cache::test_file(id)))
        .collect();
    let rel: Vec<(&Path, Option<&str>)> = abs
        .iter()
        .zip(ids)
        .map(|(p, id)| {
            let test = by_test
                .then(|| crate::cache::test_unit(id).split_once("::"))
                .flatten()
                .map(|(_, t)| t);
            tree.relative(p).map(|r| (r, test))
        })
        .collect::<Option<_>>()?;
    Some(tree.scoped(rel))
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
