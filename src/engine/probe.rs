//! `fermut cache`: what a run would do with each mutant's cache entry, decided
//! the way [`super::evaluate_admitted`] decides it, without running anything.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Serialize;

use super::identity::{
    compute_killer_scope, compute_mutant_scope, deselection_key, mutant_identity_hash,
    survivor_basis,
};
use super::{
    analyze_unique_files, known_rejector, narrow_to_baseline, retain_requested_ops,
    select_candidates, FileArtifacts,
};
use crate::cache::Cache;
use crate::config::{CacheScope, Config, Selection};
use crate::cov_identity::CovIdentity;
use crate::filter::{self, select::TIME_BUDGET_FILTER};
use crate::history::compute_scope_prefix;
use crate::mutator::{self, Mutant};
use crate::report::{Counts, MutantOutcome, Report};
use crate::test_tree::TestTree;

/// How the next run would serve a mutant.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Lookup {
    /// Full `(source, scope)` key matches: served as is.
    Hit,
    /// Cached kill whose killing test is unchanged.
    KillerHit,
    /// Cached survivor re-checked against only its new or changed tests.
    SurvivorDelta,
    /// Runs in full.
    Miss,
    /// A filter skips it: never looked up.
    Filtered,
}

impl Lookup {
    /// The JSON name, for human output.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::KillerHit => "killer_hit",
            Self::SurvivorDelta => "survivor_delta",
            Self::Miss => "miss",
            Self::Filtered => "filtered",
        }
    }
}

/// One mutant's lookup and why.
#[derive(Serialize, Debug)]
pub struct Probe {
    /// [`Mutant::relative_key`], the cache key.
    pub key: String,
    pub lookup: Lookup,
    /// Short code for the cause (`unchanged`, `no_entry`, `source_changed`,
    /// `run_shape_changed`, `tests_changed`, `killer_changed`, ...).
    pub cause: &'static str,
    /// The cause in a sentence.
    pub detail: String,
    /// Status of the stored entry, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<&'static str>,
}

pub struct CacheProbe {
    /// The loaded cache (journal replayed).
    pub cache: Cache,
    /// One per mutant probed: every generated one, or the selection.
    pub probes: Vec<Probe>,
    /// Keys no current mutant has: their file was deleted, or it is still
    /// mutated but no longer yields that mutant. Entries for files outside
    /// this run (other packages, `exclude`d) are never orphans.
    pub orphans: Vec<String>,
    /// Tally of the verdicts still valid as they are ([`Lookup::Hit`],
    /// [`Lookup::KillerHit`]), the mutant ledger applied: what every run so
    /// far adds up to.
    pub verdicts: Counts,
    /// One per probe: its verdict when still valid, else a skip, by the filter
    /// that rejects it or as [`TIME_BUDGET_FILTER`] (not tested yet).
    pub outcomes: Vec<MutantOutcome>,
}

impl CacheProbe {
    /// The report a `--max-time` run of `cfg` would give with no time to test
    /// anything.
    pub fn into_report(self, cfg: &Config) -> Report {
        let mut report = Report::new(self.outcomes);
        report.config_hash = Some(crate::history::universe_hash(cfg));
        report.coverage_selection = Some(cfg.coverage.contexts.is_some());
        report.env = Some(crate::report::env::RunEnv::capture(cfg));
        report
    }
}

