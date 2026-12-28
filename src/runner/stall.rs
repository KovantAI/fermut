//! Tell a slow run from a hang when a mutant runs out of time.
//!
//! A mutant that hangs sits in one test until the deadline. A run that is
//! only slow (beside other workers, tests starting child Pythons) is still
//! making progress: the test it is in began recently. So at a deadline where
//! the current test has been running for less than half the budget, the run
//! gets more time, once, projected from the progress it made; a run stuck in
//! one test longer is a hang, `timed_out` as before. A hang that began late
//! gets the extension and is caught at the extended deadline: a wrong guess
//! only costs time, never the verdict. A run still slow at the extended
//! deadline is `error` ("too slow to decide"), unscored rather than
//! inflating the score. The run is never restarted, so the time it already
//! had counts toward the extension.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::mutator::Mutant;
use crate::outcome::MutantOutcome;

/// How a timed-out run ran out of time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stall {
    /// Seconds the last test had been running when the run was stopped.
    /// `None` when no test began (collection, import) or no start time was
    /// reported: a hang, as before.
    pub stuck: Option<f64>,
    /// Tests that began.
    pub began: usize,
    /// Tests selected; `None` for a whole-suite sweep.
    pub selected: Option<usize>,
}

impl Stall {
    /// From a test's start time (Unix seconds, from the reporter) and when
    /// the run was stopped.
    pub(crate) fn new(
        since: Option<f64>,
        stopped: SystemTime,
        began: usize,
        selected: usize,
    ) -> Self {
        let stopped = stopped
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        Self {
            stuck: since.map(|t| (stopped - t).max(0.0)),
            began,
            selected: (selected > 0).then_some(selected),
        }
    }

    /// Still making progress when stopped at `budget`: the last test had run
    /// for less than half of it. (No absolute floor: with a budget under
    /// twice the floor no timeout could be a hang, and every hang would pay
    /// the extra time: markupsafe 15 → 28 s, more-itertools +27% with a 10 s
    /// floor, measured when slow runs were re-run.)
    pub(crate) fn slow(&self, budget: Duration) -> bool {
        self.began > 0 && self.stuck.is_some_and(|s| s < budget.as_secs_f64() / 2.0)
    }

    /// The total budget to extend a slow run to: 1.5 × the time the observed
    /// rate projects for the whole selection, at least twice `budget`, at
    /// most `ceiling`. `None` for a hang, or when `ceiling` leaves no room
    /// (an explicit `--timeout` is a hard cap: `timed_out` as before).
    pub(crate) fn extended_budget(&self, budget: Duration, ceiling: Duration) -> Option<Duration> {
        if !self.slow(budget) {
            return None;
        }
        let b = budget.as_secs_f64();
        let projected = self
            .selected
            .map_or(0.0, |n| 1.5 * b * n as f64 / self.began as f64);
        let b2 = projected.max(2.0 * b).min(ceiling.as_secs_f64());
        (b2 > b).then(|| Duration::from_secs_f64(b2))
    }

    /// The verdict of a run extended to `budget` that timed out with this
    /// stall: still slow → `error`, a hang → `outcome` (`timed_out`).
    pub(crate) fn settle(
        &self,
        mutant: &Arc<Mutant>,
        outcome: MutantOutcome,
        budget: Duration,
    ) -> MutantOutcome {
        if !self.slow(budget) {
            return outcome;
        }
        let tests = match self.selected {
            Some(n) => format!("{} of {n} tests", self.began),
            None => format!("{} tests", self.began),
        };
        let error = MutantOutcome::error(
            mutant.clone(),
            format!(
                "too slow to decide: {tests} began in {:.0} s under load; \
                 raise --timeout or lower --jobs",
                budget.as_secs_f64()
            ),
        );
        match outcome {
            MutantOutcome::TimedOut {
                timing: Some(t), ..
            } => error.with_timing(t),
            _ => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: Duration = Duration::from_secs(30);
    const CEIL: Duration = Duration::from_secs(300);

    fn stall(stuck: Option<f64>, began: usize, selected: Option<usize>) -> Stall {
        Stall {
            stuck,
            began,
            selected,
        }
    }

    #[test]
    fn a_test_stuck_half_the_budget_is_a_hang() {
        assert!(!stall(Some(15.0), 3, Some(10)).slow(B), "hang early");
        assert!(stall(Some(14.0), 3, Some(10)).slow(B), "late: extend");
        // A short budget still tells a hang.
        assert!(!stall(Some(3.0), 3, Some(10)).slow(Duration::from_secs(6)));
        assert!(stall(Some(2.0), 3, Some(10)).slow(Duration::from_secs(6)));
    }

    #[test]
    fn no_test_begun_or_no_start_time_is_a_hang() {
        assert!(!stall(None, 3, Some(10)).slow(B));
        assert!(!stall(Some(1.0), 0, Some(10)).slow(B));
        assert_eq!(stall(None, 3, Some(10)).extended_budget(B, CEIL), None);
    }

    #[test]
    fn extended_budget_projects_progress_within_bounds() {
        // 3 of 10 in 30 s → 100 s projected → 150 s.
        let b2 = stall(Some(1.0), 3, Some(10)).extended_budget(B, CEIL);
        assert_eq!(b2, Some(Duration::from_secs(150)));
        // Nearly done: at least twice the budget.
        let b2 = stall(Some(1.0), 9, Some(10)).extended_budget(B, CEIL);
        assert_eq!(b2, Some(Duration::from_secs(60)));
        // A sweep (count unknown): twice the budget.
        let b2 = stall(Some(1.0), 9, None).extended_budget(B, CEIL);
        assert_eq!(b2, Some(Duration::from_secs(60)));
        // Capped at the ceiling.
        let b2 = stall(Some(1.0), 1, Some(100)).extended_budget(B, CEIL);
        assert_eq!(b2, Some(CEIL));
        // An explicit cap the budget already reached: no extension.
        assert_eq!(stall(Some(1.0), 3, Some(10)).extended_budget(B, B), None);
    }

    #[test]
    fn still_slow_when_extended_is_an_error_and_a_hang_stays_timed_out() {
        let m = Arc::new(Mutant {
            id: "m".into(),
            file: "a.py".into(),
            operator: crate::mutator::Operator::ArithOpSwap,
            range: ruff_text_size::TextRange::default(),
            original: "+".into(),
            replacement: "-".into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: String::new(),
            site: None,
        });
        let timed_out = MutantOutcome::timed_out(m.clone());
        let b2 = Duration::from_secs(150);
        let o = stall(Some(2.0), 8, Some(10)).settle(&m, timed_out.clone(), b2);
        assert!(
            matches!(&o, MutantOutcome::Error { message, .. }
                if message.contains("too slow to decide: 8 of 10 tests began in 150 s")),
            "{o:?}"
        );
        let o = stall(Some(100.0), 8, Some(10)).settle(&m, timed_out, b2);
        assert!(matches!(o, MutantOutcome::TimedOut { .. }), "{o:?}");
    }

    #[test]
    fn stuck_is_measured_from_the_test_start_to_the_stop() {
        let stopped = UNIX_EPOCH + Duration::from_secs(1000);
        let s = Stall::new(Some(990.5), stopped, 4, 0);
        assert_eq!(s.stuck, Some(9.5));
        assert_eq!(s.selected, None);
        assert_eq!(Stall::new(None, stopped, 4, 7).stuck, None);
    }
}
