//! Mutation report types and outputs.
//!
//! - `MutantOutcome` / `Counts` / `Report` (this file) — core data types.
//! - `writers` — one writer per output format (json, junit, html, markdown).
//! - `annotations` — GitHub Actions workflow-command emission.
//! - `diff` — unified-diff regeneration for survivors (used by `show` and HTML).

pub mod annotations;
pub mod diff;
pub mod env;
pub mod fold;
pub mod suppressions;
pub mod writers;

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, Serializer};

use crate::mutator::Mutant;

pub use diff::unified_diff_for;
pub use writers::ReportSinks;

/// Read a JSON report (from `fermut run --json`) and apply the project's
/// mutant ledger to it, so a `fermut ledger add` or a hand edit shows in
/// `show`/`explain`/`next`/`suggest`/`autofix`/`dashboard`/`merge`/`mcp`
/// without a re-run. The project is the report's own (`<root>/.fermut/
/// last.json` → `<root>`), as `fermut run` resolves it.
pub fn load(path: &std::path::Path) -> Result<Report> {
    let mut report = load_raw(path)?;
    let root = crate::history::resolve_root(path);
    crate::ledger::apply(
        &crate::ledger::default_ledger_path(&root),
        &root,
        &mut report.outcomes,
        false,
    )?;
    Ok(report)
}

/// [`load`] without the ledger: the verdicts as the run recorded them.
pub(crate) fn load_raw(path: &std::path::Path) -> Result<Report> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading report {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing report {}", path.display()))
}

/// The last 15 lines of `text`, at most 1,500 characters (`--keep-output`;
/// the pytest plugins cut a failure the same way). `None` when blank.
pub(crate) fn output_tail(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.trim().lines().collect();
    let tail = lines[lines.len().saturating_sub(15)..].join("\n");
    let start = tail.len().saturating_sub(1500);
    let start = (start..=tail.len())
        .find(|&i| tail.is_char_boundary(i))
        .unwrap_or(tail.len());
    let tail = &tail[start..];
    (!tail.is_empty()).then(|| tail.to_string())
}

#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub enum ReportFormat {
    Human,
    Json,
}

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

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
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

/// Headline numbers of the run, derived from `outcomes`. Read `scored` before
/// `mutation_score`: when it is `0`, the score is a placeholder `100.0`.
// `mutation_score` is rounded to one decimal to match the human summary line;
// see `Counts::mutation_score` and `Counts::mutation_score_opt`.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    /// Every generated mutant, skipped ones included.
    pub total: usize,
    /// Mutants with status `killed`.
    pub killed: usize,
    /// Mutants with status `survived`.
    pub survived: usize,
    /// Mutants with status `timed_out`.
    pub timed_out: usize,
    /// Mutants with status `skipped`.
    pub skipped: usize,
    /// Mutants with status `equivalent`.
    pub equivalent: usize,
    /// Mutants with status `error`.
    pub errored: usize,
    /// `(killed + timed_out) / scored` in percent, one decimal. A placeholder
    /// `100.0` when `scored` is `0`.
    pub mutation_score: f64,
    /// The score's denominator: `killed + timed_out + survived`. `0` means
    /// `mutation_score` is a placeholder, not a perfect score.
    #[serde(default)]
    pub scored: usize,
    /// Dominator mutation score in percent. Present only when a fresh
    /// `fermut subsume` store covers every scored mutant.
    // See `crate::subsume::report_dominator_score`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dominator_score: Option<f64>,
    /// Survivors left once those another survivor at the same site subsumes
    /// are folded in: the number of tests to write. Equals `survived` when
    /// nothing folds; the score still counts every survivor.
    #[serde(default)]
    pub survivor_targets: usize,
    /// Of `killed`, how many were inferred from a dominator rather than run
    /// (`--only-dominators`). Absent when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub inferred_killed: usize,
    /// The score over observed verdicts only: inferred kills removed from
    /// both numerator and denominator. Present only when `inferred_killed > 0`,
    /// so an inferred score is never read without its observed counterpart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_score: Option<f64>,
    /// `skipped` split by the filter that dropped each mutant (`ty`,
    /// `coverage`, `operator`, ...). Absent when nothing was skipped.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skipped_by_filter: BTreeMap<String, usize>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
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

/// Which slice of a `--shard i/n` run a report covers. Recorded so `fermut
/// merge` can tell a missing or mismatched shard apart from a complete set.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shard {
    /// This shard's number, `i` of `--shard i/n`.
    pub index: u32,
    /// Number of shards, `n` of `--shard i/n`.
    pub total: u32,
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

