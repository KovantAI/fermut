#[test]
fn schemata_shares_the_normal_runs_cache() {
    // Same verdicts by design, so turning schemata on or off keeps the
    // cache warm instead of re-running everything.
    let on = Config {
        schemata: true,
        ..base_test_config()
    };
    let off = Config {
        schemata: false,
        ..base_test_config()
    };
    assert_eq!(compute_scope_prefix(&on), compute_scope_prefix(&off));
    assert_eq!(runner_cache_tag(RunnerKind::Pytest), "pytest");
}

use super::*;
use crate::mutator::Operator;
use ruff_text_size::{TextRange, TextSize};

fn arith_mutant(source: &str, original: &str, replacement: &str) -> Mutant {
    let start = source.find(original).unwrap();
    Mutant {
        id: "t".into(),
        file: PathBuf::from("t.py"),
        operator: Operator::ArithOpSwap,
        range: TextRange::new(
            TextSize::from(start as u32),
            TextSize::from((start + original.len()) as u32),
        ),
        original: original.into(),
        replacement: replacement.into(),
        line: 1,
        stmt_line: 1,
        body_line: 0,
        key: String::new(),
        site: None,
    }
}

#[test]
fn unrequested_ops_never_reach_the_report() {
    let op = |o: Operator| {
        let mut m = arith_mutant("return x + 0", "+", "-");
        m.operator = o;
        Arc::new(m)
    };
    let all = vec![op(Operator::ArithOpSwap), op(Operator::ExprToNone)];

    let mut mutants = all.clone();
    retain_requested_ops(&mut mutants, &base_test_config());
    assert_eq!(mutants.len(), 1);
    assert_eq!(mutants[0].operator, Operator::ArithOpSwap);

    let mut mutants = all;
    let cfg = Config {
        parity: true,
        ..base_test_config()
    };
    retain_requested_ops(&mut mutants, &cfg);
    assert_eq!(mutants.len(), 2);
}

#[test]
fn remap_no_detector_passes_through() {
    let m = arith_mutant("return x + 0", "+", "-");
    let out = MutantOutcome::survived(m.clone());
    let result = maybe_remap_equivalent(out, None, &HashMap::new());
    assert!(matches!(result, MutantOutcome::Survived { .. }));
}

#[test]
fn remap_no_detector_demotes_cached_equivalent_to_survived() {
    // Cache may hold an `Equivalent` outcome from a prior run with
    // detection enabled. When the current run has detection disabled
    // (equiv=None), the cached verdict no longer reflects user intent
    // and must be downgraded back to a plain survivor.
    let m = arith_mutant("return x + 0", "+", "-");
    let cached = MutantOutcome::equivalent(m.clone(), "stale reason", "stale-source");
    let result = maybe_remap_equivalent(cached, None, &HashMap::new());
    match result {
        MutantOutcome::Survived { mutant, .. } => assert_eq!(mutant.id, m.id),
        other => panic!("expected Survived, got {other:?}"),
    }
}

#[test]
fn remap_non_survived_is_untouched() {
    let m = arith_mutant("return x + 0", "+", "-");
    let killed = MutantOutcome::killed(m.clone());
    let pipeline = EquivPipeline::default_pipeline();
    let mut sources = HashMap::new();
    sources.insert(m.file.clone(), "return x + 0".to_string());
    let result = maybe_remap_equivalent(killed, Some(&pipeline), &sources);
    assert!(matches!(result, MutantOutcome::Killed { .. }));
}

#[test]
fn remap_missing_source_keeps_survived() {
    let m = arith_mutant("return x + 0", "+", "-");
    let out = MutantOutcome::survived(m);
    let pipeline = EquivPipeline::default_pipeline();
    let result = maybe_remap_equivalent(out, Some(&pipeline), &HashMap::new());
    assert!(matches!(result, MutantOutcome::Survived { .. }));
}

#[test]
fn cached_checked_survivor_is_pure_flip_no_reclassify() {
    // The warm-cache fix: a `Survived` cached by a detector-on run
    // (equiv_checked = true) is returned as-is with NO rewrite — proving
    // the pipeline (and its CPython bytecode subprocess) is never touched.
    // The source map is empty on purpose: if `classify` ran it would have
    // to consult it; skipping classification is the whole point.
    let m = arith_mutant("return x + 0", "+", "-");
    let cached = MutantOutcome::survived(m.clone());
    let pipeline = EquivPipeline::default_pipeline();
    let (result, rewrite) = remap_cached_outcome(cached, true, Some(&pipeline), &HashMap::new());
    assert!(matches!(result, MutantOutcome::Survived { .. }));
    assert_eq!(rewrite, None, "checked entry must not be rewritten");
}

#[test]
fn cached_checked_equivalent_stays_equivalent_no_rewrite() {
    // A cached `Equivalent` (inherently classified) under detector-on is a
    // pure pass-through: no reclassify, no rewrite.
    let m = arith_mutant("return x + 0", "+", "-");
    let cached = MutantOutcome::equivalent(m, "reason", "bytecode-identity");
    let pipeline = EquivPipeline::default_pipeline();
    let (result, rewrite) = remap_cached_outcome(cached, true, Some(&pipeline), &HashMap::new());
    assert!(matches!(result, MutantOutcome::Equivalent { .. }));
    assert_eq!(rewrite, None);
}

#[test]
fn cached_unchecked_survivor_reclassifies_once_and_requests_rewrite() {
    // A `Survived` cached by a detector-off run (equiv_checked = false):
    // detector-on now classifies it and asks the caller to rewrite the
    // entry `checked = true`, so the probe runs at most once across warm
    // runs. `return None` → `return` is bytecode-identical under CPython,
    // so classification promotes to Equivalent. Skips without python3 so
    // the test isn't environment-fragile.
    if std::process::Command::new("python3")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        eprintln!("skipping: python3 not available");
        return;
    }
    let source = "def f():\n    return None\n";
    let start = source.find("return None").unwrap();
    let m = Mutant {
        id: "t".into(),
        file: PathBuf::from("t.py"),
        operator: Operator::ReturnValueToNone,
        range: TextRange::new(
            TextSize::from(start as u32),
            TextSize::from((start + "return None".len()) as u32),
        ),
        original: "return None".into(),
        replacement: "return".into(),
        line: 2,
        stmt_line: 2,
        body_line: 0,
        key: String::new(),
        site: None,
    };
    let cached = MutantOutcome::survived(m.clone());
    let pipeline = EquivPipeline::default_pipeline();
    let mut sources = HashMap::new();
    sources.insert(m.file.clone(), source.to_string());
    let (result, rewrite) = remap_cached_outcome(cached, false, Some(&pipeline), &sources);
    assert_eq!(rewrite, Some(true), "must rewrite entry as checked");
    match result {
        MutantOutcome::Equivalent { source: src, .. } => assert_eq!(src, "bytecode-identity"),
        other => panic!("expected Equivalent, got {other:?}"),
    }
}

#[test]
fn cached_unchecked_non_survivor_is_untouched_no_rewrite() {
    // Detector-on, unchecked, but the cached outcome isn't a `Survived`
    // candidate — pass through with no classify and no rewrite.
    let m = arith_mutant("return x + 0", "+", "-");
    let cached = MutantOutcome::killed(m);
    let pipeline = EquivPipeline::default_pipeline();
    let (result, rewrite) = remap_cached_outcome(cached, false, Some(&pipeline), &HashMap::new());
    assert!(matches!(result, MutantOutcome::Killed { .. }));
    assert_eq!(rewrite, None);
}

#[test]
fn cached_detector_off_demotes_equivalent_no_rewrite() {
    // Detector off: a cached `Equivalent` demotes to `Survived` without a
    // rewrite (the stored verdict stays valid for the next detector-on run).
    let m = arith_mutant("return x + 0", "+", "-");
    let cached = MutantOutcome::equivalent(m, "reason", "bytecode-identity");
    let (result, rewrite) = remap_cached_outcome(cached, true, None, &HashMap::new());
    assert!(matches!(result, MutantOutcome::Survived { .. }));
    assert_eq!(rewrite, None);
}

