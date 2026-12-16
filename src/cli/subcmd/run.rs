//! `fermut run` — generate mutants, run the suite against each, report and
//! gate. This is the engine-facing command: it builds the runtime `Config`,
//! drives `engine::run` (or the `--watch` loop), writes every requested report
//! format, and decides the process exit code (`--fail-under`,
//! `--fail-on-regression`, `--no-fail`, and the scoreless/vacuous-100% guard).
//!
//! The config-shaping flags live in the shared [`crate::cli::RunConfigArgs`]
//! (flattened into [`RunArgs`] and handed to `build_config`); the report/gate
//! flags stay on [`RunArgs`] because the `run` arm consumes them directly.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;

use crate::cli::build_config::build_config;
use crate::cli::{Format, RunConfigArgs};
use crate::history::HistoryEntry;
use crate::report::{Report, ReportSinks};

/// `fermut run` argument struct (flattened into `Cmd::Run`).
#[derive(clap::Args, Debug)]
pub(crate) struct RunArgs {
    /// Python source root (package or module path).
    /// Omitted: the config's `source_root`, else the current directory.
    pub(crate) path: Option<PathBuf>,

    #[command(flatten)]
    pub(crate) cfg_args: RunConfigArgs,

    /// Emit GitHub Actions workflow-command annotations to stdout for
    /// each survivor / timeout / error. Auto-on when `GITHUB_ACTIONS=true`.
    #[arg(long)]
    pub(crate) annotate: bool,

    /// Watch the source root and re-run on every `.py` change. Loops
    /// until interrupted with Ctrl+C.
    #[arg(long)]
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
}

/// Every `fermut run` flag, mirrored from the `Cmd::Run` clap variant. The
/// config-building flags are grouped in the flattened [`RunConfigArgs`]; the
/// dispatch arm destructures `Cmd::Run` straight into this struct.
#[derive(Debug)]
pub struct RunOpts {
    pub path: Option<PathBuf>,
    pub cfg_args: RunConfigArgs,
    pub annotate: bool,
    pub watch: bool,
    pub format: Format,
    pub sinks: ReportSinks,
    pub trend: bool,
    pub trend_branch: Option<String>,
    pub fail_on_regression: Option<f64>,
    pub no_fail: bool,
}

impl From<RunArgs> for RunOpts {
    fn from(a: RunArgs) -> Self {
        let RunArgs {
            path,
            cfg_args,
            annotate,
            watch,
            format,
            json,
            junit,
            html,
            markdown,
            trend,
            trend_branch,
            fail_on_regression,
            no_fail,
        } = a;
        RunOpts {
            path,
            cfg_args,
            annotate,
            watch,
            format,
            sinks: ReportSinks {
                json,
                junit,
                html,
                markdown,
            },
            trend,
            trend_branch,
            fail_on_regression,
            no_fail,
        }
    }
}

pub fn run(opts: RunOpts) -> Result<()> {
    let RunOpts {
        path,
        cfg_args,
        annotate,
        watch,
        format,
        sinks,
        trend,
        trend_branch,
        fail_on_regression,
        no_fail,
    } = opts;
    let cfg = build_config(path, cfg_args)?;
    let want_annotations = annotate || std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
    let fmt = format.into();
    let last_report = crate::cli::last_report_path(&cfg.source_root);
    // The closure receives the *prior* history (entries that
    // existed before this run started) so the markdown trend
    // block plots "this run vs every earlier run" without
    // depending on whether `engine::run`'s append to the
    // history file succeeded. Append can silently fail on
    // read-only filesystems or full disks; the caller is
    // responsible for handing us the snapshot.
    let on_report = move |report: &Report, prior: &[HistoryEntry]| -> Result<()> {
        report.print(fmt);
        if want_annotations {
            report.print_github_annotations();
        }
        // Always kept, so `show` / `next` / `explain` work without `--json`
        // (the `mutmut results` workflow). Best-effort: a read-only tree
        // mustn't fail the run.
        if let Err(e) = report.write_json(&last_report) {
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
    if watch {
        crate::watch::watch_loop(&cfg, on_report)
    } else {
        let prior_snapshot = if cfg.history {
            crate::history::load(&cfg.history_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let (report, current_entry) = crate::engine::run(&cfg)?;
        on_report(&report, &prior_snapshot)?;
        if let Some(note) = &cfg.coverage_note {
            eprintln!("note: {note}");
        }
        let mut gate_failed = false;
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
            if !cfg.history {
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
                let prior_now = load_prior_excluding(&cfg.history_path, current);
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
        .find(|(f, _)| f == crate::engine::TIME_BUDGET_FILTER)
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
            MutantOutcome::skipped(scoreless_mutant("a"), crate::engine::TIME_BUDGET_FILTER),
            MutantOutcome::skipped(scoreless_mutant("b"), crate::engine::TIME_BUDGET_FILTER),
        ]);
        let note = scoreless_note(&report, false);
        assert!(note.contains("--max-time budget expired"), "got: {note}");
        assert!(note.contains("2 skipped"), "reports the count: {note}");
        assert!(!note.contains("nothing to mutate"));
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

    /// Absolute path of a `python3` on PATH with pytest importable; tests
    /// needing a real suite skip without it (same gate as the MCP tests).
    fn python_with_pytest() -> Option<PathBuf> {
        let out = std::process::Command::new("python3")
            .args(["-c", "import sys, pytest; print(sys.executable)"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    }

    fn run_opts(root: &Path, py: &Path, no_history: bool) -> RunOpts {
        RunOpts {
            path: Some(root.to_path_buf()),
            cfg_args: RunConfigArgs {
                tests: Some(root.join("tests")),
                jobs: Some(1),
                timeout: Some(30),
                python: Some(py.to_path_buf()),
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
            },
            trend: true,
            trend_branch: Some("main".into()),
            fail_on_regression: Some(0.0),
            // Keeps the regression gate from calling process::exit in-test.
            no_fail: true,
        }
    }

    #[test]
    fn run_writes_every_sink_and_evaluates_regression_gate() {
        let Some(py) = python_with_pytest() else {
            eprintln!("skipping: python3 with pytest not available");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        // `adult` is tested; `double` is not, so the run has survivors and a
        // score below 100.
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

        run(run_opts(root, &py, false)).unwrap();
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
        let mut opts = run_opts(root, &py, false);
        opts.trend = false;
        opts.trend_branch = None;
        run(opts).unwrap();
        let after = crate::history::load(&hist).unwrap();
        assert_eq!(after.len(), 2);
        assert!(crate::history::regression_against(&after[..1], &after[1]).unwrap() > 0.0);

        // --no-history: the regression gate can't evaluate and nothing is
        // appended.
        // Trend block over all branches this time.
        let mut opts = run_opts(root, &py, true);
        opts.trend_branch = None;
        run(opts).unwrap();
        assert_eq!(crate::history::load(&hist).unwrap().len(), 2);
    }

    fn entry(ts: &str, score: f64) -> HistoryEntry {
        let mut e = HistoryEntry::from_report(
            &Report::new(vec![crate::report::MutantOutcome::killed(
                scoreless_mutant("k"),
            )]),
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
