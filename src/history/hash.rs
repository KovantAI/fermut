//! The two hashes of a run's settings, from one list ([`hash_settings`]):
//! [`HistoryEntry::config_hash`] (are two runs' scores comparable?) and the
//! cache scope prefix (does a cached verdict still hold?).
//!
//! [`HistoryEntry::config_hash`]: super::HistoryEntry::config_hash

use std::collections::HashSet;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::config::{
    Config, CoverageConfig, ExecConfig, MemoryCap, OperatorProfile, PathOverrides, RunnerKind,
    SidecarConfig,
};
use crate::mutator::Operator;
use crate::util::absolutize;

/// Stable hex digest of the run-shape config — see `HistoryEntry::config_hash`.
/// Format-versioned (`v2|…`) so we can rev the shape without colliding with
/// older entries; bump the prefix if the inputs ever change.
pub fn config_hash(cfg: &Config) -> String {
    hash_settings(cfg, Purpose::Run)
}

/// [`config_hash`] of the whole run, ignoring `--shard` and `--mutants-from`
/// (a leftover wave is one more slice of the same run). Every shard of one
/// run shares it, and it equals an unsharded run's `config_hash`, so it is
/// what `fermut merge` stamps on the merged entry: the union of all `n` shards
/// is the whole universe, comparable to an unsharded run.
pub fn universe_hash(cfg: &Config) -> String {
    hash_settings(cfg, Purpose::Universe)
}

/// Hash run-wide settings that affect outcomes without changing source bytes.
/// Mixed into every cached entry's scope so cache hits require the same shape.
pub(crate) fn compute_scope_prefix(cfg: &Config) -> String {
    hash_settings(cfg, Purpose::Cache)
}

/// Which hash [`hash_settings`] computes.
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    /// [`config_hash`].
    Run,
    /// [`universe_hash`]: [`Self::Run`] without the slice of the run.
    Universe,
    /// [`compute_scope_prefix`].
    Cache,
}

/// The hash being computed. Each method feeds `tag` then `value`, or nothing
/// when the setting isn't part of this hash.
struct Feed {
    purpose: Purpose,
    hash: Sha256,
}

impl Feed {
    fn both(&mut self, tag: &str, value: impl AsRef<[u8]>) {
        self.hash.update(tag);
        self.hash.update(value);
    }

    /// `config_hash` and `universe_hash` only.
    fn history(&mut self, tag: &str, value: impl AsRef<[u8]>) {
        if self.purpose != Purpose::Cache {
            self.both(tag, value);
        }
    }

    /// The cache scope only.
    fn cache(&mut self, tag: &str, value: impl AsRef<[u8]>) {
        if self.purpose == Purpose::Cache {
            self.both(tag, value);
        }
    }
}

