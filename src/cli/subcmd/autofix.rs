//! `fermut autofix` — generate a killing test for each survivor, then
//! *verify* it before keeping it.
//!
//! `fermut suggest` writes a test but never proves it works. autofix closes
//! the loop: for each surviving mutant it generates a test, appends it to
//! the discovered test file, then checks two things against the real runner:
//!
//! 1. **Suite stays green** — the unmutated suite (including the new test)
//!    still passes. A generated test that fails on correct code is wrong.
//! 2. **The mutant now dies** — re-applying the mutation makes the suite
//!    fail. That's the proof the test actually catches the bug.
//!
//! Only when both hold is the test kept. Otherwise it's reverted, so a bad
//! suggestion never lands in the tree. The result is a ready-to-commit test
//! per fixed survivor.
//!
//! **Mirror freshness.** The per-worker test mirror is thread-local and only
//! rebuilds when the tests path changes (see `runner::with_worker_mirror`).
//! Since autofix mutates the tests dir between verifications, each
//! mutant-kill check runs on a fresh thread so its mirror snapshots the
//! just-appended test. `baseline()` builds its own one-shot mirror, so it's
//! always current.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use super::explain::MutantSummary;
use super::suggest::{
    append_to_test_file, build_context, generate_test_code, infer_apply_target, select_targets,
};
use crate::cli::Format;
use crate::equiv::llm::{before_generation, ignore_marker, TriageSummary};
use crate::llm::cache::default_cache_path;
use crate::llm::{LlmCallOpts, LlmSession, TriageMode, DEFAULT_MODEL};
use crate::mutator::Mutant;
use crate::report::MutantOutcome;
use crate::runner::{self, BaselineStatus, Runner};

pub struct AutofixOpts {
    pub report: PathBuf,
    pub target: Option<String>,
    pub all_survivors: bool,
    pub path: PathBuf,
    pub tests: Option<PathBuf>,
    pub python: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub model: Option<String>,
    pub context_lines: usize,
    pub sample_count: usize,
    pub no_cache: bool,
    pub cache_path: Option<PathBuf>,
    pub timeout: Option<u64>,
    /// Keep a generated test even when verification fails. Off by default —
    /// the whole point is to land only proven tests.
    pub keep_failed: bool,
    pub format: Format,
    pub triage: TriageMode,
}

impl From<AutofixArgs> for AutofixOpts {
    fn from(a: AutofixArgs) -> Self {
        let AutofixArgs {
            report,
            target,
            all_survivors,
            path,
            tests,
            python,
            out,
            model,
            context,
            sample_count,
            timeout,
            no_cache,
            cache_path,
            keep_failed,
            format,
            triage,
        } = a;
        let (report, target) = crate::cli::report_and_target(report, target);
        AutofixOpts {
            report,
            target,
            all_survivors,
            path,
            tests,
            python,
            out,
            model,
            context_lines: context,
            sample_count,
            timeout,
            no_cache,
            cache_path,
            keep_failed,
            format,
            triage,
        }
    }
}

// ---------------------------------------------------------------------------
// Report shape — stable JSON contract for agent consumers.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct AutofixReport {
    pub model: String,
    pub fixed: usize,
    pub failed: usize,
    /// Survivors the judge called equivalent under `--triage skip` (no test
    /// generated; neither fixed nor failed).
    #[serde(skip_serializing_if = "is_zero")]
    pub likely_equivalent: usize,
    /// `--triage audit`: how often a survivor judged equivalent was killed
    /// anyway, i.e. a proven false positive of the judge. Precision is at
    /// most `(judged_equivalent - killed_anyway) / judged_equivalent`: autofix
    /// failing to kill one doesn't prove it equivalent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage_audit: Option<TriageAudit>,
    pub entries: Vec<AutofixEntry>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct TriageAudit {
    pub judged_equivalent: usize,
    pub killed_anyway: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Serialize)]
pub struct AutofixEntry {
    pub mutant: MutantSummary,
    /// What happened, one of: `fixed`, `suite-red`, `still-survives`,
    /// `generation-failed`, `error`, or `likely-equivalent` (judged
    /// equivalent under `--triage skip`; nothing generated).
    pub outcome: &'static str,
    /// Whether the generated test was left in the tree (true) or reverted.
    pub kept: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The equivalence judge's verdict (`--triage`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage: Option<TriageSummary>,
}

