//! `fermut run` — generate mutants, run the suite against each, report and
//! gate. This is the engine-facing command: it builds the runtime `Config`,
//! drives `engine::run` (or the `--watch` loop), writes every requested report
//! format, and decides the process exit code (`--fail-under`,
//! `--fail-on-regression`, `--no-fail`, and the scoreless/vacuous-100% guard).
//!
//! The config-shaping flags live in the shared [`crate::cli::RunConfigArgs`]
//! (flattened into [`RunArgs`] and handed to `build_config`); the report/gate
//! flags stay on [`RunArgs`] because the `run` arm consumes them directly.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;

use crate::cli::build_config::build_config;
use crate::cli::{Format, RunConfigArgs};
use crate::config::{Config, Selection};
use crate::filter::select::{TIME_BUDGET_FILTER, UNSELECTED_FILTER};
use crate::history::HistoryEntry;
use crate::report::{MutantOutcome, Report, ReportSinks};

/// `fermut run` argument struct (flattened into `Cmd::Run`).
#[derive(clap::Args, Debug)]
#[command(group(
    clap::ArgGroup::new("selection")
        .multiple(true)
        .args(["mutant", "status"])
        .conflicts_with_all([
            "watch",
            "shard",
            "mutants_from",
            "sample",
            "record_kill_sets",
            "only_dominators",
            "gradual",
            "trend",
            "fail_on_regression",
        ])
))]
pub(crate) struct RunArgs {
    /// Python source roots (package or module paths).
    /// Omitted: the config's `source_root`, else the current directory.
    #[arg(value_name = "PATH")]
    pub(crate) paths: Vec<PathBuf>,

    #[command(flatten)]
    pub(crate) cfg_args: RunConfigArgs,

    /// Emit GitHub Actions workflow-command annotations to stdout for
    /// each survivor / timeout / error. Auto-on when `GITHUB_ACTIONS=true`.
    #[arg(long)]
    pub(crate) annotate: bool,

    /// Watch the source root and the tests dir; re-run on every `.py`
    /// change, cancelling a pass a newer change made stale. Loops until
    /// interrupted with Ctrl+C.
    #[arg(long, conflicts_with = "gradual")]
    pub(crate) watch: bool,

    /// stdout output format.
    #[arg(long, value_enum, default_value_t = Format::Human)]
    pub(crate) format: Format,

    /// Also write JSON report to this path (consumed by `fermut show`).
    #[arg(long)]
    pub(crate) json: Option<PathBuf>,

    /// Also write JUnit XML report to this path.
    #[arg(long)]
    pub(crate) junit: Option<PathBuf>,

    /// Also write HTML report to this path.
    #[arg(long)]
    pub(crate) html: Option<PathBuf>,

    /// Also write a Markdown report (suitable for PR comments) to this path.
    #[arg(long)]
    pub(crate) markdown: Option<PathBuf>,

    /// Also write a Stryker `mutation-testing-elements` JSON report (schema
    /// 2), viewable in any mutation-testing-elements viewer. Embeds the full
    /// source of every mutated file.
    #[arg(long, value_name = "PATH")]
    pub(crate) stryker: Option<PathBuf>,

    /// Also write a GitLab Code Quality JSON report: survived and errored
    /// mutants as issues for `artifacts:reports:codequality`.
    #[arg(long, value_name = "PATH")]
    pub(crate) codequality: Option<PathBuf>,

    /// Also write a SARIF 2.1.0 report: survived and errored mutants as
    /// results, for GitHub code scanning and IDE SARIF viewers.
    #[arg(long, value_name = "PATH")]
    pub(crate) sarif: Option<PathBuf>,

    /// Include a compact trend block (sparkline + delta vs previous
    /// run) at the top of the Markdown report. Reads prior entries
    /// from the history log; no-op when there's no prior history or
    /// `--markdown` isn't set.
    #[arg(long)]
    pub(crate) trend: bool,

    /// Restrict the markdown trend block's "previous run" lookup to
    /// entries recorded on this branch. Useful in CI where the cache
    /// restores main-branch history into a PR build — pin to `main`
    /// so the trend compares against main, not against another PR.
    #[arg(long, value_name = "NAME", requires = "trend")]
    pub(crate) trend_branch: Option<String>,

    /// Exit non-zero if the mutation score dropped more than this
    /// many points vs the most recent prior run on the same git
    /// branch. Requires history (will warn + exit non-zero when
    /// `--no-history` is in effect). Ignored in `--watch` mode.
    #[arg(long, value_name = "PTS")]
    pub(crate) fail_on_regression: Option<f64>,

    /// Never exit non-zero because of the mutation result — write every
    /// report and exit 0 even with survivors. For runs that only produce a
    /// report (a trend shard, a dashboard feed) where the mutants exist to
    /// be recorded, not to gate. Replaces the `--fail-under 0` idiom.
    /// Mutually exclusive with the gate flags. Note this also suppresses
    /// the exit for a scoreless/all-errored run (the vacuous-100% guard):
    /// the broken run is reported as N/A but still exits 0, so pair a
    /// report-only shard with a separate gated step if you need to catch a
    /// suite that errors under mutation.
    #[arg(long, conflicts_with_all = ["fail_under", "fail_on_regression"])]
    pub(crate) no_fail: bool,

