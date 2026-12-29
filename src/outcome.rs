//! One mutant's verdict (`MutantOutcome`) and the counts and scores
//! derived from a run's verdicts (`Counts`, `OperatorStat`, `ProjectSummary`).
//! Below `runner`, `filter` and `history`, which all speak in verdicts;
//! `report` collects them into a `Report`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::mutator::Mutant;

/// One mutant's verdict. `status` tells the variants apart; the other fields
/// depend on it.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MutantOutcome {
    /// A test failed with the mutant in place. Counts as detected.
    Killed {
        /// The mutation.
        mutant: Arc<Mutant>,
        /// Node id of the failing test, when known.
        // Also keys the killer-scoped verdict cache (see `crate::cache`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        killer: Option<String>,
        /// With `--keep-output`: the last lines (at most 1,500 characters) of
        /// the killer's failure. Tells a real kill from a test that failed for
        /// its own reasons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        killer_output: Option<String>,
        /// For a kill inferred rather than run (`--only-dominators`): the id of
        /// the dominator whose killing test is in this mutant's recorded
        /// kill-set. Counted in the score.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inferred_from: Option<String>,
        /// How long the run took. Absent when unmeasured (a verdict cached
        /// by an older fermut, or a runner that doesn't time runs).
        #[serde(default, flatten)]
        timing: Option<Timing>,
    },
    /// Every test passed with the mutant in place. Counts against the score.
    Survived {
        /// The mutation.
        mutant: Arc<Mutant>,
        /// How long the run took. Absent when unmeasured (a verdict cached
        /// by an older fermut, or a runner that doesn't time runs).
        #[serde(default, flatten)]
        timing: Option<Timing>,
    },
    /// The tests ran out of time with the mutant in place. Counts as detected.
    TimedOut {
        /// The mutation.
        mutant: Arc<Mutant>,
        /// Node id of the test running when time ran out. Absent when the hang
        /// came before any test (collection, import).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hung_in: Option<String>,
        /// How long the run took. Absent when unmeasured (a verdict cached
        /// by an older fermut, or a runner that doesn't time runs).
        #[serde(default, flatten)]
        timing: Option<Timing>,
    },
    /// Never ran. Not scored.
    Skipped {
        /// The mutation.
        mutant: Arc<Mutant>,
        /// Why it never ran: `experimental`, `migrations`, `parity`, `profile`,
        /// `operator`, `shard`, `sample`, `diff-only`, `since`, `coverage`,
        /// `selection`, `ruff`, `ty`, `tce` or `time-budget`. See the JSON
        /// output reference for each.
        filter: String,
    },
    /// The run failed for a reason other than a test verdict. Not scored.
    Error {
        /// The mutation.
        mutant: Arc<Mutant>,
        /// What went wrong.
        message: String,
        /// With `--keep-output`: the tail of the run's pytest output. For a kill
        /// the same tests reproduce with no mutant, the kill's failure text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// How long the run took. Absent when unmeasured (a verdict cached
        /// by an older fermut, or a runner that doesn't time runs).
        #[serde(default, flatten)]
        timing: Option<Timing>,
    },
    /// A detector proved the mutation a no-op. Not scored.
    Equivalent {
        /// The mutation.
        mutant: Arc<Mutant>,
        /// Why the detector judged it a no-op.
        reason: String,
        /// Which detector proved it, e.g. `bytecode-identity`, `arith-zero`.
        source: String,
    },
}

