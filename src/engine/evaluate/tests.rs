use super::*;
use crate::engine::tests::{
    arith_mutant, base_test_config, is_killed, with_ctx, KillRunner, PanicRunner, SurviveRunner,
};
use crate::mutator::Operator;
use anyhow::Result;
use ruff_text_size::{TextRange, TextSize};
use std::time::Duration;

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

fn eval_with_deadline(runner: &dyn Runner, deadline: Option<Instant>) -> MutantOutcome {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let cache = Mutex::new(Cache::default());
    let ctx = EvalCtx {
        cancel: None,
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
        flaky: &crate::flaky::Flaky::default(),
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
fn cancelled_run_skips_without_running() {
    // `--watch` cancels a stale run: no runner call, even with no deadline.
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    let cancel = std::sync::atomic::AtomicBool::new(true);
    with_ctx(&cfg, &PanicRunner, None, Vec::new(), |ctx| {
        let ctx = EvalCtx {
            cancel: Some(&cancel),
            ..*ctx
        };
        assert!(matches!(evaluate(&ctx, &m), MutantOutcome::Skipped { .. }));
    });
}

#[test]
fn future_deadline_still_runs() {
    // Plenty of budget left: the runner must execute normally.
    let future = Instant::now() + Duration::from_secs(3600);
    let out = eval_with_deadline(&KillRunner, Some(future));
    assert!(matches!(out, MutantOutcome::Killed { .. }));
}

#[test]
fn no_deadline_runs() {
    // `None` deadline (no --max-time) never short-circuits.
    let out = eval_with_deadline(&KillRunner, None);
    assert!(matches!(out, MutantOutcome::Killed { .. }));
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
    // A live subscriber so the `warn!` on the error arm is actually built.
    let logs = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = logs.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Capture(sink.clone()))
        .finish();
    tracing::subscriber::with_default(sub, || {
        with_ctx(&cfg, &KillRunner, None, Vec::new(), |ctx| {
            let ctx = EvalCtx {
                filters: &filters,
                ..*ctx
            };
            assert!(precheck(&ctx, &m).is_none(), "an erroring filter admits");
            assert!(is_killed(&evaluate(&ctx, &m)));
        });
    });
    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("filter errored; admitting mutant") && logs.contains("filter crashed"),
        "{logs}"
    );
}

/// `MakeWriter` target that appends into a shared buffer.
struct Capture(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn runner_error_becomes_an_error_outcome() {
    struct Failing;
    impl Runner for Failing {
        fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
            anyhow::bail!("runner exploded")
        }
        fn baseline(&self) -> Result<crate::runner::BaselineStatus> {
            unreachable!()
        }
    }
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    with_ctx(&cfg, &Failing, None, Vec::new(), |ctx| {
        match evaluate(ctx, &m) {
            MutantOutcome::Error { message, .. } => assert!(message.contains("runner exploded")),
            other => panic!("expected Error, got {other:?}"),
        }
    });
}

/// A flaky kill didn't happen again and the full re-run then failed to start:
/// the mutant is an error that carries the whole cause chain, not a kill.
#[test]
fn a_failed_re_run_of_a_flaky_kill_is_an_error_with_its_cause() {
    struct FailingReRun;
    impl Runner for FailingReRun {
        fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
            Err(anyhow::anyhow!("Argument list too long").context("spawning test runner"))
        }
        fn baseline(&self) -> Result<crate::runner::BaselineStatus> {
            unreachable!()
        }
        fn audit(&self, m: &Arc<Mutant>, _killer: &str) -> Result<Option<MutantOutcome>> {
            Ok(Some(MutantOutcome::survived(m.clone())))
        }
    }
    let killer = "tests/test_a.py::test_a";
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    let out = with_ctx(
        &base_test_config(),
        &FailingReRun,
        None,
        Vec::new(),
        |ctx| {
            ctx.flaky.add([killer.to_string()]);
            let kill = MutantOutcome::killed_by(m.clone(), Some(killer.into()));
            audit::reproduce_flaky_kill(ctx, &m, kill)
        },
    );
    let MutantOutcome::Error { message, .. } = out else {
        panic!("expected Error, got {out:?}");
    };
    assert_eq!(message, "spawning test runner: Argument list too long");
}

#[test]
fn warm_hit_on_unchecked_survivor_rewrites_entry_as_checked() {
    // A detector-off run caches an unchecked survivor; the next detector-on
    // run serves it from cache (no runner) and rewrites the entry checked,
    // so later warm runs never reclassify it.
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("x + 0", "+", "-"));
    let cache = Mutex::new(Cache::default());
    let mut hashes = HashMap::new();
    hashes.insert(m.file.clone(), "h".to_string());
    let pipeline = EquivPipeline::default_pipeline();
    let stats = CacheStats::default();
    let ctx = EvalCtx {
        cancel: None,
        cfg: &cfg,
        filters: &[],
        runner: &SurviveRunner,
        cache: &cache,
        file_hashes: &hashes,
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
    assert!(matches!(evaluate(&ctx, &m), MutantOutcome::Survived { .. }));

    let key = m.relative_key(ctx.root);
    let hash = mutant_identity_hash(&cfg, &m, &hashes, ctx.scope_maps, None).unwrap();
    let scope = compute_mutant_scope("", &cfg, ctx.test_tree, &m);
    let checked = || {
        cache
            .lock()
            .unwrap()
            .lookup_entry(&key, &hash, &scope)
            .unwrap()
            .1
    };
    assert!(!checked(), "detector-off run stores the entry unchecked");

    let warm = EvalCtx {
        runner: &PanicRunner,
        equiv: Some(&pipeline),
        ..ctx
    };
    assert!(matches!(
        evaluate(&warm, &m),
        MutantOutcome::Survived { .. }
    ));
    assert_eq!(stats.full_hits.load(Ordering::Relaxed), 1);
    assert!(checked(), "warm detector-on hit rewrites the entry checked");
}