    /// Test only the mutants this selects; every other one is skipped as
    /// `unselected`. Repeatable. An exact id (`src/m.py@120:boundary-shift:<=-><`),
    /// a def-relative id (`src/m.py::bar@12:boundary-shift:<=-><`), a glob over
    /// either, else a substring of either or of the printed row; a number is
    /// the N-th outcome of `.fermut/last.json` (as in `show N`). Selected
    /// mutants always run (no cache lookup), the verdicts are spliced into
    /// `last.json`, and no history is recorded. `--json` and the other report
    /// flags get this run's report only.
    #[arg(long = "mutant", value_name = "SEL")]
    pub(crate) mutant: Vec<String>,

    /// Re-run every mutant `.fermut/last.json` recorded with this status.
    /// Repeatable; combines with `--mutant`.
    #[arg(long, value_name = "STATUS", value_parser = [
        "survived", "killed", "timeout", "timed_out", "error", "skipped", "equivalent",
    ])]
    pub(crate) status: Vec<String>,

    /// Run the selection N times and report each mutant's tally. A mutant
    /// whose verdict changed between runs is recorded as `error` and the run
    /// exits 1. Needs `--mutant` or `--status`.
    #[arg(long, value_name = "N", requires = "selection",
          value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) repeat: Option<u32>,

    /// Keep the copies of the project the selected mutants ran in (and the
    /// schemata template's) instead of deleting them, and print their paths,
    /// to rerun a test by hand where fermut ran it. Needs `--mutant` or
    /// `--status`.
    #[arg(long, requires = "selection")]
    pub(crate) keep_mirror: bool,
}

/// Every `fermut run` flag, mirrored from the `Cmd::Run` clap variant. The
/// config-building flags are grouped in the flattened [`RunConfigArgs`]; the
/// dispatch arm destructures `Cmd::Run` straight into this struct.
#[derive(Debug)]
pub struct RunOpts {
    pub paths: Vec<PathBuf>,
    pub cfg_args: RunConfigArgs,
    pub annotate: bool,
    pub watch: bool,
    pub format: Format,
    pub sinks: ReportSinks,
    pub trend: bool,
    pub trend_branch: Option<String>,
    pub fail_on_regression: Option<f64>,
    pub no_fail: bool,
    pub mutant: Vec<String>,
    pub status: Vec<String>,
    pub repeat: Option<u32>,
    pub keep_mirror: bool,
}

impl From<RunArgs> for RunOpts {
    fn from(a: RunArgs) -> Self {
        let RunArgs {
            paths,
            cfg_args,
            annotate,
            watch,
            format,
            json,
            junit,
            html,
            markdown,
            stryker,
            codequality,
            sarif,
            trend,
            trend_branch,
            fail_on_regression,
            no_fail,
            mutant,
            status,
            repeat,
            keep_mirror,
        } = a;
        RunOpts {
            paths,
            cfg_args,
            annotate,
            watch,
            format,
            sinks: ReportSinks {
                json,
                junit,
                html,
                markdown,
                stryker,
                codequality,
                sarif,
            },
            trend,
            trend_branch,
            fail_on_regression,
            no_fail,
            mutant,
            status,
            repeat,
            keep_mirror,
        }
    }
}

/// A `--watch` pass's config: rebuilt so coverage refreshes after edits, but
/// testing the same mutants as the first pass.
fn rebuild(paths: &[PathBuf], args: &RunConfigArgs, select: &Option<Selection>) -> Result<Config> {
    let mut c = build_config(paths.to_vec(), args.clone())?;
    c.select.clone_from(select);
    Ok(c)
}