impl MutantOutcome {
    // Constructors take `impl Into<Arc<Mutant>>` so both an owned `Mutant`
    // (one Arc allocation) and an existing `Arc<Mutant>` (a refcount bump) are
    // accepted. The hot loop passes `Arc<Mutant>`, so per-outcome construction
    // and every `MutantOutcome::clone()` (cache insert / cache-hit lookup) is a
    // bump rather than a deep copy of the four heap fields.
    #[must_use]
    pub fn killed(m: impl Into<Arc<Mutant>>) -> Self {
        Self::Killed {
            mutant: m.into(),
            killer: None,
            killer_output: None,
            inferred_from: None,
            timing: None,
        }
    }
    /// `Killed` with the killing test's node id recorded (`None` = unknown).
    #[must_use]
    pub fn killed_by(m: impl Into<Arc<Mutant>>, killer: Option<String>) -> Self {
        Self::Killed {
            mutant: m.into(),
            killer,
            killer_output: None,
            inferred_from: None,
            timing: None,
        }
    }
    /// `Killed` by inference (`--only-dominators`): `killer` killed dominator
    /// `from` this run and is in the mutant's recorded kill-set.
    #[must_use]
    pub fn killed_inferred(m: impl Into<Arc<Mutant>>, killer: String, from: String) -> Self {
        Self::Killed {
            mutant: m.into(),
            killer: Some(killer),
            killer_output: None,
            inferred_from: Some(from),
            timing: None,
        }
    }
    /// The dominator a `Killed` outcome was inferred from, if it was.
    pub fn inferred_from(&self) -> Option<&str> {
        match self {
            Self::Killed { inferred_from, .. } => inferred_from.as_deref(),
            _ => None,
        }
    }
    /// The killing test's node id, for a `Killed` outcome whose runner knew it.
    pub fn killer(&self) -> Option<&str> {
        match self {
            Self::Killed { killer, .. } => killer.as_deref(),
            _ => None,
        }
    }
    #[must_use]
    pub fn survived(m: impl Into<Arc<Mutant>>) -> Self {
        Self::Survived {
            mutant: m.into(),
            timing: None,
        }
    }
    pub fn timed_out(m: impl Into<Arc<Mutant>>) -> Self {
        Self::timed_out_in(m, None)
    }
    /// `TimedOut` naming the test it hung in (`None` = unknown).
    pub fn timed_out_in(m: impl Into<Arc<Mutant>>, hung_in: Option<String>) -> Self {
        Self::TimedOut {
            mutant: m.into(),
            hung_in,
            timing: None,
        }
    }
    /// The test a `TimedOut` mutant hung in, when the runner saw it.
    pub fn hung_in(&self) -> Option<&str> {
        match self {
            Self::TimedOut { hung_in, .. } => hung_in.as_deref(),
            _ => None,
        }
    }
    /// Attach the killer's failure text to a `Killed` outcome; a no-op on
    /// any other.
    #[must_use]
    pub fn with_killer_output(mut self, out: Option<String>) -> Self {
        if let Self::Killed { killer_output, .. } = &mut self {
            *killer_output = out;
        }
        self
    }
    /// Attach a run's output to an `Error` outcome; a no-op on any other.
    #[must_use]
    pub fn with_output(mut self, out: Option<String>) -> Self {
        if let Self::Error { output, .. } = &mut self {
            *output = out;
        }
        self
    }
    /// Attach the run's timing. A no-op on outcomes that never ran a test
    /// (`skipped`, `equivalent`).
    #[must_use]
    pub fn with_timing(mut self, t: Timing) -> Self {
        match &mut self {
            Self::Killed { timing, .. }
            | Self::Survived { timing, .. }
            | Self::TimedOut { timing, .. }
            | Self::Error { timing, .. } => *timing = Some(t),
            Self::Skipped { .. } | Self::Equivalent { .. } => {}
        }
        self
    }
    /// How long the run behind this verdict took, when measured.
    pub fn timing(&self) -> Option<Timing> {
        match self {
            Self::Killed { timing, .. }
            | Self::Survived { timing, .. }
            | Self::TimedOut { timing, .. }
            | Self::Error { timing, .. } => *timing,
            Self::Skipped { .. } | Self::Equivalent { .. } => None,
        }
    }
    pub fn skipped(m: impl Into<Arc<Mutant>>, filter: impl Into<String>) -> Self {
        Self::Skipped {
            mutant: m.into(),
            filter: filter.into(),
        }
    }
    pub fn error(m: impl Into<Arc<Mutant>>, message: String) -> Self {
        Self::Error {
            mutant: m.into(),
            output: None,
            message,
            timing: None,
        }
    }
    pub fn equivalent(
        m: impl Into<Arc<Mutant>>,
        reason: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self::Equivalent {
            mutant: m.into(),
            reason: reason.into(),
            source: source.into(),
        }
    }

