//! The per-mutant verdict path: filter chain and time budget, cache lookup
//! (full, killer and survivor-delta hits), a real run, the equivalence
//! remap, and recording the verdict.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tracing::warn;

use super::audit;
use super::identity::{
    compute_killer_scope, compute_mutant_scope, mutant_identity_hash, survivor_basis,
    survivor_delta,
};
use super::{CacheStats, KillerHit};
use crate::ast_hash::ScopeMap;
use crate::cache::Cache;
use crate::config::Config;
use crate::cov_identity::CovIdentity;
use crate::equiv::{EquivPipeline, EquivVerdict};
use crate::filter::select::TIME_BUDGET_FILTER;
use crate::filter::Filter;
use crate::mutator::Mutant;
use crate::report::MutantOutcome;
use crate::runner::Runner;
use crate::sync::lock_recover;
use crate::test_tree::TestTree;

/// Read-only, per-run context shared by every `evaluate` call. Built once
/// before the per-mutant fan-out (only `mutant` varies across calls), so the
/// hot loop passes one reference instead of ten identical arguments.
pub(super) struct EvalCtx<'a> {
    pub(super) cfg: &'a Config,
    pub(super) filters: &'a [Box<dyn Filter>],
    pub(super) runner: &'a dyn Runner,
    pub(super) cache: &'a Mutex<Cache>,
    pub(super) file_hashes: &'a HashMap<PathBuf, String>,
    pub(super) scope_maps: &'a HashMap<PathBuf, ScopeMap>,
    /// Per-test executed-code digests for the `coverage` cache mode.
    pub(super) cov_identity: Option<&'a CovIdentity>,
    /// Project root, for [`Mutant::relative_key`].
    pub(super) root: &'a Path,
    pub(super) scope_prefix: &'a str,
    pub(super) test_tree: &'a TestTree,
    pub(super) equiv: Option<&'a EquivPipeline>,
    pub(super) file_sources: &'a HashMap<PathBuf, String>,
    /// Testing-phase wall-clock ceiling. Identical for every mutant in the
    /// run; a mutant reaching `evaluate` past it is a cheap `time-budget` skip.
    pub(super) deadline: Option<Instant>,
    /// Set when the run went stale (`--watch` saw a newer change): every
    /// mutant not yet started is a cheap skip, like past the deadline.
    pub(super) cancel: Option<&'a AtomicBool>,
    pub(super) stats: &'a CacheStats,
    /// Killer hits served this run, for [`audit::audit_killer_hits`].
    pub(super) killer_hits: &'a Mutex<Vec<KillerHit>>,
    /// Tests known to flake: a fresh kill by one is re-checked
    /// ([`audit::reproduce_flaky_kill`]).
    pub(super) flaky: &'a crate::flaky::Flaky,
}

