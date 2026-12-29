use super::*;
use crate::cli::FilterArgs;
use crate::util::set_mtime;

fn empty_filter() -> FilterArgs {
    FilterArgs {
        ops: None,
        skip_ops: None,
        diff_only: None,
        since: None,
        no_diff_only: false,
        coverage: None,
        no_coverage: false,
        select_tests: None,
        experimental: false,
        mutate_migrations: false,
        parity: false,
        operators: None,
        include: Vec::new(),
        exclude: Vec::new(),
    }
}

/// A `RunConfigArgs` with every flag defaulted off/none, carrying the
/// given `filter`. Tests tweak individual fields before calling.
fn run_args(filter: FilterArgs) -> RunConfigArgs {
    RunConfigArgs {
        tests: Vec::new(),
        jobs: None,
        timeout: None,
        no_ty_filter: false,
        ruff_filter: false,
        tce: false,
        hypothesis_seed: None,
        pytest_args: Vec::new(),
        no_cache: false,
        cache_path: None,
        no_history: false,
        history_path: None,
        sample: None,
        sample_seed: None,
        shard: None,
        mutants_from: None,
        runner: None,
        python: None,
        isolation: None,
        no_equiv_detect: false,
        cache_scope: None,
        fail_under: None,
        no_verify_baseline: false,
        no_private_home: false,
        keep_output: false,
        baseline_timeout: None,
        no_smart_order: false,
        smart_order: false,
        no_pytest_plugin: false,
        schemata: false,
        no_schemata: false,
        max_time: None,
        timeout_factor: None,
        no_timeout_factor: false,
        max_memory: None,
        no_max_memory: false,
        baseline_secs: None,
        record_kill_sets: None,
        gradual: false,
        only_dominators: false,
        audit_inferred: None,
        cache_audit_rate: None,
        no_cache_audit: false,
        filter,
    }
}

fn call(cli_path: PathBuf, cli_fail_under: Option<f64>) -> Result<Config> {
    call_with_filter(cli_path, cli_fail_under, empty_filter())
}

fn call_with_filter(
    cli_path: PathBuf,
    cli_fail_under: Option<f64>,
    filter: FilterArgs,
) -> Result<Config> {
    let mut args = run_args(filter);
    args.fail_under = cli_fail_under;
    build_config([cli_path], args)
}

#[test]
fn cache_and_history_co_locate_at_project_root() {
    // Run targets a `src/` subdir but the project root (pyproject.toml) is
    // one level up. Both cache and history must anchor at the project root
    // `.fermut/`, not under `src/` — otherwise the cache and history
    // diverge and the documented `actions/cache` key misses.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();

    let cfg = call(src.clone(), None).unwrap();
    let dot = root.join(".fermut");
    assert_eq!(cfg.sidecars.cache_path, dot.join("cache.json"));
    assert_eq!(cfg.sidecars.history_path, dot.join("history.jsonl"));
    assert!(
        !cfg.sidecars.cache_path.starts_with(&src),
        "cache must anchor at the project root, not under src/"
    );
}

#[test]
fn file_target_anchors_cache_and_history_in_parent_dir() {
    // Regression: a single-file target set source_root to the file, so
    // the default cache/history paths became `file.py/.fermut/...` and
    // mkdir failed at save time — silently disabling the cache.
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("mod.py");
    std::fs::write(&file, "x = 1\n").unwrap();
    let cfg = call(file.clone(), None).unwrap();
    let parent_dot = tmp.path().join(".fermut");
    assert_eq!(cfg.sidecars.cache_path, parent_dot.join("cache.json"));
    assert_eq!(cfg.sidecars.history_path, parent_dot.join("history.jsonl"));
    // Sanity: the bogus file-as-dir path is not used.
    assert!(!cfg.sidecars.cache_path.starts_with(&file));
}

#[test]
fn dir_target_anchors_cache_under_the_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = call(tmp.path().to_path_buf(), None).unwrap();
    assert_eq!(
        cfg.sidecars.cache_path,
        tmp.path().join(".fermut").join("cache.json")
    );
}

#[test]
fn fail_under_cli_overrides_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "fail_under = 50.0\n").unwrap();
    let cfg = call(tmp.path().to_path_buf(), Some(90.0)).unwrap();
    assert_eq!(cfg.fail_under, Some(90.0));
}

#[test]
fn fail_under_file_used_when_cli_absent() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "fail_under = 75.0\n").unwrap();
    let cfg = call(tmp.path().to_path_buf(), None).unwrap();
    assert_eq!(cfg.fail_under, Some(75.0));
}

#[test]
fn fail_under_none_when_neither_set() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = call(tmp.path().to_path_buf(), None).unwrap();
    assert_eq!(cfg.fail_under, None);
}

#[test]
fn fail_under_rejects_value_above_100() {
    let tmp = tempfile::tempdir().unwrap();
    let err = call(tmp.path().to_path_buf(), Some(150.0)).unwrap_err();
    assert!(
        err.to_string().contains("between 0.0 and 100.0"),
        "unexpected error: {err}"
    );
}

#[test]
fn fail_under_rejects_negative_value() {
    let tmp = tempfile::tempdir().unwrap();
    let err = call(tmp.path().to_path_buf(), Some(-1.0)).unwrap_err();
    assert!(
        err.to_string().contains("between 0.0 and 100.0"),
        "unexpected error: {err}"
    );
}

#[test]
fn fail_under_rejects_out_of_range_from_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "fail_under = 101.0\n").unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(
        err.to_string().contains("between 0.0 and 100.0"),
        "unexpected error: {err}"
    );
}

#[test]
fn exclude_from_file_loaded() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "exclude = [\"alembic/**\", \"tests/integration/**\"]\n",
    )
    .unwrap();
    let cfg = call(tmp.path().to_path_buf(), None).unwrap();
    assert_eq!(
        cfg.exclude,
        vec!["alembic/**".to_string(), "tests/integration/**".to_string()]
    );
}

#[test]
fn exclude_cli_overrides_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "exclude = [\"a/**\"]\n").unwrap();
    let mut f = empty_filter();
    f.exclude = vec!["b/**".to_string()];
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.exclude, vec!["b/**".to_string()]);
}

