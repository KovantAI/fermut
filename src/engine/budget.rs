//! Baseline verification and the time/memory budgets sized from it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use crate::config::{Config, MemoryCap};
use crate::mutator::Mutant;
use crate::runner::{self, Runner};

/// Pre-flight: confirm the unmutated suite is green before spending time
/// mutating. A red suite makes every covered mutant exit non-zero, which the
/// runner counts as "killed" — yielding a confidently-wrong score near 100%.
/// No-op when there's nothing to mutate or the user opted out.
/// Returns how long the green suite's test process ran (`None` when the
/// baseline didn't run). Under `--no-verify-baseline` it runs the capped
/// [`probe_baseline`] instead, which never fails the run.
pub(super) fn preflight_baseline(
    cfg: &Config,
    runner: &mut dyn Runner,
    mutants: &[Arc<Mutant>],
) -> Result<Option<Duration>> {
    if mutants.is_empty() {
        return Ok(None);
    }
    if !cfg.exec.verify_baseline {
        return probe_baseline(cfg, runner);
    }
    info!("verifying baseline: running the unmutated test suite");
    match runner.baseline()? {
        runner::BaselineStatus::Passed { wall } => {
            info!("baseline suite is green");
            Ok(Some(wall))
        }
        runner::BaselineStatus::Failed { output } | runner::BaselineStatus::TimedOut { output } => {
            Err(anyhow::anyhow!(
                "baseline test suite is not green — aborting before mutation.\n\n\
             A failing or erroring suite makes every covered mutant exit \
             non-zero, which fermut counts as \"killed\", producing a \
             falsely high mutation score. Fix the suite (run your tests \
             until they pass) or, if you accept the risk, re-run with \
             --no-verify-baseline.\n\n\
             If the same tests pass when you run them yourself, fermut's \
             copy of the project broke them: please report it at {}. The \
             copy leaves out gitignored directories and gitignored files \
             outside Python packages, unless git tracks them, so a test \
             that reads one of those fails only here.{}\n\n\
             Common causes: {}\n\n\
             --- test output (tail) ---\n{output}",
                crate::ISSUES_URL,
                if cfg.exec.private_home {
                    "\n\nfermut runs tests with a private, empty HOME, so a suite \
                 that reads ~/.gitconfig, credentials or caches under your \
                 home fails here; --no-private-home (private_home = false) \
                 keeps your real home."
                } else {
                    ""
                },
                crate::TROUBLESHOOTING_URL,
            ))
        }
    }
}

/// The unmutated suite, run only to size the `--timeout-factor` budget when
/// verification is off (`--no-verify-baseline`, as in the GitHub Action). The
/// budget is capped at `--timeout`, so it only tightens for a suite under
/// [`probe_cap`]; the run is stopped there and the mutants keep the flat
/// `--timeout`, as they did before the probe existed. A red suite only warns:
/// verification was turned off. Skipped when `--baseline-secs` already gives
/// the time or no factor is set.
pub(super) fn probe_baseline(cfg: &Config, runner: &mut dyn Runner) -> Result<Option<Duration>> {
    let Some(cap) = cfg
        .exec
        .timeout_factor
        .filter(|_| cfg.exec.baseline_secs.is_none())
        .and_then(|f| probe_cap(cfg.exec.timeout_secs, f))
    else {
        return Ok(None);
    };
    info!(
        cap_secs = format!("{:.1}", cap.as_secs_f64()),
        "sizing per-mutant timeouts: running the unmutated suite (capped, --no-verify-baseline)"
    );
    let set = |runner: &mut dyn Runner, t| {
        if let Some(l) = runner.limits_mut() {
            l.baseline_timeout = t;
        }
    };
    set(runner, cap);
    let status = runner.baseline()?;
    set(runner, Duration::from_secs(cfg.exec.baseline_timeout_secs));
    Ok(match status {
        runner::BaselineStatus::Passed { wall } => Some(wall),
        runner::BaselineStatus::TimedOut { .. } => {
            info!(
                timeout_secs = cfg.exec.timeout_secs,
                "the suite runs longer than {:.1}s, so --timeout-factor can't tighten \
                 the per-mutant timeout: keeping --timeout",
                cap.as_secs_f64()
            );
            None
        }
        runner::BaselineStatus::Failed { output } => {
            warn!(
                "the unmutated suite is not green (--no-verify-baseline): keeping the flat \
                 --timeout. A red suite scores mutants killed that nothing detects.\n\
                 --- test output (tail) ---\n{output}"
            );
            None
        }
    })
}