#[test]
fn remap_provable_arith_zero_via_pattern_rule_does_not_promote_to_equivalent() {
    // Layer 2 returns `LikelyEquivalent`, not `Provably`. The engine only
    // auto-promotes provable verdicts; likely ones stay Survived so a
    // human reviews them. Locks in that contract.
    let m = arith_mutant("def f():\n    return x + 0\n", "+", "-");
    let out = MutantOutcome::survived(m.clone());
    let pipeline = EquivPipeline::default_pipeline();
    let mut sources = HashMap::new();
    sources.insert(m.file.clone(), "def f():\n    return x + 0\n".to_string());
    let result = maybe_remap_equivalent(out, Some(&pipeline), &sources);
    assert!(matches!(result, MutantOutcome::Survived { .. }));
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
        cache_scope: CacheScope::Scope,
        ..base_test_config()
    };
    let file_cfg = Config {
        cache_scope: CacheScope::File,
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

/// Project fixture for per-mutant scope tests:
///
/// ```text
/// pyproject.toml
/// src/calc.py                      (mutated; line 1 covered by test_a, line 2 by test_b)
/// tests/conftest.py
/// tests/helpers.py
/// tests/a/conftest.py
/// tests/a/test_a.py
/// tests/b/conftest.py
/// tests/b/test_b.py
/// ```
pub(super) struct ScopeFixture {
    tmp: tempfile::TempDir,
}

impl ScopeFixture {
    pub(super) fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let fx = Self { tmp };
        fx.write("pyproject.toml", "");
        fx.write("src/calc.py", "x = 1 + 1\ny = 2 + 2\nz = 3 + 3\n");
        fx.write("tests/conftest.py", "root = 1\n");
        fx.write("tests/helpers.py", "def h(): pass\n");
        fx.write("tests/a/conftest.py", "a = 1\n");
        fx.write("tests/a/test_a.py", "def test_a(): pass\n");
        fx.write("tests/b/conftest.py", "b = 1\n");
        fx.write("tests/b/test_b.py", "def test_b(): pass\n");
        fx.write_coverage(&[
            (1, &["tests/a/test_a.py::test_a"]),
            (2, &["tests/b/test_b.py::test_b"]),
        ]);
        fx
    }

    pub(super) fn root(&self) -> &Path {
        self.tmp.path()
    }

    pub(super) fn write(&self, rel: &str, body: &str) {
        let p = self.root().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn write_coverage(&self, lines: &[(u32, &[&str])]) {
        let contexts: serde_json::Map<String, serde_json::Value> = lines
            .iter()
            .map(|(line, ids)| {
                let ids: Vec<String> = ids.iter().map(|id| format!("{id}|run")).collect();
                (line.to_string(), serde_json::json!(ids))
            })
            .collect();
        let doc = serde_json::json!({
            "files": { "src/calc.py": { "contexts": contexts } }
        });
        self.write("coverage.json", &doc.to_string());
    }

    pub(super) fn config(&self, runner: RunnerKind, with_coverage: bool) -> Config {
        use crate::filter::coverage::CoverageContexts;
        let coverage = with_coverage.then(|| {
            CoverageContexts::from_json(
                &self.root().join("coverage.json"),
                &self.root().join("src"),
                self.root(),
            )
            .unwrap()
        });
        Config {
            source_root: self.root().join("src"),
            tests: Some(self.root().join("tests")),
            coverage,
            runner,
            ..base_test_config()
        }
    }

    fn mutant(&self, line: u32) -> Mutant {
        let mut m = arith_mutant("x = 1 + 1", "+", "-");
        m.file = self.root().join("src/calc.py");
        m.line = line;
        m.stmt_line = line;
        m
    }

    /// Scope of the mutant on `line` against the tree as it is now.
    fn scope(&self, cfg: &Config, line: u32) -> String {
        let tree = TestTree::walk(&cfg.tests_path());
        compute_mutant_scope(&compute_scope_prefix(cfg), cfg, &tree, &self.mutant(line))
    }
}

#[test]
fn prepare_candidates_applies_only_cheap_filters() {
    struct F(&'static str, bool, fn(&Mutant) -> Result<bool>);
    impl Filter for F {
        fn name(&self) -> &'static str {
            self.0
        }
        fn admits(&self, m: &Mutant) -> Result<bool> {
            (self.2)(m)
        }
        fn costly(&self) -> bool {
            self.1
        }
        // The costly filter remembers rejecting line 4, nothing else.
        fn cached_verdict(&self, m: &Mutant) -> Option<bool> {
            (self.1 && m.line == 4).then_some(false)
        }
    }
    let mutants: Vec<Arc<Mutant>> = (1..=4)
        .map(|line| {
            let mut m = arith_mutant("x = 1 + 1", "+", "-");
            m.line = line;
            Arc::new(m)
        })
        .collect();
    let filters: Vec<Box<dyn Filter>> = vec![
        Box::new(F("cheap", false, |m| Ok(m.line != 2))),
        Box::new(F("erroring", false, |m| {
            if m.line == 3 {
                anyhow::bail!("boom")
            } else {
                Ok(true)
            }
        })),
        Box::new(F("costly", true, |_| Ok(false))),
    ];
    let lines: Vec<u32> = prepare_candidates(&filters, &mutants)
        .iter()
        .map(|m| m.line)
        .collect();
    // Line 2: cheap reject. Line 3: an error admits. The costly filter
    // (which rejects everything) isn't run, only its cached reject of
    // line 4 counts.
    assert_eq!(lines, [1, 3]);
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
        private_home: false,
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
            python: Some(d.path().join(p)),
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
    cfg.timeout_factor = Some(3.0);
    let three = compute_scope_prefix(&cfg);
    cfg.timeout_factor = Some(4.0);
    assert_ne!(unset, three);
    assert_ne!(three, compute_scope_prefix(&cfg));
}

#[test]
fn scope_prefix_tracks_only_an_explicit_memory_cap() {
    let mut cfg = base_test_config();
    let auto = compute_scope_prefix(&cfg);
    cfg.max_memory = MemoryCap::Off;
    assert_eq!(
        auto,
        compute_scope_prefix(&cfg),
        "old caches keep their scope"
    );
    cfg.max_memory = MemoryCap::Bytes(1 << 30);
    assert_ne!(auto, compute_scope_prefix(&cfg));
}

#[test]
fn memory_cap_is_explicit_or_sized_from_the_baseline_peak() {
    assert_eq!(memory_cap_bytes(MemoryCap::Off, Some(1 << 30)), None);
    assert_eq!(memory_cap_bytes(MemoryCap::Bytes(5), None), Some(5));
    assert_eq!(
        memory_cap_bytes(MemoryCap::Auto, None),
        None,
        "no baseline, no cap"
    );
    assert_eq!(
        memory_cap_bytes(MemoryCap::Auto, Some(1 << 30)),
        Some(4 << 30)
    );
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

/// Minimal `Config` for tests that exercise hash/scope logic without
/// touching the runner, filters, or cache file. Only the fields read by
/// the path under test are meaningful; the rest get safe defaults.
fn base_test_config() -> Config {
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
        max_memory: MemoryCap::Auto,
        record_kill_sets: None,
    }
}

/// Runner that must never be invoked — proves the deadline short-circuits
/// before the runner in `evaluate`.
struct PanicRunner;
impl Runner for PanicRunner {
    fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
        panic!("runner invoked past the --max-time deadline");
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Passed {
            wall: Duration::ZERO,
        })
    }
}

/// Runner that reports every mutant killed. Proves a not-yet-expired
/// deadline still lets the runner execute.
struct KillRunner;
impl Runner for KillRunner {
    fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
        Ok(MutantOutcome::killed(m.clone()))
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Passed {
            wall: Duration::ZERO,
        })
    }
}

/// Runner that reports every mutant survived.
struct SurviveRunner;
impl Runner for SurviveRunner {
    fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
        Ok(MutantOutcome::survived(m.clone()))
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Passed {
            wall: Duration::ZERO,
        })
    }
}

fn eval_with_deadline(runner: &dyn Runner, deadline: Option<Instant>) -> MutantOutcome {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let cache = Mutex::new(Cache::default());
    let ctx = EvalCtx {
        cfg: &cfg,
        filters: &[],
        runner,
        cache: &cache,
        file_hashes: &HashMap::new(),
        scope_maps: &HashMap::new(),
        cov_identity: None,
        root: Path::new(""),
        scope_prefix: "",
        test_tree: &TestTree::default(),
        equiv: None,
        file_sources: &HashMap::new(),
        deadline,
        stats: &CacheStats::default(),
        killer_hits: &Mutex::new(Vec::new()),
    };
    evaluate(&ctx, &m)
}

#[test]
fn time_budget_filter_is_stable() {
    // Callers (PR gate, skipped_by_filter) match this literal.
    assert_eq!(TIME_BUDGET_FILTER, "time-budget");
}

#[test]
fn past_deadline_skips_before_running() {
    // Deadline already elapsed: must skip with the budget filter and never
    // touch the runner (PanicRunner would blow up if it did).
    let past = Instant::now() - Duration::from_secs(1);
    let out = eval_with_deadline(&PanicRunner, Some(past));
    match out {
        MutantOutcome::Skipped { filter, .. } => assert_eq!(filter, TIME_BUDGET_FILTER),
        other => panic!("expected time-budget skip, got {other:?}"),
    }
}

#[test]
fn past_deadline_still_reports_cheap_filter_skips() {
    // A mutant a cheap filter rejects (another shard's, uncovered) keeps
    // that skip past the deadline: labelled `time-budget`, merge would
    // count it as never tested. A costly filter is not run at all.
    struct Reject(&'static str, bool);
    impl Filter for Reject {
        fn name(&self) -> &'static str {
            self.0
        }
        fn admits(&self, _m: &Mutant) -> Result<bool> {
            assert!(!self.1, "costly filter ran past the deadline");
            Ok(false)
        }
        fn costly(&self) -> bool {
            self.1
        }
    }
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    let past = Instant::now() - Duration::from_secs(1);
    for (filters, want) in [
        (vec![Reject("shard", false)], "shard"),
        (
            vec![Reject("ty", true), Reject("shard", false)],
            TIME_BUDGET_FILTER,
        ),
    ] {
        let filters: Vec<Box<dyn Filter>> = filters.into_iter().map(|f| Box::new(f) as _).collect();
        with_ctx(&cfg, &PanicRunner, None, Vec::new(), |ctx| {
            let ctx = EvalCtx {
                filters: &filters,
                deadline: Some(past),
                ..*ctx
            };
            match precheck(&ctx, &m) {
                Some(MutantOutcome::Skipped { filter, .. }) => assert_eq!(filter, want),
                other => panic!("expected {want} skip, got {other:?}"),
            }
        });
    }
}