#[test]
fn exclude_invalid_glob_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "exclude = [\"[bad\"]\n").unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(
        err.to_string().contains("invalid exclude glob"),
        "unexpected error: {err}"
    );
}

#[test]
fn no_diff_only_clears_config_diff_base() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "diff_only = \"origin/main\"\n",
    )
    .unwrap();
    let mut f = empty_filter();
    f.no_diff_only = true;
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert!(cfg.diff_base.is_none(), "diff_base = {:?}", cfg.diff_base);
    assert!(cfg.since.is_none());
}

#[test]
fn select_tests_narrows_coverage_and_disables_history() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    let src = root.join("m.py");
    std::fs::write(&src, "x = 1\ny = 2\n").unwrap();
    let cov = root.join("coverage.json");
    let doc = serde_json::json!({"files": {src.to_str().unwrap(): {"contexts": {
        "1": ["tests/test_a.py::t|run"],
        "2": ["tests/test_b.py::t|run"],
    }}}});
    std::fs::write(&cov, doc.to_string()).unwrap();
    let sel = root.join("sel.txt");
    std::fs::write(&sel, "tests/test_a.py::t\n").unwrap();
    let mut f = empty_filter();
    f.coverage = Some(cov);
    f.select_tests = Some(sel);
    let cfg = call_with_filter(root.clone(), None, f).unwrap();
    assert!(
        !cfg.sidecars.history,
        "a narrowed run must not record history"
    );
    let full = cfg
        .coverage
        .unselected
        .as_ref()
        .expect("full contexts kept");
    let narrowed = cfg.coverage.contexts.as_ref().unwrap();
    assert!(full.tests_for(&src, 2).is_some());
    assert!(narrowed.tests_for(&src, 2).is_none());
    assert!(narrowed.tests_for(&src, 1).is_some());
}

#[test]
fn select_tests_covering_nothing_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    let src = root.join("m.py");
    std::fs::write(&src, "x = 1\n").unwrap();
    let cov = root.join("coverage.json");
    let doc = serde_json::json!({"files": {src.to_str().unwrap(): {"contexts": {
        "1": ["tests/test_a.py::t|run"],
    }}}});
    std::fs::write(&cov, doc.to_string()).unwrap();
    let sel = root.join("sel.txt");
    std::fs::write(&sel, "tests/test_other.py::t\n").unwrap();
    let mut f = empty_filter();
    f.coverage = Some(cov);
    f.select_tests = Some(sel);
    let err = call_with_filter(root, None, f).unwrap_err().to_string();
    assert!(err.contains("no mutant would be tested"), "{err}");
    assert!(err.contains(crate::ISSUES_URL), "{err}");
}

#[test]
fn cli_since_overrides_config_diff_only() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "diff_only = \"main\"\n").unwrap();
    let mut f = empty_filter();
    f.since = Some("HEAD".into());
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.since.as_deref(), Some("HEAD"));
    assert!(cfg.diff_base.is_none());
}

#[test]
fn no_diff_only_clears_config_since() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "since = \"HEAD~10\"\n").unwrap();
    let mut f = empty_filter();
    f.no_diff_only = true;
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert!(cfg.since.is_none());
    assert!(cfg.diff_base.is_none());
}

#[test]
fn no_coverage_clears_config_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "coverage = \"coverage.json\"\n",
    )
    .unwrap();
    let mut f = empty_filter();
    f.no_coverage = true;
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert!(cfg.coverage.path.is_none());
    assert!(cfg.coverage.contexts.is_none());
}

#[test]
fn schemata_is_on_wherever_it_can_run_unless_turned_off() {
    let (py, rs, ut) = (RunnerKind::Pytest, RunnerKind::Rstest, RunnerKind::Unittest);
    let on = |no, yes, file, runner| resolve_schemata(no, yes, file, runner).ok();
    // Default: on with pytest and rstest on Unix, quietly off elsewhere.
    assert_eq!(on(false, false, None, py), Some(cfg!(unix)));
    assert_eq!(on(false, false, None, rs), Some(cfg!(unix)));
    assert_eq!(on(false, false, None, ut), Some(false));
    // unittest is opt-in: off by default, on when asked for.
    assert_eq!(on(false, true, None, rs), cfg!(unix).then_some(true));
    assert_eq!(on(false, true, None, ut), cfg!(unix).then_some(true));
    assert_eq!(on(false, false, Some(true), ut), cfg!(unix).then_some(true));
    // Off wins over config and is fine with any runner.
    assert_eq!(on(true, false, Some(true), py), Some(false));
    assert_eq!(on(false, false, Some(false), py), Some(false));
    assert_eq!(on(true, false, None, ut), Some(false));
    // Asked for explicitly: an unsupported platform is an error, not a
    // fallback.
    assert_eq!(on(false, true, Some(false), py), cfg!(unix).then_some(true));
}

#[test]
fn resolve_smart_order_precedence() {
    // (cli_no, cli_yes, file) -> on. A timeout is deliberately absent from
    // the signature: ordering is verdict-neutral even under a timeout (it
    // only flips killed↔timed_out, both detected), so a timeout must never
    // enter the decision. This is the guard for finding #1 — the old code
    // auto-disabled the default under an explicit timeout.
    let cases = [
        // Default on when nothing forces it.
        ((false, false, None), true),
        // Config value honored.
        ((false, false, Some(false)), false),
        ((false, false, Some(true)), true),
        // `--no-smart-order` wins over everything.
        ((true, false, None), false),
        ((true, false, Some(true)), false),
        // `--smart-order` forces on over a config-off.
        ((false, true, Some(false)), true),
        ((false, true, None), true),
    ];
    for ((cli_no, cli_yes, file), want) in cases {
        assert_eq!(
            resolve_smart_order(cli_no, cli_yes, file),
            want,
            "resolve_smart_order({cli_no}, {cli_yes}, {file:?})"
        );
    }
}