#[derive(Clone, Debug, Deserialize)]
pub struct Report {
    pub outcomes: Vec<MutantOutcome>,
    /// The shard this report covers; `None` for an unsharded run, a merged
    /// report, or one written before fermut recorded it.
    #[serde(default)]
    pub shard: Option<Shard>,
    /// Set by the engine from the dominator store after the run; surfaces as
    /// `summary.dominator_score`. Not read back from a written report.
    #[serde(skip)]
    pub dominator_score: Option<f64>,
    /// Inferred kills (`--only-dominators`) that the audit re-ran and that
    /// did not die. Non-zero fails `fermut run`. Not read back from a
    /// written report.
    #[serde(skip)]
    pub inferred_audit_failures: usize,
    /// The run's [`crate::history::universe_hash`]: its `config_hash` with
    /// `--shard` ignored, so every shard of one run carries the same value.
    /// `fermut merge` checks the shards agree and stamps it on the merged
    /// history entry. `None` on reports from before this field.
    #[serde(default)]
    pub config_hash: Option<String>,
    /// Wall-clock of the run that produced this report, in milliseconds.
    /// `fermut merge` sums it across shards: total work, not elapsed time.
    /// `None` on reports from before this field.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Per-project breakdown of an aggregated merge, worst score first.
    /// Empty for a single-project report.
    #[serde(default)]
    pub projects: Vec<ProjectSummary>,
    /// Whether the run loaded per-test coverage, so uncovered mutants were
    /// skipped and every survivor sits on a line some test executes. `None` on
    /// reports from before this field.
    #[serde(default)]
    pub coverage_selection: Option<bool>,
    /// Where and how the run happened (see [`env::RunEnv`]). `None` on
    /// reports from before this field.
    #[serde(default)]
    pub env: Option<env::RunEnv>,
    /// Suppressions the diff of a `--diff-only`/`--since` run adds (see
    /// [`suppressions`]), one line each. Empty otherwise.
    #[serde(default)]
    pub suppressions: Vec<String>,
}

// Hand-written so JSON output carries a derived `summary` object alongside
// `outcomes`. `Report` stays `{ outcomes }` in memory — the summary is
// computed at serialize time, never stored. The derived `Deserialize` ignores
// the extra `summary` key, so a written report round-trips back to a `Report`.
impl Serialize for Report {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ReportView {
            schema_version: env::SCHEMA_VERSION,
            summary: self.summary(),
            shard: self.shard,
            config_hash: self.config_hash.as_deref(),
            duration_ms: self.duration_ms,
            projects: &self.projects,
            coverage_selection: self.coverage_selection,
            env: self.env.as_ref(),
            suppressions: &self.suppressions,
            outcomes: &self.outcomes,
        }
        .serialize(serializer)
    }
}

/// The JSON report of one run, or of shards and projects merged by
/// `fermut merge`.
// The written shape of a `Report`, and the type `docs/reference/schemas/report.*`
// is generated from.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(rename = "Report"))]
pub(crate) struct ReportView<'a> {
    /// Version of this report shape, currently `1`. Raised only by a breaking
    /// change; new fields don't raise it.
    schema_version: u32,
    /// Headline counts and the score, derived from `outcomes`.
    summary: Summary,
    /// The slice of a `--shard i/n` run this report covers; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    shard: Option<Shard>,
    /// Hash of the settings that change verdicts, with `--shard` ignored, so
    /// every shard of one run agrees. History compares only runs with the same
    /// hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    config_hash: Option<&'a str>,
    /// Wall time of the run in milliseconds. After `merge`, the sum across
    /// shards.
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    /// After a `merge DIR=REPORT` only: one entry per project, worst score
    /// first.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    projects: &'a [ProjectSummary],
    /// Whether the run loaded per-test coverage, so uncovered mutants were
    /// skipped and every survivor is on a line some test runs. After `merge`,
    /// true if any input was.
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_selection: Option<bool>,
    /// Where the run happened. After `merge`, the first input's.
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<&'a env::RunEnv>,
    /// On a `--diff-only`/`--since` run: what the diff adds that can raise
    /// the score without a test (ignore markers, ledger entries, changed
    /// `ops`/`skip_ops`/`exclude`/`fail_under`/... settings), one line each.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    suppressions: &'a [String],
    /// One entry per generated mutant.
    outcomes: &'a [MutantOutcome],
}

impl Report {
    #[must_use]
    pub fn new(outcomes: Vec<MutantOutcome>) -> Self {
        Self {
            outcomes,
            shard: None,
            dominator_score: None,
            inferred_audit_failures: 0,
            config_hash: None,
            duration_ms: None,
            projects: Vec::new(),
            coverage_selection: None,
            env: None,
            suppressions: Vec::new(),
        }
    }