#[test]
fn future_deadline_still_runs() {
    // Plenty of budget left: the runner must execute normally.
    let future = Instant::now() + Duration::from_secs(3600);
    let out = eval_with_deadline(&KillRunner, Some(future));
    assert!(matches!(out, MutantOutcome::Killed { .. }));
}

/// One mutant on `>=` in `source`, written to `path`, as the visitor would
/// emit it (absolute-offset id, 1-based line).
fn ge_mutant_in(path: &std::path::Path, source: &str) -> Arc<Mutant> {
    std::fs::write(path, source).unwrap();
    let m = mutator::visitor::collect(path, source)
        .unwrap()
        .into_iter()
        .find(|m| m.operator == Operator::BoundaryShift && m.original == ">=")
        .unwrap();
    Arc::new(m)
}

/// Evaluate `m` against `cache` with fresh per-file artifacts, as a run
/// over the file's current contents would.
fn eval_in_file(
    cfg: &Config,
    cache: &Mutex<Cache>,
    runner: &dyn Runner,
    m: &Arc<Mutant>,
) -> MutantOutcome {
    let a = analyze_unique_files(
        std::slice::from_ref(m),
        matches!(cfg.cache_scope, CacheScope::Scope),
        false,
    );
    let ctx = EvalCtx {
        cfg,
        filters: &[],
        runner,
        cache,
        file_hashes: &a.hashes,
        scope_maps: &a.scope_maps,
        cov_identity: None,
        root: Path::new(""),
        scope_prefix: "",
        test_tree: &TestTree::default(),
        equiv: None,
        file_sources: &HashMap::new(),
        deadline: None,
        stats: &CacheStats::default(),
        killer_hits: &Mutex::new(Vec::new()),
    };
    evaluate(&ctx, m)
}

const BAR: &str = "def foo():\n    return 1\n\n\ndef bar(x):\n    return x >= 18\n";

#[test]
fn cached_verdict_survives_a_comment_above_the_def() {
    // File mode: a comment keeps the AST hash but moves every byte offset
    // below it, so `mutant.id` changes. The verdict must still be found,
    // and reported at the mutant's new line, not the cached one.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("m.py");
    let cfg = base_test_config();
    let cache = Mutex::new(Cache::default());

    let before = ge_mutant_in(&path, BAR);
    assert!(matches!(
        eval_in_file(&cfg, &cache, &KillRunner, &before),
        MutantOutcome::Killed { .. }
    ));

    let after = ge_mutant_in(&path, &format!("# a note\n{BAR}"));
    assert_ne!(before.id, after.id, "fixture: the id moved");
    // PanicRunner: a miss would run the mutant and panic.
    let out = eval_in_file(&cfg, &cache, &PanicRunner, &after);
    assert!(matches!(out, MutantOutcome::Killed { .. }), "{out:?}");
    assert_eq!(out.mutant().id, after.id);
    assert_eq!(out.mutant().line, after.line);
}

#[test]
fn scope_mode_verdict_survives_a_line_added_to_a_sibling() {
    // The backlog case: a line added inside `foo` moved every `bar`
    // mutant to a new id, so scope mode re-ran them despite `bar`'s
    // unchanged scope hash.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("m.py");
    let cfg = Config {
        cache_scope: CacheScope::Scope,
        ..base_test_config()
    };
    let cache = Mutex::new(Cache::default());

    let before = ge_mutant_in(&path, BAR);
    eval_in_file(&cfg, &cache, &KillRunner, &before);
    let edited = BAR.replace("    return 1\n", "    y = 2\n    return y\n");
    let after = ge_mutant_in(&path, &edited);
    assert_ne!(before.id, after.id, "fixture: the id moved");
    let out = eval_in_file(&cfg, &cache, &PanicRunner, &after);
    assert!(matches!(out, MutantOutcome::Killed { .. }), "{out:?}");
    assert_eq!(out.mutant().line, after.line);
}

#[test]
fn file_mode_still_reruns_after_a_code_edit() {
    // The key no longer changes on a sibling edit; the file hash must
    // still invalidate in the default mode.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("m.py");
    let cfg = base_test_config();
    let cache = Mutex::new(Cache::default());

    eval_in_file(&cfg, &cache, &KillRunner, &ge_mutant_in(&path, BAR));
    let edited = BAR.replace("    return 1\n", "    y = 2\n    return y\n");
    let out = eval_in_file(&cfg, &cache, &SurviveRunner, &ge_mutant_in(&path, &edited));
    assert!(
        matches!(out, MutantOutcome::Survived { .. }),
        "re-ran: {out:?}"
    );
}

#[test]
fn cache_key_is_relative_to_the_top_level_def() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("m.py");
    let m = ge_mutant_in(&path, BAR);
    let key = m.relative_key(Path::new(""));
    let rel = BAR.find(">=").unwrap() - BAR.find("def bar").unwrap();
    assert!(
        key.ends_with(&format!("::bar@{rel}:boundary-shift:>=->>")),
        "{key}"
    );

    // Module level: no enclosing def, the id is the key.
    let top = ge_mutant_in(&path, "LIMIT = 1 >= 0\n");
    assert_eq!(top.relative_key(Path::new("")), top.id);
}

#[test]
fn no_deadline_runs() {
    // `None` deadline (no --max-time) never short-circuits.
    let out = eval_with_deadline(&KillRunner, None);
    assert!(matches!(out, MutantOutcome::Killed { .. }));
}

#[test]
fn order_by_value_is_noop_without_coverage() {
    // No coverage context → no value signal → order preserved exactly.
    let cfg = base_test_config();
    let a = arith_mutant("a + 0", "+", "-");
    let mut b = arith_mutant("b + 0", "+", "-");
    b.id = "b".into();
    let mut mutants = vec![Arc::new(a.clone()), Arc::new(b.clone())];
    order_by_value(&mut mutants, &cfg);
    assert_eq!(mutants[0].id, a.id);
    assert_eq!(mutants[1].id, b.id);
}

/// `coverage`-mode identity hashes for a mutant on line 3 (`bar`, run by
/// test_a, which also runs `util.helper`), one on line 5 (`foo`, run by
/// test_b) and one on line 1 (import time: collecting `tests/t.py` also
/// ran the `def foo` line), given the sources of `mod.py` and `util.py`.
fn cov_hashes(module: &str, util: &str) -> [String; 3] {
    use crate::filter::coverage::CoverageContexts;
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("mod.py");
    std::fs::write(&py, module).unwrap();
    std::fs::write(tmp.path().join("util.py"), util).unwrap();
    let doc = r#"{"files": {
            "mod.py": {"contexts": {
                "1": ["tests/t.py|collect"], "4": ["tests/t.py|collect"],
                "3": ["tests/t.py::test_a|run"], "5": ["tests/t.py::test_b|run"]}},
            "util.py": {"contexts": {"2": ["tests/t.py::test_a|run"]}}
        }}"#;
    let cov_path = tmp.path().join("coverage.json");
    std::fs::write(&cov_path, doc).unwrap();
    let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();
    let cfg = Config {
        coverage: Some(cov.clone()),
        ..base_test_config()
    };
    let id = CovIdentity::build(&cov, &tmp.path().join("tests"), [py.as_path()]);
    [3, 5, 1].map(|line| {
        let mut m = arith_mutant("x + 1", "+", "-");
        m.file = py.clone();
        m.line = line;
        m.stmt_line = line;
        mutant_identity_hash(&cfg, &m, &HashMap::new(), &HashMap::new(), Some(&id)).unwrap()
    })
}

const MOD: &str =
    "import util\ndef bar(x):\n    return x + util.helper()\ndef foo(x):\n    return x * 2\n";
const UTIL: &str = "def helper():\n    return 3\n";

#[test]
fn coverage_identity_tracks_only_the_code_a_mutants_tests_ran() {
    let [bar, foo, import] = cov_hashes(MOD, UTIL);

    // Editing foo's body: bar's tests never ran foo, and importing the
    // module ran only foo's `def` line, not its body.
    let [bar2, foo2, import2] = cov_hashes(&MOD.replace("x * 2", "x * 3"), UTIL);
    assert_eq!(bar, bar2);
    assert_ne!(foo, foo2);
    assert_eq!(import, import2);

    // Editing another file's function bar's test calls: bar re-runs, foo doesn't.
    let [bar3, foo3, _] = cov_hashes(MOD, &UTIL.replace('3', "4"));
    assert_ne!(bar, bar3);
    assert_eq!(foo, foo3);

    // Import-time code anywhere re-runs everything.
    let [bar4, foo4, import4] = cov_hashes(MOD, &format!("LIMIT = 1\n{UTIL}"));
    assert_ne!(bar, bar4);
    assert_ne!(foo, foo4);
    assert_ne!(import, import4);

    // A comment, or a new undecorated helper no test runs: nothing re-runs.
    let all = [bar, foo, import];
    let reformatted = MOD.replace("def foo(x):\n", "def foo(x):  # doubled\n");
    assert_eq!(cov_hashes(&reformatted, UTIL), all);
    let helper = format!("{MOD}def unused():\n    return 0\n");
    assert_eq!(cov_hashes(&helper, UTIL), all);
}