    /// The same verdict, about `m`: a cached outcome carries the mutant as it
    /// was when the verdict was recorded (line, range, id), which an edit
    /// above it can since have moved. Everything else is kept.
    #[must_use]
    pub fn rebind(mut self, m: Arc<Mutant>) -> Self {
        match &mut self {
            Self::Killed { mutant, .. }
            | Self::Survived { mutant, .. }
            | Self::TimedOut { mutant, .. }
            | Self::Skipped { mutant, .. }
            | Self::Error { mutant, .. }
            | Self::Equivalent { mutant, .. } => *mutant = m,
        }
        self
    }

    pub fn mutant(&self) -> &Mutant {
        match self {
            Self::Killed { mutant, .. }
            | Self::Survived { mutant, .. }
            | Self::TimedOut { mutant, .. }
            | Self::Skipped { mutant, .. }
            | Self::Error { mutant, .. }
            | Self::Equivalent { mutant, .. } => mutant,
        }
    }

    /// Mutable handle on the outcome's mutant; `Arc::make_mut` it to edit.
    pub fn mutant_mut(&mut self) -> &mut Arc<Mutant> {
        match self {
            Self::Killed { mutant, .. }
            | Self::Survived { mutant, .. }
            | Self::TimedOut { mutant, .. }
            | Self::Skipped { mutant, .. }
            | Self::Error { mutant, .. }
            | Self::Equivalent { mutant, .. } => mutant,
        }
    }

    pub fn status_label(&self) -> &'static str {
        match self {
            Self::Killed { .. } => "killed",
            Self::Survived { .. } => "survived",
            Self::TimedOut { .. } => "timeout",
            Self::Skipped { .. } => "skipped",
            Self::Error { .. } => "error",
            Self::Equivalent { .. } => "equivalent",
        }
    }
}

// Per-mutant run timing, flattened into the outcome's JSON. Measured when the
// verdict was produced: a verdict replayed from the cache keeps the timing of
// the run that produced it. (A `//` comment: a `///` one would become the
// description of every outcome variant it is flattened into.)
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timing {
    /// Wall time of the test run in milliseconds, spawn to exit (or to the
    /// kill on a timeout). Absent when the verdict came from an older cache
    /// entry or the runner doesn't time runs.
    pub duration_ms: u64,
    /// Milliseconds inside tests, as fermut's pytest plugin measured them:
    /// call phases of passing tests plus every failed phase. `duration_ms -
    /// test_ms` is roughly process, import and collection overhead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_ms: Option<u64>,
}

#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Counts {
    /// Mutants with status `killed`.
    pub killed: usize,
    /// Mutants with status `survived`.
    pub survived: usize,
    /// Mutants with status `timed_out`.
    pub timed_out: usize,
    /// Mutants with status `skipped`.
    pub skipped: usize,
    /// Mutants with status `error`.
    pub errored: usize,
    /// Mutants with status `equivalent`.
    #[serde(default)]
    pub equivalent: usize,
    /// Of `killed`, how many were inferred rather than run
    /// (`--only-dominators`).
    #[serde(default)]
    pub inferred_killed: usize,
}

impl Counts {
    /// Tally `outcomes` by status.
    pub fn of(outcomes: &[MutantOutcome]) -> Self {
        let mut c = Self::default();
        for o in outcomes {
            match o {
                MutantOutcome::Killed { inferred_from, .. } => {
                    c.killed += 1;
                    if inferred_from.is_some() {
                        c.inferred_killed += 1;
                    }
                }
                MutantOutcome::Survived { .. } => c.survived += 1,
                MutantOutcome::TimedOut { .. } => c.timed_out += 1,
                MutantOutcome::Skipped { .. } => c.skipped += 1,
                MutantOutcome::Error { .. } => c.errored += 1,
                MutantOutcome::Equivalent { .. } => c.equivalent += 1,
            }
        }
        c
    }

    pub fn total(&self) -> usize {
        self.killed + self.survived + self.timed_out + self.skipped + self.errored + self.equivalent
    }

    /// Denominator of the mutation score: mutants that produced a real verdict
    /// (`killed`, `timed_out`, `survived`). Skipped, errored and equivalent
    /// mutants are excluded. Zero means the score is *undefined*, not perfect.
    pub fn scored(&self) -> usize {
        self.killed + self.timed_out + self.survived
    }

