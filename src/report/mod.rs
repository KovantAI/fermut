//! Mutation report types and outputs.
//!
//! - `Report` / `Summary` (this file) — the run report and its gates.
//! - `outcome` — `MutantOutcome`, `Timing`, `Counts`, `OperatorStat`: verdicts and scoring.
//! - `writers` — one writer per output format (json, junit, html, markdown, human).
//! - `annotations` — GitHub Actions workflow-command emission.
//! - `diff` — unified-diff regeneration for survivors (used by `show` and HTML).

pub mod annotations;
pub mod diff;
pub mod env;
pub mod fold;
mod outcome;
pub mod suppressions;
pub mod writers;

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, Serializer};

pub use diff::unified_diff_for;
pub use outcome::{Counts, MutantOutcome, OperatorStat, Timing};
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

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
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

    /// Resolve a selector to exactly one outcome: a 1-based index, the full
    /// `mutant.id` or key (absolute or relative, see [`crate::mutator::Mutant::relative_key`]), or
    /// any substring of either key or id, or of the printed `describe()` row (so the
    /// `file:line@offset …` form shown in `run`/`show` works). A partial selector
    /// like `file:line@offset` can match several mutants when one offset hosts
    /// multiple operators — return an error listing the candidates rather than
    /// silently picking the first (which may be a *killed* mutant, poisoning an
    /// agent loop). An exact `id` match always wins and is never ambiguous.
    pub(crate) fn find(&self, target: &str) -> Result<&MutantOutcome> {
        let outcomes = &self.outcomes;
        anyhow::ensure!(!target.is_empty(), "missing mutant selector (index or id)");
        if let Ok(idx) = target.parse::<usize>() {
            if idx >= 1 {
                return outcomes
                    .get(idx - 1)
                    .ok_or_else(|| anyhow::anyhow!("no outcome at index {idx}"));
            }
        }
        // Exact id or key wins outright — unique by construction, never ambiguous.
        if let Some(o) = outcomes
            .iter()
            .find(|o| o.mutant().id == target || o.mutant().key == target)
        {
            return Ok(o);
        }
        // A relative key or id: the absolute one ends with a separator + it.
        let ends = |s: &str| {
            s.strip_suffix(target)
                .is_some_and(|head| head.ends_with(['/', '\\']))
        };
        let suffixed: Vec<&MutantOutcome> = outcomes
            .iter()
            .filter(|o| ends(&o.mutant().id) || ends(&o.mutant().key))
            .collect();
        if let [one] = suffixed.as_slice() {
            return Ok(one);
        }
        let matches: Vec<&MutantOutcome> = outcomes
            .iter()
            .filter(|o| {
                let m = o.mutant();
                m.id.contains(target) || m.key.contains(target) || m.describe().contains(target)
            })
            .collect();
        match matches.as_slice() {
            [] => Err(anyhow::anyhow!("no mutant matches `{target}`")),
            [one] => Ok(one),
            many => {
                let list = many
                    .iter()
                    .map(|o| format!("  {}  [{}]", o.mutant().id, o.status_label()))
                    .collect::<Vec<_>>()
                    .join("\n");
                Err(anyhow::anyhow!(
                    "selector `{target}` is ambiguous — {} mutants match (e.g. multiple operators \
                     at one offset):\n{list}\nPass the full mutant id or the outcome index.",
                    many.len()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::{Mutant, Operator};
    use ruff_text_size::TextRange;
    use std::path::PathBuf;
    use std::sync::Arc;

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