#[test]
fn resolve_overrides_takes_each_key_unless_its_cli_flag_is_set() {
    use crate::config::{file::FileOverride, OperatorProfile};
    let entry = FileOverride {
        paths: vec!["legacy/**".into()],
        operators: Some(OperatorProfile::Classic),
        ops: Some(vec!["bool-op-swap".into()]),
        skip_ops: Some(vec!["number-shift".into()]),
    };
    let allow = Some(HashSet::from([Operator::ArithOpSwap]));
    let deny = HashSet::from([Operator::CompareOpSwap]);
    let resolve = |cli| {
        resolve_overrides(
            std::slice::from_ref(&entry),
            &[],
            cli,
            (OperatorProfile::Minimal, &allow, &deny),
            &BTreeMap::new(),
        )
        .unwrap()
        .entries
        .remove(0)
    };
    let own = resolve((false, false, false));
    assert_eq!(own.operator_profile, OperatorProfile::Classic);
    assert_eq!(own.ops_allow, Some(HashSet::from([Operator::BoolOpSwap])));
    assert_eq!(own.ops_deny, HashSet::from([Operator::NumberShift]));
    let cli = resolve((true, true, true));
    assert_eq!(cli.operator_profile, OperatorProfile::Minimal);
    assert_eq!(cli.ops_allow, allow);
    assert_eq!(cli.ops_deny, deny);
}

#[test]
fn overrides_scope_operators_by_path_and_cli_flags_beat_them() {
    use crate::filter::Filter;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "skip_ops = [\"arith-op-swap\"]\n\
             [[overrides]]\npaths = [\"legacy/**\"]\nskip_ops = [\"number-shift\"]\n\
             [[overrides]]\npaths = [\"legacy/**\", \"gen/**\"]\nops = [\"bool-op-swap\"]\n",
    )
    .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let cfg = call(tmp.path().to_path_buf(), None).unwrap();
    let admits = |file: &str, op| {
        let mut m = crate::mutator::visitor::collect(Path::new("t.py"), "x = a + 1\n")
            .unwrap()
            .remove(0);
        m.file = root.join(file);
        m.operator = op;
        crate::filter::operator::OperatorFilter::new(cfg.ops_allow.clone(), cfg.ops_deny.clone())
            .with_overrides(cfg.overrides.clone())
            .admits(&m)
            .unwrap()
    };
    // First match wins, whole: legacy/ uses only the first entry's lists.
    assert!(admits("legacy/a.py", Operator::ArithOpSwap));
    assert!(!admits("legacy/a.py", Operator::NumberShift));
    assert!(admits("gen/a.py", Operator::BoolOpSwap));
    assert!(!admits("gen/a.py", Operator::NumberShift));
    // Elsewhere the global lists apply.
    assert!(!admits("core/a.py", Operator::ArithOpSwap));
    assert!(admits("core/a.py", Operator::NumberShift));
    assert_ne!(
        crate::history::config_hash(&cfg),
        crate::history::config_hash(&Config {
            overrides: Default::default(),
            ..cfg.clone()
        }),
        "overrides scope the history hash"
    );

    // `--skip-ops` replaces the override's skip_ops too.
    let mut f = empty_filter();
    f.skip_ops = Some(vec!["number-shift".into()]);
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.overrides.entries[0].ops_deny, cfg.ops_deny);

    std::fs::write(
        tmp.path().join("fermut.toml"),
        "[[overrides]]\npaths = [\"[\"]\n",
    )
    .unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(
        format!("{err:#}").contains("invalid overrides glob"),
        "{err:#}"
    );
}

#[test]
fn smart_order_defaults_on() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert!(cfg.smart_order, "smart ordering is on by default");
    assert!(cfg
        .sidecars
        .kill_order_path
        .ends_with(".fermut/kill-order.json"));
}

#[test]
fn kill_order_path_from_config_resolves_against_config_dir() {
    // A relative `kill_order_path` in config resolves against the config
    // dir, not left hardcoded to `.fermut/kill-order.json`. Guards the
    // sidecar-path knob against regressing back to a fixed location.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "kill_order_path = \"artifacts/ko.json\"\n",
    )
    .unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    // `resolve_path` canonicalizes (on macOS `/var` → `/private/var`), so
    // compare the tail + absoluteness rather than the exact temp prefix.
    assert!(cfg.sidecars.kill_order_path.is_absolute());
    assert!(
        cfg.sidecars.kill_order_path.ends_with("artifacts/ko.json"),
        "kill_order_path {:?} should resolve under the config dir",
        cfg.sidecars.kill_order_path
    );
}

#[test]
fn only_dominators_refuses_a_diff_scope_from_config() {
    // clap's conflict can't see `diff_only` in the config file; the PR-gate
    // refusal must still hold.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "diff_only = \"main\"\n").unwrap();
    let mut args = run_args(empty_filter());
    args.only_dominators = true;
    let err = build_config([tmp.path().to_path_buf()], args)
        .unwrap_err()
        .to_string();
    assert!(err.contains("--only-dominators"), "{err}");
}

#[test]
fn gradual_refuses_a_cache_turned_off_in_config() {
    let tmp = tempfile::tempdir().unwrap();
    let build = |toml: &str| {
        std::fs::write(tmp.path().join("fermut.toml"), toml).unwrap();
        let mut args = run_args(empty_filter());
        args.gradual = true;
        build_config([tmp.path().to_path_buf()], args)
    };
    assert!(build("").unwrap().gradual);
    let err = build("cache = false\n").unwrap_err().to_string();
    assert!(err.contains("--gradual"), "{err}");
}

#[test]
fn operator_profile_from_config_and_cli_override() {
    use crate::config::OperatorProfile;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert_eq!(
        cfg.operator_profile,
        OperatorProfile::Minimal,
        "minimal is the default"
    );

    std::fs::write(tmp.path().join("fermut.toml"), "operators = \"classic\"\n").unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert_eq!(cfg.operator_profile, OperatorProfile::Classic);

    let f = FilterArgs {
        operators: Some(crate::cli::OperatorProfileCli::Full),
        ..empty_filter()
    };
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.operator_profile, OperatorProfile::Full, "CLI wins");
}