#[expect(
    clippy::too_many_lines,
    reason = "predates the limit; split it when next changing it"
)]
pub fn run(opts: RunOpts) -> Result<()> {
    let RunOpts {
        paths,
        cfg_args,
        annotate,
        watch,
        format,
        sinks,
        trend,
        trend_branch,
        fail_on_regression,
        no_fail,
        mutant,
        status,
        repeat,
        keep_mirror,
    } = opts;
    // `--watch` rebuilds the config per pass, so coverage refreshes after edits.
    let rebuild_args = watch.then(|| (paths.clone(), cfg_args.clone()));
    let mut cfg = build_config(paths, cfg_args)?;
    let want_annotations = annotate || std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
    let fmt = format.into();
    let last_report = crate::cli::last_report_path(&cfg.source_root);
    let project_root =
        crate::util::project_root(&cfg.source_root).unwrap_or_else(|| cfg.source_root.clone());
    let prev = apply_selection(&mut cfg, mutant, &status, &last_report)?;
    if let Some(sel) = cfg.select.as_mut() {
        sel.keep_mirror = keep_mirror;
    }
    let selected = cfg.select.is_some();
    let human = matches!(format, Format::Human);
    // The closure receives the *prior* history (entries that
    // existed before this run started) so the markdown trend
    // block plots "this run vs every earlier run" without
    // depending on whether `engine::run`'s append to the
    // history file succeeded. Append can silently fail on
    // read-only filesystems or full disks; the caller is
    // responsible for handing us the snapshot.
    let on_report = move |report: &Report, prior: &[HistoryEntry]| -> Result<()> {
        report.print(fmt);
        if selected && human {
            for line in selection_lines(report, prev.as_ref()) {
                println!("{line}");
            }
        }
        if want_annotations {
            report.print_github_annotations();
        }
        // Always kept, so `show` / `next` / `explain` work without `--json`
        // (the `mutmut results` workflow). Best-effort: a read-only tree
        // mustn't fail the run.
        let written = if selected {
            write_spliced(&last_report, report, prev.clone())
        } else {
            report.write_json(&last_report)
        };
        if let Err(e) = written {
            tracing::warn!("could not write {}: {e:#}", last_report.display());
        }
        if let Some(p) = &sinks.json {
            report.write_json(p)?;
        }
        if let Some(p) = &sinks.junit {
            report.write_junit(p)?;
        }
        if let Some(p) = &sinks.html {
            report.write_html(p)?;
        }
        if let Some(p) = &sinks.stryker {
            report.write_stryker(p, &project_root, cfg.stryker_thresholds)?;
        }
        if let Some(p) = &sinks.codequality {
            report.write_codequality(p, &project_root)?;
        }
        if let Some(p) = &sinks.sarif {
            report.write_sarif(p, &project_root)?;
        }
        if let Some(p) = &sinks.markdown {
            if trend {
                let filtered: Vec<HistoryEntry> = match &trend_branch {
                    Some(b) => prior
                        .iter()
                        .filter(|e| e.git_branch.as_deref() == Some(b.as_str()))
                        .cloned()
                        .collect(),
                    None => prior.to_vec(),
                };
                report.write_markdown_with_history(p, &filtered)?;
            } else {
                report.write_markdown(p)?;
            }
        }
        Ok(())
    };
    if let Some((paths, args)) = rebuild_args {
        let select = cfg.select.clone();
        crate::cli::watch::watch_loop(&cfg, || rebuild(&paths, &args, &select), on_report)
    } else {
        let prior_snapshot = if cfg.sidecars.history {
            crate::history::load(&cfg.sidecars.history_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let (report, current_entry, flipped) = match repeat {
            Some(n) if n > 1 => {
                // No cache writes: a flipping verdict must not be stored as
                // whichever run happened to come last. Selected mutants skip
                // the lookup anyway, so this only drops the write.
                let mut repeat_cfg = cfg.clone();
                repeat_cfg.sidecars.cache = false;
                let runs = (0..n)
                    .map(|_| crate::engine::run(&repeat_cfg).map(|(r, _)| r))
                    .collect::<Result<Vec<_>>>()?;
                let (report, lines, flipped) = combine_repeats(runs);
                if human {
                    for line in lines {
                        println!("{line}");
                    }
                }
                (report, None, flipped)
            }
            _ => {
                let (report, entry) = crate::engine::run(&cfg)?;
                (report, entry, 0)
            }
        };
        on_report(&report, &prior_snapshot)?;
        for dir in crate::runner::kept_mirrors() {
            eprintln!("kept mirror: {}", dir.display());
        }
        if let Some(note) = &cfg.coverage.note {
            eprintln!("note: {note}");
        }
        let mut gate_failed = false;
        if flipped > 0 {
            eprintln!(
                "{flipped} mutant(s) changed verdict across {} runs: recorded as `error`",
                repeat.unwrap_or(1)
            );
            gate_failed = true;
        }
        // `--only-dominators`: an inferred kill that didn't reproduce means
        // the recorded kill-sets are stale, so every other inference this run
        // is suspect too. The bad ones were re-run; fail so it gets noticed.
        if report.inferred_audit_failures > 0 {
            eprintln!(
                "{} inferred kill(s) did not reproduce against their killing test: \
                 .fermut/dominators.json is stale. Re-record kill-sets \
                 (`--record-kill-sets`) and re-run `fermut subsume`.",
                report.inferred_audit_failures
            );
            gate_failed = true;
        }
        if let Some(threshold) = fail_on_regression {
            if !cfg.sidecars.history {
                eprintln!(
                    "--fail-on-regression needs history enabled \
                     (currently --no-history)"
                );
                gate_failed = true;
            } else if let Some(current) = current_entry.as_ref() {
                if current.partial {
                    // A `--max-time` run truncated by the budget
                    // scored a nondeterministic subset, so it can't
                    // anchor a regression comparison — `regression_
                    // against` excludes it. Say so, or a green gate
                    // reads as "no regression" when it's really "not
                    // evaluated".
                    eprintln!(
                        "--fail-on-regression skipped: this run hit the --max-time \
                         budget and scored a partial subset (not comparable). Run \
                         without --max-time to gate on regression."
                    );
                }
                // Reload post-run so concurrent writers (e.g.
                // parallel `--shard` workers) become visible,
                // then compare against the in-memory current
                // entry — never against `entries.last()`,
                // which is the *previous* run when our own
                // append silently failed.
                let prior_now = load_prior_excluding(&cfg.sidecars.history_path, current);
                if let Some(drop) = crate::history::regression_against(&prior_now, current) {
                    if drop > threshold {
                        eprintln!(
                            "mutation score regressed by {drop:.1} pts \
                             (threshold {threshold:.1})"
                        );
                        gate_failed = true;
                    }
                }
            }
        }
        eprint!("{}", suppressions_note(&report));
        // A zero-denominator run has no score. Say so, so a green
        // gate is never mistaken for a genuine 100% (an all-errored
        // run fails below; nothing-to-score with no errors passes as
        // a legitimate N/A). Under `--no-fail` the exit is suppressed
        // regardless, so the errored case reports N/A too — claiming
        // "the gate fails" would contradict the exit-0 that follows.
        if report.is_scoreless() {
            eprintln!("{}", scoreless_note(&report, no_fail));
        }
        // `--no-fail`: the run exists to produce a report, not to
        // gate. Conflicts with the gate flags at the parser, so
        // `gate_failed` is always false here; the guard is explicit
        // so the intent survives a future flag that sets it.
        if gate_exits_nonzero(no_fail, report.should_fail(cfg.fail_under), gate_failed) {
            std::process::exit(1);
        }
        Ok(())
    }
}

/// `--mutant`/`--status` into `cfg.select`, with history off: a hand-picked
/// subset is no score to trend. A number becomes the id of that outcome in
/// `last`, and a status the ids of every outcome `last` recorded with it.
/// Returns the last report, when it reads: the run splices its verdicts into
/// it and prints each one against it.
pub(crate) fn apply_selection(
    cfg: &mut Config,
    mutants: Vec<String>,
    statuses: &[String],
    last: &Path,
) -> Result<Option<Report>> {
    if mutants.is_empty() && statuses.is_empty() {
        return Ok(None);
    }
    let prev = crate::report::load(last).ok();
    let need = || {
        prev.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "no readable report at {}: run `fermut run` once first",
                last.display()
            )
        })
    };
    let root = crate::util::root::resolve_root(&cfg.source_root);
    let mut sel = Selection::default();
    for s in mutants {
        if s.parse::<usize>().is_ok() {
            let o = need()?.find(&s)?;
            let id = o.mutant().relative_key(&root);
            eprintln!("--mutant {s}: {id}");
            sel.selectors.push(id);
        } else {
            sel.selectors.push(s);
        }
    }
    for status in statuses {
        let label = if status == "timed_out" {
            "timeout"
        } else {
            status
        };
        sel.ids.extend(
            need()?
                .outcomes
                .iter()
                .filter(|o| o.status_label() == label)
                .map(|o| o.mutant().relative_key(&root)),
        );
    }
    anyhow::ensure!(
        !sel.selectors.is_empty() || !sel.ids.is_empty(),
        "no mutant in {} has status {}",
        last.display(),
        statuses.join(" or ")
    );
    cfg.select = Some(sel);
    cfg.sidecars.history = false;
    Ok(prev)
}