/// Probe the cache at `cfg.sidecars.cache_path` against the mutants `cfg` generates.
/// With `select`, only those mutants are probed (each selector must match).
pub fn probe(cfg: &Config, select: Option<&Selection>) -> Result<CacheProbe> {
    let all: Vec<Arc<Mutant>> =
        mutator::collect_from_tree(&cfg.source_root, &cfg.exclude, &cfg.ignore_patterns)
            .with_context(|| format!("collecting mutations under {}", cfg.source_root.display()))?
            .into_iter()
            .map(Arc::new)
            .collect();
    let root = crate::util::root::resolve_root(&cfg.source_root);
    let cache = Cache::load_inspect(&cfg.sidecars.cache_path);
    let orphans = orphans(&cache, &all, &root);

    let mut mutants = all;
    retain_requested_ops(&mut mutants, cfg);
    // As `prepare` builds them, so hashes and scopes match a real run's.
    let mut files = analyze_unique_files(
        &mutants,
        matches!(cfg.sidecars.cache_scope, CacheScope::Scope),
        false,
    );
    files.root = root;
    if let (CacheScope::Coverage, Some(ctx)) = (cfg.sidecars.cache_scope, &cfg.coverage.contexts) {
        files.cov = Some(CovIdentity::build(
            ctx,
            &cfg.tests_path(),
            files.hashes.keys().map(std::path::PathBuf::as_path),
        ));
    }
    if let Some(sel) = select {
        let ids = filter::select::resolve(sel, &select_candidates(&mutants, &files))?;
        mutants.retain(|m| ids.contains(&m.id));
    }
    let prefix = compute_scope_prefix(cfg);
    let tree = TestTree::walk(&cfg.tests_path());
    // The narrowing the last baseline's deselection gives a run, as `prepare`.
    let narrowed = cache
        .deselection(&deselection_key(cfg, &prefix, &tree))
        .and_then(|d| narrow_to_baseline(cfg, d));
    let cfg = narrowed.as_ref().unwrap_or(cfg);
    let chain = filter::build_chain(cfg)?;
    let rejected: HashMap<&str, &str> = mutants
        .iter()
        .filter_map(|m| Some((m.id.as_str(), known_rejector(&chain, m)?)))
        .collect();

    let probes: Vec<Probe> = mutants
        .iter()
        .map(|m| {
            if !rejected.contains_key(m.id.as_str()) {
                classify(cfg, &cache, &files, &prefix, &tree, m)
            } else {
                Probe {
                    key: m.relative_key(&files.root),
                    lookup: Lookup::Filtered,
                    cause: "filtered",
                    detail: "a filter skips it (ops, coverage, diff, sample, ...); never looked up"
                        .into(),
                    cached: None,
                }
            }
        })
        .collect();
    let mut outcomes: Vec<MutantOutcome> = mutants
        .iter()
        .zip(&probes)
        .map(|(m, p)| {
            let entry = match p.lookup {
                Lookup::Hit | Lookup::KillerHit => cache.get(&p.key),
                _ => None,
            };
            match entry {
                Some(e) => e.outcome.clone().rebind(m.clone()),
                None => {
                    let filter = rejected.get(m.id.as_str()).copied();
                    MutantOutcome::skipped(m.clone(), filter.unwrap_or(TIME_BUDGET_FILTER))
                }
            }
        })
        .collect();
    crate::ledger::apply(&cfg.sidecars.ledger_path, &files.root, &mut outcomes, false)?;
    Ok(CacheProbe {
        cache,
        probes,
        orphans,
        verdicts: Counts {
            skipped: 0,
            ..Counts::of(&outcomes)
        },
        outcomes,
    })
}

/// The file part of a cache key (`src/m.py::f@3:...` → `src/m.py`).
fn key_file(key: &str) -> &str {
    key.split_once("::").map_or(key, |(f, _)| f)
}

fn orphans(cache: &Cache, all: &[Arc<Mutant>], root: &Path) -> Vec<String> {
    let live: HashSet<String> = all.iter().map(|m| m.relative_key(root)).collect();
    let mutated: HashSet<&str> = live.iter().map(|k| key_file(k)).collect();
    let mut out: Vec<String> = cache
        .iter()
        .map(|(k, _)| k)
        .filter(|k| {
            !live.contains(*k) && {
                let f = key_file(k);
                mutated.contains(f) || !root.join(f).exists()
            }
        })
        .cloned()
        .collect();
    out.sort();
    out
}

