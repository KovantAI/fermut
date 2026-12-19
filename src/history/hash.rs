//! Stable hashing of the run-shape config — see [`HistoryEntry::config_hash`].
//!
//! [`HistoryEntry::config_hash`]: super::HistoryEntry::config_hash

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::config::Config;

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
fn rel_to(root: &Path, p: &Path) -> String {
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

fn hash_with_shard(cfg: &Config, shard: Option<(u32, u32)>, mutants_from: Option<&Path>) -> String {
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
    h.update(format!("{:?}", cfg.runner).as_bytes());
    h.update(b"|python=");
    match &cfg.python {
        Some(p) => feed(&mut h, p.as_os_str().as_encoded_bytes()),
        None => h.update(b"none"),
    }
    h.update(b"|timeout=");
    h.update(cfg.timeout_secs.to_le_bytes());
    // Scores under a budgeted timeout aren't comparable with flat-timeout
    // ones. Fed only when set, so existing hashes are unchanged.
    if let Some(f) = cfg.timeout_factor {
        h.update(b"|timeout_factor=");
        h.update(f.to_le_bytes());
    }
    // Explicit caps only, as in the cache scope (engine.rs).
    if let crate::config::MemoryCap::Bytes(b) = cfg.max_memory {
        h.update(b"|max_memory=");
        h.update(b.to_le_bytes());
    }
    h.update(b"|hseed=");
    if let Some(s) = cfg.hypothesis_seed {
        h.update(s.to_le_bytes());
    } else {
        h.update(b"none");
    }
    // Fed only when the user overrides the pinned default, so existing
    // history keeps its hash (runs before the pin used a random seed, which
    // moved only order-dependent mutants).
    // Fed only on opt-out, like the seed below: existing history keeps its
    // hash under the (new) private-home default.
    if !cfg.private_home {
        h.update(b"|home=real");
    }
    let seed = crate::runner::hash_seed();
    if seed != crate::runner::DEFAULT_HASH_SEED {
        h.update(b"|pyhashseed=");
        h.update(seed.as_bytes());
    }
    h.update(b"|args=");
    h.update((cfg.pytest_args.len() as u64).to_le_bytes());
    for a in &cfg.pytest_args {
        feed(&mut h, a.as_bytes());
    }
    h.update(b"|cov=");
    h.update(if cfg.coverage.is_some() {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    h.update(b"|exp=");
    h.update(if cfg.experimental {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    // Fed only on opt-in, so history without migrations keeps its hash.
    if cfg.mutate_migrations {
        h.update(b"|migrations=on");
    }
    feed_ops(&mut h, &cfg.ops_allow, &cfg.ops_deny);
    // Parity operators expand the mutant set, so a parity run's score is not
    // comparable to a non-parity one.
    h.update(b"|parity=");
    h.update(if cfg.parity { &b"on"[..] } else { &b"off"[..] });
    // The operator profile changes the ROR/logical mutant set. Fed only when
    // not `classic` (the default before 0.7), so classic history entries keep
    // their hash, and the switch of the default to `minimal` shows in `trend`
    // as a config step, not a score regression.
    if cfg.operator_profile != crate::config::OperatorProfile::Classic {
        h.update(b"|profile=");
        h.update(cfg.operator_profile.name().as_bytes());
    }
    // `[[overrides]]` change the universe per path. Fed only when present, so
    // configs without them keep their hash.
    for o in &cfg.overrides.entries {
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
    if cfg.only_dominators {
        h.update(b"|dominators=inferred");
    }
    // Diff scope. A run restricted to changed lines scores over a different
    // universe than a full run; `--since` and `--diff-only` are mutually
    // exclusive at the parser. The spec/base string is included so a full run
    // and a `--since origin/main` run get distinct hashes.
    h.update(b"|scope=");
    if let Some(spec) = &cfg.since {
        h.update(b"since:");
        feed(&mut h, spec.as_bytes());
    } else if let Some(base) = &cfg.diff_base {
        h.update(b"diff:");
        feed(&mut h, base.as_bytes());
    } else {
        h.update(b"full");
    }
    // Sampling tests only a fraction of mutants, so a sampled score is a noisy
    // estimate, not comparable to a full run. Ratio + seed both matter: a
    // different seed selects a different subset.
    h.update(b"|sample=");
    match cfg.sample_ratio {
        Some(r) => {
            h.update(b"ratio:");
            h.update(r.to_bits().to_le_bytes());
            h.update(b":seed:");
            h.update(cfg.sample_seed.unwrap_or(0).to_le_bytes());
        }
        None => h.update(b"none"),
    }
    // Excluded paths change which files produce mutants at all. Sorted so the
    // hash is order-independent.
    h.update(b"|exclude=");
    if cfg.exclude.is_empty() {
        h.update(b"none");
    } else {
        let mut ex = cfg.exclude.clone();
        ex.sort();
        h.update((ex.len() as u64).to_le_bytes());
        for g in ex {
            feed(&mut h, g.as_bytes());
        }
    }
    // Same for line patterns. Fed only when set, so existing hashes are
    // unchanged.
    if !cfg.ignore_patterns.is_empty() {
        let mut pats = cfg.ignore_patterns.clone();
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
    h.update(if cfg.ruff_filter {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    h.update(b"|ty=");
    h.update(if cfg.ty_filter {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    // The TCE pre-filter drops provably-equivalent mutants before they run,
    // shrinking the denominator just like ruff/ty. A `--tce` run scores over a
    // different mutant universe than one without it.
    h.update(b"|tce=");
    h.update(if cfg.tce { &b"on"[..] } else { &b"off"[..] });
    // Equivalent-mutant detection flips otherwise-`Survived` mutants to
    // `Equivalent`, removing them from the killable denominator and moving the
    // score. On by default; `--no-equiv-detect` changes the universe.
    h.update(b"|equiv=");
    h.update(if cfg.equiv_detect {
        &b"on"[..]
    } else {
        &b"off"[..]
    });
    // Test-suite / coverage-file selection is run shape: pointing `--tests` at
    // a different suite (or `--coverage` at a different file) scores over a
    // different mutant universe, so those runs are not comparable. Hashed
    // relative to `source_root` so the digest stays stable across checkouts
    // whose absolute paths differ; `source_root` itself is deliberately NOT
    // hashed for the same reason (it's project/checkout identity, not shape).
    h.update(b"|tests=");
    feed(
        &mut h,
        rel_to(&cfg.source_root, &cfg.tests_path()).as_bytes(),
    );
    h.update(b"|covpath=");
    match &cfg.coverage_path {
        Some(p) => feed(&mut h, rel_to(&cfg.source_root, p).as_bytes()),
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
    use std::path::PathBuf;

    /// Minimal `Config` for exercising `config_hash`. Only the fields the hash
    /// reads are meaningful; the rest are inert defaults.
    fn cfg() -> Config {
        use crate::config::{CacheScope, IsolationMode, RunnerKind};
        Config {
            source_root: PathBuf::from("."),
            tests: None,
            jobs: None,
            timeout_secs: 30,
            timeout_explicit: false,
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
            coverage_path: None,
            coverage: None,
            coverage_unselected: None,
            coverage_note: None,
            hypothesis_seed: None,
            pytest_args: Vec::new(),
            cache: false,
            cache_audit_rate: 0.0,
            cache_path: PathBuf::from(".fermut/cache.json"),
            smart_order: false,
            pytest_plugin: false,
            schemata: false,
            kill_order_path: PathBuf::from(".fermut/kill-order.json"),
            dominators_path: PathBuf::from(".fermut/dominators.json"),
            ledger_path: PathBuf::from(".fermut/ledger.toml"),
            operator_profile: crate::config::OperatorProfile::Classic,
            only_dominators: false,
            inferred_audit_rate: 0.0,
            history: false,
            history_path: PathBuf::from(".fermut/history.jsonl"),
            sample_ratio: None,
            sample_seed: None,
            shard: None,
            mutants_from: None,
            select: None,
            runner: RunnerKind::Pytest,
            python: None,
            unittest_pattern: None,
            unittest_top_level: None,
            unittest_cwd: None,
            isolation: IsolationMode::Auto,
            equiv_detect: false,
            cache_scope: CacheScope::File,
            fail_under: None,
            exclude: Vec::new(),
            ignore_patterns: Vec::new(),
            verify_baseline: false,
            private_home: true,
            keep_output: false,
            baseline_timeout_secs: 300,
            max_time_secs: None,
            timeout_factor: None,
            baseline_secs: None,
            max_memory: crate::config::MemoryCap::Auto,
            record_kill_sets: None,
        }
    }

    #[test]
    fn only_opting_out_of_the_private_home_changes_the_hash() {
        // The pinned classic hash below is taken with the default (on).
        let mut off = cfg();
        off.private_home = false;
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
    fn minimal_profile_keeps_the_0_9_3_hash() {
        // `minimal` is the default profile. Values printed by fermut 0.9.3 for
        // the same configs. Pinned: any change here splits every default
        // user's trend history on upgrade.
        use crate::mutator::Operator;
        let minimal = Config {
            operator_profile: crate::config::OperatorProfile::Minimal,
            ..cfg()
        };
        assert_eq!(
            config_hash(&minimal),
            "1407589fdd54a49f9320fac8e2d779bd180ed85b6f0e3b384a28a586963d5786"
        );
        let ops = Config {
            ops_allow: Some(
                [Operator::ArithOpSwap, Operator::CompareOpSwap]
                    .into_iter()
                    .collect(),
            ),
            ops_deny: [Operator::NumberShift].into_iter().collect(),
            ..minimal
        };
        assert_eq!(
            config_hash(&ops),
            "e7c5c5c8a53effd75d517a2adf2c557a4c1a6d06fa7b262ec5a290ffc477edc1"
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
            timeout_factor: Some(3.0),
            ..cfg()
        });
        assert_ne!(base, budgeted, "a budgeted-timeout run must differ");
        let capped = config_hash(&Config {
            max_memory: crate::config::MemoryCap::Bytes(1 << 30),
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
            coverage_path: Some(PathBuf::from("cov.json")),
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
    fn config_hash_tests_path_is_relative_to_source_root() {
        // Absolute paths vary per checkout; the hash must depend only on the
        // suite's location relative to source_root, not the checkout prefix.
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