#[test]
fn deprecated_default_profile_name_means_classic() {
    use crate::config::OperatorProfile;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "operators = \"default\"\n").unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert_eq!(
        cfg.operator_profile,
        OperatorProfile::Classic,
        "config file"
    );

    let f = FilterArgs {
        operators: Some(crate::cli::OperatorProfileCli::Default),
        ..empty_filter()
    };
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.operator_profile, OperatorProfile::Classic, "CLI");

    std::fs::write(tmp.path().join("fermut.toml"), "operators = \"bogus\"\n").unwrap();
    assert!(call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).is_err());
}

#[test]
fn timeout_factor_from_config_and_rejects_below_two() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "timeout_factor = 3.0\n").unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert_eq!(cfg.exec.timeout_factor, Some(3.0));
    let mut args = run_args(empty_filter());
    args.timeout_factor = Some(1.5);
    let err = build_config([tmp.path().to_path_buf()], args)
        .unwrap_err()
        .to_string();
    assert!(err.contains("at least 2"), "{err}");

    // Default is on; 0 turns it off, from the flag or from config.
    let none = tempfile::tempdir().unwrap();
    let cfg = call_with_filter(none.path().to_path_buf(), None, empty_filter()).unwrap();
    assert_eq!(
        cfg.exec.timeout_factor,
        Some(crate::config::DEFAULT_TIMEOUT_FACTOR)
    );
    let mut args = run_args(empty_filter());
    args.timeout_factor = Some(0.0);
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert_eq!(cfg.exec.timeout_factor, None);
    std::fs::write(none.path().join("fermut.toml"), "timeout_factor = 0\n").unwrap();
    let cfg = call_with_filter(none.path().to_path_buf(), None, empty_filter()).unwrap();
    assert_eq!(cfg.exec.timeout_factor, None);

    let mut args = run_args(empty_filter());
    args.baseline_secs = Some(1.5);
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert_eq!(cfg.exec.baseline_secs, Some(1.5));
    let mut args = run_args(empty_filter());
    args.baseline_secs = Some(-1.0);
    assert!(build_config([tmp.path().to_path_buf()], args).is_err());
}

/// What `f` logged on this thread.
use crate::util::logged;

#[test]
fn max_memory_flag_beats_config_and_zero_is_off() {
    assert_eq!(
        resolve_max_memory(false, None, None).unwrap(),
        MemoryCap::Auto
    );
    assert_eq!(
        resolve_max_memory(false, None, Some("0")).unwrap(),
        MemoryCap::Off
    );
    assert_eq!(
        resolve_max_memory(false, None, Some("1G")).unwrap(),
        MemoryCap::Bytes(1 << 30)
    );
    assert_eq!(
        resolve_max_memory(false, Some(5), Some("1G")).unwrap(),
        MemoryCap::Bytes(5)
    );
    assert_eq!(
        resolve_max_memory(true, None, Some("1G")).unwrap(),
        MemoryCap::Off
    );
    assert!(resolve_max_memory(false, None, Some("big")).is_err());
}

#[test]
fn max_memory_reads_the_config_file_and_rejects_a_bad_size() {
    let tmp = tempfile::tempdir().unwrap();
    let toml = tmp.path().join("fermut.toml");
    std::fs::write(&toml, "max_memory = \"1G\"\n").unwrap();
    let cfg = call(tmp.path().to_path_buf(), None).unwrap();
    assert_eq!(cfg.exec.max_memory, MemoryCap::Bytes(1 << 30));

    std::fs::write(&toml, "max_memory = \"big\"\n").unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(
        err.to_string().contains("max_memory in config"),
        "unexpected error: {err}"
    );
}

#[test]
fn the_timeout_factor_defaults_on_unless_turned_off() {
    let tmp = tempfile::tempdir().unwrap();
    let factor = |toml: &str, tweak: &dyn Fn(&mut RunConfigArgs)| {
        std::fs::write(tmp.path().join("fermut.toml"), toml).unwrap();
        let mut args = run_args(empty_filter());
        tweak(&mut args);
        build_config([tmp.path().to_path_buf()], args)
            .unwrap()
            .exec
            .timeout_factor
    };
    assert_eq!(factor("", &|_| ()), Some(3.0));
    assert_eq!(factor("", &|a| a.no_timeout_factor = true), None);
    assert_eq!(factor("timeout_factor = 0\n", &|_| ()), None);
    assert_eq!(factor("schemata = false\n", &|_| ()), Some(3.0));
    assert_eq!(factor("timeout_factor = 5\n", &|_| ()), Some(5.0));
}

#[test]
fn smart_order_config_false_disables() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "smart_order = false\n").unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert!(!cfg.smart_order);
}

#[test]
fn cli_no_smart_order_overrides_config_on() {
    // Config says on; the CLI flag must win and turn it off.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "smart_order = true\n").unwrap();
    let mut args = run_args(empty_filter());
    args.no_smart_order = true;
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert!(!cfg.smart_order, "--no-smart-order wins over config on");
}

#[test]
fn pytest_plugin_defaults_on_and_both_switches_disable_it() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = build_config([tmp.path().to_path_buf()], run_args(empty_filter())).unwrap();
    assert!(cfg.pytest_plugin, "the reporter plugin is on by default");

    let mut args = run_args(empty_filter());
    args.no_pytest_plugin = true;
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert!(!cfg.pytest_plugin, "--no-pytest-plugin disables it");

    std::fs::write(tmp.path().join("fermut.toml"), "pytest_plugin = false\n").unwrap();
    let cfg = build_config([tmp.path().to_path_buf()], run_args(empty_filter())).unwrap();
    assert!(!cfg.pytest_plugin, "pytest_plugin = false disables it");
}

#[test]
fn explicit_config_timeout_keeps_default_smart_order_on() {
    // Finding #1 regression guard: a per-mutant timeout does NOT disable
    // smart ordering. Ordering only flips killed↔timed_out (both detected in
    // the score), never producing or removing a survivor, so the score and
    // the regression gate stay order-invariant — and killer-first ordering
    // helps *most* under a timeout. An explicit `timeout` in config must
    // leave the default-on ordering on.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "timeout = 30\n").unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert!(
        cfg.smart_order,
        "an explicit timeout must NOT disable default-on smart ordering"
    );
}