/// Mirrors [`super::evaluate_admitted`]'s lookup order: full key, killer,
/// survivor delta, else a miss with its cause.
fn classify(
    cfg: &Config,
    cache: &Cache,
    files: &FileArtifacts,
    prefix: &str,
    tree: &TestTree,
    m: &Arc<Mutant>,
) -> Probe {
    let key = m.relative_key(&files.root);
    let entry = cache.get(&key);
    let cached = entry.map(|e| e.outcome.status_label());
    let probe = |lookup, cause, detail: String| Probe {
        key: key.clone(),
        lookup,
        cause,
        detail,
        cached,
    };
    let Some(hash) =
        mutant_identity_hash(cfg, m, &files.hashes, &files.scope_maps, files.cov.as_ref())
    else {
        return probe(
            Lookup::Miss,
            "no_hash",
            "its file couldn't be hashed; the cache is skipped".into(),
        );
    };
    let scope = compute_mutant_scope(prefix, cfg, tree, m);
    if cache.lookup_entry(&key, &hash, &scope).is_some() {
        return probe(
            Lookup::Hit,
            "unchanged",
            "source and covering tests unchanged".into(),
        );
    }
    if let Some((_, killer)) = cache.lookup_killer(&key, &hash, |t| {
        compute_killer_scope(prefix, cfg, tree, files.cov.as_ref(), m, t)
    }) {
        return probe(
            Lookup::KillerHit,
            "killer_unchanged",
            format!("other covering tests changed, but its killer {killer} didn't"),
        );
    }
    let current = survivor_basis(prefix, cfg, tree, files.cov.as_ref(), m);
    if cfg.record_kill_sets.is_none() {
        if let (Some((_, _, old)), Some(cur)) = (cache.lookup_survivor(&key, &hash), &current) {
            if cur.prefix == old.prefix {
                let Some(delta) = cur.rerun_delta(&old) else {
                    return probe(
                        Lookup::Miss,
                        "most_tests_changed",
                        format!(
                            "more than half of its {} covering tests changed; a full run is cheaper",
                            cur.tests.len()
                        ),
                    );
                };
                let detail = if delta.is_empty() {
                    "covering tests were only removed; nothing to re-run".into()
                } else {
                    format!(
                        "re-runs {} of {} covering tests: {}",
                        delta.len(),
                        cur.tests.len(),
                        list(&delta)
                    )
                };
                return probe(Lookup::SurvivorDelta, "tests_changed", detail);
            }
        }
    }

    let Some(e) = entry else {
        return probe(
            Lookup::Miss,
            "no_entry",
            "no entry: never run, or its code moved or changed shape since".into(),
        );
    };
    if e.file_hash != hash {
        let what = match cfg.sidecars.cache_scope {
            CacheScope::File => "its file",
            CacheScope::Scope => "its enclosing scope",
            CacheScope::Coverage => "the code its covering tests run",
        };
        return probe(
            Lookup::Miss,
            "source_changed",
            format!("source changed: {what} was edited"),
        );
    }
    let shape =
        "run shape changed (runner, interpreter, timeout, pytest args, coverage on/off, ...)";
    if let Some(old) = &e.basis {
        if old.prefix != prefix {
            return probe(Lookup::Miss, "run_shape_changed", shape.into());
        }
        let detail = match &current {
            Some(cur) => format!("covering tests changed: {}", list(&cur.delta_from(old))),
            None => "covering tests changed and can't be fingerprinted one by one".into(),
        };
        return probe(Lookup::Miss, "tests_changed", detail);
    }
    if let (Some(_), Some(killer)) = (&e.killer_scope, e.outcome.killer()) {
        let detail = match compute_killer_scope(prefix, cfg, tree, files.cov.as_ref(), m, killer) {
            None => format!("its killer {killer} no longer covers it"),
            Some(_) => format!("its killer {killer} changed, or the {shape}"),
        };
        return probe(Lookup::Miss, "killer_changed", detail);
    }
    probe(
        Lookup::Miss,
        "scope_changed",
        format!("covering tests changed, or the {shape}"),
    )
}

