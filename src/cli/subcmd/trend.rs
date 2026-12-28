//! `fermut trend` — visualize mutation score over time.
//!
//! Reads `.fermut/history.jsonl` (written by `fermut run`) and prints a
//! table of the most recent entries together with an ASCII sparkline and
//! the delta against the previous run. Optional JSON output for tooling.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::cli::Format;
use crate::history::{self, HistoryEntry, StreakDir};

#[derive(Debug, Clone)]
pub struct TrendOpts {
    pub path: PathBuf,
    pub history_path: Option<PathBuf>,
    pub limit: usize,
    pub all: bool,
    pub format: Format,
    pub scale: TrendScale,
    /// Keep only entries whose `git_branch` exactly matches.
    pub branch: Option<String>,
    /// Keep only entries with `timestamp >= since` (ISO-8601 lex compare).
    /// Accepts `YYYY-MM-DD` (start-of-day UTC) or a full
    /// `YYYY-MM-DDTHH:MM:SSZ` stamp.
    pub since: Option<String>,
    /// Keep only entries with `timestamp <= until` (ISO-8601 lex compare).
    /// Accepts `YYYY-MM-DD` (end-of-day UTC, so the entire day is
    /// included) or a full `YYYY-MM-DDTHH:MM:SSZ` stamp.
    pub until: Option<String>,
    /// If set and the most recent score dropped more than this many points
    /// vs the previous filtered entry, exit non-zero.
    pub fail_on_regression: Option<f64>,
    /// When true, expand the new-survivor and newly-killed mutant lists
    /// below the score-delta summary. Default (false) only prints the
    /// counts.
    pub diff: bool,
    /// When `Some`, render an aggregation of the latest run's survivors
    /// after the table. Currently only `File` is supported (operator-
    /// grouping requires the run report, which trend doesn't load).
    pub group_by: Option<TrendGroupBy>,
    /// Fail instead of silently skipping malformed history lines. The loader
    /// drops corrupt lines so one bad line can't poison the trend; under
    /// `--strict` a malformed line is an error, so a CI job can catch a
    /// truncated history file. Newer-schema lines are warned, not failed — an
    /// older binary can't read them and can't repair them, so failing on them
    /// would only wedge CI during a version rollout.
    pub strict: bool,
    /// Show one project of an aggregated (`fermut merge DIR=REPORT`) history:
    /// its own counts and `config_hash`, entries without it dropped.
    pub project: Option<String>,
}

impl From<TrendArgs> for TrendOpts {
    fn from(a: TrendArgs) -> Self {
        let TrendArgs {
            path,
            history_path,
            limit,
            all,
            branch,
            since,
            until,
            fail_on_regression,
            scale,
            diff,
            by,
            format,
            strict,
            project,
        } = a;
        TrendOpts {
            path,
            history_path,
            limit,
            all,
            branch,
            since,
            until,
            fail_on_regression,
            scale: scale.into(),
            diff,
            group_by: by.map(Into::into),
            format,
            strict,
            project: project.map(|p| p.trim_end_matches('/').to_string()),
        }
    }
}

/// Aggregation axis for the latest-run survivor list. File grouping reads
/// only the survivor ID prefixes already stored in `history.jsonl`, so it
/// works without re-running mutmut and without loading a JSON report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrendGroupBy {
    File,
    /// Per-project sparkline + latest score of an aggregated history.
    Project,
}

/// Sparkline scaling strategy. `Fixed` always renders against `[0, 100]`
/// so charts from different windows are visually comparable. `Auto`
/// rescales to the window's own min/max, exposing small drifts at the
/// cost of cross-window comparability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrendScale {
    Fixed,
    Auto,
}

