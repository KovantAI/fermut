//! Cache keying: the run-shape prefix, per-mutant identity hash and test
//! scopes, killer scopes, survivor bases and the survivor-delta re-check.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tracing::warn;

use super::evaluate::{record, remap_cached_outcome, EvalCtx};
use crate::ast_hash::ScopeMap;
use crate::cache::{SurvivorBasis, COV_KILLER_TAG};
use crate::config::{
    CacheScope, Config, CoverageConfig, ExecConfig, MemoryCap, RunnerKind, SidecarConfig,
};
use crate::cov_identity::CovIdentity;
use crate::mutator::Mutant;
use crate::report::MutantOutcome;
use crate::sync::lock_recover;
use crate::test_tree::TestTree;

/// Fingerprint of what decides the baseline's deselection: the pytest args
/// and run shape (`scope_prefix`), the tests tree, `PYTEST_ADDOPTS`, and every
/// pytest config file and `conftest.py` in the tests root's ancestors (where
/// pytest looks for `addopts` and root conftests).
pub(super) fn deselection_key(cfg: &Config, scope_prefix: &str, test_tree: &TestTree) -> String {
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

/// The covering tests a survivor's verdict rests on (see
/// [`SurvivorBasis`]), when they are known precisely: coverage contexts name
/// them and every one's file can be fingerprinted (the same conditions as
/// [`scoped_test_fingerprint`]). `None` otherwise — no delta then.
///
/// With a coverage identity (`cov`) it also records the source each test ran
/// ([`SurvivorBasis::sources`]), so a later source edit re-runs only the tests
/// that run the edited code.
pub(super) fn survivor_basis(
    prefix: &str,
    cfg: &Config,
    tree: &TestTree,
    cov_id: Option<&CovIdentity>,
    mutant: &Mutant,
) -> Option<SurvivorBasis> {
    let cov = cfg.coverage.contexts.as_ref()?;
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
    let sources = cov_id
        .map(|c| {
            ids.iter()
                .map(|id| (id.clone(), c.test_digest(id)))
                .collect()
        })
        .unwrap_or_default();
    Some(SurvivorBasis {
        prefix: prefix.to_string(),
        tests: ids.iter().cloned().collect(),
        files,
        sources,
    })
}

/// Seed for the survivor-delta audit sample (see [`survivor_delta`]).
pub(super) const DELTA_AUDIT_SEED: u64 = 0xde17_a5ed;

/// Re-check a cached survivor against only the covering tests that are new or
/// changed since its verdict. `None` when there is no usable cached survivor,
/// the run shape changed, more than half the covering tests changed, or the
/// runner can't select tests: the caller then runs the mutant fully.
///
/// A survivor passed every covering test; an unchanged test still passes and a
/// removed one can't kill it. The delta runs new tests without the old ones
/// before them, so an order-dependent kill can be missed: a deterministic
/// sample (`--cache-audit-rate`, and the first delta of each run) also runs
/// against every covering test, and that verdict stands.
pub(super) fn survivor_delta(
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
    let current = survivor_basis(
        ctx.scope_prefix,
        ctx.cfg,
        ctx.test_tree,
        ctx.cov_identity,
        mutant,
    )?;
    if current.prefix != old.prefix {
        return None;
    }
    let delta = current.rerun_delta(&old)?;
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

    let rate = ctx.cfg.sidecars.cache_audit_rate;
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

/// The cache-key file-identity hash for `mutant`. In `CacheScope::Scope`
/// mode this is the per-enclosing-scope composite; otherwise it's the
/// file-AST hash. Returns `None` when no hash is available for the file
/// (e.g., I/O error during the eager hash pass) so the caller skips the
/// cache for that mutant.
pub(super) fn mutant_identity_hash(
    cfg: &Config,
    mutant: &Mutant,
    file_hashes: &HashMap<PathBuf, String>,
    scope_maps: &HashMap<PathBuf, ScopeMap>,
    cov: Option<&CovIdentity>,
) -> Option<String> {
    if let (Some(cov), Some(ctx)) = (cov, &cfg.coverage.contexts) {
        if let Some(h) = cov.hash_for(ctx, mutant) {
            return Some(h);
        }
    }
    if matches!(cfg.sidecars.cache_scope, CacheScope::Scope) {
        if let Some(map) = scope_maps.get(&mutant.file) {
            return Some(map.scope_hash_for(mutant.range));
        }
    }
    file_hashes.get(&mutant.file).cloned()
}

/// Hash run-wide settings that affect outcomes without changing source bytes.
/// Mixed into every cached entry's scope so cache hits require the same shape.
pub(super) fn compute_scope_prefix(cfg: &Config) -> String {
    // No `..`: a new field doesn't compile until it is fed below or ignored
    // here by name. Ignored fields can't change a cached mutant's verdict, or
    // are keyed elsewhere.
    let Config {
        source_root,
        tests: _, // per mutant: `compute_mutant_scope`
        jobs: _,
        exec,
        // Which mutants are generated, kept or selected, not how one scores.
        ty_filter: _,
        ruff_filter: _,
        tce: _,
        experimental: _,
        mutate_migrations: _,
        parity: _,
        operator_profile: _,
        ops_allow: _,
        ops_deny: _,
        overrides: _,
        diff_base: _,
        since: _,
        sample_ratio: _,
        sample_seed: _,
        shard: _,
        mutants_from: _,
        select: _,
        exclude: _,
        ignore_patterns: _,
        only_dominators: _,
        inferred_audit_rate: _,
        coverage,
        hypothesis_seed,
        pytest_args,
        sidecars,
        smart_order: _,   // speed only
        pytest_plugin: _, // verdict-neutral
        unittest_pattern,
        unittest_top_level,
        unittest_cwd,
        equiv_detect: _, // hits are remapped: `remap_cached_outcome`
        fail_under: _,
        stryker_thresholds: _,
        record_kill_sets: _,
    } = cfg;
    let ExecConfig {
        runner,
        schemata: _, // same verdicts as a normal run
        python: _,   // fed through `run_interpreter`
        isolation: _,
        timeout_secs,
        // The two below move only the ceiling of a mutant's timeout. Not fed
        // so far; feeding them would empty existing caches.
        timeout_explicit: _,
        baseline_timeout_secs: _,
        timeout_factor,
        baseline_secs: _,
        max_time_secs: _,
        max_memory,
        verify_baseline: _,
        private_home,
        keep_output: _, // never cached
    } = exec;
    let CoverageConfig {
        path: _, // the selected tests are keyed per mutant
        contexts,
        unselected: _,
        note: _,
    } = coverage;
    let SidecarConfig {
        cache: _,
        cache_path: _,
        cache_audit_rate: _,
        cache_scope,
        history: _,
        history_path: _,
        kill_order_path: _,
        dominators_path: _,
        ledger_path: _,
    } = sidecars;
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
    h.update(format!("{:?}", cache_scope).as_bytes());
    h.update(b"|runner=");
    // Schemata shares the pytest tag: its verdicts match a normal run's, and
    // a cache built either way serves the other.
    h.update(runner_cache_tag(*runner).as_bytes());
    h.update(b"|python=");
    let used = crate::runner::python::run_interpreter(cfg);
    h.update(
        crate::runner::python::interpreter_identity(
            &used,
            &crate::history::resolve_root(source_root),
        )
        .as_bytes(),
    );
    h.update(b"|timeout=");
    h.update(timeout_secs.to_le_bytes());
    // A budgeted timeout can turn a slow survivor into a timeout, so the
    // factor (not the per-run budget, which moves with the baseline) scopes
    // the verdicts. Fed only when set: existing entries keep their scope.
    if let Some(f) = timeout_factor {
        h.update(b"|timeout_factor=");
        h.update(f.to_le_bytes());
    }
    // An explicit cap can turn a survivor into a kill; the auto cap is sized
    // so it only turns a timeout into one (both detected), so it isn't fed.
    if let MemoryCap::Bytes(b) = max_memory {
        h.update(b"|max_memory=");
        h.update(b.to_le_bytes());
    }
    h.update(b"|hseed=");
    if let Some(s) = hypothesis_seed {
        h.update(s.to_le_bytes());
    } else {
        h.update(b"none");
    }
    h.update(b"|pyhashseed=");
    h.update(crate::runner::hash_seed().as_bytes());
    // A shared real home let tests race across workers (false kills).
    h.update(if *private_home {
        &b"|home=private"[..]
    } else {
        &b"|home=real"[..]
    });
    h.update(b"|args=");
    for a in pytest_args {
        h.update(b"|");
        h.update(a.as_bytes());
    }
    // Which tests unittest discovers and where it runs them. Fed only when
    // set, so existing entries keep their scope.
    if let Some(p) = unittest_pattern {
        h.update(b"|ut_pattern=");
        h.update(p.as_bytes());
    }
    for (tag, dir) in [
        (&b"|ut_top="[..], unittest_top_level),
        (&b"|ut_cwd="[..], unittest_cwd),
    ] {
        if let Some(d) = dir {
            h.update(tag);
            h.update(d.as_os_str().as_encoded_bytes());
        }
    }
    h.update(b"|cov=");
    h.update(if contexts.is_some() {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    hex::encode(h.finalize())
}

/// Stable cache tag for `RunnerKind`. Hard-coded so renaming a variant
/// is a deliberate cache-busting change, not a silent one.
pub(super) fn runner_cache_tag(kind: RunnerKind) -> &'static str {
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
pub(super) fn compute_mutant_scope(
    prefix: &str,
    cfg: &Config,
    tree: &TestTree,
    mutant: &Mutant,
) -> String {
    let mut h = Sha256::new();
    h.update(prefix.as_bytes());
    let covering = cfg
        .coverage
        .contexts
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
///
/// With a coverage identity (`cov`), the scope also folds in the killer's own
/// source digest ([`CovIdentity::test_digest`]) and is tagged
/// [`COV_KILLER_TAG`]: the kill then holds across source edits the killer
/// never runs, so [`Cache::lookup_killer`](crate::cache::Cache::lookup_killer)
/// skips the whole-identity hash check for it.
pub(super) fn compute_killer_scope(
    prefix: &str,
    cfg: &Config,
    tree: &TestTree,
    cov: Option<&CovIdentity>,
    mutant: &Mutant,
    killer: &str,
) -> Option<String> {
    let ctx = cfg.coverage.contexts.as_ref()?;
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
    // v3: a coverage identity adds the killer's own source digest.
    h.update(b"|killer:v3=");
    h.update(killer.as_bytes());
    h.update(b"|tests:scoped=");
    h.update(fp.as_bytes());
    match cov {
        Some(cov) => {
            h.update(b"|cov=");
            h.update(cov.test_digest(killer).as_bytes());
            Some(format!("{COV_KILLER_TAG}{}", hex::encode(h.finalize())))
        }
        None => Some(hex::encode(h.finalize())),
    }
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
pub(super) fn scoped_test_fingerprint(
    cfg: &Config,
    tree: &TestTree,
    node_root: &Path,
    ids: &[String],
    by_test: bool,
) -> Option<String> {
    if matches!(cfg.exec.runner, RunnerKind::Unittest) || ids.is_empty() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExecConfig, SidecarConfig};
    use crate::config::{MemoryCap, RunnerKind};
    use crate::engine::tests::{arith_mutant, base_test_config, ScopeFixture};
    use crate::engine::*;
    use ruff_text_size::{TextRange, TextSize};

    #[test]
    fn schemata_shares_the_normal_runs_cache() {
        // Same verdicts by design, so turning schemata on or off keeps the
        // cache warm instead of re-running everything.
        let on = Config {
            exec: ExecConfig {
                schemata: true,
                ..base_test_config().exec
            },
            ..base_test_config()
        };
        let off = Config {
            exec: ExecConfig {
                schemata: false,
                ..base_test_config().exec
            },
            ..base_test_config()
        };
        assert_eq!(compute_scope_prefix(&on), compute_scope_prefix(&off));
        assert_eq!(runner_cache_tag(RunnerKind::Pytest), "pytest");
    }

    #[test]
    fn mutant_identity_hash_uses_scope_map_in_scope_mode() {
        // `bar`-side mutant: scope mode must produce a hash that survives a
        // body edit to `foo` (sibling top-level fn). File mode must not.
        use crate::config::CacheScope;
        let path = PathBuf::from("t.py");
        let src_a = "def foo():\n    return 1\n\ndef bar():\n    return 99\n";
        let src_b = "def foo():\n    return 42\n\ndef bar():\n    return 99\n";

        let map_a = ast_hash::compute_scope_map(src_a).unwrap();
        let map_b = ast_hash::compute_scope_map(src_b).unwrap();
        let mut maps_a = HashMap::new();
        maps_a.insert(path.clone(), map_a);
        let mut maps_b = HashMap::new();
        maps_b.insert(path.clone(), map_b);

        let mut files_a = HashMap::new();
        files_a.insert(path.clone(), ast_hash::hash_ast_source(src_a).unwrap());
        let mut files_b = HashMap::new();
        files_b.insert(path.clone(), ast_hash::hash_ast_source(src_b).unwrap());

        // Build a mutant pointing at the `99` literal in bar's body.
        let start = src_a.find("99").unwrap();
        let mut m = arith_mutant(src_a, "99", "100");
        m.file = path.clone();
        m.range = TextRange::new(
            TextSize::from(start as u32),
            TextSize::from((start + 2) as u32),
        );

        let scope_cfg = Config {
            sidecars: SidecarConfig {
                cache_scope: CacheScope::Scope,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };
        let file_cfg = Config {
            sidecars: SidecarConfig {
                cache_scope: CacheScope::File,
                ..base_test_config().sidecars
            },
            ..base_test_config()
        };

        // Scope mode: bar-side hash stable across edits to foo's body.
        let scope_a = mutant_identity_hash(&scope_cfg, &m, &files_a, &maps_a, None).unwrap();
        let scope_b = mutant_identity_hash(&scope_cfg, &m, &files_b, &maps_b, None).unwrap();
        assert_eq!(
            scope_a, scope_b,
            "scope-mode bar hash must survive foo edit"
        );

        // File mode: any AST change anywhere invalidates the hash.
        let file_a = mutant_identity_hash(&file_cfg, &m, &files_a, &maps_a, None).unwrap();
        let file_b = mutant_identity_hash(&file_cfg, &m, &files_b, &maps_b, None).unwrap();
        assert_ne!(file_a, file_b, "file-mode bar hash must change on foo edit");
    }

    #[test]
    fn scope_prefix_ignores_test_edits() {
        // The test fingerprint lives in the per-mutant scope now, not in the
        // prefix every entry shares.
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Pytest, true);
        let before = compute_scope_prefix(&cfg);
        fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
        assert_eq!(before, compute_scope_prefix(&cfg));
    }

    #[test]
    fn scope_prefix_tracks_the_private_home() {
        let on = base_test_config();
        let off = Config {
            exec: ExecConfig {
                private_home: false,
                ..base_test_config().exec
            },
            ..base_test_config()
        };
        assert_ne!(compute_scope_prefix(&on), compute_scope_prefix(&off));
    }

    #[cfg(unix)]
    #[test]
    fn scope_prefix_keys_the_interpreter_not_its_spelling() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("python3.13"), "").unwrap();
        for venv in ["a", "b"] {
            let bin = d.path().join(venv).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::os::unix::fs::symlink(d.path().join("python3.13"), bin.join("python")).unwrap();
        }
        let with = |p: &str| {
            compute_scope_prefix(&Config {
                exec: ExecConfig {
                    python: Some(d.path().join(p)),
                    ..base_test_config().exec
                },
                ..base_test_config()
            })
        };
        assert_eq!(with("a/bin/python"), with("b/../a/bin/python"));
        assert_ne!(with("a/bin/python"), with("b/bin/python"));
    }

    #[test]
    fn scope_prefix_tracks_the_timeout_factor() {
        let mut cfg = base_test_config();
        let unset = compute_scope_prefix(&cfg);
        cfg.exec.timeout_factor = Some(3.0);
        let three = compute_scope_prefix(&cfg);
        cfg.exec.timeout_factor = Some(4.0);
        assert_ne!(unset, three);
        assert_ne!(three, compute_scope_prefix(&cfg));
    }

    #[test]
    fn scope_prefix_tracks_only_an_explicit_memory_cap() {
        let mut cfg = base_test_config();
        let auto = compute_scope_prefix(&cfg);
        cfg.exec.max_memory = MemoryCap::Off;
        assert_eq!(
            auto,
            compute_scope_prefix(&cfg),
            "old caches keep their scope"
        );
        cfg.exec.max_memory = MemoryCap::Bytes(1 << 30);
        assert_ne!(auto, compute_scope_prefix(&cfg));
    }

    #[test]
    fn mutant_scope_survives_edit_to_non_covering_test() {
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Pytest, true);
        let before = fx.scope(&cfg, 1);
        assert_eq!(before, fx.scope(&cfg, 1), "scope must be stable");
        fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
        fx.write("tests/b/conftest.py", "b = 2\n");
        fx.write("tests/b/test_new.py", "def test_new(): pass\n");
        assert_eq!(
            before,
            fx.scope(&cfg, 1),
            "unrelated test edits keep the key"
        );
    }

    #[test]
    fn mutant_scope_changes_when_a_covering_test_is_edited() {
        // The core regression: editing a covering test (no source-AST change)
        // must invalidate the cached outcome, or an agent's add-test/re-run
        // loop reads the stale pre-edit verdict forever.
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Pytest, true);
        let before = fx.scope(&cfg, 1);
        fx.write("tests/a/test_a.py", "def test_a(): assert 1\n");
        assert_ne!(before, fx.scope(&cfg, 1));
    }

    #[test]
    fn mutant_scope_tracks_conftest_chain_and_support_files() {
        for (rel, body) in [
            ("tests/conftest.py", "root = 2\n"),
            ("tests/a/conftest.py", "a = 2\n"),
            ("tests/helpers.py", "def h(): return 1\n"),
            ("tests/b/data.json", "{}"),
        ] {
            let fx = ScopeFixture::new();
            let cfg = fx.config(RunnerKind::Pytest, true);
            let before = fx.scope(&cfg, 1);
            fx.write(rel, body);
            assert_ne!(before, fx.scope(&cfg, 1), "{rel} must invalidate");
        }
    }

    #[test]
    fn mutant_scope_changes_with_a_new_covering_test() {
        let fx = ScopeFixture::new();
        let before = fx.scope(&fx.config(RunnerKind::Pytest, true), 1);
        // Same files on disk, but test_b now also covers line 1.
        fx.write_coverage(&[
            (
                1,
                &["tests/a/test_a.py::test_a", "tests/b/test_b.py::test_b"],
            ),
            (2, &["tests/b/test_b.py::test_b"]),
        ]);
        assert_ne!(before, fx.scope(&fx.config(RunnerKind::Pytest, true), 1));
    }

    #[test]
    fn mutant_scope_resolves_parametrized_and_class_node_ids() {
        let fx = ScopeFixture::new();
        fx.write_coverage(&[(1, &["tests/a/test_a.py::TestA::test_x[1-2]"])]);
        let cfg = fx.config(RunnerKind::Pytest, true);
        let before = fx.scope(&cfg, 1);
        fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
        assert_eq!(
            before,
            fx.scope(&cfg, 1),
            "resolved to test_a.py, not the tree"
        );
        fx.write("tests/a/test_a.py", "def test_a(): assert 1\n");
        assert_ne!(before, fx.scope(&cfg, 1));
    }

    #[test]
    fn mutant_scope_falls_back_to_whole_tree() {
        // Each case must make an unrelated test edit invalidate the key.
        let edit_unrelated = |fx: &ScopeFixture| {
            fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
        };

        // No coverage.
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Pytest, false);
        let before = fx.scope(&cfg, 1);
        edit_unrelated(&fx);
        assert_ne!(before, fx.scope(&cfg, 1), "no coverage");

        // unittest ignores coverage selection and runs the full suite.
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Unittest, true);
        let before = fx.scope(&cfg, 1);
        edit_unrelated(&fx);
        assert_ne!(before, fx.scope(&cfg, 1), "unittest");

        // No recorded context for the line (line 3).
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Pytest, true);
        let before = fx.scope(&cfg, 3);
        edit_unrelated(&fx);
        assert_ne!(before, fx.scope(&cfg, 3), "no context");

        // Covering test outside the tests tree (a doctest-style id in src/).
        let fx = ScopeFixture::new();
        fx.write_coverage(&[(1, &["src/calc.py::calc"])]);
        let cfg = fx.config(RunnerKind::Pytest, true);
        let before = fx.scope(&cfg, 1);
        edit_unrelated(&fx);
        assert_ne!(before, fx.scope(&cfg, 1), "covering file outside tests/");
    }

    #[test]
    fn rstest_uses_scoped_fingerprint() {
        let fx = ScopeFixture::new();
        let cfg = fx.config(RunnerKind::Rstest, true);
        let before = fx.scope(&cfg, 1);
        fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
        assert_eq!(before, fx.scope(&cfg, 1));
    }

    #[test]
    fn hypothesis_seed_is_part_of_the_scope_prefix() {
        let seeded = |s| Config {
            hypothesis_seed: s,
            ..base_test_config()
        };
        let none = compute_scope_prefix(&seeded(None));
        let one = compute_scope_prefix(&seeded(Some(1)));
        assert_ne!(none, one);
        assert_ne!(one, compute_scope_prefix(&seeded(Some(2))));
        assert_eq!(one, compute_scope_prefix(&seeded(Some(1))));
    }

    #[test]
    fn hypothesis_seed_feeds_the_scope_prefix() {
        let none = base_test_config();
        let seeded = Config {
            hypothesis_seed: Some(7),
            ..base_test_config()
        };
        let other = Config {
            hypothesis_seed: Some(8),
            ..base_test_config()
        };
        let p = compute_scope_prefix(&seeded);
        assert_ne!(p, compute_scope_prefix(&none));
        assert_ne!(p, compute_scope_prefix(&other));
    }
}