/// Every setting, which hash it feeds and in what form.
///
/// The bytes and their order are what users' caches and trend histories are
/// keyed on. Feed a new setting only when it isn't at its default, so existing
/// keys stay the same.
#[expect(clippy::too_many_lines, reason = "one decision per `Config` field")]
fn hash_settings(cfg: &Config, purpose: Purpose) -> String {
    // No `..`: a new field doesn't compile until it is fed below or ignored
    // here by name. Ignored fields change neither which mutants are scored nor
    // what their verdicts mean.
    let Config {
        source_root,     // paths are relative to its project; itself not hashed
        source_roots: _, // which targets, like `source_root`
        tests: _,        // fed through `tests_paths()`
        jobs: _,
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
        smart_order: _,   // speed only
        pytest_plugin: _, // verdict-neutral
        sample_ratio,
        sample_seed,
        shard,
        mutants_from,
        select: _, // such a run splices into the full run's report
        unittest_pattern,
        unittest_top_level,
        unittest_cwd,
        equiv_detect,
        fail_under: _,         // a gate on the score, not part of it
        stryker_thresholds: _, // display only
        include,
        exclude,
        ignore_patterns,
        custom_ops,
        record_kill_sets: _, // extra output, same verdicts
        gradual: _,          // order, and re-runs of cached verdicts
        only_dominators,
        inferred_audit_rate: _,
    } = cfg;
    let ExecConfig {
        runner,
        schemata: _, // same verdicts as a normal run
        python,
        isolation: _,
        timeout_secs,
        timeout_explicit: _,      // fed through `hashed_timeout_ceiling`
        baseline_timeout_secs: _, // same
        timeout_factor,
        baseline_secs: _, // a measurement, differs every run
        max_time_secs: _, // a leftover wave must share its first run's hash
        max_memory,
        verify_baseline: _,
        private_home,
        keep_output: _, // never cached
    } = exec;
    let CoverageConfig {
        path: coverage_path,
        contexts,
        unselected: _, // only names the skip reason
        note: _,
    } = coverage;
    // `roots` are absolute checkout paths.
    let PathOverrides { roots: _, entries } = overrides;
    // Where results are stored and reused.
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

    // Paths are fed relative to the project root: absolute ones would give
    // every checkout its own history and cache.
    let root = crate::util::root::resolve_root(source_root);
    let mut h = Feed {
        purpose,
        hash: Sha256::new(),
    };

    // v2: folds in the mutant-universe / comparability inputs the score
    // actually depends on but v1 ignored: everything from `|exp=` down.
    h.history("v2", "");
    // v8 also folds in the private-home setting and the pinned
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
    h.cache("v8", "");
    h.cache("|cache_scope=", format!("{cache_scope:?}"));

    // How a mutant is run: these can change its verdict, so they feed both.
    h.history("|runner=", format!("{runner:?}"));
    h.cache("|runner=", runner_cache_tag(*runner));
    if purpose == Purpose::Cache {
        let used = crate::runner::python::run_interpreter(cfg);
        let identity = crate::runner::python::interpreter_identity(&used, &root);
        h.cache("|python=", identity);
    }
    // Not `interpreter_identity`: it names the base Python a venv links to,
    // so every patch upgrade would start a new history.
    let python = python.as_deref().map(|p| sized(&rel_to(&root, p)));
    h.history("|python=", python.unwrap_or_else(none));
    h.both("|timeout=", timeout_secs.to_le_bytes());
    // How far a slow mutant's deadline may be extended: a survivor under a high
    // ceiling can be `timed_out` under a low one.
    if let Some(secs) = cfg.hashed_timeout_ceiling() {
        h.both("|timeout_ceiling=", secs.to_le_bytes());
    }
    // A budgeted timeout can turn a slow survivor into a timeout. The factor,
    // not the per-run budget, which moves with the baseline.
    if let Some(f) = timeout_factor {
        h.both("|timeout_factor=", f.to_le_bytes());
    }
    // An explicit cap can turn a survivor into a kill; the auto cap is sized
    // so it only turns a timeout into one (both detected), so it isn't fed.
    if let MemoryCap::Bytes(b) = max_memory {
        h.both("|max_memory=", b.to_le_bytes());
    }
    let hseed = hypothesis_seed.map(|s| s.to_le_bytes().to_vec());
    h.both("|hseed=", hseed.unwrap_or_else(none));
    // A shared real home let tests race across workers (false kills). History
    // has both this and the hash seed only when they aren't the default, so
    // entries from before either setting keep their hash. The cache has them
    // always, and in the other order.
    if !private_home {
        h.history("|home=", "real");
    }
    let seed = crate::runner::hash_seed();
    if seed != crate::runner::DEFAULT_HASH_SEED {
        h.history("|pyhashseed=", &seed);
    }
    h.cache("|pyhashseed=", &seed);
    h.cache("|home=", if *private_home { "private" } else { "real" });
    h.history("|args=", list(pytest_args));
    h.cache("|args=", "");
    for a in pytest_args {
        h.cache("|", a);
    }
    // Which tests unittest discovers and where it runs them.
    if let Some(p) = unittest_pattern {
        h.history("|ut_pattern=", sized(p));
        h.cache("|ut_pattern=", p);
    }
    for (tag, dir) in [("|ut_top=", unittest_top_level), ("|ut_cwd=", unittest_cwd)] {
        if let Some(d) = dir {
            let d = rel_to(&root, d);
            h.history(tag, sized(&d));
            h.cache(tag, d);
        }
    }
    h.both("|cov=", on_off(contexts.is_some()));

    // Which mutants are generated, kept or selected: history only. Two runs
    // that differ here score different universes and aren't comparable, but a
    // mutant in both has the same verdict.
    h.history("|exp=", on_off(*experimental));
    if *mutate_migrations {
        h.history("|migrations=", "on");
    }
    h.history("", ops(ops_allow.as_ref(), ops_deny));
    h.history("|parity=", on_off(*parity));
    // Not fed for `classic`, the default before 0.7: classic history keeps its
    // hash, and the switch of the default to `minimal` shows in `trend` as a
    // config step, not a score regression.
    if *operator_profile != OperatorProfile::Classic {
        h.history("|profile=", operator_profile.name());
    }
    for o in entries {
        h.history("|override=", "");
        for p in &o.paths {
            h.history("", sized(p));
        }
        h.history("", o.operator_profile.name());
        h.history("", ops(o.ops_allow.as_ref(), &o.ops_deny));
    }
    // A run with inferred kills is not comparable to an all-observed one.
    if *only_dominators {
        h.history("|dominators=", "inferred");
    }
    // `--since` and `--diff-only` are mutually exclusive at the parser.
    h.history("|scope=", "");
    match (since, diff_base) {
        (Some(spec), _) => h.history("since:", sized(spec)),
        (None, Some(base)) => h.history("diff:", sized(base)),
        (None, None) => h.history("full", ""),
    }
    // The seed selects the subset, so it matters only with a ratio.
    h.history("|sample=", "");
    match sample_ratio {
        Some(r) => {
            h.history("ratio:", r.to_bits().to_le_bytes());
            h.history(":seed:", sample_seed.unwrap_or(0).to_le_bytes());
        }
        None => h.history("none", ""),
    }
    if !include.paths.is_empty() {
        h.history("|include=", list(&sorted(&include.paths)));
    }
    let excluded = (!exclude.is_empty()).then(|| list(&sorted(exclude)));
    h.history("|exclude=", excluded.unwrap_or_else(none));
    if !ignore_patterns.is_empty() {
        h.history("|ignore_patterns=", list(&sorted(ignore_patterns)));
    }
    // Their code isn't fed, as fermut's own version isn't. A verdict is keyed on
    // the replacement text, so an edited operator can't make one wrong.
    if let Some(custom) = custom_ops {
        let ops = custom.targets.iter().map(|(n, t)| format!("{n}={t}"));
        h.history("|custom_ops=", list(&ops.collect::<Vec<_>>()));
    }
    // One slice of a run: index and total both pick the mutants, and a leftover
    // wave tests only what its report left unresolved.
    let whole = purpose == Purpose::Universe;
    h.history("|shard=", "");
    match shard.filter(|_| !whole) {
        Some((index, total)) => {
            h.history("", index.to_le_bytes());
            h.history("/", total.to_le_bytes());
        }
        None => h.history("none", ""),
    }
    if let Some(report) = mutants_from.as_ref().filter(|_| !whole) {
        h.history("|mutants_from=", sized(&report.to_string_lossy()));
    }
    // These drop mutants before they run, shrinking the denominator.
    h.history("|ruff=", on_off(*ruff_filter));
    h.history("|ty=", on_off(*ty_filter));
    h.history("|tce=", on_off(*tce));
    // Turns survivors into `Equivalent`, out of the denominator. Cache hits are
    // remapped instead: `remap_cached_outcome`.
    h.history("|equiv=", on_off(*equiv_detect));
    // A different suite or coverage file. The cache keys the tests that run
    // against each mutant: `compute_mutant_scope`.
    let tests = cfg.tests_paths();
    let mut tests: Vec<String> = tests
        .iter()
        .map(|t| rel_to(&root, &absolutize(t)))
        .collect();
    tests.sort(); // the same suite in another order
    let tests: Vec<u8> = tests.iter().flat_map(|t| sized(t)).collect();
    h.history("|tests=", tests);
    let covpath = coverage_path.as_deref().map(absolutize);
    let covpath = covpath.map(|p| sized(&rel_to(&root, &p)));
    h.history("|covpath=", covpath.unwrap_or_else(none));
    hex::encode(h.hash.finalize())
}