/// Longest suite the `--timeout-factor` budget can still tighten:
/// `factor × wall + floor < timeout` ⇔ `wall < (timeout − floor) / factor`.
/// `None` below a second: not worth a run.
pub(super) fn probe_cap(timeout_secs: u64, factor: f64) -> Option<Duration> {
    let secs = (timeout_secs as f64 - BUDGET_FLOOR_SECS) / factor;
    (secs >= 1.0).then(|| Duration::from_secs_f64(secs))
}

/// Fixed part of the `--timeout-factor` budget: interpreter start, imports and
/// collection that a tiny suite's wall time barely reflects, plus slack for
/// running beside other workers. ponytail: a constant (PIT and Stryker use
/// 4–5 s too); make it configurable if a project needs more.
pub(super) const BUDGET_FLOOR_SECS: f64 = 5.0;

/// Per-mutant timeout under `--timeout-factor`: `factor × baseline + floor`,
/// rounded up to whole seconds and never above `ceiling`
/// ([`Config::timeout_ceiling_secs`]: an explicit `--timeout`, else
/// `--baseline-timeout`; the default `--timeout` doesn't cut a budget the
/// baseline says a full re-run needs).
/// The baseline ran the whole suite alone; a mutant may rerun all of it beside
/// other workers, hence the factor floor of 2 in `build_config`.
pub(super) fn budget_timeout_secs(ceiling: u64, factor: f64, baseline: Duration) -> u64 {
    let budget = (factor * baseline.as_secs_f64() + BUDGET_FLOOR_SECS).ceil() as u64;
    budget.min(ceiling)
}

/// The `--timeout-factor` budget for the runner. `None` without a factor or a
/// baseline wall time to scale.
pub(super) fn budgeted_timeout_secs(cfg: &Config, baseline_wall: Option<Duration>) -> Option<u64> {
    let (Some(factor), Some(wall)) = (cfg.exec.timeout_factor, baseline_wall) else {
        return None;
    };
    let secs = budget_timeout_secs(cfg.timeout_ceiling_secs(), factor, wall);
    info!(
        baseline_secs = format!("{:.1}", wall.as_secs_f64()),
        timeout_secs = secs,
        "per-mutant timeout sized from the baseline (--timeout-factor)"
    );
    Some(secs)
}

/// The per-mutant memory cap, if any. Auto needs `peak`, the baseline's peak
/// RSS — only measured on Linux, after a baseline fermut ran itself.
pub(super) fn memory_cap_bytes(cap: MemoryCap, peak: Option<u64>) -> Option<u64> {
    match cap {
        MemoryCap::Off => None,
        MemoryCap::Bytes(b) => Some(b),
        MemoryCap::Auto => peak.map(runner::memory::auto_cap),
    }
}