#[test]
fn explicit_smart_order_true_survives_timeout() {
    // Config `smart_order = true` alongside a timeout stays on (as does the
    // default — see the sibling test; a timeout never disables ordering).
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "smart_order = true\ntimeout = 30\n",
    )
    .unwrap();
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, empty_filter()).unwrap();
    assert!(
        cfg.smart_order,
        "explicit smart_order = true must survive an explicit timeout"
    );
}

#[test]
fn explicit_cli_timeout_keeps_smart_order_on() {
    // Finding #1 guard via the CLI `--timeout`, no config at all: a timeout
    // must not disable default-on ordering (order-invariant score).
    let tmp = tempfile::tempdir().unwrap();
    let mut args = run_args(empty_filter());
    args.timeout = Some(5); // explicit per-mutant timeout
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert!(
        cfg.smart_order,
        "--timeout must NOT disable default-on smart ordering"
    );
}

#[test]
fn cli_smart_order_forces_on_over_config_off_with_timeout() {
    // `--smart-order` forces ordering on over a config `smart_order = false`,
    // timeout present or not. (The timeout itself never disables ordering.)
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "smart_order = false\n").unwrap();
    let mut args = run_args(empty_filter());
    args.timeout = Some(5);
    args.smart_order = true; // forces on over config-off
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert!(
        cfg.smart_order,
        "--smart-order must force ordering on over config smart_order = false"
    );
}

#[test]
fn ops_empty_string_clears_allowlist() {
    // Under value_delimiter = ',', `--ops ""` becomes vec![""], not vec![].
    // Empty strings must short-circuit the same way an empty Vec does.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "ops = [\"arith-op-swap\"]\n",
    )
    .unwrap();
    let mut f = empty_filter();
    f.ops = Some(vec![String::new()]);
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert!(
        cfg.ops_allow.is_none(),
        "expected cleared allowlist, got {:?}",
        cfg.ops_allow
    );
}

#[test]
fn fail_under_accepts_boundary_values() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(
        call(tmp.path().to_path_buf(), Some(0.0))
            .unwrap()
            .fail_under,
        Some(0.0)
    );
    assert_eq!(
        call(tmp.path().to_path_buf(), Some(100.0))
            .unwrap()
            .fail_under,
        Some(100.0)
    );
}

#[test]
fn cli_diff_only_overrides_config_since() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "since = \"HEAD~1\"\n").unwrap();
    let mut f = empty_filter();
    f.diff_only = Some("main".into());
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.diff_base.as_deref(), Some("main"));
    assert!(cfg.since.is_none());
}

#[test]
fn config_with_both_diff_only_and_since_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "diff_only = \"main\"\nsince = \"HEAD~1\"\n",
    )
    .unwrap();
    let err = call(tmp.path().to_path_buf(), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("mutually exclusive"), "{err}");
}

#[test]
fn stale_auto_discovered_coverage_is_ignored_with_a_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    let db = root.join(".coverage");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("CREATE TABLE coverage_schema (version integer)", [])
        .unwrap();
    drop(conn);
    set_mtime(&db, 1000);
    let src = root.join("m.py");
    std::fs::write(&src, "x = 1\n").unwrap();
    set_mtime(&src, 2000);
    let mut cfg = None;
    let log = logged(|| cfg = Some(call(root.clone(), None).unwrap()));
    assert!(log.contains("ignoring auto-discovered coverage"), "{log}");
    let cfg = cfg.unwrap();
    assert!(cfg.coverage.path.is_none());
    assert!(cfg.coverage.contexts.is_none());
}

#[test]
fn select_tests_without_coverage_warns_and_runs_full_suite() {
    let tmp = tempfile::tempdir().unwrap();
    let sel = tmp.path().join("sel.txt");
    std::fs::write(&sel, "tests/test_a.py::t\n").unwrap();
    let mut f = empty_filter();
    f.select_tests = Some(sel);
    let mut cfg = None;
    let log = logged(|| cfg = Some(call_with_filter(tmp.path().to_path_buf(), None, f).unwrap()));
    assert!(log.contains("--select-tests needs coverage data"), "{log}");
    let cfg = cfg.unwrap();
    assert!(cfg.coverage.contexts.is_none() && cfg.coverage.unselected.is_none());
}

#[test]
fn no_cache_audit_and_cli_shard_are_taken_verbatim() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "shard = \"2/3\"\n").unwrap();
    let mut args = run_args(empty_filter());
    args.no_cache_audit = true;
    args.cache_audit_rate = Some(0.5);
    args.shard = Some((1, 4));
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert_eq!(cfg.sidecars.cache_audit_rate, 0.0);
    assert_eq!(cfg.shard, Some((1, 4)), "CLI shard beats config");
}

#[test]
fn excludes_match_from_project_root_and_source_root_alike() {
    let tmp = tempfile::tempdir().unwrap();
    let (proj, src) = (tmp.path(), tmp.path().join("src"));
    std::fs::create_dir(&src).unwrap();
    let globs = || vec!["src/skills/**".to_string(), "generated/**".to_string()];
    // Walking `source_root`: the project-relative glob loses its `src/`.
    assert_eq!(
        rebase_excludes(globs(), &src, &[proj, &src]),
        ["generated/**", "skills/**", "src/skills/**"]
    );
    // Walking the project root: the source-relative glob gains `src/`.
    // A glob's form is unknown, so each is rebased from both anchors;
    // `src/src/skills/**` is the harmless no-match leftover.
    assert_eq!(
        rebase_excludes(globs(), proj, &[proj, &src]),
        [
            "generated/**",
            "src/generated/**",
            "src/skills/**",
            "src/src/skills/**"
        ]
    );
}

#[test]
fn isolation_env_parses_case_insensitively() {
    let p = |s: &str| parse_isolation_env(s.to_string());
    assert_eq!(p(" Auto "), Some(IsolationMode::Auto));
    assert_eq!(p("copy"), Some(IsolationMode::Copy));
    assert_eq!(p("HARDLINK"), Some(IsolationMode::Hardlink));
    assert_eq!(p("reflink"), Some(IsolationMode::Reflink));
    assert_eq!(p("symlink"), None);
}

