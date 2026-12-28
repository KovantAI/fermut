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
use super::{build_pool, in_order, KillerHit};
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
    // `--gradual` spends the budget on untested mutants, then `recheck_oldest`.
    if rate <= 0.0 || ctx.stats.fully_cached || (ctx.cfg.gradual && ctx.deadline.is_some()) {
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
/// the fresh run agrees on detection (the entry is then dated now), or errored
/// (no evidence either way); otherwise the fresh verdict, recorded over the entry.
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
        lock_recover(ctx.cache).confirm(key);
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

/// `--gradual`: spend what is left of the `--max-time` budget re-running the
/// verdicts in `outcomes` that came from the cache, oldest first. A confirmed
/// one is dated now, so the next run moves on to others. `started` is when
/// this run began (Unix seconds): newer entries are its own.
pub(super) fn recheck_oldest(
    cfg: &Config,
    ctx: &EvalCtx,
    started: u64,
    mutants: &[Arc<Mutant>],
    outcomes: &mut [MutantOutcome],
) -> Result<()> {
    if !cfg.gradual || ctx.deadline.is_none() || ctx.out_of_time() {
        return Ok(());
    }
    let mut oldest: Vec<(u64, usize)> = {
        let cache = lock_recover(ctx.cache);
        outcomes
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                matches!(
                    o,
                    MutantOutcome::Killed { .. }
                        | MutantOutcome::Survived { .. }
                        | MutantOutcome::TimedOut { .. }
                )
            })
            .filter_map(|(i, _)| Some((cache.get(&mutants[i].relative_key(ctx.root))?.at, i)))
            .filter(|(at, _)| *at < started)
            .collect()
    };
    if oldest.is_empty() {
        return Ok(());
    }
    oldest.sort_unstable();
    let before = ctx.stats.full_audited.load(Ordering::Relaxed);
    let cached: &[MutantOutcome] = outcomes;
    let changed = in_order(&build_pool(cfg.jobs)?, &oldest, |&(_, i)| {
        if ctx.out_of_time() {
            return None;
        }
        let m: &Arc<Mutant> = &mutants[i];
        let hash = mutant_identity_hash(
            ctx.cfg,
            m,
            ctx.file_hashes,
            ctx.scope_maps,
            ctx.cov_identity,
        )?;
        let scope = compute_mutant_scope(ctx.scope_prefix, ctx.cfg, ctx.test_tree, m);
        let key = m.relative_key(ctx.root);
        audit_full_hit(ctx, m, &cached[i], &key, &hash, &scope).map(|fresh| (i, fresh))
    });
    let mut n_changed = 0;
    for (i, fresh) in changed.into_iter().flatten() {
        outcomes[i] = fresh;
        n_changed += 1;
    }
    let rechecked = ctx.stats.full_audited.load(Ordering::Relaxed) - before;
    info!(
        "--gradual: re-ran the {rechecked} oldest of {} cached verdicts; {n_changed} changed",
        oldest.len()
    );
    Ok(())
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
mod tests;