    /// `prev` (the last full report) updated with what a `--mutant`/`--status`
    /// run tested: each mutant it ran replaces its previous outcome (matched by
    /// key, so one an edit moved replaces its old offset), one that
    /// didn't exist before is appended, everything else is kept. The summary
    /// is recomputed; `prev`'s duration, shard and coverage flag stay. `None`
    /// when the two runs scored different universes (other ops, profile or
    /// scope): the caller then keeps only `run`. Not `merge`: two verdicts
    /// for one mutant are its point, not a conflict.
    pub fn splice(prev: Report, run: &Report) -> Option<Report> {
        if prev.config_hash.is_none() || prev.config_hash != run.config_hash {
            return None;
        }
        let mut fresh: std::collections::HashMap<&str, &MutantOutcome> = run
            .outcomes
            .iter()
            .filter(|o| !matches!(o, MutantOutcome::Skipped { filter, .. } if filter == crate::filter::select::UNSELECTED_FILTER))
            .map(|o| (o.mutant().key_or_id(), o))
            .collect();
        let mut outcomes: Vec<MutantOutcome> = prev
            .outcomes
            .into_iter()
            .map(|o| match fresh.remove(o.mutant().key_or_id()) {
                Some(new) => new.clone(),
                None => o,
            })
            .collect();
        outcomes.extend(
            run.outcomes
                .iter()
                .filter(|o| fresh.contains_key(o.mutant().key_or_id()))
                .cloned(),
        );
        Some(Report {
            outcomes,
            config_hash: prev.config_hash,
            duration_ms: prev.duration_ms,
            shard: prev.shard,
            coverage_selection: prev.coverage_selection,
            // The run that just happened, not the one being amended.
            env: run.env.clone(),
            suppressions: run.suppressions.clone(),
            ..Report::new(Vec::new())
        })
    }

    /// Headline counts + score for this run. Mirrors the human summary line.
    pub fn summary(&self) -> Summary {
        let c = self.counts();
        Summary {
            total: c.total(),
            killed: c.killed,
            survived: c.survived,
            timed_out: c.timed_out,
            skipped: c.skipped,
            equivalent: c.equivalent,
            errored: c.errored,
            mutation_score: round1(c.mutation_score()),
            scored: c.scored(),
            dominator_score: self.dominator_score,
            survivor_targets: fold::fold(&fold::survivors(&self.outcomes)).len(),
            inferred_killed: c.inferred_killed,
            observed_score: c.observed_score_opt().map(round1),
            skipped_by_filter: self.skipped_by_filter().into_iter().collect(),
        }
    }

    pub fn has_survivors(&self) -> bool {
        self.outcomes
            .iter()
            .any(|o| matches!(o, MutantOutcome::Survived { .. }))
    }

    /// True when the run scored no mutant — the denominator is zero, so the
    /// mutation score is undefined (reported N/A) rather than 100%. Callers gate
    /// and display this case explicitly instead of trusting a floored percent.
    pub fn is_scoreless(&self) -> bool {
        self.counts().scored() == 0
    }