#[test]
fn merge_op_list_cli_beats_file_and_empty_file_list_is_none() {
    let file = Some(vec!["arith-op-swap".to_string()]);
    let got = merge_op_list(
        Some(vec!["number-shift".into(), " ".into()]),
        &file,
        &BTreeMap::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(got, HashSet::from([Operator::NumberShift]));
    assert!(merge_op_list(None, &Some(vec![]), &BTreeMap::new())
        .unwrap()
        .is_none());
    assert!(merge_op_list(Some(vec!["bogus".into()]), &None, &BTreeMap::new()).is_err());
}

#[test]
fn cli_diff_only_sets_base_and_config_both_scopes_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let mut f = empty_filter();
    f.diff_only = Some("main".into());
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.diff_base.as_deref(), Some("main"));
    assert!(cfg.since.is_none());

    std::fs::write(
        tmp.path().join("fermut.toml"),
        "diff_only = \"main\"\nsince = \"HEAD~1\"\n",
    )
    .unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(err.to_string().contains("mutually exclusive"), "{err}");
}

#[test]
fn stale_auto_discovered_coverage_is_declined() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    let py = root.join("a.py");
    std::fs::write(&py, "x = 1\n").unwrap();
    let db = root.join(".coverage");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("CREATE TABLE coverage_schema (version integer)", [])
        .unwrap();
    drop(conn);
    set_mtime(&db, 1000);
    set_mtime(&py, 2000);
    let mut out = None;
    let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
    let cfg = out.unwrap();
    assert!(cfg.coverage.path.is_none());
    assert!(cfg.coverage.contexts.is_none());
    assert!(log.contains("ignoring auto-discovered coverage"), "{log}");
    let note = cfg.coverage.note.expect("dropped coverage leaves a note");
    assert!(
        note.contains("a.py") && note.contains("fermut coverage"),
        "{note}"
    );
}

/// A project with `m.py` + `tests/test_m.py` and an auto-discoverable
/// `.coverage` carrying `schema`, fingerprinted as of now, then `m.py`
/// edited so content says stale while mtime is left in the DB's favour.
fn sidecar_stale_project(schema: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_m.py"), "def test(): pass\n").unwrap();
    let src = root.join("m.py");
    std::fs::write(&src, "x = 1\n").unwrap();
    let db = root.join(".coverage");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(schema).unwrap();
    drop(conn);
    crate::coverage::fingerprints::seed_fingerprints(&db, &[root.join("tests")], &root, &root);
    std::fs::write(&src, "x = 2\n").unwrap();
    set_mtime(&src, 1000);
    set_mtime(&db, 2000);
    (tmp, root)
}

#[test]
fn content_stale_auto_coverage_is_refreshed_and_kept() {
    // No test covers m.py, so the incremental refresh needs no pytest: it
    // just advances the baseline, and the DB is fresh again.
    let (_tmp, root) = sidecar_stale_project(
        "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'tests/test_m.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
    );
    let mut out = None;
    let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
    assert!(log.contains("changed); refreshing it"), "{log}");
    assert!(!log.contains("ignoring auto-discovered coverage"), "{log}");
    let cfg = out.unwrap();
    assert_eq!(cfg.coverage.path, Some(root.join(".coverage")));
    assert!(cfg.coverage.note.is_none());
}

#[test]
fn stale_explicit_coverage_is_kept_but_cache_keys_on_files() {
    // Its line numbers may be off after the edit, so the `coverage`
    // cache mode can't map them to the code each test ran.
    let (_tmp, root) = sidecar_stale_project(
        "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'm.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
    );
    let mut filter = empty_filter();
    filter.coverage = Some(root.join(".coverage"));
    let mut out = None;
    let log = logged(|| out = Some(call_with_filter(root.clone(), None, filter).unwrap()));
    assert!(log.contains("looks stale"), "{log}");
    let cfg = out.unwrap();
    assert_eq!(cfg.coverage.path, Some(root.join(".coverage")));
    assert_eq!(cfg.sidecars.cache_scope, CacheScope::File);
    // Shown after the summary too, where `-q` doesn't hide it.
    assert!(cfg.coverage.note.unwrap().contains("fermut coverage"));
}

#[test]
fn config_default_coverage_db_is_refreshed_like_auto() {
    // What `fermut init` writes. Same project as the auto test above.
    let (_tmp, root) = sidecar_stale_project(
        "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'tests/test_m.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
    );
    std::fs::write(root.join("fermut.toml"), "coverage = \".coverage\"\n").unwrap();
    let mut out = None;
    let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
    assert!(log.contains("changed); refreshing it"), "{log}");
    let cfg = out.unwrap();
    assert_eq!(cfg.coverage.path, Some(root.join(".coverage")));
    assert!(cfg.coverage.note.is_none());
}

#[test]
fn coverage_stale_only_by_a_test_edit_keeps_the_coverage_cache_scope() {
    // Source line numbers still match, and test edits are the test
    // fingerprint's job: an edited test mustn't re-key every mutant.
    let (_tmp, root) = sidecar_stale_project(
        "CREATE TABLE coverage_schema (version integer);
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1, 'tests/test_m.py::test|run');
             INSERT INTO file VALUES (1, 'm.py');
             INSERT INTO line_bits VALUES (1, 1, x'02');",
    );
    std::fs::write(root.join("m.py"), "x = 1\n").unwrap();
    std::fs::write(root.join("tests/test_m.py"), "def test(): assert 1\n").unwrap();
    std::fs::write(root.join("fermut.toml"), "coverage = \".coverage\"\n").unwrap();
    let mut out = None;
    let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
    assert!(log.contains("test_m.py"), "{log}");
    assert_eq!(out.unwrap().sidecars.cache_scope, CacheScope::Coverage);
}