/// Identity hash of a mutant on line 9 (`bar`, run by test_a) of `module`,
/// where import ran lines 2 (a class field) and 6 (`make`, called at
/// module level) and test_b ran line 4 (a method body).
fn import_time_hash(module: &str) -> String {
    use crate::filter::coverage::CoverageContexts;
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("mod.py");
    std::fs::write(&py, module).unwrap();
    let doc = r#"{"files": {"mod.py": {"contexts": {
            "2": ["tests/t.py|collect"], "6": ["tests/t.py|collect"],
            "7": ["tests/t.py|collect"], "4": ["tests/t.py::test_b|run"],
            "9": ["tests/t.py::test_a|run"]}}}}"#;
    let cov_path = tmp.path().join("coverage.json");
    std::fs::write(&cov_path, doc).unwrap();
    let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();
    let cfg = Config {
        coverage: Some(cov.clone()),
        ..base_test_config()
    };
    let id = CovIdentity::build(&cov, &tmp.path().join("tests"), [py.as_path()]);
    let mut m = arith_mutant("x + 1", "+", "-");
    m.file = py.clone();
    m.line = 9;
    m.stmt_line = 9;
    mutant_identity_hash(&cfg, &m, &HashMap::new(), &HashMap::new(), Some(&id)).unwrap()
}

const IMPORT_TIME: &str = "class Cfg:\n    LIMIT = 1\n    def get(self):\n        return 1\ndef make():\n    return 1\nAPP = make()\ndef bar():\n    return Cfg.LIMIT + APP\n";

#[test]
fn coverage_identity_sees_code_that_ran_at_import() {
    let bar = import_time_hash(IMPORT_TIME);
    // A class field: runs at import, shapes what bar reads.
    assert_ne!(
        bar,
        import_time_hash(&IMPORT_TIME.replace("LIMIT = 1", "LIMIT = 2"))
    );
    // A function called at module level: `APP` is what bar reads.
    let make = IMPORT_TIME.replace("def make():\n    return 1", "def make():\n    return 2");
    assert_ne!(bar, import_time_hash(&make));
    // A method body bar's test never ran stays out of it.
    let get = IMPORT_TIME.replace(
        "def get(self):\n        return 1",
        "def get(self):\n        return 2",
    );
    assert_eq!(bar, import_time_hash(&get));
}

#[test]
fn order_by_value_puts_covered_mutants_first() {
    use crate::filter::coverage::CoverageContexts;
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\ny = 2\nz = 3\n").unwrap();
    // Only line 1 is covered by a test.
    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": { "1": ["tests/test_a.py::test_x|run"] }
                }
            }
        }"#;
    let cov_path = tmp.path().join("coverage.json");
    std::fs::write(&cov_path, doc).unwrap();
    let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();

    let mut covered = arith_mutant("x + 0", "+", "-");
    covered.id = "covered".into();
    covered.file = py.clone();
    covered.line = 1;
    covered.stmt_line = 1;
    let mut uncovered = arith_mutant("z + 0", "+", "-");
    uncovered.id = "uncovered".into();
    uncovered.file = py.clone();
    uncovered.line = 3;
    uncovered.stmt_line = 3;

    // Input order is uncovered-first; ordering must swap it.
    let mut mutants = vec![Arc::new(uncovered.clone()), Arc::new(covered.clone())];
    let cfg = Config {
        coverage: Some(cov),
        ..base_test_config()
    };
    order_by_value(&mut mutants, &cfg);
    assert_eq!(mutants[0].id, "covered", "covered mutant must sort first");
    assert_eq!(mutants[1].id, "uncovered");
}

#[test]
fn remap_bytecode_identical_becomes_equivalent() {
    // `return None` → `return` is bytecode-identical under CPython, so
    // the bytecode-identity layer proves equivalence. Skips when no
    // python3 on PATH so the test isn't environment-fragile.
    if std::process::Command::new("python3")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        eprintln!("skipping: python3 not available");
        return;
    }
    let source = "def f():\n    return None\n";
    let start = source.find("return None").unwrap();
    let m = Mutant {
        id: "t".into(),
        file: PathBuf::from("t.py"),
        operator: Operator::ReturnValueToNone,
        range: TextRange::new(
            TextSize::from(start as u32),
            TextSize::from((start + "return None".len()) as u32),
        ),
        original: "return None".into(),
        replacement: "return".into(),
        line: 2,
        stmt_line: 2,
        body_line: 0,
        key: String::new(),
        site: None,
    };
    let out = MutantOutcome::survived(m.clone());
    let pipeline = EquivPipeline::default_pipeline();
    let mut sources = HashMap::new();
    sources.insert(m.file.clone(), source.to_string());
    let result = maybe_remap_equivalent(out, Some(&pipeline), &sources);
    match result {
        MutantOutcome::Equivalent { source: src, .. } => {
            assert_eq!(src, "bytecode-identity");
        }
        other => panic!("expected Equivalent, got {other:?}"),
    }
}

// ---- killer-keyed cache ------------------------------------------------

/// Scripted runner for the killer-cache tests: `run` kills by `killer`
/// (or survives when `survive`), `audit` reports `audit_kills`. Counts
/// both so a test can tell a cache hit (no run) from a miss.
struct ScriptRunner {
    killer: Option<String>,
    survive: bool,
    audit_kills: bool,
    runs: AtomicUsize,
    audits: AtomicUsize,
}

impl ScriptRunner {
    fn killing(killer: Option<&str>) -> Self {
        Self {
            killer: killer.map(str::to_string),
            survive: false,
            audit_kills: true,
            runs: AtomicUsize::new(0),
            audits: AtomicUsize::new(0),
        }
    }
    fn surviving() -> Self {
        Self {
            survive: true,
            ..Self::killing(None)
        }
    }
    fn runs(&self) -> usize {
        self.runs.load(Ordering::Relaxed)
    }
}

impl Runner for ScriptRunner {
    fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
        self.runs.fetch_add(1, Ordering::Relaxed);
        Ok(if self.survive {
            MutantOutcome::survived(m.clone())
        } else {
            MutantOutcome::killed_by(m.clone(), self.killer.clone())
        })
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Passed {
            wall: Duration::ZERO,
        })
    }
    fn audit(&self, m: &Arc<Mutant>, _killer: &str) -> Result<Option<MutantOutcome>> {
        self.audits.fetch_add(1, Ordering::Relaxed);
        Ok(Some(if self.audit_kills {
            MutantOutcome::killed(m.clone())
        } else {
            MutantOutcome::survived(m.clone())
        }))
    }
}

const TEST_A: &str = "tests/a/test_a.py::test_a";
const TEST_B: &str = "tests/b/test_b.py::test_b";

/// `ScopeFixture` whose line 1 is covered by both `test_a` and `test_b`.
fn two_covering() -> ScopeFixture {
    let fx = ScopeFixture::new();
    fx.write_coverage(&[(1, &[TEST_A, TEST_B])]);
    fx
}

/// Evaluate the line-1 mutant once against the tree as it is now, with
/// source identity `src_hash`. Returns the outcome and the run's stats;
/// with `audit_rate`, also runs the post-evaluation audit.
fn eval_cached(
    fx: &ScopeFixture,
    runner: &dyn Runner,
    cache: &Mutex<Cache>,
    src_hash: &str,
    audit_rate: Option<f64>,
) -> (MutantOutcome, CacheStats) {
    let cfg = Config {
        cache_audit_rate: audit_rate.unwrap_or(0.0),
        ..fx.config(RunnerKind::Pytest, true)
    };
    eval_with(fx, &cfg, runner, cache, src_hash, audit_rate.is_some())
}

fn eval_with(
    fx: &ScopeFixture,
    cfg: &Config,
    runner: &dyn Runner,
    cache: &Mutex<Cache>,
    src_hash: &str,
    audit: bool,
) -> (MutantOutcome, CacheStats) {
    let cfg = cfg.clone();
    let m = Arc::new(fx.mutant(1));
    let mut hashes = HashMap::new();
    hashes.insert(m.file.clone(), src_hash.to_string());
    let tree = TestTree::walk(&cfg.tests_path());
    let prefix = compute_scope_prefix(&cfg);
    let stats = CacheStats::default();
    let killer_hits = Mutex::new(Vec::new());
    let ctx = EvalCtx {
        cfg: &cfg,
        filters: &[],
        runner,
        cache,
        file_hashes: &hashes,
        scope_maps: &HashMap::new(),
        cov_identity: None,
        root: Path::new(""),
        scope_prefix: &prefix,
        test_tree: &tree,
        equiv: None,
        file_sources: &HashMap::new(),
        deadline: None,
        stats: &stats,
        killer_hits: &killer_hits,
    };
    let mut outcomes = vec![evaluate(&ctx, &m)];
    if audit {
        audit_killer_hits(&cfg, &ctx, &[m], &mut outcomes).unwrap();
    }
    (outcomes.pop().unwrap(), stats)
}

/// Seed the cache with a kill by `TEST_A`, then apply `edit` and return
/// the second evaluation's runner (for its run count) and stats.
fn killed_then(edit: impl FnOnce(&ScopeFixture)) -> (ScriptRunner, CacheStats) {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    let first = ScriptRunner::killing(Some(TEST_A));
    eval_cached(&fx, &first, &cache, "src-1", None);
    assert_eq!(first.runs(), 1);
    edit(&fx);
    let second = ScriptRunner::killing(Some(TEST_A));
    let (_, stats) = eval_cached(&fx, &second, &cache, "src-1", None);
    (second, stats)
}