const OUTCOME_LIKELY_EQUIVALENT: &str = "likely-equivalent";
const OUTCOME_FIXED: &str = "fixed";
const OUTCOME_SUITE_RED: &str = "suite-red";
const OUTCOME_STILL_SURVIVES: &str = "still-survives";
const OUTCOME_GENERATION_FAILED: &str = "generation-failed";
const OUTCOME_ERROR: &str = "error";

pub fn autofix(opts: AutofixOpts) -> Result<()> {
    let report = crate::report::load(&opts.report)?;
    let targets = select_targets(&report, opts.target.as_deref(), opts.all_survivors)?;
    let mutants: Vec<Mutant> = targets.iter().map(|o| o.mutant().clone()).collect();

    // Build the runtime config the same way `fermut run` does so the runner
    // mirrors the right tests dir and honors the project's fermut.toml.
    let cfg = build_run_config(&opts)?;
    let runner = runner::build(&cfg);

    let model = opts
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let cache_path = opts
        .cache_path
        .clone()
        .unwrap_or_else(|| default_cache_path(&crate::util::root::resolve_root(&cfg.source_root)));
    // ponytail: with several configured `tests` paths, only the first is mined
    // for samples and the apply target; `--tests` picks another.
    let tests_dir = opts.tests.clone().or_else(|| cfg.tests.first().cloned());

    let core = Core {
        runner: runner.as_ref(),
        tests_dir: tests_dir.as_deref(),
        out: opts.out.as_deref(),
        llm: LlmSession::new(LlmCallOpts {
            model,
            no_cache: opts.no_cache,
            cache_path,
        }),
        triage: opts.triage,
        context_lines: opts.context_lines,
        sample_count: opts.sample_count,
        keep_failed: opts.keep_failed,
        log: matches!(opts.format, Format::Human),
    };

    let report = run_autofix(&core, &mutants);

    match opts.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        Format::Human => print!("{}", render_human(&report)),
    }
    Ok(())
}

/// Build a `Config` for the runner from autofix's run-shape args. Mirrors
/// `fermut run`'s defaults; only `path`, `tests`, and `timeout` are wired
/// through — autofix doesn't mutate, it just needs the runner + baseline.
fn build_run_config(opts: &AutofixOpts) -> Result<crate::config::Config> {
    crate::cli::build_config::build_config(
        Some(opts.path.clone()).filter(|p| p != Path::new(".")),
        crate::cli::RunConfigArgs {
            tests: opts.tests.clone().into_iter().collect(),
            timeout: opts.timeout,
            no_cache: true,   // autofix doesn't read the mutation cache
            no_history: true, // a verify run isn't a real scored run
            python: opts.python.clone(),
            ..Default::default()
        },
    )
}

/// Borrowed parameters for the verification loop. Split from `AutofixOpts`
/// so tests can drive it with a `MockRunner` and without a real `Config`.
struct Core<'a> {
    runner: &'a dyn Runner,
    tests_dir: Option<&'a Path>,
    out: Option<&'a Path>,
    llm: LlmSession,
    triage: TriageMode,
    context_lines: usize,
    sample_count: usize,
    keep_failed: bool,
    log: bool,
}

fn run_autofix(core: &Core, mutants: &[Mutant]) -> AutofixReport {
    let mut entries = Vec::with_capacity(mutants.len());
    for m in mutants {
        entries.push(fix_one(core, m));
    }
    let count = |outcome: &str| entries.iter().filter(|e| e.outcome == outcome).count();
    let fixed = count(OUTCOME_FIXED);
    let likely_equivalent = count(OUTCOME_LIKELY_EQUIVALENT);
    let triage_audit = (core.triage == TriageMode::Audit).then(|| {
        let judged: Vec<&AutofixEntry> = entries
            .iter()
            .filter(|e| e.triage.as_ref().is_some_and(|t| t.verdict == "equivalent"))
            .collect();
        TriageAudit {
            judged_equivalent: judged.len(),
            killed_anyway: judged.iter().filter(|e| e.outcome == OUTCOME_FIXED).count(),
        }
    });
    AutofixReport {
        model: core.llm.opts.model.clone(),
        fixed,
        failed: entries.len() - fixed - likely_equivalent,
        likely_equivalent,
        triage_audit,
        entries,
    }
}