/// Stable cache tag for `RunnerKind`. Hard-coded so renaming a variant
/// is a deliberate cache-busting change, not a silent one. Schemata shares the
/// pytest tag: its verdicts match a normal run's, and a cache built either way
/// serves the other.
fn runner_cache_tag(kind: RunnerKind) -> &'static str {
    match kind {
        RunnerKind::Pytest => "pytest",
        RunnerKind::Rstest => "rstest",
        RunnerKind::Unittest => "unittest",
    }
}

/// Render `p` relative to `root` when it sits under it, else the path as-is.
/// Keeps the hash stable across checkouts (absolute paths vary per machine)
/// while still distinguishing a run pointed at a *different* suite/file.
fn rel_to(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

fn none() -> Vec<u8> {
    b"none".to_vec()
}

/// `s` prefixed with its length. Doing so for each variable-length,
/// user-controlled value stops adjacent fields from stream-colliding —
/// otherwise a crafted git ref, glob, or pytest arg that happened to contain a
/// later field marker (`|shard=`, …) could hash identically to a structurally
/// different config.
fn sized(s: &str) -> Vec<u8> {
    [&(s.len() as u64).to_le_bytes(), s.as_bytes()].concat()
}

/// The number of `items`, then each one [`sized`].
fn list(items: &[String]) -> Vec<u8> {
    let mut out = (items.len() as u64).to_le_bytes().to_vec();
    out.extend(items.iter().flat_map(|s| sized(s)));
    out
}

/// For settings whose order doesn't matter.
fn sorted(items: &[String]) -> Vec<String> {
    let mut items = items.to_vec();
    items.sort();
    items
}

/// The `--ops` allowlist and `--skip-ops` denylist, order-independent.
fn ops(allow: Option<&HashSet<Operator>>, deny: &HashSet<Operator>) -> String {
    let names = |ops: &HashSet<Operator>| {
        let mut names: Vec<String> = ops.iter().map(|o| format!("|{o:?}")).collect();
        names.sort();
        names.concat()
    };
    let allow = allow.map_or("all".into(), names);
    format!("|ops={allow}|deny={}", names(deny))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SidecarConfig;
    use std::path::PathBuf;

    /// Minimal `Config` for exercising `config_hash`. Only the fields the hash
    /// reads are meaningful; the rest are inert defaults.
    fn cfg() -> Config {
        use crate::config::{CacheScope, IsolationMode, RunnerKind};
        Config {
            source_root: PathBuf::from("."),
            source_roots: Vec::new(),
            tests: Vec::new(),
            jobs: None,
            exec: ExecConfig {
                timeout_secs: 30,
                timeout_explicit: false,
                schemata: false,
                runner: RunnerKind::Pytest,
                python: None,
                isolation: IsolationMode::Auto,
                verify_baseline: false,
                private_home: true,
                keep_output: false,
                baseline_timeout_secs: 300,
                max_time_secs: None,
                timeout_factor: None,
                baseline_secs: None,
                max_memory: crate::config::MemoryCap::Auto,
            },
            ty_filter: false,
            ruff_filter: false,
            tce: false,
            experimental: false,
            mutate_migrations: false,
            parity: false,
            ops_allow: None,
            ops_deny: Default::default(),
            overrides: Default::default(),
            diff_base: None,
            since: None,
            coverage: CoverageConfig {
                path: None,
                contexts: None,
                unselected: None,
                note: None,
            },
            hypothesis_seed: None,
            pytest_args: Vec::new(),
            sidecars: SidecarConfig {
                cache: false,
                cache_audit_rate: 0.0,
                cache_path: PathBuf::from(".fermut/cache.json"),
                kill_order_path: PathBuf::from(".fermut/kill-order.json"),
                dominators_path: PathBuf::from(".fermut/dominators.json"),
                ledger_path: PathBuf::from(".fermut/ledger.toml"),
                history: false,
                history_path: PathBuf::from(".fermut/history.jsonl"),
                cache_scope: CacheScope::File,
            },
            smart_order: false,
            pytest_plugin: false,
            operator_profile: crate::config::OperatorProfile::Classic,
            gradual: false,
            only_dominators: false,
            inferred_audit_rate: 0.0,
            sample_ratio: None,
            sample_seed: None,
            shard: None,
            mutants_from: None,
            select: None,
            unittest_pattern: None,
            unittest_top_level: None,
            unittest_cwd: None,
            equiv_detect: false,
            fail_under: None,
            stryker_thresholds: Default::default(),
            include: Default::default(),
            exclude: Vec::new(),
            ignore_patterns: Vec::new(),
            custom_ops: None,
            record_kill_sets: None,
        }
    }

    #[test]
    fn only_opting_out_of_the_private_home_changes_the_hash() {
        // The pinned classic hash below is taken with the default (on).
        let mut off = cfg();
        off.exec.private_home = false;
        assert_ne!(config_hash(&cfg()), config_hash(&off));
    }

    #[test]
    fn opting_into_migrations_changes_the_hash() {
        let mut on = cfg();
        on.mutate_migrations = true;
        assert_ne!(config_hash(&cfg()), config_hash(&on));
    }

    #[test]
    fn config_hash_is_stable_for_identical_config() {
        assert_eq!(config_hash(&cfg()), config_hash(&cfg()));
    }

    #[test]
    fn classic_profile_keeps_the_pre_0_7_default_hash() {
        // `classic` was `default` before 0.7 and must not feed the profile, so
        // existing history entries keep their hash. Pinned: any change here
        // splits every classic user's trend history.
        assert_eq!(
            config_hash(&cfg()),
            "c29d34cf6454f0a0d75c3a752c654fb4603818a70b88ea7d3ff25fe2e24d45c8"
        );
    }

    #[test]
    fn config_hash_feeds_hypothesis_seed_and_order_insensitive_ignore_patterns() {
        let base = config_hash(&cfg());
        let seeded = config_hash(&Config {
            hypothesis_seed: Some(7),
            ..cfg()
        });
        assert_ne!(base, seeded);
        let ab = config_hash(&Config {
            ignore_patterns: vec!["a".into(), "b".into()],
            ..cfg()
        });
        let ba = config_hash(&Config {
            ignore_patterns: vec!["b".into(), "a".into()],
            ..cfg()
        });
        assert_ne!(base, ab);
        assert_eq!(ab, ba, "pattern order must not split history");
    }

    #[test]
    fn config_hash_distinguishes_scope_sample_exclude_parity() {
        let base = config_hash(&cfg());

        // Diff scope: full vs --since vs --diff-only, and two different --since
        // specs, must all differ — a diff-scoped run is no longer mistaken for
        // a full run in the trend store.
        let since = config_hash(&Config {
            since: Some("origin/main".into()),
            ..cfg()
        });
        let since2 = config_hash(&Config {
            since: Some("v1.2.0".into()),
            ..cfg()
        });
        let diff = config_hash(&Config {
            diff_base: Some("origin/main".into()),
            ..cfg()
        });
        assert_ne!(base, since, "full vs --since must differ");
        assert_ne!(since, since2, "different --since specs must differ");
        assert_ne!(base, diff, "full vs --diff-only must differ");
        assert_ne!(since, diff, "--since vs --diff-only must differ");

        // Sampling: presence and seed both change comparability.
        let s1 = config_hash(&Config {
            sample_ratio: Some(0.5),
            sample_seed: Some(0),
            ..cfg()
        });
        let s2 = config_hash(&Config {
            sample_ratio: Some(0.5),
            sample_seed: Some(1),
            ..cfg()
        });
        assert_ne!(base, s1, "sampled run must differ from full");
        assert_ne!(s1, s2, "different sample seeds must differ");

        // Exclude: presence and content, order-independent.
        let e1 = config_hash(&Config {
            exclude: vec!["a/**".into()],
            ..cfg()
        });
        let e_ab = config_hash(&Config {
            exclude: vec!["a/**".into(), "b/**".into()],
            ..cfg()
        });
        let e_ba = config_hash(&Config {
            exclude: vec!["b/**".into(), "a/**".into()],
            ..cfg()
        });
        assert_ne!(base, e1, "an exclude must differ from none");
        assert_ne!(e1, e_ab, "different exclude sets must differ");
        assert_eq!(e_ab, e_ba, "exclude order must not matter");

        // Parity operators expand the mutant set.
        let parity = config_hash(&Config {
            parity: true,
            ..cfg()
        });
        assert_ne!(base, parity, "parity run must differ from non-parity");
        let minimal = config_hash(&Config {
            operator_profile: crate::config::OperatorProfile::Minimal,
            ..cfg()
        });
        let full = config_hash(&Config {
            operator_profile: crate::config::OperatorProfile::Full,
            ..cfg()
        });
        assert_ne!(
            base, minimal,
            "minimal-profile run must differ from classic"
        );
        assert_ne!(minimal, full, "profiles must hash apart");
        let inferred = config_hash(&Config {
            only_dominators: true,
            ..cfg()
        });
        assert_ne!(base, inferred, "an inferred-kill run must differ");
        let budgeted = config_hash(&Config {
            exec: ExecConfig {
                timeout_factor: Some(3.0),
                ..cfg().exec
            },
            ..cfg()
        });
        assert_ne!(base, budgeted, "a budgeted-timeout run must differ");
        let capped = config_hash(&Config {
            exec: ExecConfig {
                max_memory: crate::config::MemoryCap::Bytes(1 << 30),
                ..cfg().exec
            },
            ..cfg()
        });
        assert_ne!(base, capped, "an explicitly memory-capped run must differ");

        // Sharding partitions the mutant set; index and total both matter.
        let sh1 = config_hash(&Config {
            shard: Some((1, 4)),
            ..cfg()
        });
        let sh2 = config_hash(&Config {
            shard: Some((2, 4)),
            ..cfg()
        });
        let sh_total = config_hash(&Config {
            shard: Some((1, 2)),
            ..cfg()
        });
        assert_ne!(base, sh1, "sharded run must differ from full");
        assert_ne!(sh1, sh2, "different shard indices must differ");
        assert_ne!(sh1, sh_total, "different shard totals must differ");

        // ruff/ty filters and equiv detection each change the denominator.
        let ruff = config_hash(&Config {
            ruff_filter: true,
            ..cfg()
        });
        let ty = config_hash(&Config {
            ty_filter: true,
            ..cfg()
        });
        let equiv = config_hash(&Config {
            equiv_detect: true,
            ..cfg()
        });
        let tce = config_hash(&Config { tce: true, ..cfg() });
        assert_ne!(base, ruff, "ruff-filtered run must differ");
        assert_ne!(base, ty, "ty-filtered run must differ");
        assert_ne!(ruff, ty, "ruff vs ty must differ");
        assert_ne!(base, equiv, "equiv-detect toggle must differ");
        assert_ne!(base, tce, "tce-filtered run must differ");

        // Test-suite / coverage-file selection: pointing at a different suite
        // or coverage file is a shape change, so the hash must differ.
        let tests = config_hash(&Config {
            tests: vec![PathBuf::from("other_tests")],
            ..cfg()
        });
        let covpath = config_hash(&Config {
            coverage: CoverageConfig {
                path: Some(PathBuf::from("cov.json")),
                ..cfg().coverage
            },
            ..cfg()
        });
        assert_ne!(base, tests, "different --tests must differ");
        assert_ne!(base, covpath, "a --coverage file must differ from none");
    }

    #[test]
    fn config_hash_ignores_sample_seed_without_ratio() {
        // `sample_seed` is only read inside the `Some(ratio)` arm; with no
        // ratio the seed selects nothing, so it must not move the hash.
        let no_seed = config_hash(&cfg());
        let with_seed = config_hash(&Config {
            sample_seed: Some(42),
            ..cfg()
        });
        assert_eq!(no_seed, with_seed, "seed without a ratio must be inert");
    }

    #[test]
    fn config_hash_tests_path_is_relative_to_the_project_root() {
        // Absolute paths vary per checkout; the hash must depend only on the
        // suite's location in the project, not the checkout prefix.
        let a = config_hash(&Config {
            source_root: PathBuf::from("/checkout-a"),
            tests: vec![PathBuf::from("/checkout-a/tests")],
            ..cfg()
        });
        let b = config_hash(&Config {
            source_root: PathBuf::from("/checkout-b"),
            tests: vec![PathBuf::from("/checkout-b/tests")],
            ..cfg()
        });
        assert_eq!(a, b, "same relative suite across checkouts must match");
    }

    #[test]
    fn unittest_discovery_changes_the_hash_but_not_the_checkout() {
        let in_checkout = |f: fn(&Path, &mut Config)| {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            std::fs::write(root.join("pyproject.toml"), "").unwrap();
            std::fs::create_dir(root.join("src")).unwrap();
            let mut c = Config {
                source_root: root.join("src"),
                tests: vec![root.join("src/tests")],
                ..cfg()
            };
            f(root, &mut c);
            config_hash(&c)
        };
        let shapes: [fn(&Path, &mut Config); 6] = [
            |_, _| {},
            |_, c| c.unittest_pattern = Some("*_test.py".into()),
            |r, c| c.unittest_top_level = Some(r.to_path_buf()),
            |r, c| c.unittest_top_level = Some(r.join("Tests")),
            |r, c| c.unittest_cwd = Some(r.to_path_buf()),
            |r, c| c.unittest_cwd = Some(r.join("Tests")),
        ];
        let hashes = shapes.map(in_checkout);
        assert_eq!(hashes, shapes.map(in_checkout), "checkout path leaked");
        let distinct: std::collections::HashSet<_> = hashes.iter().collect();
        assert_eq!(distinct.len(), shapes.len(), "{hashes:?}");
    }

    #[test]
    fn universe_hash_ignores_shard_and_mutants_from_only() {
        // Every shard of one run, at any shard count, shares the unsharded
        // run's hash — that is what makes a merged run comparable to it.
        let full = config_hash(&cfg());
        for shard in [Some((1, 4)), Some((3, 4)), Some((1, 16)), None] {
            assert_eq!(universe_hash(&Config { shard, ..cfg() }), full);
        }
        // A leftover wave is one more slice of the same run: same universe,
        // but its own run hash.
        let leftover = Config {
            mutants_from: Some(PathBuf::from("merged.json")),
            ..cfg()
        };
        assert_eq!(universe_hash(&leftover), full);
        assert_ne!(config_hash(&leftover), full);
        // Anything else still moves it.
        let sampled = Config {
            sample_ratio: Some(0.1),
            shard: Some((1, 4)),
            ..cfg()
        };
        assert_ne!(universe_hash(&sampled), full);
    }

    #[test]
    fn universe_hash_ignores_select() {
        // A `--mutant` run splices into the full run's report only while the
        // two share a universe hash.
        let picked = Config {
            select: Some(crate::config::Selection {
                selectors: vec!["src/m.py*".into()],
                ids: ["src/m.py@1:arith-op-swap:+->-".to_string()].into(),
                ..Default::default()
            }),
            ..cfg()
        };
        assert_eq!(universe_hash(&picked), universe_hash(&cfg()));
    }
}