const TEST_C: &str = "tests/c/test_c.py::test_c";

/// What a fake runner answers.
#[derive(Clone, Copy)]
enum Verdict {
    Survive,
    KillBy(&'static str),
    TimeOut,
}

impl Verdict {
    fn outcome(self, m: &Arc<Mutant>) -> MutantOutcome {
        match self {
            Verdict::Survive => MutantOutcome::survived(m.clone()),
            Verdict::KillBy(t) => MutantOutcome::killed_by(m.clone(), Some(t.to_string())),
            Verdict::TimeOut => MutantOutcome::timed_out(m.clone()),
        }
    }
}

/// Runner for the survivor-delta tests: a full run answers `full`, a run
/// on selected tests answers `delta` (or can't select when `None`), and
/// every selection asked for is recorded.
struct DeltaRunner {
    full: Verdict,
    delta: Option<Verdict>,
    full_runs: AtomicUsize,
    asked: Mutex<Vec<Vec<String>>>,
}

impl DeltaRunner {
    fn new(full: Verdict, delta: Option<Verdict>) -> Self {
        Self {
            full,
            delta,
            full_runs: AtomicUsize::new(0),
            asked: Mutex::new(Vec::new()),
        }
    }
    fn full_runs(&self) -> usize {
        self.full_runs.load(Ordering::Relaxed)
    }
    fn asked(&self) -> Vec<Vec<String>> {
        lock_recover(&self.asked).clone()
    }
}

impl Runner for DeltaRunner {
    fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
        self.full_runs.fetch_add(1, Ordering::Relaxed);
        Ok(self.full.outcome(m))
    }
    fn run_tests(&self, m: &Arc<Mutant>, tests: &[String]) -> Result<Option<MutantOutcome>> {
        lock_recover(&self.asked).push(tests.to_vec());
        Ok(self.delta.map(|v| v.outcome(m)))
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Passed {
            wall: Duration::ZERO,
        })
    }
}

/// Cache a survivor of the line-1 mutant under `fx` as it is, apply
/// `edit`, then evaluate again with `second`.
fn survived_then(
    fx: &ScopeFixture,
    edit: impl FnOnce(&ScopeFixture),
    second: &DeltaRunner,
) -> (MutantOutcome, CacheStats) {
    let cache = Mutex::new(Cache::default());
    let first = DeltaRunner::new(Verdict::Survive, None);
    let (out, _) = eval_cached(fx, &first, &cache, "src-1", None);
    assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
    edit(fx);
    eval_cached(fx, second, &cache, "src-1", None)
}

fn add_test_c(fx: &ScopeFixture) {
    fx.write("tests/c/test_c.py", "def test_c(): assert False\n");
    fx.write_coverage(&[(1, &[TEST_A, TEST_B, TEST_C])]);
}

#[test]
fn survivor_runs_only_a_new_covering_test() {
    let fx = two_covering();
    let second = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    let (out, stats) = survived_then(&fx, add_test_c, &second);
    assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
    assert_eq!(second.full_runs(), 0);
    assert_eq!(second.asked(), vec![vec![TEST_C.to_string()]]);
    assert_eq!(stats.delta_hits.load(Ordering::Relaxed), 1);
    assert_eq!(stats.delta_tests.load(Ordering::Relaxed), 1);
    assert_eq!(stats.delta_full_tests.load(Ordering::Relaxed), 3);
}

#[test]
fn delta_survivor_is_stored_under_the_new_scope() {
    // After the delta, nothing changed: a plain full hit.
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &DeltaRunner::new(Verdict::Survive, None),
        &cache,
        "src-1",
        None,
    );
    add_test_c(&fx);
    let delta = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    eval_cached(&fx, &delta, &cache, "src-1", None);
    let third = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    let (_, stats) = eval_cached(&fx, &third, &cache, "src-1", None);
    assert_eq!(stats.full_hits.load(Ordering::Relaxed), 1);
    assert!(third.asked().is_empty());
    assert_eq!(third.full_runs(), 0);
}

#[test]
fn survivor_runs_only_the_edited_file_tests() {
    let fx = two_covering();
    let second = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    survived_then(
        &fx,
        |fx| fx.write("tests/b/test_b.py", "def test_b(): assert 2\n"),
        &second,
    );
    assert_eq!(second.asked(), vec![vec![TEST_B.to_string()]]);
    assert_eq!(second.full_runs(), 0);
}

#[test]
fn survivor_ignores_a_new_uncovering_test_in_a_covering_file() {
    let fx = two_covering();
    let second = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    let (out, _) = survived_then(
        &fx,
        |fx| {
            fx.write(
                "tests/b/test_b.py",
                "def test_b(): pass\n\ndef test_b2(): pass\n",
            )
        },
        &second,
    );
    assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
    assert!(second.asked().is_empty(), "test_b is unchanged");
    assert_eq!(second.full_runs(), 0);
}

#[test]
fn support_file_edit_puts_every_covering_test_in_the_delta() {
    let fx = two_covering();
    let second = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    survived_then(
        &fx,
        |fx| fx.write("tests/helpers.py", "changed = 1\n"),
        &second,
    );
    assert_eq!(
        second.asked(),
        vec![vec![TEST_A.to_string(), TEST_B.to_string()]]
    );
}

#[test]
fn survivor_with_a_test_removed_is_reused_without_running() {
    let fx = two_covering();
    let second = DeltaRunner::new(Verdict::KillBy(TEST_A), Some(Verdict::KillBy(TEST_A)));
    let (out, stats) = survived_then(&fx, |fx| fx.write_coverage(&[(1, &[TEST_A])]), &second);
    assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
    assert_eq!(second.full_runs(), 0);
    assert!(second.asked().is_empty());
    assert_eq!(stats.delta_hits.load(Ordering::Relaxed), 1);
}

#[test]
fn delta_kill_is_stored_as_a_kill() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &DeltaRunner::new(Verdict::Survive, None),
        &cache,
        "src-1",
        None,
    );
    add_test_c(&fx);
    let delta = DeltaRunner::new(Verdict::Survive, Some(Verdict::KillBy(TEST_C)));
    let (out, _) = eval_cached(&fx, &delta, &cache, "src-1", None);
    assert_eq!(out.killer(), Some(TEST_C));
    let third = DeltaRunner::new(Verdict::Survive, None);
    let (out, stats) = eval_cached(&fx, &third, &cache, "src-1", None);
    assert_eq!(out.killer(), Some(TEST_C));
    assert_eq!(stats.full_hits.load(Ordering::Relaxed), 1);
}

#[test]
fn timed_out_verdict_takes_no_delta() {
    // Editing the test that hung can turn a timeout into a survivor.
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &DeltaRunner::new(Verdict::TimeOut, None),
        &cache,
        "src-1",
        None,
    );
    fx.write("tests/b/test_b.py", "def test_b(): assert 2\n");
    let second = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    eval_cached(&fx, &second, &cache, "src-1", None);
    assert_eq!(second.full_runs(), 1);
    assert!(second.asked().is_empty());
}

#[test]
fn runner_that_cannot_select_runs_fully() {
    let fx = two_covering();
    let second = DeltaRunner::new(Verdict::Survive, None);
    survived_then(&fx, add_test_c, &second);
    assert_eq!(second.full_runs(), 1);
}

#[test]
fn source_edit_or_run_shape_change_takes_no_delta() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &DeltaRunner::new(Verdict::Survive, None),
        &cache,
        "src-1",
        None,
    );
    add_test_c(&fx);
    let edited = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    eval_cached(&fx, &edited, &cache, "src-2", None);
    assert_eq!(edited.full_runs(), 1, "source changed");

    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &DeltaRunner::new(Verdict::Survive, None),
        &cache,
        "src-1",
        None,
    );
    add_test_c(&fx);
    let cfg = Config {
        timeout_secs: 99,
        ..fx.config(RunnerKind::Pytest, true)
    };
    let reshaped = DeltaRunner::new(Verdict::Survive, Some(Verdict::Survive));
    eval_with(&fx, &cfg, &reshaped, &cache, "src-1", false);
    assert_eq!(reshaped.full_runs(), 1, "timeout changed");
}

#[test]
fn audited_delta_survivor_uses_the_full_run() {
    // The new test only fails after an old one (order dependence): the
    // delta says survived, the full covering set kills it.
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &DeltaRunner::new(Verdict::Survive, None),
        &cache,
        "src-1",
        None,
    );
    add_test_c(&fx);
    let second = DeltaRunner::new(Verdict::KillBy(TEST_A), Some(Verdict::Survive));
    let cfg = Config {
        cache_audit_rate: 0.05,
        ..fx.config(RunnerKind::Pytest, true)
    };
    // The first delta of a run is always audited.
    let (out, stats) = eval_with(&fx, &cfg, &second, &cache, "src-1", false);
    assert_eq!(out.killer(), Some(TEST_A));
    assert_eq!(second.full_runs(), 1);
    assert_eq!(stats.delta_audited.load(Ordering::Relaxed), 1);
    assert_eq!(stats.delta_disagreed.load(Ordering::Relaxed), 1);
}