impl EvalCtx<'_> {
    /// Whether the `--max-time` budget is spent.
    pub(super) fn out_of_time(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

/// A mutant the time budget (or a cancelled run) left untested.
fn budget_skip(mutant: &Arc<Mutant>) -> MutantOutcome {
    MutantOutcome::skipped(mutant.clone(), TIME_BUDGET_FILTER)
}

pub(super) fn evaluate(ctx: &EvalCtx, mutant: &Arc<Mutant>) -> MutantOutcome {
    precheck(ctx, mutant).unwrap_or_else(|| evaluate_admitted(ctx, mutant))
}

/// The filter chain: `Some(skipped)` when `mutant` must not be tested, `None`
/// when it is admitted.
pub(super) fn precheck(ctx: &EvalCtx, mutant: &Arc<Mutant>) -> Option<MutantOutcome> {
    // Past the deadline nothing expensive starts, so the wall-clock ceiling
    // holds. The cheap filters still run: a mutant another shard owns, or no
    // test covers, was never going to be tested, and calling it `time-budget`
    // makes merge count it as untested work for a leftover wave. A costly one
    // (ty, the dominant per-mutant cost) only answers from memory; without an
    // answer the mutant goes on to the cache lookup, since one with a cached
    // verdict was admitted when it ran (a CI cache may hold verdicts but not
    // ty's answers). [`evaluate_admitted`] skips those it can't serve.
    let cancelled = ctx.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let out_of_time = cancelled || ctx.out_of_time();

    // Filter chain first — skip decisions depend on current filter config,
    // so we can't satisfy them from cache.
    for f in ctx.filters {
        if out_of_time && f.costly() && f.cached_verdict(mutant).is_none() {
            continue;
        }
        match f.admits(mutant) {
            Ok(true) => continue,
            Ok(false) => return Some(MutantOutcome::skipped(mutant.clone(), f.name())),
            Err(e) => {
                warn!(filter = f.name(), error = %e, "filter errored; admitting mutant");
            }
        }
    }
    cancelled.then(|| budget_skip(mutant))
}

/// Cache lookup, then a real run, for a mutant the filter chain admitted.
/// Past the deadline a cached verdict is still served, and anything that would
/// run a test is a `time-budget` skip. Mutants already running finish.
pub(super) fn evaluate_admitted(ctx: &EvalCtx, mutant: &Arc<Mutant>) -> MutantOutcome {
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
            if !ctx.out_of_time() && audit::picks_full_hit(ctx, &key) {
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
                    survivor_basis(
                        ctx.scope_prefix,
                        ctx.cfg,
                        ctx.test_tree,
                        ctx.cov_identity,
                        mutant,
                    ),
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
            compute_killer_scope(
                ctx.scope_prefix,
                ctx.cfg,
                ctx.test_tree,
                ctx.cov_identity,
                mutant,
                t,
            )
        });
        if let Some((outcome, killer)) = killer_hit {
            ctx.stats.killer_hits.fetch_add(1, Ordering::Relaxed);
            lock_recover(ctx.killer_hits).push(KillerHit {
                mutant: mutant.clone(),
                killer,
            });
            return outcome.rebind(mutant.clone());
        }
        if ctx.out_of_time() {
            return budget_skip(mutant);
        }
        // A cached survivor whose covering tests changed: every test it
        // passed before still passes, so run only the new or changed ones.
        if let Some(outcome) = survivor_delta(ctx, mutant, &key, hash, &scope) {
            return outcome;
        }
        ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
    }
    if ctx.out_of_time() {
        return budget_skip(mutant);
    }

    run_and_cache(ctx, mutant, key, scope, identity_hash)
}

/// Run `mutant` for real, remap it through the equiv detector, and cache the
/// verdict under `(identity_hash, scope)` — plus the killer scope when the
/// runner named the killing test.
pub(super) fn run_and_cache(
    ctx: &EvalCtx,
    mutant: &Arc<Mutant>,
    key: String,
    scope: String,
    identity_hash: Option<String>,
) -> MutantOutcome {
    let outcome = ctx
        .runner
        .run(mutant)
        .unwrap_or_else(|e| MutantOutcome::error(mutant.clone(), format!("{e:#}")));
    let outcome = audit::reproduce_flaky_kill(ctx, mutant, outcome);
    record(ctx, mutant, key, scope, identity_hash, outcome)
}

/// Remap a fresh `outcome` through the equiv detector and cache it under
/// `(key, identity_hash, scope)`, with the killer scope for a kill and the
/// survivor basis for a survivor.
pub(super) fn record(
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
            compute_killer_scope(
                ctx.scope_prefix,
                ctx.cfg,
                ctx.test_tree,
                ctx.cov_identity,
                mutant,
                t,
            )
        });
        let basis = matches!(
            outcome,
            MutantOutcome::Survived { .. } | MutantOutcome::Equivalent { .. }
        )
        .then(|| {
            survivor_basis(
                ctx.scope_prefix,
                ctx.cfg,
                ctx.test_tree,
                ctx.cov_identity,
                mutant,
            )
        })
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
pub(super) fn maybe_remap_equivalent(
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
pub(super) fn remap_cached_outcome(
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

#[cfg(test)]
mod tests;