/// Write `run` (a selected run) to `path` spliced into `prev`; this run's
/// report alone, with a note, when there's no comparable previous report.
pub(crate) fn write_spliced(path: &Path, run: &Report, prev: Option<Report>) -> Result<()> {
    match prev.and_then(|p| Report::splice(p, run)) {
        Some(spliced) => spliced.write_json(path),
        None => {
            eprintln!(
                "note: no comparable previous report: {} now holds only the re-run mutants",
                path.display()
            );
            run.write_json(path)
        }
    }
}

fn is_unselected(o: &MutantOutcome) -> bool {
    matches!(o, MutantOutcome::Skipped { filter, .. } if filter == UNSELECTED_FILTER)
}

/// One row per selected mutant: its verdict, after the previous one when it
/// changed (`survived → killed`), the answer to "did my test kill it".
fn selection_lines(run: &Report, prev: Option<&Report>) -> Vec<String> {
    let before: HashMap<&str, &str> = prev
        .map(|p| {
            p.outcomes
                .iter()
                .map(|o| (o.mutant().key_or_id(), o.status_label()))
                .collect()
        })
        .unwrap_or_default();
    run.outcomes
        .iter()
        .filter(|o| !is_unselected(o))
        .map(|o| {
            let now = o.status_label();
            match before.get(o.mutant().key_or_id()) {
                Some(&was) if was != now => format!("{}  {was} → {now}", o.mutant().describe()),
                _ => format!("{}  {now}", o.mutant().describe()),
            }
        })
        .collect()
}