#[test]
fn is_cached_agrees_with_evaluate() {
    let fx = two_covering();
    let cfg = fx.config(RunnerKind::Pytest, true);
    let cache = Mutex::new(Cache::default());
    let cached = |fx: &ScopeFixture| {
        let mut hashes = HashMap::new();
        hashes.insert(fx.mutant(1).file, "src-1".to_string());
        is_cached(
            &cfg,
            &lock_recover(&cache),
            &FileArtifacts {
                hashes,
                ..FileArtifacts::default()
            },
            &compute_scope_prefix(&cfg),
            &TestTree::walk(&cfg.tests_path()),
            &fx.mutant(1),
        )
    };
    assert!(!cached(&fx), "empty cache");
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(TEST_A)),
        &cache,
        "src-1",
        None,
    );
    assert!(cached(&fx), "full hit");
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    assert!(cached(&fx), "killer hit");
    fx.write("tests/a/test_a.py", "def test_a(): assert 2\n");
    assert!(!cached(&fx), "killer edited");
}

#[test]
fn killer_hit_survives_edit_to_other_covering_file() {
    let (runner, stats) = killed_then(|fx| {
        fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    });
    assert_eq!(
        runner.runs(),
        0,
        "kill by test_a must survive a test_b edit"
    );
    assert_eq!(stats.killer_hits.load(Ordering::Relaxed), 1);
    assert_eq!(stats.full_hits.load(Ordering::Relaxed), 0);
}

#[test]
fn killer_hit_survives_new_test_in_killer_file() {
    let (runner, stats) = killed_then(|fx| {
        fx.write(
            "tests/a/test_a.py",
            "def test_a(): pass\n\ndef test_a2(): assert 1\n",
        );
    });
    assert_eq!(runner.runs(), 0, "test_a is unchanged");
    assert_eq!(stats.killer_hits.load(Ordering::Relaxed), 1);
}

#[test]
fn killer_file_import_edit_invalidates() {
    let (runner, _) = killed_then(|fx| {
        fx.write("tests/a/test_a.py", "import os\n\ndef test_a(): pass\n");
    });
    assert_eq!(runner.runs(), 1, "shared statements count");
}

#[test]
fn unchanged_tree_is_a_full_hit_not_a_killer_hit() {
    let (runner, stats) = killed_then(|_| {});
    assert_eq!(runner.runs(), 0);
    assert_eq!(stats.full_hits.load(Ordering::Relaxed), 1);
    assert_eq!(stats.killer_hits.load(Ordering::Relaxed), 0);
}

#[test]
fn killer_edit_invalidates() {
    let (runner, stats) = killed_then(|fx| {
        fx.write("tests/a/test_a.py", "def test_a(): assert 1\n");
    });
    assert_eq!(runner.runs(), 1);
    assert_eq!(stats.misses.load(Ordering::Relaxed), 1);
}

#[test]
fn killer_conftest_chain_edit_invalidates() {
    for rel in [
        "tests/a/conftest.py",
        "tests/conftest.py",
        "tests/helpers.py",
    ] {
        let (runner, _) = killed_then(|fx| fx.write(rel, "changed = 1\n"));
        assert_eq!(runner.runs(), 1, "{rel} must invalidate the killer hit");
    }
}

#[test]
fn killer_removed_from_covering_set_misses() {
    let (runner, _) = killed_then(|fx| fx.write_coverage(&[(1, &[TEST_B])]));
    assert_eq!(runner.runs(), 1, "test_a no longer covers the mutant");
}

#[test]
fn budget_scales_the_baseline_and_never_exceeds_timeout() {
    let s = Duration::from_secs_f64;
    assert_eq!(
        budget_timeout_secs(30, 3.0, s(1.43)),
        10,
        "3 × 1.43 + 5 = 9.29 → 10"
    );
    assert_eq!(budget_timeout_secs(30, 1.0, s(0.0)), 5, "floor");
    assert_eq!(
        budget_timeout_secs(30, 3.0, s(9.0)),
        30,
        "capped at --timeout"
    );
    assert_eq!(budget_timeout_secs(60, 3.0, s(9.0)), 32);
}

#[test]
fn budgeted_timeout_needs_a_factor_and_a_baseline() {
    let mut cfg = base_test_config();
    cfg.timeout_secs = 60;
    let wall = Some(Duration::from_secs(9));
    assert_eq!(budgeted_timeout_secs(&cfg, wall), None, "no factor");
    cfg.timeout_factor = Some(3.0);
    assert_eq!(budgeted_timeout_secs(&cfg, None), None, "no baseline");
    assert_eq!(budgeted_timeout_secs(&cfg, wall), Some(32));
}

#[test]
fn only_an_explicit_timeout_caps_the_budget() {
    let mut cfg = base_test_config();
    cfg.timeout_factor = Some(3.0);
    cfg.baseline_timeout_secs = 100;
    let wall = Some(Duration::from_secs(20));
    // Default `--timeout 30`: 3 × 20 + 5 = 65 s stands, under the
    // baseline timeout.
    assert_eq!(budgeted_timeout_secs(&cfg, wall), Some(65));
    assert_eq!(
        budgeted_timeout_secs(&cfg, Some(Duration::from_secs(60))),
        Some(100)
    );
    cfg.timeout_explicit = true;
    assert_eq!(budgeted_timeout_secs(&cfg, wall), Some(30));
    assert_eq!(cfg.timeout_ceiling_secs(), 30);
}

/// Runner whose baseline is green and reports a 5 s test process.
struct SlowGreenRunner;
impl Runner for SlowGreenRunner {
    fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
        unreachable!()
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Passed {
            wall: Duration::from_secs(5),
        })
    }
}

/// Runner whose baseline is red.
struct RedBaselineRunner;
impl Runner for RedBaselineRunner {
    fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
        unreachable!()
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok(runner::BaselineStatus::Failed {
            output: "1 failed".into(),
        })
    }
}

#[test]
fn preflight_baseline_times_a_green_suite_and_refuses_a_red_one() {
    let mut cfg = base_test_config();
    let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
    cfg.verify_baseline = true;
    let took = preflight_baseline(&cfg, &mut SlowGreenRunner, &ms).unwrap();
    assert_eq!(
        took,
        Some(Duration::from_secs(5)),
        "the runner's wall, not ours"
    );
    let err = preflight_baseline(&cfg, &mut RedBaselineRunner, &ms).unwrap_err();
    assert!(err.to_string().contains("1 failed"), "{err}");
    assert_eq!(
        preflight_baseline(&cfg, &mut RedBaselineRunner, &[]).unwrap(),
        None
    );
    cfg.verify_baseline = false;
    assert_eq!(
        preflight_baseline(&cfg, &mut RedBaselineRunner, &ms).unwrap(),
        None
    );
}

/// Runner that answers its baseline with `status` and records the
/// baseline timeouts it was given.
struct ProbeRunner {
    status: fn() -> runner::BaselineStatus,
    timeouts: Vec<Duration>,
    ran: bool,
}
impl Runner for ProbeRunner {
    fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
        unreachable!()
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        Ok((self.status)())
    }
    fn set_baseline_timeout(&mut self, t: Duration) {
        self.timeouts.push(t);
        self.ran = true;
    }
}

#[test]
fn no_verify_baseline_probes_capped_and_never_fails() {
    let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
    let mut cfg = base_test_config();
    cfg.verify_baseline = false;
    cfg.timeout_secs = 30;
    cfg.timeout_factor = Some(3.0);
    cfg.baseline_timeout_secs = 300;
    let probe = |cfg: &Config, status: fn() -> runner::BaselineStatus| {
        let mut r = ProbeRunner {
            status,
            timeouts: Vec::new(),
            ran: false,
        };
        let got = preflight_baseline(cfg, &mut r, &ms).unwrap();
        (got, r)
    };
    let green = || runner::BaselineStatus::Passed {
        wall: Duration::from_secs(2),
    };
    let (got, r) = probe(&cfg, green);
    assert_eq!(
        got,
        Some(Duration::from_secs(2)),
        "green probe sizes the budget"
    );
    // (30 − 5) / 3 ≈ 8.3 s, then restored for anything after it.
    assert_eq!(r.timeouts.len(), 2);
    assert!(
        (r.timeouts[0].as_secs_f64() - 25.0 / 3.0).abs() < 1e-9,
        "{:?}",
        r.timeouts
    );
    assert_eq!(r.timeouts[1], Duration::from_secs(300));

    let slow = || runner::BaselineStatus::TimedOut {
        output: "killed".into(),
    };
    assert_eq!(
        probe(&cfg, slow).0,
        None,
        "over the cap: flat --timeout, no error"
    );
    let red = || runner::BaselineStatus::Failed {
        output: "1 failed".into(),
    };
    assert_eq!(probe(&cfg, red).0, None, "red: warns, no error");

    // Nothing to size, or already sized: no probe.
    for tweak in [
        (|c: &mut Config| c.timeout_factor = None) as fn(&mut Config),
        |c| c.baseline_secs = Some(4.0),
        |c| c.timeout_secs = 7, // (7 − 5) / 3 < 1 s
    ] {
        let mut c = cfg.clone();
        tweak(&mut c);
        let (got, r) = probe(&c, green);
        assert_eq!((got, r.ran), (None, false));
    }
}