    /// Mutation score in percent, or `None` when nothing was scored. A zero
    /// denominator makes the ratio undefined — an all-errored or all-skipped
    /// run has no score, which is not the same as 100%. Prefer this wherever
    /// "nothing to score" must be told apart from a genuine perfect run (gates,
    /// N/A reporting); use [`mutation_score`](Self::mutation_score) only where a
    /// bare `f64` is required and the empty-denominator floor is acceptable.
    pub fn mutation_score_opt(&self) -> Option<f64> {
        let scored = self.scored();
        if scored == 0 {
            return None;
        }
        let detected = self.killed + self.timed_out;
        Some(100.0 * (detected as f64) / (scored as f64))
    }

    /// 95% Wilson score interval around [`mutation_score_opt`](Self::mutation_score_opt),
    /// treating the scored mutants as a random sample. `None` when nothing was
    /// scored. Leaves out the finite-population correction, so it is a little
    /// wide when the sample is a large share of the mutants.
    pub fn wilson_interval(&self) -> Option<ScoreInterval> {
        const Z: f64 = 1.959_964;
        if self.scored() == 0 {
            return None;
        }
        let n = self.scored() as f64;
        let p = (self.killed + self.timed_out) as f64 / n;
        let z2n = Z * Z / n;
        let center = p + z2n / 2.0;
        let half = Z * (p * (1.0 - p) / n + z2n / (4.0 * n)).sqrt();
        let pct = |x: f64| (100.0 * x / (1.0 + z2n)).clamp(0.0, 100.0);
        Some(ScoreInterval {
            low: pct(center - half),
            high: pct(center + half),
        })
    }

    /// Score over observed verdicts only (inferred kills dropped from both
    /// sides). `None` when nothing was inferred, or nothing was observed.
    pub fn observed_score_opt(&self) -> Option<f64> {
        if self.inferred_killed == 0 {
            return None;
        }
        let scored = self.scored() - self.inferred_killed;
        (scored > 0).then(|| {
            let detected = self.killed - self.inferred_killed + self.timed_out;
            100.0 * detected as f64 / scored as f64
        })
    }

    /// Percent score with the historical empty-denominator floor of `100.0`.
    /// Retained for the JSON summary and history schema, which carry a bare
    /// `f64`. New gate/reporting logic should use
    /// [`mutation_score_opt`](Self::mutation_score_opt) instead.
    pub fn mutation_score(&self) -> f64 {
        self.mutation_score_opt().unwrap_or(100.0)
    }

    /// Human display of the score: a one-decimal percent, or `N/A` when
    /// nothing was scored (a zero denominator is undefined, not 100%). Use
    /// this for any surface a person reads (`show`, HTML/Markdown reports); the
    /// bare floored [`mutation_score`](Self::mutation_score) stays only for the
    /// JSON/history schema.
    pub fn score_label(&self) -> String {
        match self.mutation_score_opt() {
            Some(s) => format!("{s:.1}%"),
            None => "N/A".to_string(),
        }
    }
}

/// 95% confidence interval (Wilson) for a score measured on a sample of the
/// mutants.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreInterval {
    /// Lower bound, in percent, one decimal.
    pub low: f64,
    /// Upper bound, in percent, one decimal.
    pub high: f64,
}

/// One project's slice of an aggregated (`fermut merge DIR=REPORT`) report.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectSummary {
    /// Repo-relative project root, as given on the merge command line.
    pub dir: String,
    /// The project's own `config_hash`, so its trend stays comparable when
    /// another project's config changes.
    pub config_hash: Option<String>,
    #[serde(flatten)]
    pub counts: Counts,
}

/// Per-operator verdict breakdown for one run. Only real verdicts are counted;
/// skipped/errored/equivalent mutants say nothing about an operator's value.
/// Used to surface "noise" operators whose survivors swamp their kills —
/// candidates for `skip_ops`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorStat {
    pub operator: &'static str,
    pub killed: usize,
    pub survived: usize,
    pub timed_out: usize,
}

impl OperatorStat {
    /// Mutants that produced a real verdict for this operator.
    pub fn scored(&self) -> usize {
        self.killed + self.survived + self.timed_out
    }

    /// Detected mutants (killed or timed out — both count as caught).
    pub fn detected(&self) -> usize {
        self.killed + self.timed_out
    }

