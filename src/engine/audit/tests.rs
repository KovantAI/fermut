use super::*;
use crate::config::SidecarConfig;
use crate::engine::*;

use crate::engine::tests::{
    arith_mutant, base_test_config, is_killed, with_ctx, AuditByIdRunner, KillRunner, PanicRunner,
    ScriptRunner, TEST_A,
};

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
        sidecars: SidecarConfig {
            cache_audit_rate: 1.0,
            ..base_test_config().sidecars
        },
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
        sidecars: SidecarConfig {
            cache_audit_rate: 1.0,
            ..base_test_config().sidecars
        },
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
        cancel: None,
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
        flaky: &crate::flaky::Flaky::default(),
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
    assert!(matches!(outs[0], MutantOutcome::Survived { .. }));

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
        sidecars: SidecarConfig {
            cache_audit_rate: 1.0,
            ..base_test_config().sidecars
        },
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

/// A runner that kills by `TEST_A` on `run` unless `survive`, and whose
/// audit kills only when `audit_kills`.
fn script(survive: bool, audit_kills: bool) -> ScriptRunner {
    ScriptRunner {
        survive,
        audit_kills,
        ..ScriptRunner::killing(Some(TEST_A))
    }
}

#[test]
fn a_kill_by_a_flaky_test_that_does_not_happen_again_is_re_run() {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let r = script(true, false);
    let (out, rechecked, unreproduced) = with_ctx(&cfg, &r, None, vec![], |ctx| {
        ctx.flaky.add([TEST_A.to_string()]);
        let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
        (
            reproduce_flaky_kill(ctx, &m, kill),
            ctx.stats.flaky_rechecked.load(Ordering::Relaxed),
            ctx.stats.flaky_unreproduced.load(Ordering::Relaxed),
        )
    });
    assert!(matches!(out, MutantOutcome::Survived { .. }), "{out:?}");
    assert_eq!((r.audits.load(Ordering::Relaxed), r.runs()), (1, 1));
    assert_eq!((rechecked, unreproduced), (1, 1));
}

#[test]
fn a_kill_by_a_flaky_test_that_happens_again_stands() {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let r = script(true, true);
    let (out, unreproduced) = with_ctx(&cfg, &r, None, vec![], |ctx| {
        ctx.flaky.add([TEST_A.to_string()]);
        let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
        (
            reproduce_flaky_kill(ctx, &m, kill),
            ctx.stats.flaky_unreproduced.load(Ordering::Relaxed),
        )
    });
    assert!(is_killed(&out));
    assert_eq!((r.audits.load(Ordering::Relaxed), r.runs()), (1, 0));
    assert_eq!(unreproduced, 0);
}

#[test]
fn a_kill_by_a_test_not_known_to_flake_is_not_re_checked() {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let r = script(true, false);
    let out = with_ctx(&cfg, &r, None, vec![], |ctx| {
        let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
        reproduce_flaky_kill(ctx, &m, kill)
    });
    assert!(is_killed(&out));
    assert_eq!((r.audits.load(Ordering::Relaxed), r.runs()), (0, 0));
}

#[test]
fn a_cached_kill_that_does_not_reproduce_marks_its_killer_flaky() {
    let cfg = Config {
        sidecars: SidecarConfig {
            cache_audit_rate: 1.0,
            ..base_test_config().sidecars
        },
        ..base_test_config()
    };
    let (ms, hits, mut outs) = one_hit();
    let r = script(true, false);
    let flaky = with_bare_ctx(&cfg, &r, &[], None, hits, |ctx| {
        audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
        ctx.flaky.contains(TEST_A)
    });
    assert!(flaky);
}