fn fix_one(core: &Core, m: &Mutant) -> AutofixEntry {
    let summary = MutantSummary {
        id: m.id.clone(),
        key: String::new(),
        file: m.file.display().to_string(),
        line: m.line,
        operator: m.operator.name().to_string(),
        original: m.original.clone(),
        replacement: m.replacement.clone(),
    };
    if core.log {
        eprintln!(
            "→ autofix {}:{} [{}]",
            m.file.display(),
            m.line,
            m.operator.name()
        );
    }

    // 0. triage (`--triage`): skip a survivor judged equivalent, or carry the
    //    judge's explanation of the difference into generation.
    let mut ctx = build_context(m, core.context_lines, core.tests_dir, core.sample_count);
    let llm = &core.llm;
    let (triage, skip) = before_generation(
        core.triage,
        m,
        &mut ctx,
        &llm.opts,
        &llm.client_cell,
        &llm.cache,
    );
    let mut e = if skip {
        let reason = triage.as_ref().map_or("", |t| t.reason.as_str());
        if core.log {
            eprintln!("  ~ judged equivalent; no test generated");
        }
        entry(
            summary,
            OUTCOME_LIKELY_EQUIVALENT,
            false,
            None,
            Some(format!(
                "{reason} If you agree, mark it: {}",
                ignore_marker(m.file.display(), m.line, m.operator.name())
            )),
        )
    } else {
        generate_and_verify(core, m, summary, &ctx)
    };
    e.triage = triage;
    e
}

/// Generate a test from `ctx`, append it, and keep it only if it verifies.
fn generate_and_verify(
    core: &Core,
    m: &Mutant,
    summary: MutantSummary,
    ctx: &crate::llm::prompt::PromptContext,
) -> AutofixEntry {
    // 1. generate
    let llm = &core.llm;
    let code = match generate_test_code(m, ctx, &llm.opts, &llm.client_cell, &llm.cache) {
        Ok(v) => v,
        Err(e) => {
            return entry(
                summary,
                OUTCOME_GENERATION_FAILED,
                false,
                None,
                Some(e.to_string()),
            )
        }
    };

    // 2. pick a target file: --out when given, else inferred from the
    //    enclosing symbol
    let target_path = match core
        .out
        .map(|p| Ok(p.to_path_buf()))
        .unwrap_or_else(|| infer_apply_target(m, ctx))
    {
        Ok(p) => p,
        Err(e) => return entry(summary, OUTCOME_ERROR, false, None, Some(e.to_string())),
    };

    let payload = format!(
        "\n# fermut autofix: kills mutation `{}` → `{}` at {}:{}\n{}\n",
        m.original,
        m.replacement,
        m.file.display(),
        m.line,
        code,
    );

    // 3. snapshot (so we can revert) and append.
    let snapshot = Snapshot::take(&target_path);
    if let Err(e) = append_to_test_file(&target_path, &payload) {
        return entry(summary, OUTCOME_ERROR, false, None, Some(e.to_string()));
    }

    // 4. verify, reverting unless verification passed (or --keep-failed).
    let applied = Some(target_path.display().to_string());
    match verify(core.runner, m) {
        Ok(Verdict::Fixed) => {
            if core.log {
                eprintln!(
                    "  ✓ kept — mutant now killed, suite green ({})",
                    target_path.display()
                );
            }
            entry(summary, OUTCOME_FIXED, true, applied, None)
        }
        Ok(Verdict::SuiteRed(out)) => revert_or_keep(
            core,
            summary,
            snapshot,
            &target_path,
            applied,
            Rejection {
                outcome: OUTCOME_SUITE_RED,
                reason: "generated test fails on unmutated code",
                extra: Some(out),
            },
        ),
        Ok(Verdict::StillSurvives) => revert_or_keep(
            core,
            summary,
            snapshot,
            &target_path,
            applied,
            Rejection {
                outcome: OUTCOME_STILL_SURVIVES,
                reason: "generated test does not catch the mutation",
                extra: None,
            },
        ),
        Err(e) => revert_or_keep(
            core,
            summary,
            snapshot,
            &target_path,
            applied,
            Rejection {
                outcome: OUTCOME_ERROR,
                reason: "verification error",
                extra: Some(e.to_string()),
            },
        ),
    }
}