    /// Decide whether the run should exit non-zero.
    ///
    /// With `fail_under` set, round the mutation score to the precision used
    /// by human output (one decimal place) before comparing against the raw
    /// threshold, so a printed `80.0%` never fails against a `--fail-under 80`
    /// due to f64 rounding while sub-decimal thresholds stay honoured exactly.
    /// Without it, any survivor fails the run.
    ///
    /// A zero denominator is *not* a passing 100%. When nothing was scored the
    /// run fails if any mutant errored — an all-errored run otherwise collapses
    /// to a vacuous 100% and slips through — regardless of whether a threshold
    /// was set. It passes only when there was genuinely nothing to score and
    /// nothing errored (e.g. a diff touching no mutable lines), which is a
    /// legitimate N/A rather than a fake perfect score. When there *is* a real
    /// score, a threshold gate compares against it and the default gate fails on
    /// any survivor.
    pub fn should_fail(&self, fail_under: Option<f64>) -> bool {
        let c = self.counts();
        match c.mutation_score_opt() {
            Some(score) => match fail_under {
                Some(threshold) => round1(score) < threshold,
                None => self.has_survivors(),
            },
            // Scoreless: fail iff something errored, in both gate modes.
            None => c.errored > 0,
        }
    }

    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for o in &self.outcomes {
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

    /// Skipped-mutant counts grouped by the filter that dropped each one
    /// (`operator`, `parity`, `experimental`, `ty`, `coverage`, ...), sorted
    /// by count descending then name. Lets the summary explain *why* a large
    /// `skipped` total isn't mutants silently going untested.
    pub fn skipped_by_filter(&self) -> Vec<(String, usize)> {
        let mut map: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for o in &self.outcomes {
            if let MutantOutcome::Skipped { filter, .. } = o {
                *map.entry(filter.as_str()).or_default() += 1;
            }
        }
        let mut v: Vec<(String, usize)> =
            map.into_iter().map(|(k, n)| (k.to_string(), n)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v
    }

    /// Per-operator verdict breakdown, noisiest (most survivors) first. Only
    /// operators that produced at least one real verdict appear. Lets a caller
    /// (or the human summary) surface `is_noisy` operators as `skip_ops`
    /// candidates without re-scanning `outcomes`.
    pub fn operator_stats(&self) -> Vec<OperatorStat> {
        let mut map: std::collections::BTreeMap<&'static str, OperatorStat> =
            std::collections::BTreeMap::new();
        for o in &self.outcomes {
            let name = o.mutant().operator.name();
            let e = map.entry(name).or_insert(OperatorStat {
                operator: name,
                killed: 0,
                survived: 0,
                timed_out: 0,
            });
            match o {
                MutantOutcome::Killed { .. } => e.killed += 1,
                MutantOutcome::Survived { .. } => e.survived += 1,
                MutantOutcome::TimedOut { .. } => e.timed_out += 1,
                // Skipped/Error/Equivalent carry no operator-value signal.
                _ => {}
            }
        }
        let mut v: Vec<OperatorStat> = map.into_values().filter(|s| s.scored() > 0).collect();
        v.sort_by(|a, b| {
            b.survived
                .cmp(&a.survived)
                .then_with(|| a.operator.cmp(b.operator))
        });
        v
    }

    pub fn print(&self, fmt: ReportFormat) {
        match fmt {
            ReportFormat::Json => {
                let s = serde_json::to_string_pretty(self).expect("serialize report");
                println!("{s}");
            }
            ReportFormat::Human => self.print_human(),
        }
    }

    fn print_human(&self) {
        for o in &self.outcomes {
            match o {
                MutantOutcome::Killed { .. } => {}
                MutantOutcome::Survived { mutant, .. } => {
                    println!("SURVIVED  {}", mutant.describe());
                }
                MutantOutcome::TimedOut {
                    mutant, hung_in, ..
                } => match hung_in {
                    Some(t) => println!("TIMEOUT   {} (in {t})", mutant.describe()),
                    None => println!("TIMEOUT   {}", mutant.describe()),
                },
                MutantOutcome::Skipped { .. } => {}
                MutantOutcome::Error {
                    mutant, message, ..
                } => {
                    println!("ERROR     {} :: {message}", mutant.describe());
                }
                MutantOutcome::Equivalent {
                    mutant,
                    reason,
                    source,
                } => {
                    println!("EQUIV     {} [{source}] {reason}", mutant.describe());
                }
            }
        }
        let c = self.counts();
        // Spell out the skip breakdown — a large `skipped` total is almost
        // always operator/parity/experimental filtering, not mutants quietly
        // escaping coverage. Showing the reasons inline pre-empts the "is it
        // silently not testing things?" reaction.
        let skipped = {
            let detail = self.skipped_by_filter();
            if detail.is_empty() {
                c.skipped.to_string()
            } else {
                let parts: Vec<String> = detail.iter().map(|(k, n)| format!("{k} {n}")).collect();
                format!("{} ({})", c.skipped, parts.join(", "))
            }
        };
        // `score_label`, not the floored `mutation_score`: an all-skipped run
        // (e.g. a `--max-time` budget that expired before any mutant ran) has a
        // zero denominator and reads `N/A`, never a vacuous `100.0%`.
        println!(
            "\n{} mutants — killed: {}, survived: {}, timeout: {}, skipped: {}, equivalent: {}, errored: {}  | score: {}",
            c.total(),
            c.killed,
            c.survived,
            c.timed_out,
            skipped,
            c.equivalent,
            c.errored,
            c.score_label()
        );
        // Inferred kills (`--only-dominators`) are in `killed` and the score;
        // never print that score without the observed-only one beside it.
        if c.inferred_killed > 0 {
            let observed = c
                .observed_score_opt()
                .map_or_else(|| "N/A".to_string(), |s| format!("{s:.1}%"));
            println!(
                "{} of the kills inferred from dominators, not run  | observed-only score: {observed}",
                c.inferred_killed
            );
        }
        // Flag operators that produced at least as many survivors as kills:
        // they cost test time for little signal, and are the usual `skip_ops`
        // candidates. Only shown when there is something to act on.
        let noisy: Vec<&str> = self
            .operator_stats()
            .iter()
            .filter(|s| s.is_noisy())
            .map(|s| s.operator)
            .collect();
        if !noisy.is_empty() {
            println!(
                "noisy operators (survivors ≥ kills): {} — add to `skip_ops` if their \
                 survivors aren't observably wrong",
                noisy.join(", ")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::Operator;
    use ruff_text_size::TextRange;
    use std::path::PathBuf;

    #[test]
    fn report_json_carries_schema_version_and_env_round_trips() {
        let mut r = Report::new(Vec::new());
        r.env = Some(env::RunEnv {
            fermut_version: "1.2.3".into(),
            python_version: Some("3.12.1".into()),
            ..env::RunEnv::default()
        });
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["schema_version"], env::SCHEMA_VERSION);
        assert_eq!(json["env"]["python_version"], "3.12.1");
        let back: Report = serde_json::from_value(json).unwrap();
        assert_eq!(back.env, r.env);
        // Older reports have neither field.
        let old: Report = serde_json::from_str(r#"{"outcomes": []}"#).unwrap();
        assert!(old.env.is_none());
    }

    #[test]
    fn splice_takes_env_from_the_new_run() {
        let env_of = |v: &str| {
            Some(env::RunEnv {
                fermut_version: v.into(),
                ..env::RunEnv::default()
            })
        };
        let mut prev = Report::new(Vec::new());
        prev.config_hash = Some("h".into());
        prev.env = env_of("old");
        let mut run = Report::new(Vec::new());
        run.config_hash = Some("h".into());
        run.env = env_of("new");
        assert_eq!(Report::splice(prev, &run).unwrap().env, env_of("new"));
    }

    #[test]
    fn splice_replaces_appends_and_keeps_the_rest() {
        use crate::filter::select::UNSELECTED_FILTER;
        let m = |id: &str| Mutant {
            id: id.into(),
            ..crate::report::testing::make_mutant()
        };
        let mut prev = Report::new(vec![
            MutantOutcome::survived(m("a")),
            MutantOutcome::survived(m("b")),
            MutantOutcome::killed(m("c")),
        ]);
        prev.config_hash = Some("u".into());
        prev.duration_ms = Some(9_000);
        let mut run = Report::new(vec![
            MutantOutcome::killed(m("a")),
            MutantOutcome::skipped(m("b"), UNSELECTED_FILTER),
            MutantOutcome::skipped(m("c"), UNSELECTED_FILTER),
            MutantOutcome::survived(m("new")),
        ]);
        run.config_hash = Some("u".into());
        run.duration_ms = Some(10);
        let out = Report::splice(prev.clone(), &run).unwrap();
        let got: Vec<_> = out
            .outcomes
            .iter()
            .map(|o| (o.mutant().id.as_str(), o.status_label()))
            .collect();
        assert_eq!(
            got,
            [
                ("a", "killed"),
                ("b", "survived"),
                ("c", "killed"),
                ("new", "survived")
            ]
        );
        assert_eq!(out.summary().killed, 2);

        // An edit above moved `a`: same key, new id. It replaces the old row.
        let moved = Mutant {
            key: "k".into(),
            ..m("a@2")
        };
        let mut prev2 = prev.clone();
        Arc::make_mut(prev2.outcomes[0].mutant_mut()).key = "k".into();
        let mut run2 = Report::new(vec![MutantOutcome::killed(moved)]);
        run2.config_hash = Some("u".into());
        let ids: Vec<_> = Report::splice(prev2, &run2)
            .unwrap()
            .outcomes
            .iter()
            .map(|o| o.mutant().id.clone())
            .collect();
        assert_eq!(ids, ["a@2", "b", "c"]);
        assert_eq!(
            out.duration_ms,
            Some(9_000),
            "keeps the full run's duration"
        );

        // Another universe (or a report from before the hash): no splice.
        run.config_hash = Some("other".into());
        assert!(Report::splice(prev.clone(), &run).is_none());
        prev.config_hash = None;
        assert!(Report::splice(prev, &run).is_none());
    }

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
    fn operator_stats_ranks_and_flags_noisy_operators() {
        fn m(op: Operator) -> Mutant {
            Mutant {
                id: "x".into(),
                file: PathBuf::from("t.py"),
                operator: op,
                range: TextRange::new(0u32.into(), 1u32.into()),
                original: "+".into(),
                replacement: "-".into(),
                line: 1,
                stmt_line: 1,
                body_line: 0,
                key: String::new(),
                site: None,
            }
        }
        let r = Report::new(vec![
            MutantOutcome::killed(m(Operator::ArithOpSwap)), // 2 killed, 0 surv → signal
            MutantOutcome::killed(m(Operator::ArithOpSwap)),
            MutantOutcome::survived(m(Operator::ConstantReplace)), // 0 killed, 2 surv → noise
            MutantOutcome::survived(m(Operator::ConstantReplace)),
            MutantOutcome::killed(m(Operator::CompareOpSwap)), // 1 killed, 1 surv → noise (>=)
            MutantOutcome::survived(m(Operator::CompareOpSwap)),
            MutantOutcome::skipped(m(Operator::BoundaryShift), "ty"), // no verdict → excluded
        ]);
        let stats = r.operator_stats();
        let names: Vec<&str> = stats.iter().map(|s| s.operator).collect();
        // Sorted by survivors desc; boundary-shift excluded (only skipped).
        assert_eq!(
            names,
            vec!["constant-replace", "compare-op-swap", "arith-op-swap"]
        );
        let noisy: Vec<&str> = stats
            .iter()
            .filter(|s| s.is_noisy())
            .map(|s| s.operator)
            .collect();
        assert_eq!(noisy, vec!["constant-replace", "compare-op-swap"]);
        let arith = stats
            .iter()
            .find(|s| s.operator == "arith-op-swap")
            .unwrap();
        assert!(
            !arith.is_noisy(),
            "an all-killed operator is signal, not noise"
        );
        assert_eq!(arith.killed, 2);
    }

    fn make_mutant() -> Mutant {
        Mutant {
            id: "id-1".into(),
            file: PathBuf::from("test.py"),
            operator: Operator::ArithOpSwap,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line: 2,
            stmt_line: 2,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    fn report(outcomes: Vec<MutantOutcome>) -> Report {
        Report::new(outcomes)
    }

    #[test]
    fn output_tail_keeps_the_last_lines_and_characters() {
        assert_eq!(output_tail("  \n "), None);
        let many: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let t = output_tail(&many).unwrap();
        assert!(t.starts_with("line 6\n") && t.ends_with("line 20"), "{t}");
        // Cut by characters on a char boundary, keeping the end.
        let long = "é".repeat(1000) + "END";
        let t = output_tail(&long).unwrap();
        assert!(t.len() <= 1500 && t.ends_with("END"), "{}", t.len());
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
    fn inferred_kills_count_in_the_score_and_get_an_observed_score() {
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed_inferred(make_mutant(), "t".into(), "d".into()),
            MutantOutcome::killed_inferred(make_mutant(), "t".into(), "d".into()),
            MutantOutcome::survived(make_mutant()),
        ]);
        let s = r.summary();
        assert_eq!(s.killed, 3);
        assert_eq!(s.inferred_killed, 2);
        assert_eq!(s.mutation_score, 75.0);
        // Observed only: 1 killed of 2 run.
        assert_eq!(s.observed_score, Some(50.0));
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["observed_score"], 50.0);
        // Without inference neither field appears.
        let plain =
            serde_json::to_value(report(vec![MutantOutcome::killed(make_mutant())]).summary())
                .unwrap();
        assert!(plain.get("inferred_killed").is_none());
        assert!(plain.get("observed_score").is_none());
    }

    #[test]
    fn summary_counts_survivor_targets_after_folding() {
        let s = report(testing::folded_pair()).summary();
        assert_eq!(s.survived, 2);
        assert_eq!(s.survivor_targets, 1);
        // Score is untouched by folding.
        assert_eq!(s.mutation_score, 0.0);
    }

    #[test]
    fn counts_aggregate_correctly() {
        let r = report(vec![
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
        let r = report(vec![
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
        let r = report(vec![MutantOutcome::skipped(make_mutant(), "ty")]);
        assert!((r.counts().mutation_score() - 100.0).abs() < 0.001);
    }

    #[test]
    fn timeouts_count_as_kills_in_score() {
        let r = report(vec![
            MutantOutcome::timed_out(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!((r.counts().mutation_score() - 50.0).abs() < 0.001);
    }

    #[test]
    fn has_survivors_reflects_survived_only() {
        let with_survivor = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!(with_survivor.has_survivors());

        let without = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::timed_out(make_mutant()),
            MutantOutcome::skipped(make_mutant(), "ty"),
        ]);
        assert!(!without.has_survivors());
    }

    #[test]
    fn should_fail_default_fails_on_any_survivor() {
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!(r.should_fail(None));
    }

    #[test]
    fn should_fail_default_passes_with_no_survivors() {
        let r = report(vec![MutantOutcome::killed(make_mutant())]);
        assert!(!r.should_fail(None));
    }

    #[test]
    fn should_fail_passes_when_score_meets_threshold() {
        // 2 killed, 1 survived → 66.67%
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!(!r.should_fail(Some(60.0)));
    }

    #[test]
    fn should_fail_fails_when_score_below_threshold() {
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!(r.should_fail(Some(80.0)));
    }

    #[test]
    fn mutation_score_opt_is_none_when_nothing_scored() {
        // Only skipped/errored mutants — zero denominator.
        let r = report(vec![
            MutantOutcome::skipped(make_mutant(), "coverage"),
            MutantOutcome::error(make_mutant(), "boom".into()),
        ]);
        assert!(r.counts().mutation_score_opt().is_none());
        // The floored accessor still returns the historical 100.0.
        assert!((r.counts().mutation_score() - 100.0).abs() < f64::EPSILON);
        assert!(r.is_scoreless());
    }

    #[test]
    fn all_time_budget_skipped_run_labels_na_not_vacuous_hundred() {
        // A --max-time budget that expired before any mutant ran: every mutant
        // is a time-budget skip, zero denominator. The human summary uses
        // `score_label`, so it must read N/A, never a vacuous 100.0%.
        let r = report(vec![
            MutantOutcome::skipped(make_mutant(), "time-budget"),
            MutantOutcome::skipped(make_mutant(), "time-budget"),
        ]);
        assert!(r.is_scoreless());
        assert_eq!(r.counts().score_label(), "N/A");
    }

    #[test]
    fn score_label_is_na_when_scoreless_else_percent() {
        let scoreless = report(vec![MutantOutcome::error(make_mutant(), "boom".into())]);
        assert_eq!(scoreless.counts().score_label(), "N/A");
        let real = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert_eq!(real.counts().score_label(), "50.0%");
    }

    #[test]
    fn should_fail_fails_vacuous_hundred_when_all_errored() {
        // The reported bug: every mutant errored, denominator is zero, the
        // floored score is a vacuous 100% that must NOT pass a threshold gate.
        let r = report(vec![
            MutantOutcome::error(make_mutant(), "boom".into()),
            MutantOutcome::error(make_mutant(), "boom".into()),
        ]);
        assert!(r.should_fail(Some(50.0)));
    }

    #[test]
    fn should_fail_default_fails_vacuous_hundred_when_all_errored() {
        // Same vacuous 100%, but no --fail-under: the default gate must also
        // fail rather than exit 0 while claiming the gate failed.
        let r = report(vec![
            MutantOutcome::error(make_mutant(), "boom".into()),
            MutantOutcome::error(make_mutant(), "boom".into()),
        ]);
        assert!(r.should_fail(None));
    }

    #[test]
    fn should_fail_default_passes_when_nothing_to_score_and_no_errors() {
        // No threshold, nothing scored, nothing errored — legitimate N/A pass.
        let r = report(vec![MutantOutcome::skipped(make_mutant(), "coverage")]);
        assert!(!r.should_fail(None));
        assert!(r.is_scoreless());
    }

    #[test]
    fn summary_scored_zero_flags_vacuous_score() {
        // JSON consumers read `scored` to tell a real 100% from an N/A floor.
        let r = report(vec![MutantOutcome::error(make_mutant(), "boom".into())]);
        let s = r.summary();
        assert_eq!(s.scored, 0);
        assert!((s.mutation_score - 100.0).abs() < f64::EPSILON);

        let real = report(vec![MutantOutcome::killed(make_mutant())]);
        assert_eq!(real.summary().scored, 1);
    }

    #[test]
    fn should_fail_passes_when_nothing_to_score_and_no_errors() {
        // Nothing scored and nothing errored — a legitimate N/A (e.g. a diff
        // touching no mutable lines), a pass rather than a fake perfect score.
        let r = report(vec![
            MutantOutcome::skipped(make_mutant(), "coverage"),
            MutantOutcome::skipped(make_mutant(), "shard"),
        ]);
        assert!(!r.should_fail(Some(90.0)));
        assert!(r.is_scoreless());
    }

    #[test]
    fn should_fail_empty_report_passes_threshold_gate() {
        // No mutants at all: N/A, not a failing gate.
        let r = report(vec![]);
        assert!(!r.should_fail(Some(90.0)));
        assert!(r.is_scoreless());
    }

    #[test]
    fn should_fail_ignores_survivors_when_score_above() {
        // 9 killed, 1 survived → 90%, threshold 80 → pass
        let mut outcomes: Vec<MutantOutcome> = (0..9)
            .map(|_| MutantOutcome::killed(make_mutant()))
            .collect();
        outcomes.push(MutantOutcome::survived(make_mutant()));
        let r = report(outcomes);
        assert!(!r.should_fail(Some(80.0)));
    }

    #[test]
    fn should_fail_passes_when_score_equals_threshold() {
        // 1 killed, 1 survived → 50.0%, threshold 50.0 → pass.
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        assert!(!r.should_fail(Some(50.0)));
    }

    #[test]
    fn should_fail_passes_at_boundary_when_score_rounds_to_threshold() {
        // 4 killed, 1 survived → 80.0%, threshold 80.0 → pass at boundary.
        // Guards against f64 drift where the printed score equals the
        // threshold but the raw comparison would fail.
        let mut outcomes: Vec<MutantOutcome> = (0..4)
            .map(|_| MutantOutcome::killed(make_mutant()))
            .collect();
        outcomes.push(MutantOutcome::survived(make_mutant()));
        let r = report(outcomes);
        assert!(!r.should_fail(Some(80.0)));
    }

    #[test]
    fn should_fail_honours_sub_decimal_threshold() {
        // 4 killed, 1 survived → 80.0% exactly. Threshold 80.04 must fail
        // (score strictly below threshold). Previously the threshold was
        // rounded to 80.0 and passed, silently shifting the user's bar by up
        // to 0.05 points.
        let mut outcomes: Vec<MutantOutcome> = (0..4)
            .map(|_| MutantOutcome::killed(make_mutant()))
            .collect();
        outcomes.push(MutantOutcome::survived(make_mutant()));
        let r = report(outcomes);
        assert!(r.should_fail(Some(80.04)));
    }

    #[test]
    fn round1_helper_rounds_to_one_decimal() {
        assert!((round1(79.9999) - 80.0).abs() < f64::EPSILON);
        assert!((round1(80.04) - 80.0).abs() < f64::EPSILON);
        assert!((round1(80.05) - 80.1).abs() < f64::EPSILON);
    }

    #[test]
    fn json_roundtrip() {
        let original = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        let s = serde_json::to_string(&original).unwrap();
        let parsed: Report = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed.counts().total(), 2);
        assert!(parsed.has_survivors());
    }

    #[test]
    fn skipped_by_filter_groups_and_sorts_by_count_desc() {
        let r = report(vec![
            MutantOutcome::skipped(make_mutant(), "operator"),
            MutantOutcome::skipped(make_mutant(), "operator"),
            MutantOutcome::skipped(make_mutant(), "operator"),
            MutantOutcome::skipped(make_mutant(), "parity"),
            MutantOutcome::skipped(make_mutant(), "parity"),
            MutantOutcome::skipped(make_mutant(), "experimental"),
            MutantOutcome::killed(make_mutant()),
        ]);
        let by = r.skipped_by_filter();
        assert_eq!(
            by,
            vec![
                ("operator".to_string(), 3),
                ("parity".to_string(), 2),
                ("experimental".to_string(), 1),
            ]
        );
    }

    #[test]
    fn summary_json_carries_skipped_by_filter_only_when_nonzero() {
        let r = report(vec![
            MutantOutcome::skipped(make_mutant(), "ty"),
            MutantOutcome::skipped(make_mutant(), "ty"),
            MutantOutcome::killed(make_mutant()),
        ]);
        let v = serde_json::to_value(r.summary()).unwrap();
        assert_eq!(v["skipped_by_filter"], serde_json::json!({"ty": 2}));
        let clean = report(vec![MutantOutcome::killed(make_mutant())]);
        let v = serde_json::to_value(clean.summary()).unwrap();
        assert!(v.get("skipped_by_filter").is_none());
    }

    #[test]
    fn skipped_by_filter_empty_when_nothing_skipped() {
        let r = report(vec![MutantOutcome::killed(make_mutant())]);
        assert!(r.skipped_by_filter().is_empty());
    }

    #[test]
    fn skipped_by_filter_ties_break_by_name() {
        // Equal counts must order deterministically (alphabetical) so the
        // summary line is stable across runs.
        let r = report(vec![
            MutantOutcome::skipped(make_mutant(), "ty"),
            MutantOutcome::skipped(make_mutant(), "coverage"),
        ]);
        let by = r.skipped_by_filter();
        assert_eq!(by[0].0, "coverage");
        assert_eq!(by[1].0, "ty");
    }

    #[test]
    fn json_output_carries_top_level_summary() {
        // 3 killed, 1 survived → 75.0%. An agent must read the score straight
        // from `summary` without counting outcomes itself.
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
            MutantOutcome::skipped(make_mutant(), "ty"),
        ]);
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        let summary = &v["summary"];
        assert_eq!(summary["mutation_score"], 75.0);
        assert_eq!(summary["total"], 5);
        assert_eq!(summary["killed"], 3);
        assert_eq!(summary["survived"], 1);
        assert_eq!(summary["skipped"], 1);
        // `outcomes` is still present and unchanged.
        assert_eq!(v["outcomes"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn report_with_summary_deserializes_back() {
        // The written form `{summary, outcomes}` must parse back into a
        // `Report` (summary ignored, outcomes authoritative) — proves callers
        // that re-load `last.json` aren't broken by the new field.
        let r = report(vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
        ]);
        let s = serde_json::to_string(&r).unwrap();
        assert!(
            s.contains("\"summary\""),
            "serialized form must include summary"
        );
        let parsed: Report = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed.counts().total(), 2);
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use crate::mutator::{Mutant, Operator};
    use ruff_text_size::TextRange;
    use std::path::PathBuf;

    /// Test-only helper: a stub `Mutant` used by writer tests.
    pub fn make_mutant() -> Mutant {
        Mutant {
            id: "id-1".into(),
            file: PathBuf::from("test.py"),
            operator: Operator::ArithOpSwap,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line: 2,
            stmt_line: 2,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    /// `a < b` survivors `>` and `>=`, as the visitor emits them: `>`
    /// subsumes `>=`, so they fold to one target.
    pub fn folded_pair() -> Vec<crate::report::MutantOutcome> {
        crate::mutator::visitor::collect(std::path::Path::new("t.py"), "if a < b:\n    pass\n")
            .unwrap()
            .into_iter()
            .filter(|m| m.site.is_some() && matches!(m.replacement.as_str(), ">" | ">="))
            .map(|m| crate::report::MutantOutcome::survived(std::sync::Arc::new(m)))
            .collect()
    }
}
