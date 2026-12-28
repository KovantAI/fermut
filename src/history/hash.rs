//! Stable hashing of the run-shape config — see [`HistoryEntry::config_hash`].
//!
//! [`HistoryEntry::config_hash`]: super::HistoryEntry::config_hash

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::config::{
    Config, CoverageConfig, ExecConfig, MemoryCap, OperatorProfile, PathOverrides,
};
use crate::util::absolutize;

/// Feed a length-delimited byte field. Prefixing each variable-length,
/// user-controlled value with its length stops adjacent fields from
/// stream-colliding — otherwise a crafted git ref, glob, or pytest arg that
/// happened to contain a later field marker (`|shard=`, …) could hash
/// identically to a structurally different config.
fn feed(h: &mut Sha256, bytes: &[u8]) {
    h.update((bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

/// Render `p` relative to `root` when it sits under it, else the path as-is.
/// Keeps the hash stable across checkouts (absolute paths vary per machine)
/// while still distinguishing a run pointed at a *different* suite/file.
pub(crate) fn rel_to(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

/// Stable hex digest of the run-shape config — see `HistoryEntry::config_hash`.
/// Format-versioned (`v2|…`) so we can rev the shape without colliding with
/// older entries; bump the prefix if the inputs ever change.
pub fn config_hash(cfg: &Config) -> String {
    hash_with_shard(cfg, cfg.shard, cfg.mutants_from.as_deref())
}

/// [`config_hash`] of the whole run, ignoring `--shard` and `--mutants-from`
/// (a leftover wave is one more slice of the same run). Every shard of one
/// run shares it, and it equals an unsharded run's `config_hash`, so it is
/// what `fermut merge` stamps on the merged entry: the union of all `n` shards
/// is the whole universe, comparable to an unsharded run.
pub fn universe_hash(cfg: &Config) -> String {
    hash_with_shard(cfg, None, None)
}

#[expect(clippy::too_many_lines, reason = "one decision per `Config` field")]
fn hash_with_shard(cfg: &Config, shard: Option<(u32, u32)>, mutants_from: Option<&Path>) -> String {
    // No `..`: a new field doesn't compile until it is fed below or ignored
    // here by name. Ignored fields don't change which mutants are scored or
    // what their verdicts mean.
    let Config {
        source_root,
        tests: _, // fed through `tests_path()`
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
        sidecars: _,      // where results are stored and reused
        smart_order: _,   // speed only
        pytest_plugin: _, // verdict-neutral
        sample_ratio,
        sample_seed,
        shard: _,        // the `shard` argument
        mutants_from: _, // the `mutants_from` argument
        select: _,       // such a run splices into the full run's report
        unittest_pattern,
        unittest_top_level,
        unittest_cwd,
        equiv_detect,
        fail_under: _,         // a gate on the score, not part of it
        stryker_thresholds: _, // display only
        exclude,
        ignore_patterns,
        record_kill_sets: _, // extra output, same verdicts
        only_dominators,
        inferred_audit_rate: _,
    } = cfg;
    let ExecConfig {
        runner,
        schemata: _, // verdict-equivalent by design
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
        keep_output: _,
    } = exec;
    let CoverageConfig {
        path: coverage_path,
        contexts,
        unselected: _, // only names the skip reason
        note: _,
    } = coverage;
    // `roots` are absolute checkout paths.
    let PathOverrides { roots: _, entries } = overrides;
    // Paths are fed relative to the project root: absolute ones would give
    // every checkout its own history. `source_root` itself is not hashed
    // (project identity, not shape).
    let root = super::resolve_root(source_root);
    let mut h = Sha256::new();
    // v2: folds in the mutant-universe / comparability inputs the score
    // actually depends on but v1 ignored — parity operators, diff scope
    // (`--since`/`--diff-only`), `--sample`, `--exclude`, `--shard`, the
    // ruff/ty filters, equivalent-mutant detection, and the test-suite /
    // coverage-file selection. These are exactly the
    // filter-chain selectors in `filter::build_chain` plus the engine's equiv
    // pass; each changes which mutants are tested or counted. Two runs with
    // different values here are NOT comparable, so a diff-scoped or sampled run
    // must no longer hash identically to a full run (which is what forced the
    // PR gate onto `--no-history` and the trend merge onto a manual `ci_scope`).
    h.update(b"v2|runner=");
    h.update(format!("{:?}", runner).as_bytes());
    h.update(b"|python=");
    match python {
        // Not `interpreter_identity`: it names the base Python a venv links to,
        // so every patch upgrade would start a new history.
        Some(p) => feed(&mut h, rel_to(&root, p).as_bytes()),
        None => h.update(b"none"),
    }
    h.update(b"|timeout=");
    h.update(timeout_secs.to_le_bytes());
    // The same `--timeout` caps a slow mutant at 30 s when explicit and at
    // `--baseline-timeout` when it's the default.
    if let Some(secs) = cfg.hashed_timeout_ceiling() {
        h.update(b"|timeout_ceiling=");
        h.update(secs.to_le_bytes());
    }
    // Scores under a budgeted timeout aren't comparable with flat-timeout
    // ones. Fed only when set, so existing hashes are unchanged.
    if let Some(f) = timeout_factor {
        h.update(b"|timeout_factor=");
        h.update(f.to_le_bytes());
    }
    // Explicit caps only, as in the cache scope (engine.rs).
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
    // Fed only when the user overrides the pinned default, so existing
    // history keeps its hash (runs before the pin used a random seed, which
    // moved only order-dependent mutants).
    // Fed only on opt-out, like the seed below: existing history keeps its
    // hash under the (new) private-home default.
    if !private_home {
        h.update(b"|home=real");
    }
    let seed = crate::runner::hash_seed();
    if seed != crate::runner::DEFAULT_HASH_SEED {
        h.update(b"|pyhashseed=");
        h.update(seed.as_bytes());
    }
    h.update(b"|args=");
    h.update((pytest_args.len() as u64).to_le_bytes());
    for a in pytest_args {
        feed(&mut h, a.as_bytes());
    }
    // Which tests unittest discovers and where it runs them. Fed only when
    // set, so existing history keeps its hash.
    if let Some(p) = unittest_pattern {
        h.update(b"|ut_pattern=");
        feed(&mut h, p.as_bytes());
    }
    for (tag, dir) in [
        (&b"|ut_top="[..], unittest_top_level),
        (&b"|ut_cwd="[..], unittest_cwd),
    ] {
        if let Some(d) = dir {
            h.update(tag);
            feed(&mut h, rel_to(&root, d).as_bytes());
        }
    }
    h.update(b"|cov=");
    h.update(if contexts.is_some() {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    h.update(b"|exp=");
    h.update(if *experimental {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    // Fed only on opt-in, so history without migrations keeps its hash.
    if *mutate_migrations {
        h.update(b"|migrations=on");
    }
    feed_ops(&mut h, ops_allow, ops_deny);
    // Parity operators expand the mutant set, so a parity run's score is not
    // comparable to a non-parity one.
    h.update(b"|parity=");
    h.update(if *parity { &b"on"[..] } else { &b"off"[..] });
    // The operator profile changes the ROR/logical mutant set. Fed only when
    // not `classic` (the default before 0.7), so classic history entries keep
    // their hash, and the switch of the default to `minimal` shows in `trend`
    // as a config step, not a score regression.
    if *operator_profile != OperatorProfile::Classic {
        h.update(b"|profile=");
        h.update(operator_profile.name().as_bytes());
    }
    // `[[overrides]]` change the universe per path. Fed only when present, so
    // configs without them keep their hash.
    for o in entries {
        h.update(b"|override=");
        for p in &o.paths {
            feed(&mut h, p.as_bytes());
        }
        h.update(o.operator_profile.name().as_bytes());
        feed_ops(&mut h, &o.ops_allow, &o.ops_deny);
    }
    // A run with inferred kills is not comparable to an all-observed one:
    // `trend` shows the switch as a config change, not a score move. Fed only
    // when on, so existing hashes are unchanged.
    if *only_dominators {
        h.update(b"|dominators=inferred");
    }
    // Diff scope. A run restricted to changed lines scores over a different
    // universe than a full run; `--since` and `--diff-only` are mutually
    // exclusive at the parser. The spec/base string is included so a full run
    // and a `--since origin/main` run get distinct hashes.
    h.update(b"|scope=");
    if let Some(spec) = since {
        h.update(b"since:");
        feed(&mut h, spec.as_bytes());
    } else if let Some(base) = diff_base {
        h.update(b"diff:");
        feed(&mut h, base.as_bytes());
    } else {
        h.update(b"full");
    }
    // Sampling tests only a fraction of mutants, so a sampled score is a noisy
    // estimate, not comparable to a full run. Ratio + seed both matter: a
    // different seed selects a different subset.
    h.update(b"|sample=");
    match sample_ratio {
        Some(r) => {
            h.update(b"ratio:");
            h.update(r.to_bits().to_le_bytes());
            h.update(b":seed:");
            h.update(sample_seed.unwrap_or(0).to_le_bytes());
        }
        None => h.update(b"none"),
    }
    // Excluded paths change which files produce mutants at all. Sorted so the
    // hash is order-independent.
    h.update(b"|exclude=");
    if exclude.is_empty() {
        h.update(b"none");
    } else {
        let mut ex = exclude.clone();
        ex.sort();
        h.update((ex.len() as u64).to_le_bytes());
        for g in ex {
            feed(&mut h, g.as_bytes());
        }
    }
    // Same for line patterns. Fed only when set, so existing hashes are
    // unchanged.
    if !ignore_patterns.is_empty() {
        let mut pats = ignore_patterns.clone();
        pats.sort();
        h.update(b"|ignore_patterns=");
        h.update((pats.len() as u64).to_le_bytes());
        for p in pats {
            feed(&mut h, p.as_bytes());
        }
    }
    // Sharding partitions the mutant set (`ShardFilter`, a hash modulo): a
    // `--shard i/n` run scores over 1/n of the universe, not comparable to a
    // full run. Index + total both matter — different shards test different
    // mutants.
    h.update(b"|shard=");
    match shard {
        Some((index, total)) => {
            h.update(index.to_le_bytes());
            h.update(b"/");
            h.update(total.to_le_bytes());
        }
        None => h.update(b"none"),
    }
    // A leftover wave tests only what its report left unresolved. Fed only
    // when set, so every hash from before the flag stays the same.
    if let Some(report) = mutants_from {
        h.update(b"|mutants_from=");
        feed(&mut h, report.to_string_lossy().as_bytes());
    }
    // The ruff/ty filters drop mutants those tools reject before they are ever
    // run, shrinking the denominator. A `--ruff`/`--ty` run is not comparable
    // to one without.
    h.update(b"|ruff=");
    h.update(if *ruff_filter {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    h.update(b"|ty=");
    h.update(if *ty_filter { &b"on"[..] } else { &b"off"[..] });
    // The TCE pre-filter drops provably-equivalent mutants before they run,
    // shrinking the denominator just like ruff/ty. A `--tce` run scores over a
    // different mutant universe than one without it.
    h.update(b"|tce=");
    h.update(if *tce { &b"on"[..] } else { &b"off"[..] });
    // Equivalent-mutant detection flips otherwise-`Survived` mutants to
    // `Equivalent`, removing them from the killable denominator and moving the
    // score. On by default; `--no-equiv-detect` changes the universe.
    h.update(b"|equiv=");
    h.update(if *equiv_detect {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    // Test-suite / coverage-file selection is run shape: pointing `--tests` at
    // a different suite (or `--coverage` at a different file) scores over a
    // different mutant universe, so those runs are not comparable.
    h.update(b"|tests=");
    feed(
        &mut h,
        rel_to(&root, &absolutize(&cfg.tests_path())).as_bytes(),
    );
    h.update(b"|covpath=");
    match coverage_path {
        Some(p) => feed(&mut h, rel_to(&root, &absolutize(p)).as_bytes()),
        None => h.update(b"none"),
    }
    hex::encode(h.finalize())
}

/// The `--ops` allowlist and `--skip-ops` denylist, order-independent.
fn feed_ops(
    h: &mut Sha256,
    allow: &Option<std::collections::HashSet<crate::mutator::Operator>>,
    deny: &std::collections::HashSet<crate::mutator::Operator>,
) {
    h.update(b"|ops=");
    if let Some(allow) = allow {
        let mut sorted: Vec<String> = allow.iter().map(|o| format!("{o:?}")).collect();
        sorted.sort();
        for o in sorted {
            h.update(b"|");
            h.update(o.as_bytes());
        }
    } else {
        h.update(b"all");
    }
    h.update(b"|deny=");
    let mut sorted: Vec<String> = deny.iter().map(|o| format!("{o:?}")).collect();
    sorted.sort();
    for o in sorted {
        h.update(b"|");
        h.update(o.as_bytes());
    }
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
            tests: None,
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
            exclude: Vec::new(),
            ignore_patterns: Vec::new(),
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
            tests: Some(PathBuf::from("other_tests")),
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
            tests: Some(PathBuf::from("/checkout-a/tests")),
            ..cfg()
        });
        let b = config_hash(&Config {
            source_root: PathBuf::from("/checkout-b"),
            tests: Some(PathBuf::from("/checkout-b/tests")),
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
                tests: Some(root.join("src/tests")),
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