/// Why a generated test was rejected at verification, and how to label the
/// resulting entry. Bundles the three fields that vary per rejection branch so
/// `revert_or_keep` takes the run environment plus one decision value.
struct Rejection {
    /// Stable `OUTCOME_*` label recorded on the entry.
    outcome: &'static str,
    /// Human reason, prefixed onto the detail line and the log message.
    reason: &'static str,
    /// Extra context (suite tail / error message) appended to `reason`.
    extra: Option<String>,
}

fn revert_or_keep(
    core: &Core,
    summary: MutantSummary,
    snapshot: Snapshot,
    path: &Path,
    applied: Option<String>,
    rej: Rejection,
) -> AutofixEntry {
    let Rejection {
        outcome,
        reason,
        extra,
    } = rej;
    let detail = match extra {
        Some(x) => Some(format!("{reason}: {x}")),
        None => Some(reason.to_string()),
    };
    if core.keep_failed {
        if core.log {
            eprintln!(
                "  ! {reason} — kept anyway (--keep-failed) at {}",
                path.display()
            );
        }
        return entry(summary, outcome, true, applied, detail);
    }
    if let Err(e) = snapshot.restore(path) {
        if core.log {
            eprintln!("  ! revert of {} failed: {e}", path.display());
        }
        return entry(
            summary,
            outcome,
            true, // could not revert — the test is still on disk
            applied,
            Some(format!("{reason}; ALSO failed to revert: {e}")),
        );
    }
    if core.log {
        eprintln!("  ✗ {reason} — reverted {}", path.display());
    }
    entry(summary, outcome, false, applied, detail)
}

fn entry(
    mutant: MutantSummary,
    outcome: &'static str,
    kept: bool,
    applied_to: Option<String>,
    detail: Option<String>,
) -> AutofixEntry {
    AutofixEntry {
        mutant,
        outcome,
        kept,
        applied_to,
        detail,
        triage: None,
    }
}

enum Verdict {
    /// Suite green and the mutant is now killed — keep the test.
    Fixed,
    /// The new test made the unmutated suite fail. `String` is the tail.
    SuiteRed(String),
    /// Suite green but the mutant still survives — the test doesn't catch it.
    StillSurvives,
}

/// Run the two verification steps against the real runner.
fn verify(runner: &dyn Runner, m: &Mutant) -> Result<Verdict> {
    // Suite-green check first: `baseline()` builds a one-shot mirror, so it
    // reflects the just-appended test on whatever thread we call it.
    match runner.baseline()? {
        BaselineStatus::Failed { output } | BaselineStatus::TimedOut { output } => {
            return Ok(Verdict::SuiteRed(output));
        }
        BaselineStatus::Passed { .. } => {}
    }
    // Mutant-kill check on a fresh thread → fresh thread-local mirror that
    // snapshots the updated tests dir.
    let outcome = run_on_fresh_thread(runner, m)?;
    Ok(match outcome {
        MutantOutcome::Killed { .. } | MutantOutcome::TimedOut { .. } => Verdict::Fixed,
        _ => Verdict::StillSurvives,
    })
}

/// Evaluate one mutant on a dedicated thread so `with_worker_mirror`'s
/// thread-local cache starts empty and rebuilds against the current tests.
fn run_on_fresh_thread(runner: &dyn Runner, m: &Mutant) -> Result<MutantOutcome> {
    // Not the hot loop — one survivor verified at a time, each running the full
    // suite — so wrapping in a fresh `Arc` here (one clone) is negligible and
    // keeps `verify`'s public `&Mutant` signature.
    let m = std::sync::Arc::new(m.clone());
    std::thread::scope(|s| {
        s.spawn(|| runner.run(&m))
            .join()
            .map_err(|_| anyhow::anyhow!("verification thread panicked"))?
    })
}

/// The prior contents of a test file, captured before an append so a failed
/// verification can be rolled back. `Absent` means the file didn't exist —
/// reverting deletes it.
enum Snapshot {
    Absent,
    Existing(Vec<u8>),
}

impl Snapshot {
    fn take(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => Snapshot::Existing(bytes),
            Err(_) => Snapshot::Absent,
        }
    }

    fn restore(&self, path: &Path) -> Result<()> {
        match self {
            Snapshot::Existing(bytes) => {
                std::fs::write(path, bytes).with_context(|| format!("restoring {}", path.display()))
            }
            Snapshot::Absent => match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
            },
        }
    }
}