#[test]
fn narrow_to_baseline_needs_a_deselection_and_no_select_tests() {
    let fx = two_covering();
    let cfg = fx.config(RunnerKind::Pytest, true);
    let set = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect();
    let d = runner::Deselection {
        deselected: set(&[TEST_A]),
        ran: set(&[TEST_B]),
    };
    assert!(narrow_to_baseline(&cfg, &runner::Deselection::default()).is_none());
    let n = narrow_to_baseline(&cfg, &d).expect("narrowed");
    let line1 = |c: &Config| {
        c.coverage
            .as_ref()
            .unwrap()
            .tests_for_mutant(&fx.mutant(1))
            .map(<[String]>::to_vec)
    };
    assert_eq!(line1(&n), Some(vec![TEST_B.to_string()]));
    assert!(
        n.coverage_unselected.is_some(),
        "full contexts kept for the filter"
    );
    assert!(
        narrow_to_baseline(&n, &d).is_none(),
        "--select-tests already narrowed"
    );
}

#[test]
fn selection_baseline_runs_the_union_of_covering_tests() {
    let fx = ScopeFixture::new();
    fx.write_coverage(&[(1, &[TEST_A]), (2, &[TEST_A, TEST_B])]);
    let cfg = fx.config(RunnerKind::Pytest, true);
    let picked = Config {
        select: Some(crate::config::Selection::default()),
        ..cfg.clone()
    };
    let run = |lines: &[u32]| -> Vec<Arc<Mutant>> {
        lines.iter().map(|&l| Arc::new(fx.mutant(l))).collect()
    };
    assert_eq!(
        selection_baseline_ids(&picked, &run(&[1, 2])),
        Some(vec![TEST_A.to_string(), TEST_B.to_string()])
    );
    assert_eq!(
        selection_baseline_ids(&picked, &run(&[1])),
        Some(vec![TEST_A.to_string()])
    );
    // No selection, no coverage, or a mutant no test covers (it runs the
    // whole suite): the whole-suite baseline.
    assert_eq!(selection_baseline_ids(&cfg, &run(&[1])), None);
    let uncovered = Config {
        coverage: None,
        ..picked.clone()
    };
    assert_eq!(selection_baseline_ids(&uncovered, &run(&[1])), None);
    assert_eq!(selection_baseline_ids(&picked, &run(&[1, 9])), None);
}

#[test]
fn killer_outside_select_tests_is_no_killer_hit() {
    // A full run caches a kill by test_a. A `--select-tests` run that
    // selected only test_b must not report test_a's kill: the narrowed
    // contexts don't list test_a, so `compute_killer_scope` refuses it.
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(TEST_A)),
        &cache,
        "src-1",
        None,
    );
    let full = fx.config(RunnerKind::Pytest, true);
    let narrowed = full
        .coverage
        .as_ref()
        .unwrap()
        .select(&std::iter::once(TEST_B.to_string()).collect());
    let cfg = Config {
        coverage_unselected: full.coverage.clone(),
        coverage: Some(narrowed),
        ..full
    };
    let runner = ScriptRunner::surviving();
    let (outcome, stats) = eval_with(&fx, &cfg, &runner, &cache, "src-1", false);
    assert_eq!(runner.runs(), 1, "must re-run against the selection");
    assert_eq!(stats.killer_hits.load(Ordering::Relaxed), 0);
    assert!(
        matches!(outcome, MutantOutcome::Survived { .. }),
        "{outcome:?}"
    );
}

#[test]
fn source_change_invalidates_killer_hit() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(TEST_A)),
        &cache,
        "src-1",
        None,
    );
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    let second = ScriptRunner::killing(Some(TEST_A));
    eval_cached(&fx, &second, &cache, "src-2", None);
    assert_eq!(second.runs(), 1);
}

#[test]
fn survived_never_uses_killer_scope() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(&fx, &ScriptRunner::surviving(), &cache, "src-1", None);
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    let second = ScriptRunner::surviving();
    eval_cached(&fx, &second, &cache, "src-1", None);
    assert_eq!(
        second.runs(),
        1,
        "a covering-test edit must re-test a survivor"
    );
}

#[test]
fn no_killer_falls_back_to_scope_key() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(&fx, &ScriptRunner::killing(None), &cache, "src-1", None);
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    let second = ScriptRunner::killing(None);
    eval_cached(&fx, &second, &cache, "src-1", None);
    assert_eq!(second.runs(), 1);
}

#[test]
fn killer_hit_resolves_parametrized_and_class_node_ids() {
    let killer = "tests/a/test_a.py::TestA::test_x[1-2]";
    let fx = ScopeFixture::new();
    fx.write_coverage(&[(1, &[killer, TEST_B])]);
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(killer)),
        &cache,
        "src-1",
        None,
    );
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    let second = ScriptRunner::killing(Some(killer));
    let (out, _) = eval_cached(&fx, &second, &cache, "src-1", None);
    assert_eq!(second.runs(), 0);
    assert_eq!(
        out.killer(),
        Some(killer),
        "killer round-trips through the cache"
    );
}

#[test]
fn audit_confirmation_keeps_entry() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(TEST_A)),
        &cache,
        "src-1",
        None,
    );
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    let second = ScriptRunner::killing(Some(TEST_A));
    let (out, stats) = eval_cached(&fx, &second, &cache, "src-1", Some(0.01));
    // Rate 1% of one hit still audits it (minimum one).
    assert_eq!(second.audits.load(Ordering::Relaxed), 1);
    assert_eq!(second.runs(), 0);
    assert_eq!(stats.audited.load(Ordering::Relaxed), 1);
    assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    assert!(matches!(out, MutantOutcome::Killed { .. }));
}

#[test]
fn audit_disagreement_drops_entry() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(TEST_A)),
        &cache,
        "src-1",
        None,
    );
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    // Audit says the kill doesn't reproduce; the full re-run survives.
    let second = ScriptRunner {
        audit_kills: false,
        ..ScriptRunner::surviving()
    };
    let (out, stats) = eval_cached(&fx, &second, &cache, "src-1", Some(1.0));
    assert_eq!(
        second.runs(),
        1,
        "disagreement must re-run the mutant fully"
    );
    assert_eq!(stats.dropped.load(Ordering::Relaxed), 1);
    assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
    // The re-run's verdict replaced the stale kill in the cache.
    let third = ScriptRunner::surviving();
    let (out, _) = eval_cached(&fx, &third, &cache, "src-1", None);
    assert_eq!(third.runs(), 0);
    assert!(matches!(out, MutantOutcome::Survived { .. }));
}

#[test]
fn zero_audit_rate_never_audits() {
    let fx = two_covering();
    let cache = Mutex::new(Cache::default());
    eval_cached(
        &fx,
        &ScriptRunner::killing(Some(TEST_A)),
        &cache,
        "src-1",
        None,
    );
    fx.write("tests/b/test_b.py", "def test_b(): assert 1\n");
    let second = ScriptRunner::killing(Some(TEST_A));
    eval_cached(&fx, &second, &cache, "src-1", Some(0.0));
    assert_eq!(second.audits.load(Ordering::Relaxed), 0);
}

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

// ---- audits, persist, file analysis -----------------------------------

/// Runner whose `audit` verdict is chosen by mutant id (`none`, `err`,
/// `kill`, anything else survives); a full `run` always survives.
struct AuditByIdRunner {
    runs: AtomicUsize,
    records: Vec<crate::kill_order::KillRecord>,
}

impl AuditByIdRunner {
    fn new() -> Self {
        Self {
            runs: AtomicUsize::new(0),
            records: Vec::new(),
        }
    }
}

impl Runner for AuditByIdRunner {
    fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
        self.runs.fetch_add(1, Ordering::Relaxed);
        Ok(MutantOutcome::survived(m.clone()))
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        unreachable!()
    }
    fn audit(&self, m: &Arc<Mutant>, _killer: &str) -> Result<Option<MutantOutcome>> {
        match m.id.as_str() {
            "none" => Ok(None),
            "err" => anyhow::bail!("audit blew up"),
            "kill" => Ok(Some(MutantOutcome::killed(m.clone()))),
            _ => Ok(Some(MutantOutcome::survived(m.clone()))),
        }
    }
    fn take_kill_records(&self) -> Vec<crate::kill_order::KillRecord> {
        self.records.clone()
    }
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

/// Build an `EvalCtx` over empty cache/hash state and hand it to `f`.
fn with_ctx<R>(
    cfg: &Config,
    runner: &dyn Runner,
    deadline: Option<Instant>,
    hits: Vec<KillerHit>,
    f: impl FnOnce(&EvalCtx) -> R,
) -> R {
    let cache = Mutex::new(Cache::default());
    let killer_hits = Mutex::new(hits);
    let stats = CacheStats::default();
    let empty_hashes = HashMap::new();
    let empty_maps = HashMap::new();
    let empty_sources = HashMap::new();
    let tree = TestTree::default();
    let ctx = EvalCtx {
        cfg,
        filters: &[],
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
    };
    f(&ctx)
}

fn is_killed(o: &MutantOutcome) -> bool {
    matches!(o, MutantOutcome::Killed { .. })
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
        cache_audit_rate: 1.0,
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
        cache_audit_rate: 1.0,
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

#[test]
fn erroring_filter_admits_the_mutant() {
    struct Broken;
    impl Filter for Broken {
        fn name(&self) -> &'static str {
            "broken"
        }
        fn admits(&self, _m: &Mutant) -> Result<bool> {
            anyhow::bail!("filter crashed")
        }
    }
    let cfg = base_test_config();
    let filters: Vec<Box<dyn Filter>> = vec![Box::new(Broken)];
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    with_ctx(&cfg, &KillRunner, None, Vec::new(), |ctx| {
        let ctx = EvalCtx {
            filters: &filters,
            ..*ctx
        };
        assert!(precheck(&ctx, &m).is_none(), "an erroring filter admits");
        assert!(is_killed(&evaluate(&ctx, &m)));
    });
}