/// Up to five test ids, then a count.
fn list(tests: &[String]) -> String {
    const SHOW: usize = 5;
    let mut s = tests
        .iter()
        .take(SHOW)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if tests.len() > SHOW {
        s.push_str(&format!(" (+{} more)", tests.len() - SHOW));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SidecarConfig;

    #[test]
    fn orphans_are_dead_keys_in_mutated_or_deleted_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/m.py"), "def f(a, b):\n    return a + b\n").unwrap();
        std::fs::write(root.join("other.py"), "x = 1\n").unwrap();
        let all: Vec<Arc<Mutant>> = mutator::collect_from_tree(&root.join("pkg"), &[], &[])
            .unwrap()
            .into_iter()
            .map(Arc::new)
            .collect();
        let live = all[0].relative_key(&root);
        let mut cache = Cache::default();
        // Keys carry the native separator (`pkg\\m.py` on Windows).
        let gone = format!("{}::f@0:gone:+->*", key_file(&live)); // mutated file, mutant gone
        for key in [
            live.as_str(),
            gone.as_str(),
            "other.py::<module>@0:x:1->2", // file not mutated this run: kept
            "pkg/deleted.py::f@0:x:1->2",  // file deleted
        ] {
            cache.insert(
                key.into(),
                "h".into(),
                "s".into(),
                MutantOutcome::killed(all[0].clone()),
            );
        }
        assert_eq!(
            orphans(&cache, &all, &root),
            ["pkg/deleted.py::f@0:x:1->2", gone.as_str()]
        );
    }

    /// The causes `probe_classifies_each_entry_shape_as_a_run_would` can't
    /// reach with one config: each is one entry, classified directly.
    #[test]
    fn classify_names_the_remaining_causes() {
        use crate::config::RunnerKind;
        use crate::engine::tests::ScopeFixture;

        let fx = ScopeFixture::new();
        let mut cfg = fx.config(RunnerKind::Pytest, true);
        let all: Vec<Arc<Mutant>> = mutator::collect_from_tree(&cfg.source_root, &[], &[])
            .unwrap()
            .into_iter()
            .map(Arc::new)
            .collect();
        let mut files = analyze_unique_files(&all, false, false);
        files.root = crate::util::root::resolve_root(&cfg.source_root);
        let prefix = compute_scope_prefix(&cfg);
        let tree = TestTree::walk(&cfg.tests_path());
        let m = all.iter().find(|m| m.line == 1).unwrap();
        let key = m.relative_key(&files.root);
        let hash = mutant_identity_hash(&cfg, m, &files.hashes, &files.scope_maps, None).unwrap();
        let basis = survivor_basis(&prefix, &cfg, &tree, None, m).unwrap();
        let one = |hash: &str, outcome, killer_scope, basis| {
            let mut c = Cache::default();
            c.insert_checked(
                key.clone(),
                hash.into(),
                "stale".into(),
                outcome,
                false,
                killer_scope,
                basis,
            );
            c
        };
        let classify = |cfg: &Config, files: &FileArtifacts, cache: &Cache| {
            let p = classify(cfg, cache, files, &prefix, &tree, m);
            (p.cause, p.detail)
        };

        let mut bare = analyze_unique_files(&[], false, false);
        bare.root = files.root.clone();
        assert_eq!(classify(&cfg, &bare, &Cache::default()).0, "no_hash");

        let edited = one("old", MutantOutcome::killed(m.clone()), None, None);
        for (scope, what) in [
            (CacheScope::Scope, "its enclosing scope"),
            (CacheScope::Coverage, "the code its covering tests run"),
        ] {
            let c = Config {
                sidecars: SidecarConfig {
                    cache_scope: scope,
                    ..cfg.clone().sidecars
                },
                ..cfg.clone()
            };
            let detail = format!("source changed: {what} was edited");
            assert_eq!(classify(&c, &files, &edited), ("source_changed", detail));
        }

        let same = one(&hash, MutantOutcome::survived(m.clone()), None, Some(basis));
        let removed = "covering tests were only removed; nothing to re-run".to_string();
        assert_eq!(classify(&cfg, &files, &same), ("tests_changed", removed));
        // Recording kill sets re-runs survivors in full.
        let rec = Config {
            record_kill_sets: Some("ks.json".into()),
            ..cfg.clone()
        };
        let (cause, detail) = classify(&rec, &files, &same);
        assert_eq!(cause, "tests_changed");
        assert!(detail.starts_with("covering tests changed: "), "{detail}");

        let test_b = "tests/b/test_b.py::test_b";
        let elsewhere = one(
            &hash,
            MutantOutcome::killed_by(m.clone(), Some(test_b.into())),
            Some("stale".into()),
            None,
        );
        let detail = format!("its killer {test_b} no longer covers it");
        assert_eq!(
            classify(&cfg, &files, &elsewhere),
            ("killer_changed", detail)
        );

        // Coverage scope builds the coverage identity before probing.
        cfg.sidecars.cache_path = fx.root().join(".fermut/cache.json");
        cfg.sidecars.cache_scope = CacheScope::Coverage;
        assert_eq!(probe(&cfg, None).unwrap().probes.len(), all.len());
    }

    #[test]
    fn label_is_the_json_name() {
        for l in [
            Lookup::Hit,
            Lookup::KillerHit,
            Lookup::SurvivorDelta,
            Lookup::Miss,
            Lookup::Filtered,
        ] {
            assert_eq!(serde_json::to_value(l).unwrap(), l.label());
        }
    }

    #[test]
    fn list_shows_five_then_a_count() {
        let ids = |n: usize| (0..n).map(|i| format!("t{i}")).collect::<Vec<_>>();
        assert_eq!(list(&ids(5)), "t0, t1, t2, t3, t4");
        assert_eq!(list(&ids(7)), "t0, t1, t2, t3, t4 (+2 more)");
    }

    /// Each cached entry shape lands on the lookup and cause a run would
    /// give it. `src/calc.py`: line 1 covered by test_a, line 2 by test_b,
    /// line 3 by nothing (filtered).
    #[test]
    #[expect(clippy::too_many_lines, reason = "one table of cases")]
    fn probe_classifies_each_entry_shape_as_a_run_would() {
        use crate::config::RunnerKind;
        use crate::engine::tests::ScopeFixture;
        use std::collections::HashMap;

        let fx = ScopeFixture::new();
        let mut cfg = fx.config(RunnerKind::Pytest, true);
        cfg.sidecars.cache_path = fx.root().join(".fermut/cache.json");
        let all: Vec<Arc<Mutant>> = mutator::collect_from_tree(&cfg.source_root, &[], &[])
            .unwrap()
            .into_iter()
            .map(Arc::new)
            .collect();
        let root = crate::util::root::resolve_root(&cfg.source_root);
        let files = analyze_unique_files(&all, false, false);
        let prefix = compute_scope_prefix(&cfg);
        let tree = TestTree::walk(&cfg.tests_path());
        let on = |line: u32| all.iter().filter(move |m| m.line == line);
        let (l1, l2): (Vec<_>, Vec<_>) = (on(1).collect(), on(2).collect());
        assert!(l1.len() >= 8 && l2.len() >= 2 && on(3).count() > 0);
        let hash = |m: &Mutant| {
            mutant_identity_hash(&cfg, m, &files.hashes, &files.scope_maps, None).unwrap()
        };
        let key = |m: &Mutant| m.relative_key(&root);
        let (test_a, test_b) = ("tests/a/test_a.py::test_a", "tests/b/test_b.py::test_b");

        let mut cache = Cache::default();
        let mut put = |m: &Arc<Mutant>, h: String, scope: &str, outcome, killer_scope, basis| {
            cache.insert_checked(key(m), h, scope.into(), outcome, false, killer_scope, basis);
        };
        let basis = survivor_basis(&prefix, &cfg, &tree, None, l1[2]).unwrap();
        let mut edited = basis.clone();
        edited.files.values_mut().for_each(|fp| *fp = "old".into());
        let mut other_shape = basis.clone();
        other_shape.prefix = "other".into();
        let killed = |m: &Arc<Mutant>, t: &str| MutantOutcome::killed_by(m.clone(), Some(t.into()));
        put(
            l1[0],
            hash(l1[0]),
            &compute_mutant_scope(&prefix, &cfg, &tree, l1[0]),
            MutantOutcome::killed(l1[0].clone()),
            None,
            None,
        );
        let ks = compute_killer_scope(&prefix, &cfg, &tree, None, l1[1], test_a);
        put(l1[1], hash(l1[1]), "stale", killed(l1[1], test_a), ks, None);
        put(
            l1[2],
            hash(l1[2]),
            "stale",
            MutantOutcome::survived(l1[2].clone()),
            None,
            Some(edited),
        );
        put(
            l1[3],
            hash(l1[3]),
            "stale",
            MutantOutcome::survived(l1[3].clone()),
            None,
            Some(other_shape),
        );
        put(
            l1[4],
            "stale".into(),
            "stale",
            MutantOutcome::killed(l1[4].clone()),
            None,
            None,
        );
        put(
            l1[5],
            hash(l1[5]),
            "stale",
            MutantOutcome::killed(l1[5].clone()),
            None,
            None,
        );
        put(
            l2[0],
            hash(l2[0]),
            "stale",
            killed(l2[0], test_b),
            Some("stale".into()),
            None,
        );
        // Same basis as now: only removals, nothing to re-run.
        let same = survivor_basis(&prefix, &cfg, &tree, None, l1[6]);
        put(
            l1[6],
            hash(l1[6]),
            "stale",
            MutantOutcome::survived(l1[6].clone()),
            None,
            same,
        );
        // Killer test_b doesn't cover line 1.
        put(
            l1[7],
            hash(l1[7]),
            "stale",
            killed(l1[7], test_b),
            Some("stale".into()),
            None,
        );
        let gone = format!("{}::gone", key_file(&key(l1[0])));
        cache.insert(
            gone.clone(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(l1[0].clone()),
        );
        cache.save(&cfg.sidecars.cache_path).unwrap();

        let p = probe(&cfg, None).unwrap();
        // Only the hit and the killer hit still hold; a delta has tests to re-run.
        assert_eq!((p.verdicts.killed, p.verdicts.total()), (2, 2));
        assert_eq!(p.cache.len(), 10);
        assert_eq!(p.orphans, [gone]);
        let got: HashMap<&str, (Lookup, &str, Option<&str>)> = p
            .probes
            .iter()
            .map(|pr| (pr.key.as_str(), (pr.lookup, pr.cause, pr.cached)))
            .collect();
        let at = |m: &Mutant| got[key(m).as_str()];
        assert_eq!(at(l1[0]), (Lookup::Hit, "unchanged", Some("killed")));
        assert_eq!(
            at(l1[1]),
            (Lookup::KillerHit, "killer_unchanged", Some("killed"))
        );
        assert_eq!(
            at(l1[2]),
            (Lookup::Miss, "most_tests_changed", Some("survived"))
        );
        assert_eq!(
            at(l1[3]),
            (Lookup::Miss, "run_shape_changed", Some("survived"))
        );
        assert_eq!(at(l1[4]), (Lookup::Miss, "source_changed", Some("killed")));
        assert_eq!(at(l1[5]), (Lookup::Miss, "scope_changed", Some("killed")));
        assert_eq!(at(l2[0]), (Lookup::Miss, "killer_changed", Some("killed")));
        assert_eq!(at(l2[1]), (Lookup::Miss, "no_entry", None));
        assert!(on(3).all(|m| at(m).0 == Lookup::Filtered));

        let detail = |m: &Mutant| {
            let pr = p.probes.iter().find(|pr| pr.key == key(m)).unwrap();
            (pr.lookup, pr.cause, pr.detail.as_str())
        };
        assert_eq!(
            detail(l1[6]),
            (
                Lookup::SurvivorDelta,
                "tests_changed",
                "covering tests were only removed; nothing to re-run"
            )
        );
        assert_eq!(
            detail(l1[7]),
            (
                Lookup::Miss,
                "killer_changed",
                format!("its killer {test_b} no longer covers it").as_str()
            )
        );

        let no_hash = FileArtifacts {
            root: root.clone(),
            ..Default::default()
        };
        let pr = classify(&cfg, &p.cache, &no_hash, &prefix, &tree, l1[0]);
        assert_eq!((pr.lookup, pr.cause), (Lookup::Miss, "no_hash"));

        let sel = |m: &Mutant| Selection {
            selectors: vec![key(m)],
            ..Default::default()
        };
        let one = probe(&cfg, Some(&sel(l1[0]))).unwrap();
        assert_eq!(one.probes.len(), 1);
        assert_eq!(one.probes[0].key, key(l1[0]));

        // Recording kill sets turns survivor deltas off: a plain miss.
        let rec = Config {
            record_kill_sets: Some(root.join("kill-sets.json")),
            ..cfg.clone()
        };
        let one = probe(&rec, Some(&sel(l1[2]))).unwrap();
        assert_eq!(
            (one.probes[0].lookup, one.probes[0].detail.as_str()),
            (
                Lookup::Miss,
                format!("covering tests changed: {test_a}").as_str()
            )
        );

        for (scope, what) in [
            (CacheScope::Scope, "its enclosing scope"),
            (CacheScope::Coverage, "the code its covering tests run"),
        ] {
            let cfg = Config {
                sidecars: SidecarConfig {
                    cache_scope: scope,
                    ..cfg.clone().sidecars
                },
                ..cfg.clone()
            };
            let one = probe(&cfg, Some(&sel(l1[4]))).unwrap();
            assert_eq!(
                one.probes[0].detail,
                format!("source changed: {what} was edited")
            );
        }
    }
}