#[test]
fn failed_refresh_of_stale_auto_coverage_drops_it_with_a_note() {
    // No `file` table: the incremental plan can't read coverers and errors.
    let (_tmp, root) = sidecar_stale_project("CREATE TABLE coverage_schema (version integer);");
    let mut out = None;
    let log = logged(|| out = Some(call(root.clone(), None).unwrap()));
    assert!(log.contains("refreshing coverage"), "{log}");
    assert!(log.contains("failed"), "{log}");
    assert!(log.contains("ignoring auto-discovered coverage"), "{log}");
    let cfg = out.unwrap();
    assert!(cfg.coverage.path.is_none());
    let note = cfg.coverage.note.expect("dropped coverage leaves a note");
    assert!(note.contains("m.py"), "{note}");
}

#[test]
fn shard_from_cli_beats_config_and_bad_config_shard_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let toml = tmp.path().join("fermut.toml");
    std::fs::write(&toml, "shard = \"2/3\"\n").unwrap();
    assert_eq!(
        call(tmp.path().to_path_buf(), None).unwrap().shard,
        Some((2, 3))
    );
    let mut args = run_args(empty_filter());
    args.shard = Some((1, 2));
    assert_eq!(
        build_config([tmp.path().to_path_buf()], args)
            .unwrap()
            .shard,
        Some((1, 2))
    );
    std::fs::write(&toml, "shard = \"4/3\"\n").unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
}

#[test]
fn invalid_ignore_pattern_regex_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fermut.toml"),
        "ignore_patterns = [\"(unclosed\"]\n",
    )
    .unwrap();
    let err = call(tmp.path().to_path_buf(), None).unwrap_err();
    assert!(
        format!("{err:#}").contains("invalid ignore_patterns regex"),
        "{err:#}"
    );
}

#[test]
fn custom_operator_names_must_be_configured() {
    let tmp = tempfile::tempdir().unwrap();
    let load = |toml: &str| {
        std::fs::write(tmp.path().join("fermut.toml"), toml).unwrap();
        call(tmp.path().to_path_buf(), None)
    };
    const OPS: &str = "[custom_ops]\ndrop-timeout = \"acme:drop\"\n";

    let cfg = load(&format!("skip_ops = [\"custom:drop-timeout\"]\n{OPS}")).unwrap();
    assert!(cfg
        .ops_deny
        .iter()
        .any(|o| o.name() == "custom:drop-timeout"));
    let custom = cfg.custom_ops.unwrap();
    assert_eq!(custom.targets["drop-timeout"], "acme:drop");
    assert_eq!(custom.cwd, tmp.path());
    assert!(load("jobs = 1\n").unwrap().custom_ops.is_none());

    for typo in [
        format!("ops = [\"custom:drop-timeuot\"]\n{OPS}"),
        format!("{OPS}[[overrides]]\npaths = [\"a/**\"]\nops = [\"custom:drop-timeuot\"]\n"),
    ] {
        let err = load(&typo).unwrap_err().to_string();
        assert!(
            err.contains("unknown operator: custom:drop-timeuot"),
            "{err}"
        );
    }
    let err = load("[custom_ops]\na = \"acme\"\n")
        .unwrap_err()
        .to_string();
    assert!(err.contains("module:function"), "{err}");
}

#[test]
fn no_cache_audit_zeroes_the_rate() {
    let tmp = tempfile::tempdir().unwrap();
    let mut args = run_args(empty_filter());
    args.no_cache_audit = true;
    args.cache_audit_rate = Some(0.5);
    let cfg = build_config([tmp.path().to_path_buf()], args).unwrap();
    assert_eq!(cfg.sidecars.cache_audit_rate, 0.0);
}

#[test]
fn op_lists_from_cli_and_empty_file_list() {
    let tmp = tempfile::tempdir().unwrap();
    let mut f = empty_filter();
    f.ops = Some(vec!["arith-op-swap".into()]);
    let cfg = call_with_filter(tmp.path().to_path_buf(), None, f).unwrap();
    assert_eq!(cfg.ops_allow, Some(HashSet::from([Operator::ArithOpSwap])));
    assert_eq!(
        merge_op_list(None, &Some(Vec::new()), &BTreeMap::new()).unwrap(),
        None
    );
    assert_eq!(merge_op_list(None, &None, &BTreeMap::new()).unwrap(), None);
    assert!(merge_op_list(Some(vec!["no-such-op".into()]), &None, &BTreeMap::new()).is_err());
}

#[test]
fn parse_isolation_env_is_case_and_space_insensitive() {
    assert_eq!(
        parse_isolation_env(" Auto ".into()),
        Some(IsolationMode::Auto)
    );
    assert_eq!(
        parse_isolation_env("COPY".into()),
        Some(IsolationMode::Copy)
    );
    assert_eq!(
        parse_isolation_env("hardlink".into()),
        Some(IsolationMode::Hardlink)
    );
    assert_eq!(
        parse_isolation_env("reflink".into()),
        Some(IsolationMode::Reflink)
    );
    assert_eq!(parse_isolation_env("bogus".into()), None);
}

#[test]
fn several_source_roots_from_the_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for f in [
        "src/a.py",
        "src/gen/g.py",
        "lib/b.py",
        "lib/gen/h.py",
        "tools/c.py",
    ] {
        std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
        std::fs::write(root.join(f), "def f(x):\n    return x + 1\n").unwrap();
    }
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    let toml = |s: &str| std::fs::write(root.join("fermut.toml"), s).unwrap();
    let build = |paths: Vec<PathBuf>| build_config(paths, run_args(empty_filter()));
    let files = |cfg: &Config| -> std::collections::BTreeSet<String> {
        let mutants = cfg.collect_mutants().unwrap();
        let rel = |m: &crate::mutator::Mutant| m.file.strip_prefix(&root).unwrap().to_owned();
        mutants
            .iter()
            .map(|m| rel(m).to_string_lossy().replace('\\', "/"))
            .collect()
    };

    // `gen/**` is relative to each root, `lib/b.py` to the project.
    toml("source_root = [\"src\", \"lib\"]\nexclude = [\"gen/**\", \"lib/b.py\"]\n");
    let cfg = build(vec![root.join("src"), root.join("lib")]).unwrap();
    assert_eq!(cfg.source_root, root);
    assert_eq!(cfg.roots(), [root.join("lib"), root.join("src")]);
    assert_eq!(cfg.tests_paths(), [root.join("tests")]);
    assert_eq!(files(&cfg), ["src/a.py".to_string()].into());

    // `PATH`s replace the config's roots, and find its file above them.
    toml("source_root = \"src\"\nexclude = [\"gen/**\"]\n");
    let cfg = build(vec![root.join("lib"), root.join("tools")]).unwrap();
    assert_eq!(files(&cfg), ["lib/b.py".into(), "tools/c.py".into()].into());
    // One root: unchanged.
    let cfg = build(vec![root.join("src")]).unwrap();
    assert_eq!(
        (cfg.source_root.clone(), cfg.source_roots.len()),
        (root.join("src"), 0)
    );
    assert_eq!(files(&cfg), ["src/a.py".to_string()].into());

    // A typo in a list would otherwise drop that tree without a word.
    let err = build(vec![root.join("src"), root.join("libb")]).unwrap_err();
    assert!(format!("{err:#}").contains("libb"), "{err:#}");
}