pub fn trend(opts: TrendOpts) -> Result<()> {
    let history_path = opts
        .history_path
        .clone()
        .unwrap_or_else(|| history::default_history_path(&history::resolve_root(&opts.path)));
    let (mut entries, stats) = history::load_with_stats(&history_path)?;
    if let Some(dir) = &opts.project {
        entries = entries.iter().filter_map(|e| e.project(dir)).collect();
    }
    // Integrity check on malformed lines only. A malformed line doesn't parse,
    // so it carries no branch/date and can't be attributed to a query window —
    // the check is necessarily global. Newer-schema lines are readable in
    // principle (just by a newer binary) and are only warned, not failed, so
    // `--strict` doesn't wedge an old binary during a version rollout.
    if opts.strict && stats.malformed > 0 {
        anyhow::bail!(
            "history at {} has {} malformed line(s) that could not be parsed — \
             the trend would be computed over a silently truncated set. \
             Inspect the file's entries by hand, then re-run. (Drop --strict to skip them.)",
            history_path.display(),
            stats.malformed,
        );
    }

    let since_norm = opts
        .since
        .as_deref()
        .map(|s| normalize_date_bound(s, false, "--since"))
        .transpose()?;
    let until_norm = opts
        .until
        .as_deref()
        .map(|s| normalize_date_bound(s, true, "--until"))
        .transpose()?;
    let filtered: Vec<HistoryEntry> = entries
        .into_iter()
        .filter(|e| match &opts.branch {
            Some(b) => e.git_branch.as_deref() == Some(b.as_str()),
            None => true,
        })
        .filter(|e| match &since_norm {
            Some(s) => e.timestamp.as_str() >= s.as_str(),
            None => true,
        })
        .filter(|e| match &until_norm {
            Some(s) => e.timestamp.as_str() <= s.as_str(),
            None => true,
        })
        .collect();

    if filtered.is_empty() {
        match opts.format {
            Format::Human => println!(
                "no history matching filters at {}\n  run `fermut run …` once to populate it",
                history_path.display()
            ),
            Format::Json => println!("[]"),
        }
        return Ok(());
    }

    let window: &[HistoryEntry] = if opts.all {
        &filtered
    } else {
        let n = filtered.len().saturating_sub(opts.limit);
        &filtered[n..]
    };

    match opts.format {
        Format::Human => print_human(window, &history_path, opts.scale, opts.diff, opts.group_by),
        Format::Json => print_json(window)?,
    }

    // Regression gate runs after rendering so the user still sees the table
    // before we exit non-zero. Uses the same branch-scoped helper as
    // `fermut run --fail-on-regression`, applied to the filtered (not
    // windowed) set so `--limit 1` still detects a drop. When `--branch X`
    // pre-filters the window, branch scoping inside the helper is a no-op;
    // without `--branch`, the helper anchors to the most recent entry's
    // branch so cross-branch noise doesn't trigger the gate.
    if let Some(threshold) = opts.fail_on_regression {
        let failures = regressions(&filtered, threshold);
        for f in &failures {
            eprintln!("{f}");
        }
        if !failures.is_empty() {
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Every regression beyond `threshold`: the whole history's, then each
/// project's of an aggregated latest entry. Each project is checked against
/// its own `config_hash`, so a config change in one project neither hides
/// nor fakes a drop in another.
fn regressions(entries: &[HistoryEntry], threshold: f64) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(drop) = history::branch_scoped_regression(entries).filter(|&d| d > threshold) {
        out.push(format!(
            "mutation score regressed by {drop:.1} pts (threshold {threshold:.1})"
        ));
    }
    for p in entries.last().map_or(&[][..], |e| &e.projects) {
        let series: Vec<HistoryEntry> = entries.iter().filter_map(|e| e.project(&p.dir)).collect();
        if let Some(drop) = history::branch_scoped_regression(&series).filter(|&d| d > threshold) {
            out.push(format!(
                "project {}: mutation score regressed by {drop:.1} pts (threshold {threshold:.1})",
                p.dir
            ));
        }
    }
    out
}

/// Resolve the sparkline range from the requested scale strategy.
/// Returns `(lo, hi, label)` — `label` is a printable suffix (empty for
/// fixed, ` (scale lo-hi)` for auto) so the caller can append it to the
/// score line without a conditional. Auto-scale falls back to fixed
/// when the window's span is too small to be meaningful (< 1 pt),
/// preventing micro-jitter from being amplified into a misleading
/// full-height chart.
fn resolve_scale(entries: &[HistoryEntry], scale: TrendScale) -> (f64, f64, String) {
    if scale == TrendScale::Fixed || entries.is_empty() {
        return (0.0, 100.0, String::new());
    }
    // Only comparable runs set the range. A scoreless vacuous-100 or a
    // `--max-time` partial subset score would warp the auto-scale (a real
    // 40-60 window stretched to 40-100, or a subset 40 dropping the floor).
    let lo = entries
        .iter()
        .filter(|e| e.is_comparable())
        .map(|e| e.mutation_score)
        .fold(f64::INFINITY, f64::min);
    let hi = entries
        .iter()
        .filter(|e| e.is_comparable())
        .map(|e| e.mutation_score)
        .fold(f64::NEG_INFINITY, f64::max);
    if !lo.is_finite() || !hi.is_finite() || hi - lo < 1.0 {
        return (0.0, 100.0, String::new());
    }
    let label = format!("  (scale {lo:.1}-{hi:.1})");
    (lo, hi, label)
}

/// Expand a date-only filter bound (`YYYY-MM-DD`) to a full ISO-8601 UTC
/// timestamp so lex compare against `entry.timestamp` does the right
/// thing. `end_of_day=false` yields `T00:00:00Z` (used by `--since`,
/// inclusive lower bound); `end_of_day=true` yields `T23:59:59Z` (used
/// by `--until`, inclusive upper bound covering the whole day). Full
/// timestamps pass through unchanged. Anything else is rejected to
/// avoid silently misfiltering.
fn normalize_date_bound(s: &str, end_of_day: bool, flag: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let date_shape = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    let full_shape = bytes.len() == 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'Z';
    if date_shape {
        let suffix = if end_of_day {
            "T23:59:59Z"
        } else {
            "T00:00:00Z"
        };
        Ok(format!("{s}{suffix}"))
    } else if full_shape {
        Ok(s.to_string())
    } else {
        Err(anyhow!(
            "{flag} must be YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ, got `{s}`"
        ))
    }
}

fn print_human(
    entries: &[HistoryEntry],
    history_path: &Path,
    scale: TrendScale,
    diff: bool,
    group_by: Option<TrendGroupBy>,
) {
    println!(
        "history: {} ({} entries)",
        history_path.display(),
        entries.len()
    );
    if history::mixed_config_hashes(entries) {
        println!(
            "note: window contains runs with different config hashes — \
             scores may not be directly comparable"
        );
    }
    println!();

    // Summary sparkline and first→last span read from comparable runs only — a
    // scoreless vacuous-100 would draw a phantom spike and fake the overall
    // delta, and a `--max-time` partial subset score would do the same. The
    // per-run table below still lists every run (N/A for scoreless, a badged
    // real % for partial) so nothing is hidden.
    let scored: Vec<&HistoryEntry> = entries.iter().filter(|e| e.is_comparable()).collect();
    let scores = scored.iter().map(|e| e.mutation_score);
    let (lo, hi, scale_label) = resolve_scale(entries, scale);
    let sparkline = history::sparkline_scaled(scores, lo, hi);
    let first = scored.first().map(|e| e.mutation_score).unwrap_or(0.0);
    let last = scored.last().map(|e| e.mutation_score).unwrap_or(0.0);
    let overall_delta = last - first;
    println!(
        "score: {sparkline}   {:.1}% → {:.1}%  ({}{:.1} pts){}",
        first,
        last,
        if overall_delta >= 0.0 { "+" } else { "" },
        overall_delta,
        scale_label,
    );
    if let Some((dir, count)) = history::trailing_streak(entries) {
        let (arrow, word) = match dir {
            StreakDir::Up => ("↑", "improving"),
            StreakDir::Down => ("↓", "regressing"),
        };
        println!("streak: {arrow} {word} ({count} runs in a row)");
    }
    println!();

    println!(
        "  {:<20} {:>7} {:>5} {:>5} {:>5} {:>10} git",
        "timestamp", "score", "kill", "surv", "to", "delta"
    );
    let mut prev_score: Option<f64> = None;
    for e in entries {
        // Scoreless runs have no real score: show N/A. A `--max-time` partial
        // run has a real subset score to show, but it isn't comparable — so
        // neither a partial nor a scoreless run gets a delta or seeds the next
        // row's delta (see `history::trend_step`). `scoreless` still gates the
        // score cell (partial shows its %).
        let scoreless = e.is_scoreless();
        let (delta, next_prev) = history::trend_step(prev_score, e);
        let delta_s = match delta {
            Some(d) if d.abs() < 0.05 => "  0.0".to_string(),
            Some(d) if d >= 0.0 => format!("+{d:.1}"),
            Some(d) => format!("{d:.1}"),
            None => "—".to_string(),
        };
        let git = match (&e.git_branch, &e.git_sha) {
            (Some(b), Some(s)) => format!("{b}@{s}"),
            (None, Some(s)) => s.clone(),
            (Some(b), None) => b.clone(),
            (None, None) => "".into(),
        };
        // Mark the day-one anchor written by `fermut baseline` so it reads as
        // run zero rather than an ordinary run in the table. Mark a `--max-time`
        // partial run too, so a "—" delta on a real score reads as "truncated
        // subset, not comparable" rather than a glitch.
        let mut tags = String::new();
        if e.baseline {
            tags.push_str(" [baseline]");
        }
        if e.partial {
            tags.push_str(" [partial]");
        }
        let git = if tags.is_empty() {
            git
        } else if git.is_empty() {
            tags.trim_start().to_string()
        } else {
            format!("{git}{tags}")
        };
        let score_s = if scoreless {
            format!("{:>7}", "N/A")
        } else {
            format!("{:>6.1}%", e.mutation_score)
        };
        println!(
            "  {:<20} {} {:>5} {:>5} {:>5} {:>10} {}",
            truncate(&e.timestamp, 19),
            score_s,
            e.killed,
            e.survived,
            e.timed_out,
            delta_s,
            git,
        );
        prev_score = next_prev;
    }

    print_survivor_diff(entries, diff);
    if let Some(axis) = group_by {
        print_grouping(entries, axis);
    }
}

/// Render the latest run's survivors aggregated along `axis`. Reads from
/// `entries.last().survivor_ids` and pairs each id with its persistence
/// age (consecutive trailing runs it survived). Silent when the latest
/// entry has no survivor data.
fn print_grouping(entries: &[HistoryEntry], axis: TrendGroupBy) {
    let Some(last) = entries.last() else {
        return;
    };
    match axis {
        TrendGroupBy::File => print_survivors_by_file(entries, last),
        TrendGroupBy::Project => print_projects(entries, last),
    }
}

fn print_survivors_by_file(entries: &[HistoryEntry], last: &HistoryEntry) {
    let Some(ids) = last.survivor_ids.as_ref() else {
        return;
    };
    if ids.is_empty() {
        return;
    }
    let ages = history::survivor_age_map(entries);
    println!();
    println!("survivors by file ({} total):", ids.len());
    for (file, members) in history::survivors_by_file(ids) {
        let max_age = members
            .iter()
            .map(|id| ages.get(id).copied().unwrap_or(1))
            .max()
            .unwrap_or(1);
        println!(
            "  {:>4}  {:<60}  oldest survivor: {} run{}",
            members.len(),
            file,
            max_age,
            if max_age == 1 { "" } else { "s" },
        );
    }
}

/// Per project of the latest aggregated entry: a sparkline over the window's
/// comparable runs of that project, and its latest score. Silent when the
/// latest entry isn't an aggregate.
fn print_projects(entries: &[HistoryEntry], last: &HistoryEntry) {
    if last.projects.is_empty() {
        return;
    }
    println!();
    println!("projects ({}):", last.projects.len());
    for p in &last.projects {
        let scores = entries
            .iter()
            .filter_map(|e| e.project(&p.dir))
            .filter(HistoryEntry::is_comparable)
            .map(|e| e.mutation_score);
        println!(
            "  {:<40} {:<20} {:>7}",
            p.dir,
            history::sparkline_scaled(scores, 0.0, 100.0),
            p.counts.score_label()
        );
    }
}

/// Print a one-line summary of survivor changes between the second-to-last
/// and last entry in the window, with optional expansion into the full
/// mutant-id lists when `expand` is set. Silent when the diff is empty or
/// either entry lacks survivor data (older entries pre-dating the field).
fn print_survivor_diff(entries: &[HistoryEntry], expand: bool) {
    if entries.len() < 2 {
        return;
    }
    let prev = &entries[entries.len() - 2];
    let curr = &entries[entries.len() - 1];
    let Some(history::SurvivorDiff {
        new_survivors: new_surv,
        newly_killed: new_killed,
        newly_excluded: new_excluded,
    }) = history::survivor_diff(prev, curr)
    else {
        return;
    };
    if new_surv.is_empty() && new_killed.is_empty() && new_excluded.is_empty() {
        return;
    }
    println!();
    println!(
        "diff vs prev: +{} new survivor{}, -{} newly killed{}",
        new_surv.len(),
        if new_surv.len() == 1 { "" } else { "s" },
        new_killed.len(),
        match new_excluded.len() {
            0 => String::new(),
            n => format!(", -{n} newly excluded"),
        },
    );
    if !expand {
        return;
    }
    let ages = history::survivor_age_map(entries);
    if !new_surv.is_empty() {
        println!("new survivors ({}):", new_surv.len());
        for id in &new_surv {
            println!("  {id}");
        }
    }
    // Surface the longest-lived survivors so triage knows which mutants are
    // chronic blockers vs. one-off appearances. Only print when at least
    // one survivor has age ≥ 2 (a survivor with age 1 has no streak to
    // report). Limited to the top 5 by age; tie-broken by id for stability.
    let mut persistent: Vec<(&&str, &usize)> = ages.iter().filter(|(_, age)| **age >= 2).collect();
    if !persistent.is_empty() {
        persistent.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let take = persistent.len().min(5);
        println!("persistent survivors (top {take}):");
        for (id, age) in persistent.iter().take(take) {
            println!("  age {age:>3}  {id}");
        }
    }
    for (label, ids) in [
        ("newly killed", &new_killed),
        ("newly excluded", &new_excluded),
    ] {
        if !ids.is_empty() {
            println!("{label} ({}):", ids.len());
            for id in ids {
                println!("  {id}");
            }
        }
    }
}

fn print_json(entries: &[HistoryEntry]) -> Result<()> {
    let s = serde_json::to_string_pretty(entries)?;
    println!("{s}");
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        s[..max].to_string()
    }
}

#[derive(clap::Args, Debug)]
pub(crate) struct TrendArgs {
    /// Where to start the project-root walk. Defaults to cwd.
    #[arg(default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Custom path to the history log. Defaults to `.fermut/history.jsonl`
    /// under the project root (nearest ancestor of `<path>` with
    /// a project marker such as `pyproject.toml`, `setup.py` or `.git`).
    #[arg(long)]
    pub(crate) history_path: Option<std::path::PathBuf>,

    /// Show only the most recent N entries (default 10). Ignored when `--all` is set.
    #[arg(long, default_value_t = 10)]
    pub(crate) limit: usize,

    /// Show every recorded entry.
    #[arg(long)]
    pub(crate) all: bool,

    /// Keep only entries recorded on this git branch. Useful in CI where
    /// feature-branch runs would otherwise dilute the main-branch trend.
    #[arg(long)]
    pub(crate) branch: Option<String>,

    /// Keep only entries newer than this date. Accepts `YYYY-MM-DD`
    /// (start-of-day UTC) or a full `YYYY-MM-DDTHH:MM:SSZ` timestamp.
    #[arg(long, value_name = "DATE")]
    pub(crate) since: Option<String>,

    /// Keep only entries older than this date. Accepts `YYYY-MM-DD`
    /// (end-of-day UTC, so the full day is included) or a full
    /// `YYYY-MM-DDTHH:MM:SSZ` timestamp.
    #[arg(long, value_name = "DATE")]
    pub(crate) until: Option<String>,

    /// Exit non-zero if the most recent run dropped more than this many
    /// score points vs the previous filtered entry. CI gate.
    #[arg(long, value_name = "PTS")]
    pub(crate) fail_on_regression: Option<f64>,

    /// Sparkline scaling. `fixed` (default) renders against [0, 100]
    /// so charts from different windows are visually comparable.
    /// `auto` rescales to the window's own min/max to expose small
    /// drifts; loses cross-window comparability and falls back to
    /// fixed when the window's span is under 1 point.
    #[arg(long, value_enum, default_value_t = crate::cli::TrendScaleCli::Fixed)]
    pub(crate) scale: crate::cli::TrendScaleCli,

    /// Expand the per-run survivor diff into the full new-survivor and
    /// newly-killed mutant-id lists below the table. Without this flag,
    /// only the counts are shown.
    #[arg(long)]
    pub(crate) diff: bool,

    /// Aggregate the latest run. `file` groups its survivors by source
    /// file and prints counts + the oldest survivor's age per group.
    /// `project` prints a sparkline + latest score per project of an
    /// aggregated (`fermut merge DIR=REPORT`) history. Reads only data
    /// already stored in `history.jsonl`, no report needed.
    #[arg(long, value_enum, value_name = "AXIS")]
    pub(crate) by: Option<crate::cli::TrendGroupByCli>,

    /// stdout output format.
    #[arg(long, value_enum, default_value_t = crate::cli::Format::Human)]
    pub(crate) format: crate::cli::Format,

    /// Fail if the history log has any malformed (corrupt, unparseable)
    /// line instead of silently skipping it, so a `fermut trend --strict`
    /// CI step catches a truncated history file before the trend is
    /// trusted. Newer-schema lines an older binary can't read are warned,
    /// not failed — nothing this binary can do about them. Does not change
    /// the `fermut run --fail-on-regression` gate, which loads history on
    /// its own; run this as a separate step to guard the shared file.
    #[arg(long)]
    pub(crate) strict: bool,

    /// Trend one project of an aggregated (`fermut merge DIR=REPORT`)
    /// history: its own counts and `config_hash`, so its regression gate
    /// ignores config changes in other projects.
    #[arg(long, value_name = "DIR")]
    pub(crate) project: Option<String>,
}

#[cfg(test)]
mod tests;
