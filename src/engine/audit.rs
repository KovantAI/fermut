//! Sampled re-checks of kills the run didn't observe directly: inferred kills
//! (`--only-dominators`), killer-scoped cache hits and full cache hits.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use rayon::prelude::*;
use tracing::{info, warn};

use super::evaluate::{evaluate_admitted, record, run_and_cache, EvalCtx};
use super::identity::{compute_mutant_scope, mutant_identity_hash};
use super::{build_pool, KillerHit};
use crate::config::Config;
use crate::mutator::Mutant;
use crate::report::MutantOutcome;
use crate::sync::lock_recover;

/// Re-run a sample of inferred kills against their killing test alone. A kill
/// that doesn't reproduce means the recorded kill-sets no longer describe the
/// suite (an edited test, a flaky one): the mutant is re-run fully, its real
/// outcome replaces the inferred one, and the failure is counted so `fermut
/// run` exits non-zero. Returns the number of failures.
pub(super) fn audit_inferred(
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
            .filter_map(|hit| audit_inferred_one(ctx, hit))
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

/// Audit one inferred kill. `None` when the kill reproduced (or the runner
/// can't audit); otherwise the mutant's fresh full-run outcome.
pub(super) fn audit_inferred_one(ctx: &EvalCtx, hit: &KillerHit) -> Option<MutantOutcome> {
    let verdict = match ctx.runner.audit(&hit.mutant, &hit.killer) {
        // The runner can't audit (unittest): nothing to compare.
        Ok(None) => return None,
        Ok(Some(v)) => v,
        Err(e) => MutantOutcome::error(hit.mutant.clone(), format!("{e:#}")),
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
pub(super) fn audit_killer_hits(
    cfg: &Config,
    ctx: &EvalCtx,
    mutants: &[Arc<Mutant>],
    outcomes: &mut [MutantOutcome],
) -> Result<()> {
    let hits = std::mem::take(&mut *lock_recover(ctx.killer_hits));
    let picked = sample_for_audit(hits, cfg.sidecars.cache_audit_rate);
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
pub(super) fn audit_one(ctx: &EvalCtx, hit: &KillerHit) -> Option<MutantOutcome> {
    let verdict = match ctx.runner.audit(&hit.mutant, &hit.killer) {
        Ok(None) => return None,
        Ok(Some(v)) => v,
        Err(e) => MutantOutcome::error(hit.mutant.clone(), format!("{e:#}")),
    };
    ctx.stats.audited.fetch_add(1, Ordering::Relaxed);
    if matches!(verdict, MutantOutcome::Killed { .. }) {
        return None;
    }
    ctx.stats.dropped.fetch_add(1, Ordering::Relaxed);
    // Same mutant, same test, and the source and the test unchanged: a kill
    // that won't happen again means the test flakes (or depends on order).
    if !matches!(verdict, MutantOutcome::Error { .. }) {
        ctx.flaky.add([hit.killer.clone()]);
    }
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

/// A fresh kill by a test seen to flake (see [`crate::flaky`]) is re-run
/// against that test alone, mutant still applied, before it stands. If the
/// test passes, the kill was the flake's: the mutant is re-run once in full
/// and that verdict is the one reported. Kills by any other test, and kills
/// the runner can't re-check, pass through untouched, so a suite with no
/// known flakes pays nothing.
pub(super) fn reproduce_flaky_kill(
    ctx: &EvalCtx,
    mutant: &Arc<Mutant>,
    outcome: MutantOutcome,
) -> MutantOutcome {
    let Some(killer) = outcome
        .killer()
        .filter(|k| ctx.flaky.contains(k))
        .map(str::to_string)
    else {
        return outcome;
    };
    let again = match ctx.runner.audit(mutant, &killer) {
        Ok(Some(v)) => v,
        // Can't re-check, or the re-check broke: no evidence against the kill.
        Ok(None) | Err(_) => return outcome,
    };
    ctx.stats.flaky_rechecked.fetch_add(1, Ordering::Relaxed);
    if matches!(
        again,
        MutantOutcome::Killed { .. } | MutantOutcome::Error { .. }
    ) {
        return outcome;
    }
    ctx.stats.flaky_unreproduced.fetch_add(1, Ordering::Relaxed);
    ctx.flaky.add([killer.clone()]);
    warn!(
        mutant = %mutant.id,
        file = %mutant.file.display(),
        line = mutant.line,
        killer = %killer,
        "a kill by a test known to flake didn't happen again with the mutant \
         applied; re-running the mutant"
    );
    ctx.runner
        .run(mutant)
        .unwrap_or_else(|e| MutantOutcome::error(mutant.clone(), format!("{e:#}")))
}

/// Full hits are audited at this share of `cache_audit_rate` (1 % at the
/// default 5 %). A fully cached run skips the baseline and the schemata
/// template, so each audited hit is a cold run: at 5 %, pyjwt's 0.5 s warm run
/// took 10 s (87 of 1800). Every one of the 1800, re-run, agreed.
const FULL_HIT_AUDIT_SHARE: f64 = 0.2;

/// Whether this run audits the full hit `key`: with probability
/// `cache_audit_rate × FULL_HIT_AUDIT_SHARE`, decided by a per-run random
/// hash so each run checks a different sample. No minimum, unlike killer
/// hits: a warm run is mostly full hits, and a fully cached run shouldn't
/// always pay for a mutant run. Off when the whole run is cached: a stale
/// verdict needs an edit to code the mutant reaches, and that code's own
/// mutants then miss, so a fully cached run is low risk, and its first
/// mutant run would pay the whole start-up (pyjwt: 0.5 s → 6 s at 1 %).
pub(super) fn picks_full_hit(ctx: &EvalCtx, key: &str) -> bool {
    let rate = ctx.cfg.sidecars.cache_audit_rate * FULL_HIT_AUDIT_SHARE;
    if rate <= 0.0 || ctx.stats.fully_cached {
        return false;
    }
    let h = std::hash::BuildHasher::hash_one(&ctx.stats.audit_seed, key);
    #[allow(clippy::cast_precision_loss)]
    let u = h as f64 / u64::MAX as f64;
    u < rate
}

/// Re-run a full cache hit in full. The identity keys on the code the
/// covering tests ran in the baseline, so a mutant that steers a test into
/// code the baseline never ran (an error handler, the other branch) has a
/// verdict that depends on code its identity doesn't hash: editing that code
/// keeps serving the old verdict. Sampling full hits bounds that. `None` when
/// the fresh run agrees on detection, or errored (no evidence either way);
/// otherwise the fresh verdict, recorded over the entry.
pub(super) fn audit_full_hit(
    ctx: &EvalCtx,
    mutant: &Arc<Mutant>,
    cached: &MutantOutcome,
    key: &str,
    hash: &str,
    scope: &str,
) -> Option<MutantOutcome> {
    let fresh = ctx
        .runner
        .run(mutant)
        .ok()
        .filter(|o| !matches!(o, MutantOutcome::Error { .. }))?;
    ctx.stats.full_audited.fetch_add(1, Ordering::Relaxed);
    let detected = |o: &MutantOutcome| {
        matches!(
            o,
            MutantOutcome::Killed { .. } | MutantOutcome::TimedOut { .. }
        )
    };
    if detected(&fresh) == detected(cached) {
        return None;
    }
    ctx.stats.full_disagreed.fetch_add(1, Ordering::Relaxed);
    warn!(
        mutant = %mutant.id,
        file = %mutant.file.display(),
        line = mutant.line,
        cached = cached.status_label(),
        fresh = fresh.status_label(),
        "cache audit: a cached verdict disagrees with a fresh run (code the \
         mutant reaches changed without changing its cache key, or a flaky \
         test); using the fresh run"
    );
    Some(record(
        ctx,
        mutant,
        key.to_string(),
        scope.to_string(),
        Some(hash.to_string()),
        fresh,
    ))
}

/// Pick `ceil(rate × n)` of `hits` (at least one when `rate > 0`) uniformly at
/// random. Uses the process-random `RandomState` hasher as the shuffle key, so
/// each run audits a different sample without a `rand` dependency.
pub(super) fn sample_for_audit(mut hits: Vec<KillerHit>, rate: f64) -> Vec<KillerHit> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SidecarConfig;
    use crate::engine::*;

    use crate::engine::tests::{
        arith_mutant, base_test_config, is_killed, with_ctx, AuditByIdRunner, KillRunner,
        PanicRunner, ScriptRunner, TEST_A,
    };

    #[test]
    fn sample_for_audit_sizes() {
        let hits = |n: usize| -> Vec<KillerHit> {
            (0..n)
                .map(|i| {
                    let mut m = arith_mutant("x + 0", "+", "-");
                    m.id = format!("m{i}");
                    KillerHit {
                        mutant: Arc::new(m),
                        killer: TEST_A.into(),
                    }
                })
                .collect()
        };
        assert_eq!(sample_for_audit(hits(0), 0.05).len(), 0);
        assert_eq!(sample_for_audit(hits(10), 0.0).len(), 0);
        assert_eq!(sample_for_audit(hits(10), 0.05).len(), 1, "minimum one");
        assert_eq!(sample_for_audit(hits(100), 0.05).len(), 5);
        assert_eq!(sample_for_audit(hits(101), 0.05).len(), 6, "rounds up");
        assert_eq!(sample_for_audit(hits(7), 1.0).len(), 7);
    }

    /// One mutant per audit verdict, each "killed" by `TEST_A`, plus the
    /// matching killer hits.
    fn audit_fixture() -> (Vec<Arc<Mutant>>, Vec<MutantOutcome>, Vec<KillerHit>) {
        let mutants: Vec<Arc<Mutant>> = ["none", "err", "kill", "survive"]
            .iter()
            .map(|id| {
                let mut m = arith_mutant("x + 0", "+", "-");
                m.id = (*id).into();
                Arc::new(m)
            })
            .collect();
        let outcomes = mutants
            .iter()
            .map(|m| MutantOutcome::killed_by(m.clone(), Some(TEST_A.into())))
            .collect();
        let hits = mutants
            .iter()
            .map(|m| KillerHit {
                mutant: m.clone(),
                killer: TEST_A.into(),
            })
            .collect();
        (mutants, outcomes, hits)
    }

    #[test]
    fn audit_inferred_reruns_kills_that_do_not_reproduce() {
        let cfg = Config {
            inferred_audit_rate: 1.0,
            ..base_test_config()
        };
        let runner = AuditByIdRunner::new();
        let (mutants, mut outcomes, hits) = audit_fixture();
        let failed = with_ctx(&cfg, &runner, None, Vec::new(), |ctx| {
            audit_inferred(&cfg, ctx, &mutants, &mut outcomes, hits).unwrap()
        });
        // An erroring audit and a surviving one both fail; a runner that
        // can't audit (`None`) and a reproduced kill don't.
        assert_eq!(failed, 2);
        assert_eq!(runner.runs.load(Ordering::Relaxed), 2, "failures re-run");
        let killed: Vec<bool> = outcomes.iter().map(is_killed).collect();
        assert_eq!(killed, [true, false, true, false]);
    }

    #[test]
    fn audit_inferred_is_skipped_past_the_deadline() {
        let cfg = Config {
            inferred_audit_rate: 1.0,
            ..base_test_config()
        };
        let runner = AuditByIdRunner::new();
        let (mutants, mut outcomes, hits) = audit_fixture();
        let past = Instant::now() - Duration::from_secs(1);
        let failed = with_ctx(&cfg, &runner, Some(past), Vec::new(), |ctx| {
            audit_inferred(&cfg, ctx, &mutants, &mut outcomes, hits).unwrap()
        });
        assert_eq!(failed, 0);
        assert_eq!(runner.runs.load(Ordering::Relaxed), 0);
        assert!(outcomes.iter().all(is_killed));
    }

    #[test]
    fn audit_killer_hits_counts_errors_as_disagreements_and_skips_unauditable() {
        let cfg = Config {
            sidecars: SidecarConfig {
                cache_audit_rate: 1.0,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        let runner = AuditByIdRunner::new();
        let (mutants, mut outcomes, hits) = audit_fixture();
        let (audited, dropped) = with_ctx(&cfg, &runner, None, hits, |ctx| {
            audit_killer_hits(&cfg, ctx, &mutants, &mut outcomes).unwrap();
            (
                ctx.stats.audited.load(Ordering::Relaxed),
                ctx.stats.dropped.load(Ordering::Relaxed),
            )
        });
        assert_eq!(audited, 3, "`None` is not an audit");
        assert_eq!(dropped, 2, "error + survivor");
        let killed: Vec<bool> = outcomes.iter().map(is_killed).collect();
        assert_eq!(killed, [true, false, true, false]);
    }

    #[test]
    fn audit_killer_hits_is_skipped_past_the_deadline() {
        let cfg = Config {
            sidecars: SidecarConfig {
                cache_audit_rate: 1.0,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        let runner = AuditByIdRunner::new();
        let (mutants, mut outcomes, hits) = audit_fixture();
        let past = Instant::now() - Duration::from_secs(1);
        let audited = with_ctx(&cfg, &runner, Some(past), hits, |ctx| {
            audit_killer_hits(&cfg, ctx, &mutants, &mut outcomes).unwrap();
            ctx.stats.audited.load(Ordering::Relaxed)
        });
        assert_eq!(audited, 0);
        assert_eq!(runner.runs.load(Ordering::Relaxed), 0);
        assert!(outcomes.iter().all(is_killed));
    }

    /// Runner whose `run` survives and whose `audit` always errors.
    struct ErrAuditRunner {
        runs: AtomicUsize,
    }

    impl Runner for ErrAuditRunner {
        fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            Ok(MutantOutcome::survived(m.clone()))
        }
        fn baseline(&self) -> Result<runner::BaselineStatus> {
            unreachable!()
        }
        fn audit(&self, _m: &Arc<Mutant>, _killer: &str) -> Result<Option<MutantOutcome>> {
            anyhow::bail!("audit exploded")
        }
    }

    /// Run `f` against an `EvalCtx` with no cache hashes, no scope maps and the
    /// given filters/deadline/killer hits.
    fn with_bare_ctx<R>(
        cfg: &Config,
        runner: &dyn Runner,
        filters: &[Box<dyn Filter>],
        deadline: Option<Instant>,
        hits: Vec<KillerHit>,
        f: impl FnOnce(&EvalCtx) -> R,
    ) -> R {
        let cache = Mutex::new(Cache::default());
        let stats = CacheStats::default();
        let killer_hits = Mutex::new(hits);
        let tree = TestTree::default();
        let empty_hashes = HashMap::new();
        let empty_maps = HashMap::new();
        let empty_sources = HashMap::new();
        let ctx = EvalCtx {
            cancel: None,
            cfg,
            filters,
            runner,
            cache: &cache,
            file_hashes: &empty_hashes,
            scope_maps: &empty_maps,
            cov_identity: None,
            root: Path::new(""),
            scope_prefix: "",
            test_tree: &tree,
            equiv: None,
            file_sources: &empty_sources,
            deadline,
            stats: &stats,
            killer_hits: &killer_hits,
            flaky: &crate::flaky::Flaky::default(),
        };
        f(&ctx)
    }

    fn one_hit() -> (Vec<Arc<Mutant>>, Vec<KillerHit>, Vec<MutantOutcome>) {
        let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
        let hits = vec![KillerHit {
            mutant: m.clone(),
            killer: TEST_A.into(),
        }];
        let outcomes = vec![MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()))];
        (vec![m], hits, outcomes)
    }

    #[test]
    fn audit_inferred_reruns_on_disagreement_and_error_but_not_on_none() {
        let cfg = Config {
            inferred_audit_rate: 1.0,
            ..base_test_config()
        };
        // Audit disagrees: the mutant is re-run and its real verdict wins.
        let (ms, hits, mut outs) = one_hit();
        let r = ScriptRunner {
            audit_kills: false,
            ..ScriptRunner::surviving()
        };
        let n = with_bare_ctx(&cfg, &r, &[], None, vec![], |ctx| {
            audit_inferred(&cfg, ctx, &ms, &mut outs, hits).unwrap()
        });
        assert_eq!(n, 1);
        assert_eq!(r.runs(), 1);
        assert!(matches!(outs[0], MutantOutcome::Survived { .. }));

        // Audit errors: counted as a failure and re-run too.
        let (ms, hits, mut outs) = one_hit();
        let r = ErrAuditRunner {
            runs: AtomicUsize::new(0),
        };
        let n = with_bare_ctx(&cfg, &r, &[], None, vec![], |ctx| {
            audit_inferred(&cfg, ctx, &ms, &mut outs, hits).unwrap()
        });
        assert_eq!(n, 1);
        assert_eq!(r.runs.load(Ordering::Relaxed), 1);
        assert!(matches!(outs[0], MutantOutcome::Survived { .. }));

        // Runner can't audit (default `Ok(None)`): nothing to compare.
        let (ms, hits, mut outs) = one_hit();
        let n = with_bare_ctx(&cfg, &KillRunner, &[], None, vec![], |ctx| {
            audit_inferred(&cfg, ctx, &ms, &mut outs, hits).unwrap()
        });
        assert_eq!(n, 0);
        assert!(matches!(outs[0], MutantOutcome::Killed { .. }));
    }

    #[test]
    fn audit_inferred_skips_past_the_deadline() {
        let cfg = Config {
            inferred_audit_rate: 1.0,
            ..base_test_config()
        };
        let (ms, hits, mut outs) = one_hit();
        let past = Instant::now() - Duration::from_secs(1);
        let n = with_bare_ctx(&cfg, &PanicRunner, &[], Some(past), vec![], |ctx| {
            audit_inferred(&cfg, ctx, &ms, &mut outs, hits).unwrap()
        });
        assert_eq!(n, 0);
        assert!(matches!(outs[0], MutantOutcome::Killed { .. }));
    }

    #[test]
    fn cache_audit_handles_error_none_and_deadline() {
        let cfg = Config {
            sidecars: SidecarConfig {
                cache_audit_rate: 1.0,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        // Audit error: the cached kill is dropped and the mutant re-run.
        let (ms, hits, mut outs) = one_hit();
        let r = ErrAuditRunner {
            runs: AtomicUsize::new(0),
        };
        let (audited, dropped) = with_bare_ctx(&cfg, &r, &[], None, hits, |ctx| {
            audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
            (
                ctx.stats.audited.load(Ordering::Relaxed),
                ctx.stats.dropped.load(Ordering::Relaxed),
            )
        });
        assert_eq!((audited, dropped), (1, 1));
        assert_eq!(r.runs.load(Ordering::Relaxed), 1);
        assert!(matches!(outs[0], MutantOutcome::Survived { .. }));

        // Runner can't audit: kill kept, nothing counted as audited.
        let (ms, hits, mut outs) = one_hit();
        let audited = with_bare_ctx(&cfg, &KillRunner, &[], None, hits, |ctx| {
            audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
            ctx.stats.audited.load(Ordering::Relaxed)
        });
        assert_eq!(audited, 0);
        assert!(matches!(outs[0], MutantOutcome::Killed { .. }));

        // Budget exhausted: the audit is skipped, the runner never touched.
        let (ms, hits, mut outs) = one_hit();
        let past = Instant::now() - Duration::from_secs(1);
        with_bare_ctx(&cfg, &PanicRunner, &[], Some(past), hits, |ctx| {
            audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
        });
        assert!(matches!(outs[0], MutantOutcome::Killed { .. }));
    }

    /// A runner that kills by `TEST_A` on `run` unless `survive`, and whose
    /// audit kills only when `audit_kills`.
    fn script(survive: bool, audit_kills: bool) -> ScriptRunner {
        ScriptRunner {
            survive,
            audit_kills,
            ..ScriptRunner::killing(Some(TEST_A))
        }
    }

    #[test]
    fn a_kill_by_a_flaky_test_that_does_not_happen_again_is_re_run() {
        let cfg = base_test_config();
        let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
        let r = script(true, false);
        let (out, rechecked, unreproduced) = with_ctx(&cfg, &r, None, vec![], |ctx| {
            ctx.flaky.add([TEST_A.to_string()]);
            let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
            (
                reproduce_flaky_kill(ctx, &m, kill),
                ctx.stats.flaky_rechecked.load(Ordering::Relaxed),
                ctx.stats.flaky_unreproduced.load(Ordering::Relaxed),
            )
        });
        assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
        assert_eq!((r.audits.load(Ordering::Relaxed), r.runs()), (1, 1));
        assert_eq!((rechecked, unreproduced), (1, 1));
    }

    #[test]
    fn a_kill_by_a_flaky_test_that_happens_again_stands() {
        let cfg = base_test_config();
        let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
        let r = script(true, true);
        let (out, unreproduced) = with_ctx(&cfg, &r, None, vec![], |ctx| {
            ctx.flaky.add([TEST_A.to_string()]);
            let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
            (
                reproduce_flaky_kill(ctx, &m, kill),
                ctx.stats.flaky_unreproduced.load(Ordering::Relaxed),
            )
        });
        assert!(is_killed(&out));
        assert_eq!((r.audits.load(Ordering::Relaxed), r.runs()), (1, 0));
        assert_eq!(unreproduced, 0);
    }

    #[test]
    fn a_kill_by_a_test_not_known_to_flake_is_not_re_checked() {
        let cfg = base_test_config();
        let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
        let r = script(true, false);
        let out = with_ctx(&cfg, &r, None, vec![], |ctx| {
            let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
            reproduce_flaky_kill(ctx, &m, kill)
        });
        assert!(is_killed(&out));
        assert_eq!((r.audits.load(Ordering::Relaxed), r.runs()), (0, 0));
    }

    #[test]
    fn a_cached_kill_that_does_not_reproduce_marks_its_killer_flaky() {
        let cfg = Config {
            sidecars: SidecarConfig {
                cache_audit_rate: 1.0,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        let (ms, hits, mut outs) = one_hit();
        let r = script(true, false);
        let flaky = with_bare_ctx(&cfg, &r, &[], None, hits, |ctx| {
            audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
            ctx.flaky.contains(TEST_A)
        });
        assert!(flaky);
    }

    #[test]
    fn a_fully_cached_run_audits_no_full_hits() {
        // Rate 5 × the full-hit share (0.2): every full hit, unless cached.
        let cfg = Config {
            sidecars: SidecarConfig {
                cache_audit_rate: 5.0,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        let picks = |fully_cached: bool| {
            let stats = CacheStats {
                fully_cached,
                ..CacheStats::default()
            };
            let ctx = EvalCtx {
                cancel: None,
                cfg: &cfg,
                filters: &[],
                runner: &PanicRunner,
                cache: &Mutex::new(Cache::default()),
                file_hashes: &HashMap::new(),
                scope_maps: &HashMap::new(),
                cov_identity: None,
                root: Path::new(""),
                scope_prefix: "",
                test_tree: &TestTree::default(),
                equiv: None,
                file_sources: &HashMap::new(),
                deadline: None,
                stats: &stats,
                killer_hits: &Mutex::new(Vec::new()),
                flaky: &crate::flaky::Flaky::default(),
            };
            picks_full_hit(&ctx, "k")
        };
        assert!(picks(false));
        assert!(!picks(true));
    }

    fn hit(id: &str) -> KillerHit {
        let mut m = arith_mutant("return x + 0", "+", "-");
        m.id = id.into();
        KillerHit {
            mutant: Arc::new(m),
            killer: TEST_A.into(),
        }
    }

    #[test]
    fn an_unreproduced_audit_warns_with_the_mutant_and_its_killer() {
        let cfg = base_test_config();
        let runner = AuditByIdRunner::new();
        let h = hit("m-survive");
        let log = crate::util::logged(|| {
            with_ctx(&cfg, &runner, None, vec![], |ctx| {
                assert!(audit_one(ctx, &h).is_some());
                assert!(audit_inferred_one(ctx, &h).is_some());
            });
        });
        assert!(log.contains("cached kill did not reproduce"), "{log}");
        assert!(log.contains("inferred kill did not reproduce"), "{log}");
        assert!(log.contains("m-survive") && log.contains(TEST_A), "{log}");
    }

    #[test]
    fn audits_past_the_deadline_say_why_they_skipped() {
        let cfg = Config {
            inferred_audit_rate: 1.0,
            sidecars: SidecarConfig {
                cache_audit_rate: 1.0,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        let past = Instant::now() - Duration::from_secs(1);
        let log = crate::util::logged(|| {
            let (ms, hits, mut outs) = one_hit();
            let (_, inferred, _) = one_hit();
            with_bare_ctx(&cfg, &PanicRunner, &[], Some(past), hits, |ctx| {
                audit_inferred(&cfg, ctx, &ms, &mut outs, inferred).unwrap();
                audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
            });
        });
        assert!(log.contains("inferred-kill audit skipped"), "{log}");
        assert!(log.contains("cache audit skipped"), "{log}");
    }

    #[test]
    fn audit_inferred_with_nothing_picked_or_an_unknown_mutant_changes_nothing() {
        let runner = AuditByIdRunner::new();
        let none = Config {
            inferred_audit_rate: 0.0,
            ..base_test_config()
        };
        let n = with_ctx(&none, &runner, None, vec![], |ctx| {
            audit_inferred(&none, ctx, &[], &mut [], vec![hit("x")]).unwrap()
        });
        assert_eq!(n, 0);
        assert_eq!(runner.runs.load(Ordering::Relaxed), 0);

        // A failed audit whose mutant isn't in the run's list: counted, but
        // there's no outcome to replace.
        let all = Config {
            inferred_audit_rate: 1.0,
            ..base_test_config()
        };
        let n = with_ctx(&all, &runner, None, vec![], |ctx| {
            audit_inferred(&all, ctx, &[], &mut [], vec![hit("x")]).unwrap()
        });
        assert_eq!(n, 1);
    }

    #[test]
    fn a_flaky_kill_the_runner_cannot_re_check_stands() {
        let cfg = base_test_config();
        let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
        let err = ErrAuditRunner {
            runs: AtomicUsize::new(0),
        };
        for runner in [&KillRunner as &dyn Runner, &err] {
            let rechecked = with_ctx(&cfg, runner, None, vec![], |ctx| {
                ctx.flaky.add([TEST_A.to_string()]);
                let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
                assert!(is_killed(&reproduce_flaky_kill(ctx, &m, kill)));
                ctx.stats.flaky_rechecked.load(Ordering::Relaxed)
            });
            assert_eq!(rechecked, 0);
        }
        assert_eq!(err.runs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_unreproduced_flaky_kill_warns() {
        let cfg = base_test_config();
        let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
        let r = script(true, false);
        let log = crate::util::logged(|| {
            with_ctx(&cfg, &r, None, vec![], |ctx| {
                ctx.flaky.add([TEST_A.to_string()]);
                let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
                reproduce_flaky_kill(ctx, &m, kill);
            });
        });
        assert!(log.contains("known to flake didn't happen again"), "{log}");
    }
}