/// Bookkeeping IO failures (cache, kill-order, kill-sets, history,
/// dominator store) warn but never sink the run: `persist` still returns
/// the report and the history entry.
#[test]
fn persist_survives_every_bookkeeping_write_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("not-a-dir");
    std::fs::write(&blocker, "").unwrap();
    let bad = |name: &str| blocker.join(name);
    let garbage = tmp.path().join("dominators.json");
    std::fs::write(&garbage, "{not json").unwrap();
    let cfg = Config {
        source_root: tmp.path().to_path_buf(),
        cache: true,
        cache_path: bad("cache.json"),
        smart_order: true,
        kill_order_path: bad("kill-order.json"),
        record_kill_sets: Some(bad("kill-sets.jsonl")),
        history: true,
        history_path: bad("history.jsonl"),
        dominators_path: garbage,
        max_time_secs: Some(1),
        ..base_test_config()
    };
    let runner = AuditByIdRunner {
        records: vec![crate::kill_order::KillRecord {
            file: "t.py".into(),
            operator: "arith".into(),
            nodeid: TEST_A.into(),
        }],
        ..AuditByIdRunner::new()
    };
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    let outcomes = vec![
        MutantOutcome::killed(m.clone()),
        MutantOutcome::skipped(m, TIME_BUDGET_FILTER),
    ];
    let (report, entry) = persist(
        &cfg,
        Instant::now(),
        &runner,
        &Mutex::new(Cache::default()),
        &CacheStats::default(),
        Some(Instant::now()),
        outcomes,
    );
    assert_eq!(report.outcomes.len(), 2);
    assert_eq!(report.dominator_score, None, "broken store is ignored");
    assert!(entry.is_some(), "entry flows back despite the append error");
    assert!(!bad("history.jsonl").exists());
}

#[test]
fn analyze_unique_files_degrades_per_file() {
    let tmp = tempfile::tempdir().unwrap();
    let at = |name: &str, body: &[u8]| {
        let p = tmp.path().join(name);
        std::fs::write(&p, body).unwrap();
        let mut m = arith_mutant("x + 0", "+", "-");
        m.file = p;
        Arc::new(m)
    };
    let good = at("good.py", b"x + 0\n");
    let broken = at("broken.py", b"def (:\n");
    let binary = at("binary.py", b"\xff\xfe x + 0\n");
    let mut missing = arith_mutant("x + 0", "+", "-");
    missing.file = tmp.path().join("missing.py");
    let missing = Arc::new(missing);
    let all = [
        good.clone(),
        broken.clone(),
        binary.clone(),
        missing.clone(),
    ];
    let a = analyze_unique_files(&all, true, true);

    assert!(!a.hashes.contains_key(&missing.file), "unreadable: no hash");
    for m in [&good, &broken, &binary] {
        assert!(a.hashes.contains_key(&m.file), "{}", m.file.display());
    }
    assert!(a.scope_maps.contains_key(&good.file));
    assert!(!a.scope_maps.contains_key(&broken.file), "unparseable");
    assert!(a.sources.contains_key(&broken.file));
    assert!(!a.sources.contains_key(&binary.file), "not utf-8");

    // Scope mode keys the cache on the enclosing scope when a map exists,
    // and falls back to the file hash when it doesn't.
    let cfg = Config {
        cache_scope: CacheScope::Scope,
        ..base_test_config()
    };
    let scoped = mutant_identity_hash(&cfg, &good, &a.hashes, &a.scope_maps, None);
    assert_eq!(
        scoped,
        Some(a.scope_maps[&good.file].scope_hash_for(good.range))
    );
    assert_eq!(
        mutant_identity_hash(&cfg, &broken, &a.hashes, &a.scope_maps, None),
        a.hashes.get(&broken.file).cloned()
    );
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
fn red_baseline_mentions_private_home_only_when_on() {
    let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
    let msg = |private_home| {
        let cfg = Config {
            verify_baseline: true,
            private_home,
            ..base_test_config()
        };
        preflight_baseline(&cfg, &mut RedBaselineRunner, &ms)
            .unwrap_err()
            .to_string()
    };
    assert!(msg(true).contains("--no-private-home"));
    assert!(!msg(false).contains("--no-private-home"));
}

// ---- audit / persist error paths ---------------------------------------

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
    assert!(
        matches!(outs[0], MutantOutcome::Survived { .. }),
        "{:?}",
        outs[0]
    );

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
        cache_audit_rate: 1.0,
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

/// Runner that hands back one kill record and one kill-set, so `persist`
/// has something to write.
struct RecordingRunner;

impl Runner for RecordingRunner {
    fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
        unreachable!()
    }
    fn baseline(&self) -> Result<runner::BaselineStatus> {
        unreachable!()
    }
    fn take_kill_records(&self) -> Vec<crate::kill_order::KillRecord> {
        vec![crate::kill_order::KillRecord {
            file: "t.py".into(),
            operator: "arith-op-swap".into(),
            nodeid: TEST_A.into(),
        }]
    }
}

#[test]
fn persist_survives_every_side_write_failing() {
    // A regular file used as a directory: every write beneath it fails.
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    let under = |name: &str| blocker.join(name);
    let dominators = tmp.path().join("dominators.json");
    std::fs::write(&dominators, "not json").unwrap();
    let cfg = Config {
        cache: true,
        cache_path: under("cache.json"),
        smart_order: true,
        kill_order_path: under("kill-order.json"),
        record_kill_sets: Some(under("kill-sets.jsonl")),
        history: true,
        history_path: under("history.jsonl"),
        dominators_path: dominators,
        max_time_secs: Some(1),
        ..base_test_config()
    };
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let outcomes = vec![
        MutantOutcome::killed(m.clone()),
        MutantOutcome::skipped(m.clone(), TIME_BUDGET_FILTER),
    ];
    let (report, entry) = persist(
        &cfg,
        Instant::now(),
        &RecordingRunner,
        &Mutex::new(Cache::default()),
        &CacheStats::default(),
        Some(Instant::now()),
        outcomes,
    );
    assert_eq!(report.outcomes.len(), 2);
    assert_eq!(report.dominator_score, None, "broken store is ignored");
    assert!(entry.is_some(), "history entry still flows back");
    assert!(!under("history.jsonl").exists());
}

#[test]
fn stale_dominator_store_yields_no_score() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("dominators.json");
    let store = serde_json::json!({
        "version": crate::subsume::STORE_VERSION,
        "generated_at": "2026-01-01T00:00:00Z",
        "kill_sets": "ks.jsonl",
        "stats": {
            "records": 0, "killed": 0, "survived": 0, "killed_unattributed": 0,
            "other": 0, "classes": 0, "dominators": 0, "reduction_pct": 0.0,
            "dominator_score": null
        },
        "classes": [],
        "file_hashes": {}
    });
    std::fs::write(&path, store.to_string()).unwrap();
    let cfg = Config {
        dominators_path: path,
        ..base_test_config()
    };
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    // `t.py` was never recorded in the store: stale, so no score.
    assert_eq!(dominator_score(&cfg, &[MutantOutcome::killed(m)]), None);
}

#[test]
fn analyze_unique_files_skips_unreadable_and_non_utf8_files() {
    let tmp = tempfile::tempdir().unwrap();
    let binary = tmp.path().join("bin.py");
    std::fs::write(&binary, [0xff, 0xfe, 0x00, 0x80]).unwrap();
    let mk = |file: PathBuf| {
        let mut m = arith_mutant("x + 0", "+", "-");
        m.file = file;
        Arc::new(m)
    };
    let ms = vec![mk(tmp.path().join("missing.py")), mk(binary.clone())];
    let a = analyze_unique_files(&ms, true, true);
    assert_eq!(a.hashes.len(), 1, "missing file gets no hash");
    assert!(a.hashes.contains_key(&binary), "byte-fallback hash");
    assert!(a.scope_maps.is_empty(), "unparseable: no scope map");
    assert!(a.sources.is_empty(), "non-utf8: no source");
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

#[test]
fn red_baseline_message_mentions_private_home_only_when_on() {
    let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
    let mut cfg = Config {
        verify_baseline: true,
        ..base_test_config()
    };
    let msg = |cfg: &Config| {
        preflight_baseline(cfg, &mut RedBaselineRunner, &ms)
            .unwrap_err()
            .to_string()
    };
    assert!(msg(&cfg).contains("--no-private-home"));
    cfg.private_home = false;
    assert!(!msg(&cfg).contains("--no-private-home"));
}

#[test]
fn runner_build_picks_each_kind_without_spawning() {
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    for kind in [RunnerKind::Pytest, RunnerKind::Rstest, RunnerKind::Unittest] {
        let cfg = Config {
            runner: kind,
            tests: Some(PathBuf::from("tests")),
            ..base_test_config()
        };
        let r = runner::build(&cfg);
        assert!(r.take_kill_records().is_empty(), "{kind:?}");
        assert!(r.take_kill_sets().is_empty(), "{kind:?}");
        if matches!(kind, RunnerKind::Unittest) {
            // unittest can't select a single test: never audits.
            assert!(r.audit(&m, TEST_A).unwrap().is_none());
        }
    }
}