    /// True when survivors meet or exceed detections and there is at least one
    /// survivor — the operator produced at least as much noise as signal this
    /// run. Mirrors the `survived >= killed` rule projects hand-tune into
    /// `skip_ops` (e.g. `constant-replace`, `keyword-arg-drop`).
    pub fn is_noisy(&self) -> bool {
        self.survived > 0 && self.survived >= self.detected()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::testing::make_mutant;
    use crate::report::Report;

    #[test]
    fn mutant_mut_edits_every_outcome_kind() {
        use crate::report::testing::make_mutant;
        let mut all = vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
            MutantOutcome::timed_out(make_mutant()),
            MutantOutcome::skipped(make_mutant(), "coverage"),
            MutantOutcome::error(make_mutant(), "boom".into()),
            MutantOutcome::equivalent(make_mutant(), "reason", "bytecode"),
        ];
        for o in &mut all {
            Arc::make_mut(o.mutant_mut()).replacement = "edited".into();
            assert_eq!(o.mutant().replacement, "edited", "{}", o.status_label());
        }
    }

    #[test]
    fn killed_and_timed_out_score_identically() {
        // The invariant that makes smart ordering verdict-neutral even under a
        // per-mutant timeout (finding #1): `timed_out` and `killed` are both
        // *detected*, so moving a mutant between the two leaves the score and
        // its denominator untouched. Reordering can only ever flip these two
        // (never produce/remove a `survived`), so it can't move the score.
        let with_kill = Counts {
            killed: 3,
            timed_out: 0,
            survived: 2,
            ..Default::default()
        };
        // Same set, but one detection landed as a timeout instead of a kill —
        // exactly what reordering the selected tests under a timeout can do.
        let with_timeout = Counts {
            killed: 2,
            timed_out: 1,
            survived: 2,
            ..Default::default()
        };
        assert_eq!(with_kill.scored(), with_timeout.scored());
        assert_eq!(
            with_kill.mutation_score_opt(),
            with_timeout.mutation_score_opt(),
            "shifting a detection killed↔timed_out must not move the score"
        );
    }

    #[test]
    fn error_output_is_optional() {
        let e = MutantOutcome::error(make_mutant(), "pytest exit 3".into());
        assert!(serde_json::to_value(&e).unwrap().get("output").is_none());
        let v = serde_json::to_value(e.with_output(Some("INTERNALERROR> boom".into()))).unwrap();
        assert_eq!(v["output"], "INTERNALERROR> boom");
        let back: MutantOutcome = serde_json::from_value(v).unwrap();
        assert!(matches!(
            back,
            MutantOutcome::Error {
                output: Some(_),
                ..
            }
        ));
        // Only an error carries it.
        let s = MutantOutcome::survived(make_mutant()).with_output(Some("x".into()));
        assert!(serde_json::to_value(&s).unwrap().get("output").is_none());
    }