fn render_human(report: &AutofixReport) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for e in &report.entries {
        let m = &e.mutant;
        let mark = if e.kept { "kept" } else { "reverted" };
        let _ = writeln!(
            s,
            "[{}] {}:{} [{}] — {} ({mark})",
            e.outcome,
            m.file,
            m.line,
            m.operator,
            e.detail.as_deref().unwrap_or("ok")
        );
    }
    let _ = writeln!(
        s,
        "\nautofix: {} fixed, {} failed, {} likely equivalent ({} total)",
        report.fixed,
        report.failed,
        report.likely_equivalent,
        report.entries.len()
    );
    if let Some(a) = &report.triage_audit {
        let _ = writeln!(
            s,
            "triage: {} judged equivalent, {} of them killed anyway{}",
            a.judged_equivalent,
            a.killed_anyway,
            if a.judged_equivalent > 0 {
                format!(
                    " (judge precision at most {:.0}%: a survivor autofix couldn't kill may still not be equivalent)",
                    100.0 * (a.judged_equivalent - a.killed_anyway) as f64
                        / a.judged_equivalent as f64
                )
            } else {
                String::new()
            }
        );
    }
    s
}

#[cfg(test)]
mod tests;

#[derive(clap::Args, Debug)]
pub(crate) struct AutofixArgs {
    /// JSON report from `fermut run`. Defaults to `.fermut/last.json`, which
    /// every `run` writes.
    pub(crate) report: Option<std::path::PathBuf>,

    /// Mutant selector: 1-based index, or substring of mutant id or key.
    /// Omit when `--all-survivors` is set.
    pub(crate) target: Option<String>,

    /// Fix every surviving (or timed-out) mutant in the report.
    #[arg(long)]
    pub(crate) all_survivors: bool,

    /// Python source root (for the runner + baseline). Defaults to the
    /// configured source_root or `.`.
    #[arg(long, default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Tests directory: mined for style samples + the apply target, and
    /// mirrored by the verifier. Defaults to the first configured tests path.
    #[arg(long)]
    pub(crate) tests: Option<std::path::PathBuf>,

    /// Python interpreter (path) or virtualenv (dir) the verifier runs
    /// pytest with (`<python> -m pytest`). Same discovery as `fermut run`.
    #[arg(long, value_name = "PATH")]
    pub(crate) python: Option<std::path::PathBuf>,

    /// Force generated tests into this file instead of the inferred one.
    /// Must live inside the tests tree or the verifier won't see it.
    #[arg(long)]
    pub(crate) out: Option<std::path::PathBuf>,

    /// Anthropic model id. Defaults to `claude-sonnet-5-6`.
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Source lines of context around the mutant in the prompt.
    #[arg(long, default_value_t = 8)]
    pub(crate) context: usize,

    /// How many existing tests to include in the prompt for style.
    #[arg(long, default_value_t = 2)]
    pub(crate) sample_count: usize,

    /// Per-mutant verification timeout, in seconds.
    #[arg(long, value_name = "SECS")]
    pub(crate) timeout: Option<u64>,

    /// Disable the LLM response cache.
    #[arg(long)]
    pub(crate) no_cache: bool,

    /// Custom path for the LLM response cache.
    #[arg(long)]
    pub(crate) cache_path: Option<std::path::PathBuf>,

    /// Keep generated tests even when verification fails (default reverts
    /// them). Useful for inspecting why a suggestion didn't work.
    #[arg(long)]
    pub(crate) keep_failed: bool,

    /// Output format. `json` (default) emits the structured report;
    /// `human` prints a per-mutant summary.
    #[arg(long, value_enum, default_value_t = crate::cli::Format::Json)]
    pub(crate) format: crate::cli::Format,

    /// Ask an LLM equivalence judge about each survivor first (one extra,
    /// cached call each). `skip`: report survivors judged equivalent as
    /// `likely-equivalent` without generating, and steer the rest with the
    /// judge's explanation of how the mutant behaves differently. `audit`:
    /// judge, but still generate and verify every survivor, and count how
    /// often a "likely equivalent" one was killed anyway (the judge's
    /// measured false positives). The mutation score never changes.
    #[arg(long, value_enum, default_value_t = TriageMode::Off)]
    pub(crate) triage: TriageMode,
}