/// Testing-phase wall-clock ceiling from `--max-time`. `None` when unset.
/// Called after baseline verification and the source-hash pass so the budget
/// covers the per-mutant testing phase only, matching the flag's scope.
pub(super) fn compute_test_deadline(cfg: &Config) -> Option<Instant> {
    cfg.exec
        .max_time_secs
        .map(|secs| Instant::now() + Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExecConfig;
    use crate::config::MemoryCap;
    use crate::engine::tests::{arith_mutant, base_test_config};
    use crate::engine::*;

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
        cfg.exec.timeout_secs = 60;
        let wall = Some(Duration::from_secs(9));
        assert_eq!(budgeted_timeout_secs(&cfg, wall), None, "no factor");
        cfg.exec.timeout_factor = Some(3.0);
        assert_eq!(budgeted_timeout_secs(&cfg, None), None, "no baseline");
        assert_eq!(budgeted_timeout_secs(&cfg, wall), Some(32));
    }

    #[test]
    fn only_an_explicit_timeout_caps_the_budget() {
        let mut cfg = base_test_config();
        cfg.exec.timeout_factor = Some(3.0);
        cfg.exec.baseline_timeout_secs = 100;
        let wall = Some(Duration::from_secs(20));
        // Default `--timeout 30`: 3 × 20 + 5 = 65 s stands, under the
        // baseline timeout.
        assert_eq!(budgeted_timeout_secs(&cfg, wall), Some(65));
        assert_eq!(
            budgeted_timeout_secs(&cfg, Some(Duration::from_secs(60))),
            Some(100)
        );
        cfg.exec.timeout_explicit = true;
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
        cfg.exec.verify_baseline = true;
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
        cfg.exec.verify_baseline = false;
        assert_eq!(
            preflight_baseline(&cfg, &mut RedBaselineRunner, &ms).unwrap(),
            None
        );
    }

    /// Runner that answers its baseline with `status` and records the
    /// baseline timeout it ran under.
    struct ProbeRunner {
        status: fn() -> runner::BaselineStatus,
        limits: runner::RunLimits,
        ran_under: std::sync::Mutex<Option<Duration>>,
    }

    impl Runner for ProbeRunner {
        fn run(&self, _m: &Arc<Mutant>) -> Result<MutantOutcome> {
            unreachable!()
        }
        fn baseline(&self) -> Result<runner::BaselineStatus> {
            *self.ran_under.lock().unwrap() = Some(self.limits.baseline_timeout);
            Ok((self.status)())
        }
        fn limits_mut(&mut self) -> Option<&mut runner::RunLimits> {
            Some(&mut self.limits)
        }
    }

    #[test]
    fn no_verify_baseline_probes_capped_and_never_fails() {
        let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
        let mut cfg = base_test_config();
        cfg.exec.verify_baseline = false;
        cfg.exec.timeout_secs = 30;
        cfg.exec.timeout_factor = Some(3.0);
        cfg.exec.baseline_timeout_secs = 300;
        let probe = |cfg: &Config, status: fn() -> runner::BaselineStatus| {
            let mut r = ProbeRunner {
                status,
                limits: runner::RunLimits::default(),
                ran_under: std::sync::Mutex::new(None),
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
        let capped = r.ran_under.lock().unwrap().expect("probe ran the baseline");
        assert!(
            (capped.as_secs_f64() - 25.0 / 3.0).abs() < 1e-9,
            "{capped:?}"
        );
        assert_eq!(r.limits.baseline_timeout, Duration::from_secs(300));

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
            (|c: &mut Config| c.exec.timeout_factor = None) as fn(&mut Config),
            |c| c.exec.baseline_secs = Some(4.0),
            |c| c.exec.timeout_secs = 7, // (7 − 5) / 3 < 1 s
        ] {
            let mut c = cfg.clone();
            tweak(&mut c);
            let (got, r) = probe(&c, green);
            assert_eq!((got, *r.ran_under.lock().unwrap()), (None, None));
        }
    }

    #[test]
    fn red_baseline_mentions_private_home_only_when_on() {
        let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
        let msg = |private_home| {
            let cfg = Config {
                exec: ExecConfig {
                    verify_baseline: true,
                    private_home,
                    ..base_test_config().exec
                },
                ..base_test_config()
            };
            preflight_baseline(&cfg, &mut RedBaselineRunner, &ms)
                .unwrap_err()
                .to_string()
        };
        assert!(msg(true).contains("--no-private-home"));
        assert!(!msg(false).contains("--no-private-home"));
    }

    #[test]
    fn red_baseline_message_mentions_private_home_only_when_on() {
        let ms = vec![Arc::new(arith_mutant("return x + 0", "+", "-"))];
        let mut cfg = Config {
            exec: ExecConfig {
                verify_baseline: true,
                ..base_test_config().exec
            },
            ..base_test_config()
        };
        let msg = |cfg: &Config| {
            preflight_baseline(cfg, &mut RedBaselineRunner, &ms)
                .unwrap_err()
                .to_string()
        };
        assert!(msg(&cfg).contains("--no-private-home"));
        cfg.exec.private_home = false;
        assert!(!msg(&cfg).contains("--no-private-home"));
    }
}