    #[test]
    fn killer_output_is_optional_and_absent_when_unknown() {
        // Absent stays absent: a cached kill's JSON (and so its MAC) is
        // unchanged by the field's existence.
        let plain = MutantOutcome::killed_by(make_mutant(), Some("t.py::a".into()));
        let v = serde_json::to_value(&plain).unwrap();
        assert!(v.get("killer_output").is_none(), "{v}");
        let o = plain.with_killer_output(Some("E   boom".into()));
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["killer_output"], "E   boom");
        let back: MutantOutcome = serde_json::from_value(v).unwrap();
        assert!(
            matches!(back, MutantOutcome::Killed { killer_output: Some(t), .. } if t == "E   boom")
        );
        // Only a kill carries it.
        let s = MutantOutcome::survived(make_mutant()).with_killer_output(Some("x".into()));
        assert!(serde_json::to_value(&s)
            .unwrap()
            .get("killer_output")
            .is_none());
    }

    #[test]
    fn timing_and_hung_in_are_flat_optional_json_fields() {
        let timing = Timing {
            duration_ms: 1500,
            test_ms: Some(900),
        };
        let o =
            MutantOutcome::timed_out_in(make_mutant(), Some("t.py::a".into())).with_timing(timing);
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["status"], "timed_out");
        assert_eq!(v["hung_in"], "t.py::a");
        assert_eq!(v["duration_ms"], 1500);
        assert_eq!(v["test_ms"], 900);
        let back: MutantOutcome = serde_json::from_value(v).unwrap();
        assert!(matches!(
            back,
            MutantOutcome::TimedOut { hung_in: Some(_), timing: Some(t), .. } if t == timing
        ));

        // Unmeasured outcomes serialize exactly as before (cache MACs and old
        // reports stay valid), and old JSON reads back with no timing.
        let plain = serde_json::to_value(MutantOutcome::survived(make_mutant())).unwrap();
        assert_eq!(plain.as_object().unwrap().len(), 2, "{plain}");
        let back: MutantOutcome = serde_json::from_value(plain).unwrap();
        assert!(matches!(back, MutantOutcome::Survived { timing: None, .. }));

        // Never-run outcomes ignore timing.
        let skipped = MutantOutcome::skipped(make_mutant(), "ty").with_timing(timing);
        assert!(serde_json::to_value(skipped)
            .unwrap()
            .get("duration_ms")
            .is_none());
    }

    #[test]
    fn counts_aggregate_correctly() {
        let r = Report::new(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
            MutantOutcome::timed_out(make_mutant()),
            MutantOutcome::skipped(make_mutant(), "ty"),
            MutantOutcome::error(make_mutant(), "boom".into()),
        ]);
        let c = r.counts();
        assert_eq!(c.killed, 2);
        assert_eq!(c.survived, 1);
        assert_eq!(c.timed_out, 1);
        assert_eq!(c.skipped, 1);
        assert_eq!(c.errored, 1);
        assert_eq!(c.total(), 6);
    }

    #[test]
    fn mutation_score_excludes_skipped_and_errored() {
        let r = Report::new(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
            MutantOutcome::skipped(make_mutant(), "ty"),
            MutantOutcome::error(make_mutant(), "x".into()),
        ]);
        assert!((r.counts().mutation_score() - 75.0).abs() < 0.001);
    }

    #[test]
    fn mutation_score_is_100_when_nothing_to_score() {
        let r = Report::new(vec![MutantOutcome::skipped(make_mutant(), "ty")]);
        assert!((r.counts().mutation_score() - 100.0).abs() < 0.001);
    }

    #[test]
    fn timeouts_count_as_kills_in_score() {
        let r = Report::new(vec![
            MutantOutcome::timed_out(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!((r.counts().mutation_score() - 50.0).abs() < 0.001);
    }

    #[test]
    fn wilson_interval_matches_known_values() {
        let want = |low: &str, high: &str| Some((low.to_string(), high.to_string()));
        let at = |killed, timed_out, survived| {
            Counts {
                killed,
                timed_out,
                survived,
                ..Counts::default()
            }
            .wilson_interval()
            .map(|i| (format!("{:.1}", i.low), format!("{:.1}", i.high)))
        };
        assert_eq!(at(0, 0, 0), None);
        // Timeouts count as detected.
        assert_eq!(at(4, 1, 5), want("23.7", "76.3"));
        assert_eq!(at(50, 0, 50), want("40.4", "59.6"));
        // Never collapses to a point, nor leaves 0..=100, at the edges.
        assert_eq!(at(10, 0, 0), want("72.2", "100.0"));
        assert_eq!(at(0, 0, 10), want("0.0", "27.8"));
    }

    #[test]
    fn mutation_score_opt_is_none_when_nothing_scored() {
        // Only skipped/errored mutants — zero denominator.
        let r = Report::new(vec![
            MutantOutcome::skipped(make_mutant(), "coverage"),
            MutantOutcome::error(make_mutant(), "boom".into()),
        ]);
        assert!(r.counts().mutation_score_opt().is_none());
        // The floored accessor still returns the historical 100.0.
        assert!((r.counts().mutation_score() - 100.0).abs() < f64::EPSILON);
        assert!(r.is_scoreless());
    }

    #[test]
    fn score_label_is_na_when_scoreless_else_percent() {
        let scoreless = Report::new(vec![MutantOutcome::error(make_mutant(), "boom".into())]);
        assert_eq!(scoreless.counts().score_label(), "N/A");
        let real = Report::new(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert_eq!(real.counts().score_label(), "50.0%");
    }
}