#[test]
fn source_roots_without_a_common_project_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = ["a", "b"].map(|d| tmp.path().join(d));
    for d in &dirs {
        std::fs::create_dir(d).unwrap();
        std::fs::write(d.join("pyproject.toml"), "").unwrap();
    }
    let err = build_config(dirs, run_args(empty_filter())).unwrap_err();
    assert!(err.to_string().contains("no project in common"), "{err}");
}

/// Files with mutants, relative to `proj`, when `paths` are run with `include`.
fn included(proj: &Path, paths: &[&str], include: &[&str]) -> Vec<String> {
    let proj = proj.canonicalize().unwrap();
    let mut filter = empty_filter();
    filter.include = include.iter().map(|s| s.to_string()).collect();
    let paths: Vec<PathBuf> = paths.iter().map(|p| proj.join(p)).collect();
    let cfg = build_config(paths, run_args(filter)).unwrap();
    let files: std::collections::BTreeSet<String> = cfg
        .collect_mutants()
        .unwrap()
        .iter()
        .map(|m| {
            m.file
                .strip_prefix(&proj)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    files.into_iter().collect()
}

#[test]
fn include_limits_the_run_whatever_path_is_given() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    for f in [
        "src/api/v1/a.py",
        "src/api/gen.py",
        "src/db/api/b.py",
        "src/c.py",
    ] {
        std::fs::create_dir_all(proj.join(f).parent().unwrap()).unwrap();
        std::fs::write(proj.join(f), "def f(x):\n    return x + 1\n").unwrap();
    }
    let config = |include: &str| {
        let text =
            format!("source_root = \"src\"\ninclude = [{include}]\nexclude = [\"api/gen.py\"]\n");
        std::fs::write(proj.join("fermut.toml"), text).unwrap();
    };
    // Project-relative, source-relative and a bare directory; exclude applies.
    for glob in ["'src/api/**'", "'api/**'", "'src/api'", "'src/api/'"] {
        config(glob);
        assert_eq!(included(proj, &["src"], &[]), ["src/api/v1/a.py"], "{glob}");
        // Below, at and outside the included directory.
        assert_eq!(
            included(proj, &["src/api/v1"], &[]),
            ["src/api/v1/a.py"],
            "{glob}"
        );
        assert_eq!(
            included(proj, &["src/api/v1/a.py"], &[]),
            ["src/api/v1/a.py"],
            "{glob}"
        );
        assert!(included(proj, &["src/c.py"], &[]).is_empty(), "{glob}");
        // A config glob isn't relative to PATH: `src/db/api` isn't `api`.
        assert!(included(proj, &["src/db"], &[]).is_empty(), "{glob}");
    }
    // The CLI replaces the list, and may be relative to PATH.
    assert_eq!(included(proj, &["src"], &["src/c.py"]), ["src/c.py"]);
    assert_eq!(
        included(proj, &["src/db"], &["api/**"]),
        ["src/db/api/b.py"]
    );
    // An empty list limits nothing.
    config("");
    assert_eq!(included(proj, &["src"], &[]).len(), 3);
}

#[test]
fn invalid_include_glob_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let mut filter = empty_filter();
    filter.include = vec!["[unterminated".into()];
    let err = build_config([tmp.path().to_path_buf()], run_args(filter)).unwrap_err();
    assert!(err.to_string().contains("invalid include glob"), "{err}");
}

#[test]
fn several_tests_paths_from_config_or_repeated_flag() {
    use clap::Parser;
    #[derive(Parser)]
    struct Run {
        #[command(flatten)]
        args: RunConfigArgs,
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for d in ["src", "tests", "integration", "e2e"] {
        std::fs::create_dir(root.join(d)).unwrap();
    }
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    let toml = |s: &str| std::fs::write(root.join("fermut.toml"), s).unwrap();
    let build = |argv: &[String]| {
        let argv = std::iter::once("fermut".to_string()).chain(argv.iter().cloned());
        build_config([root.join("src")], Run::parse_from(argv).args)
    };
    let two = "tests = [\"tests\", \"integration\"]\n";

    toml(two);
    let cfg = build(&[]).unwrap();
    assert_eq!(
        cfg.tests_paths(),
        [root.join("tests"), root.join("integration")]
    );
    let hash = crate::history::config_hash(&cfg);
    // The same suite in another order keeps its trend.
    toml("tests = [\"integration\", \"tests\"]\n");
    assert_eq!(crate::history::config_hash(&build(&[]).unwrap()), hash);
    toml("tests = \"tests\"\n");
    assert_ne!(crate::history::config_hash(&build(&[]).unwrap()), hash);

    // `--tests` replaces the config's list.
    let flags = ["e2e", "tests"].map(|d| format!("--tests={}", root.join(d).display()));
    let cfg = build(&flags).unwrap();
    assert_eq!(cfg.tests_paths(), [root.join("e2e"), root.join("tests")]);

    // `unittest discover -s` takes one directory.
    toml(&format!("{two}runner = \"unittest\"\n"));
    let err = build(&[]).unwrap_err().to_string();
    assert!(err.contains("takes one `tests` path"), "{err}");
}