/// `--repeat N`: fold N reports of the same selection into one. A mutant
/// keeps its verdict only when every run agreed; otherwise it becomes an
/// `error` naming the split, so a flaky verdict counts as neither a kill nor
/// a survivor. Returns the report, one tally row per mutant, and how many
/// flipped.
fn combine_repeats(mut runs: Vec<Report>) -> (Report, Vec<String>, usize) {
    let n = runs.len();
    let mut tallies: HashMap<String, Vec<(&'static str, usize)>> = HashMap::new();
    for o in runs.iter().flat_map(|r| &r.outcomes) {
        if is_unselected(o) {
            continue;
        }
        let t = tallies.entry(o.mutant().id.clone()).or_default();
        match t.iter_mut().find(|(l, _)| *l == o.status_label()) {
            Some((_, c)) => *c += 1,
            None => t.push((o.status_label(), 1)),
        }
    }
    let mut report = runs.pop().expect("--repeat runs at least once");
    let (mut lines, mut flipped) = (Vec::new(), 0);
    for o in &mut report.outcomes {
        let Some(t) = tallies.get_mut(&o.mutant().id) else {
            continue;
        };
        t.sort_by_key(|a| std::cmp::Reverse(a.1));
        let tally = t
            .iter()
            .map(|(l, c)| format!("{l} {c}/{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let row = format!("{}  {tally}", o.mutant().describe());
        if t.len() > 1 {
            flipped += 1;
            let split = t
                .iter()
                .map(|(l, c)| format!("{l} {c}"))
                .collect::<Vec<_>>()
                .join(", ");
            *o = MutantOutcome::error(
                o.mutant_mut().clone(),
                format!("verdict flipped across {n} runs: {split}"),
            );
            lines.push(format!("{row}  ← flaky"));
        } else {
            lines.push(row);
        }
    }
    (report, lines, flipped)
}

/// Load history from disk and drop the tail entry if it is the run we
/// just finished. When append succeeded the tail equals `current` and is
/// stripped; when it failed the tail is some earlier run and stays in
/// the prior window. Either way the returned slice never includes
/// `current`, so [`crate::history::regression_against`] sees a clean
/// "everything before this run" view.
fn load_prior_excluding(path: &Path, current: &HistoryEntry) -> Vec<HistoryEntry> {
    let mut prior = crate::history::load(path).unwrap_or_default();
    if prior.last().map(|e| same_run(e, current)).unwrap_or(false) {
        prior.pop();
    }
    prior
}

/// Whether `fermut run` should exit non-zero after producing its report.
/// `--no-fail` suppresses the exit unconditionally — the run existed to
/// produce a report, not to gate — otherwise the run fails if the mutation
/// result is below the bar (`result_fails`) or a regression gate tripped
/// (`gate_failed`). Extracted so the gate decision is unit-testable without a
/// live pytest run.
fn gate_exits_nonzero(no_fail: bool, result_fails: bool, gate_failed: bool) -> bool {
    !no_fail && (result_fails || gate_failed)
}

/// The suppressions this diff adds, for stderr (backticks are Markdown-only);
/// empty when there are none.
fn suppressions_note(report: &Report) -> String {
    if report.suppressions.is_empty() {
        return String::new();
    }
    let mut note =
        "suppressions this diff adds (each can raise the score without a test):\n".to_string();
    for s in &report.suppressions {
        note.push_str(&format!("  {}\n", s.replace('`', "")));
    }
    note
}

/// Human note for a scoreless (zero-denominator) run — its score is undefined
/// (N/A), never a vacuous 100%. Distinguishes the causes so the message is
/// actionable: all-errored (which fails the gate unless `--no-fail`), a
/// `--max-time` budget that expired before any mutant ran, or a genuinely
/// empty scope. Pure so the branch selection is unit-tested.
fn scoreless_note(report: &Report, no_fail: bool) -> String {
    let errored = report.counts().errored;
    if errored > 0 && !no_fail {
        format!(
            "no mutants scored: {errored} errored, so the score is \
             undefined (not 100%) and the gate fails"
        )
    } else if errored > 0 {
        format!(
            "no mutants scored: {errored} errored, so the score is \
             undefined (not 100%) — reported N/A, exit suppressed by --no-fail"
        )
    } else if let Some((_, n)) = report
        .skipped_by_filter()
        .into_iter()
        .find(|(f, _)| f == TIME_BUDGET_FILTER)
    {
        // The budget expired before any mutant was scored — distinct from an
        // empty scope; say so rather than claiming "nothing to mutate".
        format!(
            "no mutants scored: --max-time budget expired before any mutant \
             ran ({n} skipped/`time-budget`) — mutation score N/A (not 100%)"
        )
    } else {
        "no mutants scored: nothing to mutate in scope — \
         mutation score N/A (not 100%)"
            .to_string()
    }
}

/// Two entries describe the same run when the identifying fields the
/// engine writes — timestamp, git sha, mutation score — all match.
/// Exact match because the engine constructs both sides from the same
/// `Report` and `Instant` window; serde round-tripping preserves bits.
fn same_run(a: &HistoryEntry, b: &HistoryEntry) -> bool {
    a.timestamp == b.timestamp
        && a.git_sha == b.git_sha
        && a.mutation_score.to_bits() == b.mutation_score.to_bits()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_fail_suppresses_every_gate_exit() {
        // Whatever the result/regression state, --no-fail exits 0.
        for result_fails in [false, true] {
            for gate_failed in [false, true] {
                assert!(
                    !gate_exits_nonzero(true, result_fails, gate_failed),
                    "no_fail must suppress exit (result_fails={result_fails}, gate_failed={gate_failed})"
                );
            }
        }
    }

    #[test]
    fn without_no_fail_a_failing_result_or_gate_exits_nonzero() {
        assert!(!gate_exits_nonzero(false, false, false), "clean run passes");
        assert!(
            gate_exits_nonzero(false, true, false),
            "survivors/threshold fail"
        );
        assert!(
            gate_exits_nonzero(false, false, true),
            "regression gate fails"
        );
        assert!(gate_exits_nonzero(false, true, true), "both fail");
    }

    fn scoreless_mutant(id: &str) -> crate::mutator::Mutant {
        use crate::mutator::{Mutant, Operator};
        use ruff_text_size::TextRange;
        Mutant {
            id: id.into(),
            file: PathBuf::from("a.py"),
            operator: Operator::ArithOpSwap,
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

    #[test]
    fn scoreless_note_flags_time_budget_exhaustion() {
        use crate::report::MutantOutcome;
        // Budget expired before any mutant ran: every mutant is a time-budget
        // skip, no errors. The note must name the budget, not "nothing to
        // mutate".
        let report = Report::new(vec![
            MutantOutcome::skipped(scoreless_mutant("a"), TIME_BUDGET_FILTER),
            MutantOutcome::skipped(scoreless_mutant("b"), TIME_BUDGET_FILTER),
        ]);
        let note = scoreless_note(&report, false);
        assert!(note.contains("--max-time budget expired"), "got: {note}");
        assert!(note.contains("2 skipped"), "reports the count: {note}");
        assert!(!note.contains("nothing to mutate"));
    }

    #[test]
    fn suppressions_note_lists_each_without_backticks() {
        let mut r = Report::new(vec![]);
        assert_eq!(suppressions_note(&r), "");
        r.suppressions = vec!["`fermut.toml`: `fail_under` `90` → `80`".into()];
        assert_eq!(
            suppressions_note(&r),
            "suppressions this diff adds (each can raise the score without a test):\n  \
             fermut.toml: fail_under 90 → 80\n"
        );
    }

    #[test]
    fn scoreless_note_empty_scope_vs_errored() {
        use crate::report::MutantOutcome;
        // No mutants at all → empty scope wording.
        let empty = Report::new(vec![]);
        assert!(scoreless_note(&empty, false).contains("nothing to mutate in scope"));

        // All errored, gate live → the gate-fails wording.
        let errored = Report::new(vec![MutantOutcome::error(
            scoreless_mutant("e"),
            "boom".into(),
        )]);
        assert!(scoreless_note(&errored, false).contains("and the gate fails"));
        // Same run under --no-fail → exit-suppressed wording, never "gate fails".
        let note = scoreless_note(&errored, true);
        assert!(note.contains("exit suppressed by --no-fail"));
        assert!(!note.contains("and the gate fails"));
    }

    fn named(id: &str) -> crate::mutator::Mutant {
        crate::mutator::Mutant {
            id: format!("/p/{id}"),
            file: PathBuf::from("/p/a.py"),
            ..scoreless_mutant(id)
        }
    }

    #[test]
    fn apply_selection_resolves_indexes_and_statuses_and_turns_history_off() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        let cfg = || build_config(Some(root.clone()), RunConfigArgs::default()).unwrap();
        let last = root.join("last.json");
        // No report yet: a plain selector is fine, an index or status isn't.
        let err = apply_selection(&mut cfg(), vec!["2".into()], &[], &last).unwrap_err();
        assert!(
            err.to_string().contains("run `fermut run` once first"),
            "{err}"
        );
        assert!(apply_selection(&mut cfg(), vec![], &["survived".into()], &last).is_err());
        assert!(apply_selection(&mut cfg(), vec!["a.py".into()], &[], &last)
            .unwrap()
            .is_none());

        let at = |id: &str| crate::mutator::Mutant {
            id: root.join(id).display().to_string(),
            file: root.join("a.py"),
            ..scoreless_mutant(id)
        };
        Report::new(vec![
            MutantOutcome::killed(at("a.py@1:k")),
            MutantOutcome::survived(at("a.py@2:s")),
            MutantOutcome::timed_out(at("a.py@3:t")),
        ])
        .write_json(&last)
        .unwrap();
        let mut c = cfg();
        assert!(c.sidecars.history);
        let prev = apply_selection(
            &mut c,
            vec!["1".into(), "glob*".into()],
            &["survived".into(), "timed_out".into()],
            &last,
        )
        .unwrap();
        assert!(prev.is_some());
        assert!(!c.sidecars.history, "a selected run records no history");
        let sel = c.select.unwrap();
        assert_eq!(sel.selectors, ["a.py@1:k", "glob*"], "index → relative id");
        assert_eq!(
            sel.ids,
            std::collections::HashSet::from(["a.py@2:s".to_string(), "a.py@3:t".to_string()])
        );
        // A status nothing has is an error, not an empty run.
        assert!(apply_selection(&mut cfg(), vec![], &["error".into()], &last).is_err());
    }

    #[test]
    fn combine_repeats_keeps_agreed_verdicts_and_errors_flips() {
        let run = |second: MutantOutcome| {
            Report::new(vec![
                MutantOutcome::killed(named("steady")),
                second,
                MutantOutcome::skipped(named("other"), UNSELECTED_FILTER),
            ])
        };
        let mut runs: Vec<Report> = (0..9)
            .map(|_| run(MutantOutcome::killed(named("flaky"))))
            .collect();
        runs.push(run(MutantOutcome::survived(named("flaky"))));
        let (report, lines, flipped) = combine_repeats(runs);
        assert_eq!(flipped, 1);
        assert_eq!(report.outcomes[0].status_label(), "killed");
        match &report.outcomes[1] {
            MutantOutcome::Error { message, .. } => {
                assert_eq!(
                    message,
                    "verdict flipped across 10 runs: killed 9, survived 1"
                )
            }
            o => panic!("expected error, got {}", o.status_label()),
        }
        assert_eq!(report.outcomes[2].status_label(), "skipped");
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("killed 10/10"), "{}", lines[0]);
        assert!(
            lines[1].ends_with("killed 9/10, survived 1/10  ← flaky"),
            "{}",
            lines[1]
        );

        let (_, _, flipped) = combine_repeats(vec![run(MutantOutcome::survived(named("x")))]);
        assert_eq!(flipped, 0);
    }

    #[test]
    fn selection_lines_show_the_previous_verdict_when_it_changed() {
        let prev = Report::new(vec![
            MutantOutcome::survived(named("a")),
            MutantOutcome::killed(named("b")),
        ]);
        let run = Report::new(vec![
            MutantOutcome::killed(named("a")),
            MutantOutcome::killed(named("b")),
            MutantOutcome::skipped(named("c"), UNSELECTED_FILTER),
        ]);
        let lines = selection_lines(&run, Some(&prev));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("  survived → killed"), "{}", lines[0]);
        assert!(lines[1].ends_with("`  killed"), "{}", lines[1]);
    }

    fn hist_entry(ts: &str, sha: Option<&str>, score: f64) -> HistoryEntry {
        let mut e: HistoryEntry = serde_json::from_value(serde_json::json!({
            "timestamp": ts, "mutation_score": score, "killed": 1,
            "survived": 0, "timed_out": 0, "skipped": 0, "errored": 0
        }))
        .unwrap();
        e.git_sha = sha.map(str::to_string);
        e
    }

    #[test]
    fn same_run_requires_timestamp_sha_and_exact_score() {
        let a = hist_entry("t1", Some("abc"), 80.0);
        assert!(same_run(&a, &a.clone()));
        assert!(!same_run(&a, &hist_entry("t2", Some("abc"), 80.0)));
        assert!(!same_run(&a, &hist_entry("t1", Some("def"), 80.0)));
        assert!(!same_run(&a, &hist_entry("t1", None, 80.0)));
        assert!(!same_run(&a, &hist_entry("t1", Some("abc"), 80.000_001)));
    }

    #[test]
    fn load_prior_excluding_strips_only_a_matching_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("history.jsonl");
        let older = hist_entry("t1", None, 70.0);
        let current = hist_entry("t2", None, 80.0);
        crate::history::append(&p, &older).unwrap();
        // Append failed: the tail is an earlier run and stays in the window.
        let prior = load_prior_excluding(&p, &current);
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].timestamp, "t1");
        // Append succeeded: the tail is this run and is dropped.
        crate::history::append(&p, &current).unwrap();
        let prior = load_prior_excluding(&p, &current);
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].timestamp, "t1");
        // Missing history file → empty window, not an error.
        assert!(load_prior_excluding(&tmp.path().join("nope.jsonl"), &current).is_empty());
    }

    fn run_opts(root: &Path, no_history: bool) -> RunOpts {
        RunOpts {
            paths: vec![root.to_path_buf()],
            cfg_args: RunConfigArgs {
                tests: Some(root.join("tests")),
                jobs: Some(1),
                timeout: Some(30),
                history_path: Some(root.join("history.jsonl")),
                no_history,
                ..Default::default()
            },
            annotate: true,
            watch: false,
            format: Format::Json,
            sinks: ReportSinks {
                json: Some(root.join("out/r.json")),
                junit: Some(root.join("out/r.xml")),
                html: Some(root.join("out/r.html")),
                markdown: Some(root.join("out/r.md")),
                stryker: Some(root.join("out/r.stryker.json")),
                codequality: Some(root.join("out/r.cq.json")),
                sarif: Some(root.join("out/r.sarif")),
            },
            trend: true,
            trend_branch: Some("main".into()),
            fail_on_regression: Some(0.0),
            // Keeps the regression gate from calling process::exit in-test.
            no_fail: true,
            mutant: Vec::new(),
            status: Vec::new(),
            repeat: None,
            keep_mirror: false,
        }
    }

    /// `adult` is tested; `double` is not, so a run has survivors and a
    /// score below 100.
    fn calc_project(root: &Path) {
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        std::fs::write(
            root.join("calc.py"),
            "def adult(x):\n    return x >= 18\n\ndef double(x):\n    return x * 2\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(
            root.join("tests/test_calc.py"),
            "from calc import adult\n\ndef test_adult():\n    assert adult(18)\n    assert not adult(17)\n",
        )
        .unwrap();
    }

    #[test]
    #[ignore = "requires pytest on PATH"]
    fn repeat_in_human_format_survives_unwritable_last_report() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        calc_project(root);
        // A directory where `.fermut/last.json` goes: that write is
        // best-effort, so the run must still succeed and write its sinks.
        std::fs::create_dir_all(root.join(".fermut/last.json")).unwrap();
        let mut opts = run_opts(root, true);
        opts.format = Format::Human;
        opts.repeat = Some(2);
        opts.fail_on_regression = None;
        run(opts).unwrap();
        assert!(root.join(".fermut/last.json").is_dir());
        let report = crate::report::load(&root.join("out/r.json")).unwrap();
        // Both verdicts agree across repeats: no flake turned into an error.
        assert_eq!(report.counts().errored, 0);
        assert!(report.counts().killed > 0 && report.counts().survived > 0);
    }

    #[test]
    #[ignore = "requires pytest on PATH"]
    fn run_writes_every_sink_and_evaluates_regression_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        calc_project(root);

        run(run_opts(root, false)).unwrap();
        for f in ["r.json", "r.xml", "r.html", "r.md"] {
            assert!(root.join("out").join(f).is_file(), "{f} written");
        }
        let report = crate::report::load(&root.join("out/r.json")).unwrap();
        assert!(report.counts().survived > 0, "double() survivors expected");
        let hist = root.join("history.jsonl");
        let first = crate::history::load(&hist).unwrap();
        assert_eq!(first.len(), 1);

        // Rewrite the anchor as a perfect run so the second run regresses
        // against it; `--no-fail` keeps the tripped gate from exiting.
        let mut perfect = first[0].clone();
        perfect.mutation_score = 100.0;
        perfect.timestamp = "2000-01-01T00:00:00Z".into();
        std::fs::write(
            &hist,
            format!("{}\n", serde_json::to_string(&perfect).unwrap()),
        )
        .unwrap();
        // Plain markdown (no trend block) on this run.
        let mut opts = run_opts(root, false);
        opts.trend = false;
        opts.trend_branch = None;
        run(opts).unwrap();
        let after = crate::history::load(&hist).unwrap();
        assert_eq!(after.len(), 2);
        assert!(crate::history::regression_against(&after[..1], &after[1]).unwrap() > 0.0);

        // --no-history: the regression gate can't evaluate and nothing is
        // appended.
        // Trend block over all branches this time.
        let mut opts = run_opts(root, true);
        opts.trend_branch = None;
        run(opts).unwrap();
        assert_eq!(crate::history::load(&hist).unwrap().len(), 2);
    }

    #[test]
    fn watch_rebuild_keeps_first_pass_selection() {
        let tmp = tempfile::tempdir().unwrap();
        calc_project(tmp.path());
        let args = run_opts(tmp.path(), true).cfg_args;
        let path = [tmp.path().to_path_buf()];
        let select = Some(Selection {
            selectors: vec!["calc.py*".into()],
            ..Default::default()
        });
        let cfg = rebuild(&path, &args, &select).unwrap();
        assert_eq!(cfg.select.unwrap().selectors, ["calc.py*"]);
        assert!(rebuild(&path, &args, &None).unwrap().select.is_none());
        // A config that no longer builds is an error, not a stale config.
        std::fs::write(tmp.path().join("fermut.toml"), "jobs = \"x\"").unwrap();
        assert!(rebuild(&path, &args, &select).is_err());
    }

    /// Linux only: inotify doesn't replay the just-written project (FSEvents
    /// can), which would cancel the first pass and loop forever.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires pytest on PATH"]
    fn watch_returns_first_pass_handler_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        calc_project(root);
        let mut opts = run_opts(root, true);
        opts.watch = true;
        // The JSON sink is a directory: writing it fails the first pass's
        // handler, which ends the watch instead of looping.
        std::fs::create_dir_all(root.join("out/r.json")).unwrap();
        let err = run(opts).unwrap_err();
        assert!(format!("{err:#}").contains("r.json"), "got: {err:#}");
    }

    fn entry(ts: &str, score: f64) -> HistoryEntry {
        let mut e = HistoryEntry::from_outcomes(
            &[crate::report::MutantOutcome::killed(scoreless_mutant("k"))],
            &[],
            Path::new("."),
            None,
            None,
        );
        e.timestamp = ts.into();
        e.mutation_score = score;
        e
    }

    #[test]
    fn same_run_matches_on_timestamp_sha_and_score_bits() {
        let a = entry("t1", 50.0);
        assert!(same_run(&a, &a.clone()));
        assert!(!same_run(&a, &entry("t2", 50.0)));
        assert!(!same_run(&a, &entry("t1", 50.5)));
        let mut other_sha = a.clone();
        other_sha.git_sha = Some("deadbeef".into());
        assert!(!same_run(&a, &other_sha));
    }

    #[test]
    fn load_prior_excluding_drops_only_a_tail_equal_to_current() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history.jsonl");
        let (old, current) = (entry("t1", 80.0), entry("t2", 60.0));
        // Missing file → empty prior, no panic.
        assert!(load_prior_excluding(&path, &current).is_empty());
        // Append failed: tail is an earlier run, kept.
        crate::history::append(&path, &old).unwrap();
        let prior = load_prior_excluding(&path, &current);
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].timestamp, "t1");
        // Append succeeded: tail is this run, stripped.
        crate::history::append(&path, &current).unwrap();
        let prior = load_prior_excluding(&path, &current);
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].timestamp, "t1");
    }
}