#[test]
fn a_fully_cached_run_audits_no_full_hits() {
    // Rate 5 × the full-hit share (0.2): every full hit, unless cached.
    let cfg = Config {
        sidecars: SidecarConfig {
            cache_audit_rate: 5.0,
            ..base_test_config().sidecars
        },
        ..base_test_config()
    };
    let picks = |fully_cached: bool| {
        let stats = CacheStats {
            fully_cached,
            ..CacheStats::default()
        };
        let ctx = EvalCtx {
            cancel: None,
            cfg: &cfg,
            filters: &[],
            runner: &PanicRunner,
            cache: &Mutex::new(Cache::default()),
            file_hashes: &HashMap::new(),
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
        picks_full_hit(&ctx, "k")
    };
    assert!(picks(false));
    assert!(!picks(true));
}

fn hit(id: &str) -> KillerHit {
    let mut m = arith_mutant("return x + 0", "+", "-");
    m.id = id.into();
    KillerHit {
        mutant: Arc::new(m),
        killer: TEST_A.into(),
    }
}

#[test]
fn an_unreproduced_audit_warns_with_the_mutant_and_its_killer() {
    let cfg = base_test_config();
    let runner = AuditByIdRunner::new();
    let h = hit("m-survive");
    let log = crate::util::logged(|| {
        with_ctx(&cfg, &runner, None, vec![], |ctx| {
            assert!(audit_one(ctx, &h).is_some());
            assert!(audit_inferred_one(ctx, &h).is_some());
        });
    });
    assert!(log.contains("cached kill did not reproduce"), "{log}");
    assert!(log.contains("inferred kill did not reproduce"), "{log}");
    assert!(log.contains("m-survive") && log.contains(TEST_A), "{log}");
}

#[test]
fn audits_past_the_deadline_say_why_they_skipped() {
    let cfg = Config {
        inferred_audit_rate: 1.0,
        sidecars: SidecarConfig {
            cache_audit_rate: 1.0,
            ..base_test_config().sidecars
        },
        ..base_test_config()
    };
    let past = Instant::now() - Duration::from_secs(1);
    let log = crate::util::logged(|| {
        let (ms, hits, mut outs) = one_hit();
        let (_, inferred, _) = one_hit();
        with_bare_ctx(&cfg, &PanicRunner, &[], Some(past), hits, |ctx| {
            audit_inferred(&cfg, ctx, &ms, &mut outs, inferred).unwrap();
            audit_killer_hits(&cfg, ctx, &ms, &mut outs).unwrap();
        });
    });
    assert!(log.contains("inferred-kill audit skipped"), "{log}");
    assert!(log.contains("cache audit skipped"), "{log}");
}

#[test]
fn audit_inferred_with_nothing_picked_or_an_unknown_mutant_changes_nothing() {
    let runner = AuditByIdRunner::new();
    let none = Config {
        inferred_audit_rate: 0.0,
        ..base_test_config()
    };
    let n = with_ctx(&none, &runner, None, vec![], |ctx| {
        audit_inferred(&none, ctx, &[], &mut [], vec![hit("x")]).unwrap()
    });
    assert_eq!(n, 0);
    assert_eq!(runner.runs.load(Ordering::Relaxed), 0);

    // A failed audit whose mutant isn't in the run's list: counted, but
    // there's no outcome to replace.
    let all = Config {
        inferred_audit_rate: 1.0,
        ..base_test_config()
    };
    let n = with_ctx(&all, &runner, None, vec![], |ctx| {
        audit_inferred(&all, ctx, &[], &mut [], vec![hit("x")]).unwrap()
    });
    assert_eq!(n, 1);
}

#[test]
fn a_flaky_kill_the_runner_cannot_re_check_stands() {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let err = ErrAuditRunner {
        runs: AtomicUsize::new(0),
    };
    for runner in [&KillRunner as &dyn Runner, &err] {
        let rechecked = with_ctx(&cfg, runner, None, vec![], |ctx| {
            ctx.flaky.add([TEST_A.to_string()]);
            let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
            assert!(is_killed(&reproduce_flaky_kill(ctx, &m, kill)));
            ctx.stats.flaky_rechecked.load(Ordering::Relaxed)
        });
        assert_eq!(rechecked, 0);
    }
    assert_eq!(err.runs.load(Ordering::Relaxed), 0);
}

#[test]
fn an_unreproduced_flaky_kill_warns() {
    let cfg = base_test_config();
    let m = Arc::new(arith_mutant("return x + 0", "+", "-"));
    let r = script(true, false);
    let log = crate::util::logged(|| {
        with_ctx(&cfg, &r, None, vec![], |ctx| {
            ctx.flaky.add([TEST_A.to_string()]);
            let kill = MutantOutcome::killed_by(m.clone(), Some(TEST_A.into()));
            reproduce_flaky_kill(ctx, &m, kill);
        });
    });
    assert!(log.contains("known to flake didn't happen again"), "{log}");
}

/// Killed verdicts dated 30, 10, 20 (all from earlier runs) in the cache.
fn dated_fixture(ctx: &EvalCtx) -> (Vec<Arc<Mutant>>, Vec<MutantOutcome>) {
    let mutants: Vec<Arc<Mutant>> = ["a", "b", "c"]
        .iter()
        .map(|id| {
            let mut m = arith_mutant("x + 0", "+", "-");
            m.id = (*id).into();
            m.key = (*id).into();
            Arc::new(m)
        })
        .collect();
    let mut cache = lock_recover(ctx.cache);
    let outcomes = mutants
        .iter()
        .zip([30, 10, 20])
        .map(|(m, at)| {
            let key = m.relative_key(ctx.root);
            let o = MutantOutcome::killed(m.clone());
            cache.insert(key.clone(), "h".into(), "s".into(), o.clone());
            cache.set_date(&key, at);
            o
        })
        .collect();
    drop(cache);
    (mutants, outcomes)
}

/// Kills or survives every mutant, logging the order.
struct OrderRunner {
    kills: bool,
    order: Mutex<Vec<String>>,
}

impl Runner for OrderRunner {
    fn run(&self, m: &Arc<Mutant>) -> Result<MutantOutcome> {
        lock_recover(&self.order).push(m.id.clone());
        Ok(if self.kills {
            MutantOutcome::killed(m.clone())
        } else {
            MutantOutcome::survived(m.clone())
        })
    }
    fn baseline(&self) -> Result<crate::runner::BaselineStatus> {
        Ok(crate::runner::BaselineStatus::Passed {
            wall: Duration::ZERO,
        })
    }
}

fn gradual_cfg() -> Config {
    Config {
        gradual: true,
        jobs: Some(1),
        ..base_test_config()
    }
}

fn recheck(cfg: &Config, kills: bool, budget: Option<i64>) -> (Vec<String>, Vec<bool>, Vec<u64>) {
    let runner = OrderRunner {
        kills,
        order: Mutex::default(),
    };
    let deadline = budget.map(|s| {
        let now = Instant::now();
        if s < 0 {
            now.checked_sub(Duration::from_secs(1)).unwrap()
        } else {
            now + Duration::from_secs(s.unsigned_abs())
        }
    });
    let hashes = HashMap::from([(arith_mutant("x + 0", "+", "-").file, "h".to_string())]);
    let (killed, dates) = with_ctx(cfg, &runner, deadline, Vec::new(), |ctx| {
        let ctx = &EvalCtx {
            file_hashes: &hashes,
            ..*ctx
        };
        let (mutants, mut outcomes) = dated_fixture(ctx);
        // "a" (30) counts as this run's own.
        recheck_oldest(cfg, ctx, 25, &mutants, &mut outcomes).unwrap();
        let cache = lock_recover(ctx.cache);
        let dates = mutants
            .iter()
            .map(|m| cache.get(&m.relative_key(ctx.root)).unwrap().at)
            .collect();
        (outcomes.iter().map(is_killed).collect(), dates)
    });
    (runner.order.into_inner().unwrap(), killed, dates)
}

#[test]
fn recheck_oldest_goes_oldest_first_and_redates_what_it_confirms() {
    let (order, killed, dates) = recheck(&gradual_cfg(), true, Some(600));
    assert_eq!(order, ["b", "c"], "oldest first, this run's own left out");
    assert_eq!(killed, [true; 3]);
    assert_eq!(dates[0], 30);
    assert!(
        dates[1] > 1_700_000_000 && dates[2] > 1_700_000_000,
        "{dates:?}"
    );
}

#[test]
fn recheck_oldest_reports_and_stores_a_changed_verdict() {
    let (_, killed, dates) = recheck(&gradual_cfg(), false, Some(600));
    assert_eq!(killed, [true, false, false]);
    assert!(dates[1] > 1_700_000_000, "{dates:?}");
}

#[test]
fn recheck_oldest_needs_gradual_and_budget_left() {
    let off = Config {
        gradual: false,
        ..gradual_cfg()
    };
    for (cfg, budget) in [
        (&off, Some(600)),
        (&gradual_cfg(), None),
        (&gradual_cfg(), Some(-1)),
    ] {
        let (order, killed, dates) = recheck(cfg, false, budget);
        assert!(order.is_empty(), "{order:?}");
        assert_eq!(killed, [true; 3]);
        assert_eq!(dates, [30, 10, 20]);
    }
}
