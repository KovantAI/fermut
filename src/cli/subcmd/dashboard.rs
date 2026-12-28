//! `fermut dashboard` — emit a single self-contained HTML page combining
//! the trend log with the latest run's survivor drill-down.
//!
//! No JavaScript framework, no external assets. Inline CSS, inline SVG
//! sparkline. Drop the file in CI artifacts or a `gh-pages` branch and
//! reviewers can open it directly.
//!
//! Inputs:
//! - `history.jsonl` for the trend.
//! - Optional JSON report (from `fermut run --json`) for survivor diffs.
//!   Without it, the dashboard still renders survivor IDs but skips
//!   inline diffs (since history doesn't store source bytes).

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};

use crate::history::{self, HistoryEntry, StreakDir};
use crate::report::diff::unified_diff_for;
use crate::report::writers::html_escape;
use crate::report::{MutantOutcome, Report};

pub(crate) fn dashboard(opts: DashboardArgs) -> Result<()> {
    let history_path = opts
        .history_path
        .clone()
        .unwrap_or_else(|| history::default_history_path(&history::resolve_root(&opts.path)));
    let entries = history::load(&history_path)?;
    let report = match &opts.report {
        Some(p) => Some(crate::report::load(p)?),
        None => None,
    };

    let html = render_dashboard(&entries, opts.limit, report.as_ref(), &history_path);
    if let Some(parent) = opts.output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("mkdir {}", parent.display()))?;
        }
    }
    std::fs::write(&opts.output, html)
        .with_context(|| format!("writing {}", opts.output.display()))?;
    println!("wrote {}", opts.output.display());
    if opts.open {
        open_in_browser(&opts.output);
    }
    Ok(())
}

/// Best-effort hand-off to the OS's default URL opener. Failure prints a
/// hint and returns — never aborts. We resolve the path to absolute (so
/// `xdg-open` doesn't choke on relative paths from a moved cwd) but only
/// when the canonicalization itself succeeds.
fn open_in_browser(path: &Path) {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(target_os = "macos")]
    let cmd_args: (&str, Vec<&std::ffi::OsStr>) = ("open", vec![target.as_os_str()]);
    #[cfg(target_os = "linux")]
    let cmd_args: (&str, Vec<&std::ffi::OsStr>) = ("xdg-open", vec![target.as_os_str()]);
    #[cfg(target_os = "windows")]
    let cmd_args: (&str, Vec<&std::ffi::OsStr>) = (
        "cmd",
        vec![
            std::ffi::OsStr::new("/C"),
            std::ffi::OsStr::new("start"),
            std::ffi::OsStr::new(""),
            target.as_os_str(),
        ],
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let cmd_args: (&str, Vec<&std::ffi::OsStr>) = ("", vec![]);

    if cmd_args.0.is_empty() {
        eprintln!("--open is not supported on this platform");
        return;
    }
    match std::process::Command::new(cmd_args.0)
        .args(&cmd_args.1)
        .spawn()
    {
        Ok(_) => {}
        Err(e) => eprintln!(
            "couldn't launch `{}` to open dashboard: {e} (open {} manually)",
            cmd_args.0,
            target.display()
        ),
    }
}

fn render_dashboard(
    entries: &[HistoryEntry],
    limit: usize,
    report: Option<&Report>,
    history_path: &Path,
) -> String {
    let window: &[HistoryEntry] = if entries.len() <= limit {
        entries
    } else {
        &entries[entries.len() - limit..]
    };

    let mut body = String::new();
    body.push_str(&format!(
        "<h1>fermut dashboard</h1>\
         <div class='meta'>history: <code>{}</code> · {} total entries</div>",
        html_escape(&history_path.display().to_string()),
        entries.len()
    ));

    body.push_str(&render_config_warning(window));
    body.push_str(&render_summary(window));
    body.push_str(&render_sparkline(window));
    body.push_str(&render_trend_table(window));
    body.push_str(&render_by_file(window));
    body.push_str(&render_survivors(window, report));

    format!(
        "<!doctype html><html><head><meta charset='utf-8'>\
         <title>fermut dashboard</title><style>{CSS}</style></head>\
         <body>{body}</body></html>"
    )
}

fn render_config_warning(window: &[HistoryEntry]) -> String {
    if !history::mixed_config_hashes(window) {
        return String::new();
    }
    "<section class='card warn'>\
     <h2>⚠ Config mismatch</h2>\
     <p>This window contains runs recorded with different \
     <code>config_hash</code> values (different runner, operator set, \
     pytest args, or coverage setting). Score deltas may reflect the \
     config change rather than a real regression — interpret with care.</p>\
     </section>"
        .into()
}

fn render_summary(window: &[HistoryEntry]) -> String {
    let Some(last) = window.last() else {
        return "<div class='card empty'>No runs recorded yet.</div>".into();
    };
    // Delta the latest run posted against the previous comparable run.
    // Suppressed when the latest run isn't comparable — a scoreless run
    // (headline N/A) or a `--max-time` partial run (subset score) — so a delta
    // carried over from older runs never misreads as that run's move.
    // Non-comparable priors are skipped so the comparison is full-vs-full.
    let mut comparable_rev = window.iter().rev().filter(|e| e.is_comparable());
    let latest_comparable = last
        .is_comparable()
        .then(|| comparable_rev.next())
        .flatten();
    let delta_html = match (latest_comparable, comparable_rev.next()) {
        (Some(cur), Some(p)) => {
            let d = cur.mutation_score - p.mutation_score;
            let cls = if d > 0.05 {
                "up"
            } else if d < -0.05 {
                "down"
            } else {
                "flat"
            };
            let sign = if d >= 0.0 { "+" } else { "" };
            format!("<span class='delta {cls}'>{sign}{d:.1} pts</span>")
        }
        _ => String::new(),
    };
    // The headline reflects the latest run itself — N/A when it scored nothing,
    // never the floored 100.0.
    let score_html = if last.is_scoreless() {
        "<div class='big-score na'>N/A</div>".to_string()
    } else {
        format!("<div class='big-score'>{:.1}%</div>", last.mutation_score)
    };
    let streak_html = match history::trailing_streak(window) {
        Some((StreakDir::Up, n)) => format!(
            "<span class='streak up' title='Score improved {n} runs in a row'>\
             ↑ improving {n} runs</span>"
        ),
        Some((StreakDir::Down, n)) => format!(
            "<span class='streak down' title='Score regressed {n} runs in a row'>\
             ↓ regressing {n} runs</span>"
        ),
        None => String::new(),
    };
    let duration = last
        .duration_ms
        .map(|ms| format!("<span class='aux'>· {:.1}s</span>", ms as f64 / 1000.0))
        .unwrap_or_default();
    let git = match (&last.git_branch, &last.git_sha) {
        (Some(b), Some(s)) => format!(
            "<span class='aux'>· {}@{}</span>",
            html_escape(b),
            html_escape(s)
        ),
        (None, Some(s)) => format!("<span class='aux'>· {}</span>", html_escape(s)),
        (Some(b), None) => format!("<span class='aux'>· {}</span>", html_escape(b)),
        _ => String::new(),
    };
    format!(
        "<section class='card summary'>\
         <h2>Latest run</h2>\
         {score_html}\
         {delta_html}\
         {streak_html}\
         <div class='counts'>\
           <span class='k'>killed: {}</span>\
           <span class='s'>survived: {}</span>\
           <span class='t'>timeout: {}</span>\
           <span class='x'>skipped: {}</span>\
           <span class='e'>errored: {}</span>\
         </div>\
         <div class='aux-line'>{} {duration} {git}</div>\
         </section>",
        last.killed,
        last.survived,
        last.timed_out,
        last.skipped,
        last.errored,
        html_escape(&last.timestamp),
    )
}

fn render_sparkline(window: &[HistoryEntry]) -> String {
    // Header counts every run in the window so it matches the history table;
    // the plot itself uses comparable runs only — a scoreless run's vacuous
    // 100.0 would spike to the top, and a `--max-time` partial subset score
    // would draw a phantom dip. Both are still listed (badged) in the table.
    let total_runs = window.len();
    let window: Vec<&HistoryEntry> = window.iter().filter(|e| e.is_comparable()).collect();
    if window.is_empty() {
        return String::new();
    }
    const W: f64 = 720.0;
    const H: f64 = 120.0;
    const PAD: f64 = 8.0;
    let n = window.len();
    let xs = |i: usize| -> f64 {
        if n == 1 {
            W / 2.0
        } else {
            PAD + (W - 2.0 * PAD) * (i as f64 / (n - 1) as f64)
        }
    };
    let ys = |score: f64| -> f64 {
        let clamped = score.clamp(0.0, 100.0);
        PAD + (H - 2.0 * PAD) * (1.0 - clamped / 100.0)
    };
    let mut points = String::new();
    let mut circles = String::new();
    for (i, e) in window.iter().enumerate() {
        let x = xs(i);
        let y = ys(e.mutation_score);
        if i > 0 {
            points.push(' ');
        }
        points.push_str(&format!("{x:.1},{y:.1}"));
        // The baseline anchor gets a larger, distinctly-classed dot and a
        // "(baseline)" title so run zero is identifiable on the chart.
        let (r, class, suffix) = if e.baseline {
            ("4.5", " class='anchor'", " (baseline)")
        } else {
            ("3", "", "")
        };
        circles.push_str(&format!(
            "<circle cx='{x:.1}' cy='{y:.1}' r='{r}'{class}><title>{} — {:.1}%{suffix}</title></circle>",
            html_escape(&e.timestamp),
            e.mutation_score
        ));
    }
    format!(
        "<section class='card chart'>\
         <h2>Trend ({total_runs} runs)</h2>\
         <svg viewBox='0 0 {W} {H}' role='img' aria-label='mutation score over time'>\
           <line x1='{PAD}' y1='{PAD}' x2='{PAD}' y2='{}' class='axis'/>\
           <line x1='{PAD}' y1='{}' x2='{}' y2='{}' class='axis'/>\
           <polyline points='{points}' class='spark'/>{circles}\
         </svg>\
         <div class='axis-label'>0% – 100% (fixed scale)</div>\
         </section>",
        H - PAD,
        H - PAD,
        W - PAD,
        H - PAD,
    )
}

fn render_trend_table(window: &[HistoryEntry]) -> String {
    if window.is_empty() {
        return String::new();
    }
    let mut rows = String::new();
    let mut prev_score: Option<f64> = None;
    for e in window {
        // Scoreless runs have no real score: N/A cell. A `--max-time` partial
        // run shows its real subset score but isn't comparable — so neither a
        // partial nor a scoreless run gets a delta or seeds the next row (see
        // `history::trend_step`). `scoreless` still gates the score cell.
        let scoreless = e.is_scoreless();
        let (delta, next_prev) = history::trend_step(prev_score, e);
        let delta_cell = match delta {
            Some(d) if d.abs() < 0.05 => "<td class='flat'>0.0</td>".into(),
            Some(d) if d >= 0.0 => format!("<td class='up'>+{d:.1}</td>"),
            Some(d) => format!("<td class='down'>{d:.1}</td>"),
            None => "<td class='flat'>—</td>".into(),
        };
        let score_cell = if scoreless {
            "<td class='score'>N/A</td>".to_string()
        } else {
            format!("<td class='score'>{:.1}%</td>", e.mutation_score)
        };
        let git = match (&e.git_branch, &e.git_sha) {
            (Some(b), Some(s)) => format!("{}@{}", html_escape(b), html_escape(s)),
            (None, Some(s)) => html_escape(s),
            (Some(b), None) => html_escape(b),
            _ => String::new(),
        };
        // Tag the baseline anchor row so it reads as run zero, not a run; tag a
        // `--max-time` partial run so a "—" delta on a real score reads as
        // "truncated subset, not comparable" rather than a glitch.
        let (tr_class, ts_badge) = if e.baseline {
            (" class='baseline'", " <span class='badge'>baseline</span>")
        } else if e.partial {
            ("", " <span class='badge'>partial</span>")
        } else {
            ("", "")
        };
        rows.push_str(&format!(
            "<tr{tr_class}>\
             <td class='ts'>{}{ts_badge}</td>\
             {score_cell}\
             {delta_cell}\
             <td>{}</td><td>{}</td><td>{}</td>\
             <td class='git'>{git}</td>\
             </tr>",
            html_escape(&e.timestamp),
            e.killed,
            e.survived,
            e.timed_out,
        ));
        prev_score = next_prev;
    }
    format!(
        "<section class='card table-wrap'>\
         <h2>History (last {})</h2>\
         <table>\
           <thead><tr>\
             <th>Timestamp</th><th>Score</th><th>Δ</th>\
             <th>Killed</th><th>Survived</th><th>Timeout</th><th>Git</th>\
           </tr></thead>\
           <tbody>{rows}</tbody>\
         </table></section>",
        window.len(),
    )
}

/// Render a compact "survivors by file" card. Pure history-derived: parses
/// the mutant-id prefix, so works whether or not the user passed a JSON
/// report. Bar widths are normalized against the worst-offender file so
/// proportions read at a glance.
fn render_by_file(window: &[HistoryEntry]) -> String {
    let Some(last) = window.last() else {
        return String::new();
    };
    let Some(ids) = last.survivor_ids.as_ref() else {
        return String::new();
    };
    if ids.is_empty() {
        return String::new();
    }
    let groups = history::survivors_by_file(ids);
    if groups.is_empty() {
        return String::new();
    }
    let ages = history::survivor_age_map(window);
    let max_count = groups.first().map(|(_, v)| v.len()).unwrap_or(1).max(1);
    let mut rows = String::new();
    for (file, members) in &groups {
        let pct = (members.len() as f64 / max_count as f64 * 100.0).round() as u32;
        let max_age = members
            .iter()
            .map(|id| ages.get(id).copied().unwrap_or(1))
            .max()
            .unwrap_or(1);
        rows.push_str(&format!(
            "<tr>\
             <td class='file'>{}</td>\
             <td class='count'>{}</td>\
             <td class='bar-cell'><div class='bar' style='width:{}%'></div></td>\
             <td class='age'>{} run{}</td>\
             </tr>",
            html_escape(file),
            members.len(),
            pct,
            max_age,
            if max_age == 1 { "" } else { "s" },
        ));
    }
    format!(
        "<section class='card table-wrap'>\
         <h2>Survivors by file ({} file{}, {} mutant{})</h2>\
         <table>\
           <thead><tr>\
             <th>File</th><th>Count</th><th>Share</th><th>Oldest survivor</th>\
           </tr></thead>\
           <tbody>{rows}</tbody>\
         </table></section>",
        groups.len(),
        if groups.len() == 1 { "" } else { "s" },
        ids.len(),
        if ids.len() == 1 { "" } else { "s" },
    )
}

fn render_survivors(window: &[HistoryEntry], report: Option<&Report>) -> String {
    let Some(last) = window.last() else {
        return String::new();
    };
    let Some(ids) = last.survivor_ids.as_ref() else {
        return "<section class='card'><h2>Survivors</h2>\
                <p class='hint'>No survivor IDs recorded for the most recent run \
                (entry pre-dates the field). Re-run <code>fermut run …</code> \
                to populate.</p></section>"
            .into();
    };
    if ids.is_empty() {
        return "<section class='card'><h2>Survivors</h2>\
                <p class='hint'>None — every mutant was detected. 🎯</p></section>"
            .into();
    }

    // Map report survivors by mutant id so we can attach the source diff
    // when a report is available.
    let report_by_id: HashMap<&str, &MutantOutcome> = report
        .map(|r| {
            r.outcomes
                .iter()
                .filter(|o| matches!(o, MutantOutcome::Survived { .. }))
                .map(|o| (o.mutant().id.as_str(), o))
                .collect()
        })
        .unwrap_or_default();

    // Age map needs the full window — a survivor's age is its consecutive
    // streak across prior entries, not a property of any single entry.
    let ages = history::survivor_age_map(window);
    // Render survivors sorted by descending age so persistent blockers
    // surface at the top instead of being buried by id-order.
    let mut sorted_ids: Vec<&String> = ids.iter().collect();
    sorted_ids.sort_by(|a, b| {
        let aa = ages.get(a.as_str()).copied().unwrap_or(1);
        let ab = ages.get(b.as_str()).copied().unwrap_or(1);
        ab.cmp(&aa).then_with(|| a.cmp(b))
    });

    let mut items = String::new();
    for id in sorted_ids {
        let age = ages.get(id.as_str()).copied().unwrap_or(1);
        let age_cls = if age >= 5 {
            "age chronic"
        } else if age >= 2 {
            "age"
        } else {
            "age fresh"
        };
        let age_badge = format!("<span class='{age_cls}'>age {age}</span>");
        items.push_str("<li class='surv'>");
        if let Some(outcome) = report_by_id.get(id.as_str()) {
            let m = outcome.mutant();
            items.push_str(&format!(
                "<div class='surv-head'>{age_badge} <code>{}</code>:<b>{}</b> · {} · \
                 <code>{}</code> → <code>{}</code></div>",
                html_escape(&m.file.display().to_string()),
                m.line,
                html_escape(m.operator.name()),
                html_escape(&m.original),
                html_escape(&m.replacement),
            ));
            if let Ok(diff) = unified_diff_for(m) {
                items.push_str(&format!(
                    "<details class='diff'><summary>diff</summary><pre>{}</pre></details>",
                    html_escape(&diff)
                ));
            }
        } else {
            items.push_str(&format!(
                "<div class='surv-head'>{age_badge} <code>{}</code></div>\
                 <div class='hint'>Pass <code>--report &lt;file.json&gt;</code> \
                 to see the inline diff for this survivor.</div>",
                html_escape(id),
            ));
        }
        items.push_str("</li>");
    }

    format!(
        "<section class='card'>\
         <h2>Survivors ({})</h2>\
         <ul class='surv-list'>{items}</ul></section>",
        ids.len(),
    )
}

const CSS: &str = r#"
* { box-sizing: border-box; }
body { font: 14px/1.5 -apple-system, system-ui, sans-serif; margin: 0; padding: 2em; color: #222; background: #f7f7f9; }
h1 { margin: 0 0 .2em; font-size: 1.6em; }
h2 { margin: 0 0 .8em; font-size: 1.1em; color: #444; }
.meta { color: #666; margin-bottom: 1.5em; font-size: 12.5px; }
.card { background: #fff; border-radius: 8px; padding: 1.2em 1.4em; margin-bottom: 1em; box-shadow: 0 1px 2px rgba(0,0,0,0.04); }
.card.warn { background: #fff8e1; border-left: 4px solid #ef6c00; }
.card.warn h2 { color: #b35400; }
.card.warn p { margin: 0; color: #5d4400; font-size: 13px; line-height: 1.55; }
.summary .big-score { font-size: 2.4em; font-weight: 700; color: #2e7d32; display: inline-block; margin-right: .6em; }
.summary .delta { font-size: 1em; font-weight: 600; padding: .15em .55em; border-radius: 999px; vertical-align: middle; }
.summary .delta.up   { background: #e8f5e9; color: #2e7d32; }
.summary .delta.down { background: #fdecea; color: #c62828; }
.summary .delta.flat { background: #eee;     color: #555;    }
.summary .streak { font-size: .9em; font-weight: 600; padding: .15em .55em; border-radius: 999px; vertical-align: middle; margin-left: .4em; }
.summary .streak.up   { background: #e8f5e9; color: #2e7d32; }
.summary .streak.down { background: #fdecea; color: #c62828; }
.summary .counts { margin: .8em 0 .2em; font-family: ui-monospace, monospace; font-size: 12.5px; }
.summary .counts span { margin-right: 1em; }
.summary .counts .k { color: #2e7d32; }
.summary .counts .s { color: #c62828; }
.summary .counts .t { color: #ef6c00; }
.summary .counts .x { color: #757575; }
.summary .counts .e { color: #6a1b9a; }
.summary .aux-line { color: #666; font-size: 12.5px; }
.aux { margin-right: .3em; }
.chart svg { width: 100%; height: auto; max-height: 160px; }
.chart .spark { fill: none; stroke: #3949ab; stroke-width: 2; }
.chart circle { fill: #3949ab; stroke: #fff; stroke-width: 1.5; }
.chart circle.anchor { fill: #ef6c00; stroke: #fff; stroke-width: 1.5; }
.chart .axis { stroke: #ccc; stroke-width: 1; }
.chart .axis-label { color: #888; font-size: 11.5px; margin-top: .3em; }
.table-wrap { padding: 0; overflow: hidden; }
.table-wrap h2 { padding: 1em 1.2em 0; }
table { width: 100%; border-collapse: collapse; font-family: ui-monospace, monospace; font-size: 12.5px; }
th, td { padding: .5em .8em; text-align: left; border-bottom: 1px solid #eee; }
th { background: #fafafa; font-weight: 600; color: #555; font-size: 11.5px; text-transform: uppercase; letter-spacing: .04em; }
td.score { font-weight: 600; }
td.up { color: #2e7d32; }
td.down { color: #c62828; }
td.flat { color: #999; }
td.ts { white-space: nowrap; color: #555; }
td.git { color: #555; }
tr.baseline td { background: #fff8f0; }
.badge { display: inline-block; margin-left: .5em; padding: .05em .45em; border-radius: 999px; background: #ef6c00; color: #fff; font-size: 10.5px; font-weight: 600; letter-spacing: .03em; vertical-align: middle; }
.surv-list { list-style: none; padding: 0; margin: 0; }
.surv { padding: .7em .9em; border-left: 3px solid #c62828; background: #fdecea; border-radius: 4px; margin-bottom: .6em; }
.surv-head { font-family: ui-monospace, monospace; font-size: 12.5px; }
.diff { margin-top: .4em; }
.diff pre { background: #fff; padding: .6em .9em; border-radius: 4px; overflow-x: auto; font-size: 12px; line-height: 1.4; border: 1px solid #f1d0cc; margin: 0; }
.hint { color: #777; font-size: 12px; margin-top: .3em; }
code { background: rgba(0,0,0,0.05); padding: 0 .3em; border-radius: 3px; }
.age { display: inline-block; font-size: 11px; font-weight: 600; padding: .05em .45em; border-radius: 999px; background: #eef2ff; color: #3949ab; margin-right: .4em; vertical-align: middle; }
.age.fresh { background: #fff3e0; color: #ef6c00; }
.age.chronic { background: #fce4ec; color: #ad1457; }
td.file { font-family: ui-monospace, monospace; }
td.count { font-weight: 600; font-variant-numeric: tabular-nums; text-align: right; }
td.bar-cell { width: 40%; padding: .35em .8em; }
td.bar-cell .bar { height: 10px; background: linear-gradient(90deg, #c62828, #ef6c00); border-radius: 3px; }
td.age { color: #555; font-size: 12px; white-space: nowrap; }
"#;

#[derive(clap::Args, Debug)]
pub(crate) struct DashboardArgs {
    /// Where to start the project-root walk. Defaults to cwd.
    #[arg(default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Custom path to the history log. Defaults to `.fermut/history.jsonl`
    /// under the project root (nearest ancestor of `<path>` with
    /// a project marker such as `pyproject.toml`, `setup.py` or `.git`).
    #[arg(long)]
    pub(crate) history_path: Option<std::path::PathBuf>,

    /// Output path for the generated HTML. Created if missing.
    #[arg(long, default_value = "fermut-dashboard.html")]
    pub(crate) output: std::path::PathBuf,

    /// Optional JSON report (from `fermut run --json`) used to
    /// attach inline source diffs to each survivor. Without it the
    /// survivor list still renders, but only the IDs are shown.
    #[arg(long)]
    pub(crate) report: Option<std::path::PathBuf>,

    /// How many trailing history entries to show in the chart and
    /// table. Defaults to 30.
    #[arg(long, default_value_t = 30)]
    pub(crate) limit: usize,

    /// After writing, hand the file off to the OS's default browser
    /// (`open` / `xdg-open` / `start`). Best-effort: a failure to
    /// launch the helper degrades to a printed hint, not a non-zero
    /// exit.
    #[arg(long)]
    pub(crate) open: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::CURRENT_SCHEMA_V;

    fn entry(ts: &str, score: f64, survivors: Option<&[&str]>) -> HistoryEntry {
        HistoryEntry {
            schema_version: CURRENT_SCHEMA_V,
            timestamp: ts.into(),
            mutation_score: score,
            killed: 0,
            survived: survivors.map(|s| s.len()).unwrap_or(0),
            timed_out: 0,
            skipped: 0,
            errored: 0,
            equivalent: 0,
            total: None,
            duration_ms: None,
            config_hash: None,
            fermut_version: None,
            git_sha: None,
            git_branch: None,
            survivor_ids: survivors.map(|s| s.iter().map(|x| x.to_string()).collect()),
            excluded_ids: None,
            baseline: false,
            partial: false,
            projects: Vec::new(),
        }
    }

    #[test]
    fn dashboard_html_has_expected_sections() {
        let entries = vec![
            entry("2026-01-01T00:00:00Z", 80.0, Some(&["a"])),
            entry("2026-01-02T00:00:00Z", 85.0, Some(&["a", "b"])),
        ];
        let html = render_dashboard(&entries, 10, None, Path::new("/tmp/history.jsonl"));
        assert!(html.contains("fermut dashboard"));
        assert!(html.contains("Latest run"));
        assert!(html.contains("Trend (2 runs)"));
        assert!(html.contains("History"));
        assert!(html.contains("Survivors (2)"));
        assert!(html.contains("85.0%"));
    }

    #[test]
    fn dashboard_scoreless_latest_shows_na_and_no_delta() {
        // Latest run scored nothing (killed+survived+timed_out == 0) → vacuous
        // 100.0. Headline must read N/A, no delta may carry over from the older
        // real run, and the trend header still counts both runs.
        let real = entry("2026-01-01T00:00:00Z", 80.0, Some(&["a"]));
        let scoreless = entry("2026-01-02T00:00:00Z", 100.0, Some(&[]));
        assert!(scoreless.is_scoreless());
        let html = render_dashboard(&[real, scoreless], 10, None, Path::new("/tmp/h.jsonl"));
        // Headline N/A, not a floored 100.0%.
        assert!(html.contains("big-score na"));
        assert!(html.contains(">N/A<"));
        // No summary delta pill carried over from the older run.
        assert!(!html.contains("class='delta"));
        // Header counts BOTH runs even though only the scored one is plotted.
        assert!(html.contains("Trend (2 runs)"));
    }

    #[test]
    fn dashboard_partial_latest_shows_score_but_no_delta() {
        // Latest run was `--max-time`-truncated → real subset score, but not
        // comparable. Headline shows its % (it IS a measurement, unlike a
        // scoreless run), yet no summary delta may be computed against it.
        let real = entry("2026-01-01T00:00:00Z", 80.0, Some(&["a"]));
        let mut partial = entry("2026-01-02T00:00:00Z", 40.0, Some(&["a", "b"]));
        partial.partial = true;
        assert!(!partial.is_scoreless() && !partial.is_comparable());
        let html = render_dashboard(&[real, partial], 10, None, Path::new("/tmp/h.jsonl"));
        // Real subset score is shown, not N/A.
        assert!(html.contains("40.0%"));
        assert!(!html.contains("big-score na"));
        // No summary delta pill: 80→40 would be a phantom -40 vs a subset.
        assert!(!html.contains("class='delta"));
        // The history row is badged partial and shows a "—" delta cell.
        assert!(html.contains("<span class='badge'>partial</span>"));
    }

    #[test]
    fn dashboard_partial_prior_does_not_seed_next_delta() {
        // full(80) → partial(40) → full(78). The last row's delta must be
        // 78−80 = −2 (vs the last FULL run), never 78−40 = +38 (vs the subset).
        let a = entry("2026-01-01T00:00:00Z", 80.0, Some(&["a"]));
        let mut b = entry("2026-01-02T00:00:00Z", 40.0, Some(&["a", "b"]));
        b.partial = true;
        let c = entry("2026-01-03T00:00:00Z", 78.0, Some(&["a", "c"]));
        let html = render_dashboard(&[a, b, c], 10, None, Path::new("/tmp/h.jsonl"));
        assert!(
            html.contains(">-2.0<"),
            "delta must skip the partial baseline"
        );
        assert!(
            !html.contains(">+38.0<"),
            "must not delta against the subset"
        );
    }

    #[test]
    fn dashboard_marks_the_baseline_anchor() {
        let mut anchor = entry("2026-01-01T00:00:00Z", 54.0, Some(&["a"]));
        anchor.baseline = true;
        let later = entry("2026-01-02T00:00:00Z", 70.0, Some(&["a"]));
        let html = render_dashboard(&[anchor, later], 10, None, Path::new("/tmp/h.jsonl"));
        // Table row tagged + badged, chart dot distinctly classed and titled.
        assert!(html.contains("<tr class='baseline'>"));
        assert!(html.contains("<span class='badge'>baseline</span>"));
        assert!(html.contains("class='anchor'"));
        assert!(html.contains("(baseline)"));
        // The ordinary later run carries none of the anchor markup.
        assert!(!html.contains("<tr class='baseline'><td class='ts'>2026-01-02"));
    }

    #[test]
    fn dashboard_handles_empty_history() {
        let html = render_dashboard(&[], 10, None, Path::new("/tmp/history.jsonl"));
        assert!(html.contains("No runs recorded yet"));
    }

    #[test]
    fn dashboard_celebrates_zero_survivors() {
        let entries = vec![entry("2026-01-01T00:00:00Z", 100.0, Some(&[]))];
        let html = render_dashboard(&entries, 10, None, Path::new("/tmp/history.jsonl"));
        assert!(html.contains("every mutant was detected"));
    }

    #[test]
    fn dashboard_notes_missing_survivor_ids_for_legacy_entries() {
        let entries = vec![entry("2026-01-01T00:00:00Z", 90.0, None)];
        let html = render_dashboard(&entries, 10, None, Path::new("/tmp/history.jsonl"));
        assert!(html.contains("pre-dates the field"));
    }

    #[test]
    fn dashboard_surfaces_config_mismatch_warning() {
        let mut a = entry("2026-01-01T00:00:00Z", 80.0, Some(&["x"]));
        let mut b = entry("2026-01-02T00:00:00Z", 90.0, Some(&["y"]));
        a.config_hash = Some("aaa".into());
        b.config_hash = Some("bbb".into());
        let html = render_dashboard(&[a, b], 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("Config mismatch"));
        assert!(html.contains("config_hash"));
    }

    #[test]
    fn dashboard_omits_warning_for_uniform_hashes() {
        let mut a = entry("2026-01-01T00:00:00Z", 80.0, Some(&["x"]));
        let mut b = entry("2026-01-02T00:00:00Z", 90.0, Some(&["y"]));
        a.config_hash = Some("same".into());
        b.config_hash = Some("same".into());
        let html = render_dashboard(&[a, b], 10, None, Path::new("/tmp/h.jsonl"));
        assert!(!html.contains("Config mismatch"));
    }

    #[test]
    fn dashboard_renders_by_file_card_and_age_badges() {
        // Two runs, three survivors in the latest: two in a.py, one in b.py.
        // "x" survives both runs → age 2 (chronic-ish); "z" appears only in
        // the latest → age 1 (fresh).
        let mut e1 = entry("2026-01-01T00:00:00Z", 80.0, None);
        e1.survivor_ids = Some(vec!["src/a.py@1:x->y".into()]);
        let mut e2 = entry("2026-01-02T00:00:00Z", 85.0, None);
        e2.survivor_ids = Some(vec![
            "src/a.py@1:x->y".into(),
            "src/a.py@2:m->n".into(),
            "src/b.py@1:p->q".into(),
        ]);
        let html = render_dashboard(&[e1, e2], 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("Survivors by file"));
        assert!(html.contains("src/a.py"));
        assert!(html.contains("src/b.py"));
        // Age badge present (at minimum for the fresh ones).
        assert!(html.contains("age 1"));
        assert!(html.contains("age 2"));
    }

    #[test]
    fn dashboard_writes_file_to_output_path() {
        let tmp = tempfile::tempdir().unwrap();
        let hist = tmp.path().join("history.jsonl");
        let e = entry("2026-01-01T00:00:00Z", 90.0, Some(&["x"]));
        history::append(&hist, &e).unwrap();
        let out = tmp.path().join("out").join("dash.html");
        dashboard(DashboardArgs {
            path: tmp.path().to_path_buf(),
            history_path: Some(hist),
            output: out.clone(),
            report: None,
            limit: 10,
            open: false,
        })
        .unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.contains("fermut dashboard"));
    }

    #[test]
    fn dashboard_renders_streak_chip_in_summary() {
        // Three monotonically improving runs → "improving 2 runs" streak.
        let entries = vec![
            entry("2026-01-01T00:00:00Z", 60.0, Some(&["a"])),
            entry("2026-01-02T00:00:00Z", 70.0, Some(&["a"])),
            entry("2026-01-03T00:00:00Z", 80.0, Some(&["a"])),
        ];
        let html = render_dashboard(&entries, 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("improving 2 runs"));
        assert!(html.contains("class='streak up'"));
    }

    #[test]
    fn dashboard_renders_down_and_flat_deltas_and_git_variants() {
        let mut a = entry("2026-01-01T00:00:00Z", 90.0, Some(&["a"]));
        a.git_sha = Some("abc".into());
        let mut b = entry("2026-01-02T00:00:00Z", 80.0, Some(&["a"]));
        b.git_branch = Some("main".into());
        let mut c = entry("2026-01-03T00:00:00Z", 70.0, Some(&["a"]));
        c.git_branch = Some("main".into());
        c.git_sha = Some("def".into());
        c.duration_ms = Some(2500);
        let html = render_dashboard(
            &[a.clone(), b.clone(), c],
            10,
            None,
            Path::new("/tmp/h.jsonl"),
        );
        assert!(html.contains("class='delta down'"));
        assert!(html.contains("regressing 2 runs"));
        assert!(html.contains("class='streak down'"));
        assert!(html.contains("· 2.5s"));
        assert!(html.contains("main@def"));

        // Flat delta + sha-only / branch-only summary git chip.
        let mut flat = b.clone();
        flat.mutation_score = 80.0;
        flat.git_branch = None;
        flat.git_sha = Some("only-sha".into());
        let html = render_dashboard(&[b.clone(), flat], 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("class='delta flat'"));
        assert!(html.contains("· only-sha</span>"));
        let html = render_dashboard(&[a, b], 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("· main</span>"));
    }

    #[test]
    fn dashboard_with_report_inlines_survivor_diff_and_chronic_age() {
        use crate::mutator::{Mutant, Operator};
        use ruff_text_size::TextRange;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("calc.py");
        std::fs::write(&src, "x = a + b\n").unwrap();
        let id = format!("{}@1:arith-op-swap:+->-", src.display());
        let m = Mutant {
            id: id.clone(),
            file: src.clone(),
            operator: Operator::ArithOpSwap,
            range: TextRange::new(6u32.into(), 7u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: String::new(),
            site: None,
        };
        let report_path = tmp.path().join("report.json");
        Report::new(vec![MutantOutcome::survived(m)])
            .write_json(&report_path)
            .unwrap();
        // Five consecutive runs with the same survivor → chronic age badge.
        let hist = tmp.path().join("history.jsonl");
        for day in 1..=5 {
            let e = entry(
                &format!("2026-01-0{day}T00:00:00Z"),
                50.0,
                Some(&[id.as_str()]),
            );
            history::append(&hist, &e).unwrap();
        }
        let out = tmp.path().join("dash.html");
        dashboard(DashboardArgs {
            path: tmp.path().to_path_buf(),
            history_path: Some(hist),
            output: out.clone(),
            report: Some(report_path),
            limit: 10,
            open: false,
        })
        .unwrap();
        let html = std::fs::read_to_string(&out).unwrap();
        assert!(html.contains("age chronic"), "five-run survivor is chronic");
        assert!(html.contains("<details class='diff'>"), "diff inlined");
        assert!(html.contains("x = a - b"), "diff shows the mutated line");
        assert!(!html.contains("Pass <code>--report"));
    }

    #[test]
    fn dashboard_streak_chip_omitted_when_no_streak() {
        // Two entries: not enough to call it a trend.
        let entries = vec![
            entry("2026-01-01T00:00:00Z", 60.0, Some(&["a"])),
            entry("2026-01-02T00:00:00Z", 70.0, Some(&["a"])),
        ];
        let html = render_dashboard(&entries, 10, None, Path::new("/tmp/h.jsonl"));
        assert!(!html.contains("class='streak"));
    }

    #[test]
    fn dashboard_limit_windows_flat_delta_down_streak_and_git_variants() {
        // Four regressing runs (90 → 80 → 70 → 70) with limit 3: the oldest is
        // cut from the window but still counted in the header total.
        let mut es: Vec<HistoryEntry> = [90.0, 80.0, 75.0, 75.0]
            .iter()
            .enumerate()
            .map(|(i, s)| entry(&format!("2026-01-0{}T00:00:00Z", i + 1), *s, Some(&["a"])))
            .collect();
        es[1].git_sha = Some("abc123".into()); // sha only
        es[2].git_branch = Some("dev".into()); // branch only
        es[3].git_branch = Some("main".into());
        es[3].git_sha = Some("def456".into());
        es[3].duration_ms = Some(2500);
        let html = render_dashboard(&es, 3, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("4 total entries"));
        assert!(html.contains("History (last 3)"));
        assert!(!html.contains("2026-01-01T00"), "oldest run windowed out");
        // 75 → 75 is a flat delta pill.
        assert!(html.contains("class='delta flat'>+0.0 pts"));
        assert!(html.contains("· 2.5s"));
        assert!(html.contains("main@def456"));
        assert!(html.contains("<td class='git'>abc123</td>"));
        assert!(html.contains("<td class='git'>dev</td>"));

        // Strictly regressing → down delta pill + regressing streak chip.
        let down: Vec<HistoryEntry> = [90.0, 80.0, 70.0]
            .iter()
            .enumerate()
            .map(|(i, s)| entry(&format!("2026-02-0{}T00:00:00Z", i + 1), *s, Some(&["a"])))
            .collect();
        let html = render_dashboard(&down, 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("class='delta down'>-10.0 pts"));
        assert!(html.contains("class='streak down'"));
        assert!(html.contains("regressing 2 runs"));
    }

    #[test]
    fn dashboard_summary_git_variants_and_chronic_age() {
        // A survivor present in five consecutive runs is badged chronic.
        let mut es: Vec<HistoryEntry> = (1..=5)
            .map(|i| entry(&format!("2026-01-0{i}T00:00:00Z"), 80.0, Some(&["x"])))
            .collect();
        es[4].git_sha = Some("abc123".into());
        let html = render_dashboard(&es, 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("<span class='age chronic'>age 5</span>"));
        assert!(html.contains("<span class='aux'>· abc123</span>"));
        es[4].git_sha = None;
        es[4].git_branch = Some("main".into());
        let html = render_dashboard(&es, 10, None, Path::new("/tmp/h.jsonl"));
        assert!(html.contains("<span class='aux'>· main</span>"));
    }

    #[test]
    fn dashboard_attaches_report_diff_to_matching_survivor() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("m.py");
        std::fs::write(&src, "x = a + b\n").unwrap();
        let id = "m.py@1:arith-op-swap:+->-";
        let report_json = serde_json::json!({"outcomes": [{
            "status": "survived",
            "mutant": {"id": id, "file": src, "operator": "arith-op-swap",
                       "range": [6, 7], "original": "+", "replacement": "-", "line": 1}
        }]});
        let report_path = tmp.path().join("report.json");
        std::fs::write(&report_path, report_json.to_string()).unwrap();
        let hist = tmp.path().join("history.jsonl");
        history::append(
            &hist,
            &entry("2026-01-01T00:00:00Z", 50.0, Some(&[id, "other"])),
        )
        .unwrap();
        let out = tmp.path().join("dash.html");
        dashboard(DashboardArgs {
            path: tmp.path().to_path_buf(),
            history_path: Some(hist),
            output: out.clone(),
            report: Some(report_path),
            limit: 10,
            open: false,
        })
        .unwrap();
        let html = std::fs::read_to_string(&out).unwrap();
        // Matched survivor: header with operator + original → replacement, and
        // an inline unified diff of the mutated line.
        assert!(html.contains("arith-op-swap"));
        assert!(html.contains("<code>+</code> → <code>-</code>"));
        assert!(html.contains("<details class='diff'>"));
        assert!(html.contains("+x = a - b"));
        // Unmatched survivor falls back to the "pass --report" hint.
        assert!(html.contains("<code>other</code>"));
    }

    fn runs(scores: &[f64]) -> Vec<HistoryEntry> {
        let ts = |i| format!("2026-01-0{}T00:00:00Z", i + 1);
        let run = |(i, s): (usize, &f64)| entry(&ts(i), *s, Some(&["a"]));
        scores.iter().enumerate().map(run).collect()
    }

    #[test]
    fn dashboard_limit_keeps_the_newest_runs() {
        let html = render_dashboard(&runs(&[50.0; 5]), 2, None, Path::new("h"));
        assert!(html.contains("History (last 2)"));
        assert!(!html.contains("2026-01-03") && html.contains("2026-01-04"));
    }

    #[test]
    fn dashboard_sparkline_spans_the_plot_area() {
        // 720x120 with 8 of padding: 0% on the bottom edge, 100% on the top.
        let html = render_sparkline(&runs(&[0.0, 25.0, 100.0]));
        assert!(
            html.contains("points='8.0,112.0 360.0,86.0 712.0,8.0'"),
            "{html}"
        );
        assert!(html.contains("x2='712' y2='112'"), "{html}");
        let html = render_sparkline(&runs(&[50.0]));
        assert!(html.contains("points='360.0,60.0'"), "a lone run: {html}");
    }

    #[test]
    fn dashboard_deltas_are_flat_only_within_a_twentieth_of_a_point() {
        // (from, to, summary pill, table cell). ±0.05 is the edge: the pill
        // still calls it flat, the table doesn't.
        for (from, to, pill, cell) in [
            (80.0, 90.0, "up'>+10.0 pts", "up'>+10.0<"),
            (90.0, 80.0, "down'>-10.0 pts", "down'>-10.0<"),
            (80.0, 80.0, "flat'>+0.0 pts", "flat'>0.0<"),
            (0.0, 0.05, "flat'>+0.1 pts", "up'>+0.1<"),
            (0.05, 0.0, "flat'>-0.1 pts", "down'>-0.1<"),
        ] {
            let window = runs(&[from, to]);
            let summary = render_summary(&window);
            assert!(
                summary.contains(&format!("<span class='delta {pill}</span>")),
                "{from} -> {to}: {summary}"
            );
            let table = render_trend_table(&window);
            assert!(
                table.contains(&format!("<td class='{cell}/td>")),
                "{from} -> {to}: {table}"
            );
        }
    }

    #[test]
    fn dashboard_names_branch_and_commit_together() {
        let mut window = runs(&[80.0]);
        window[0].git_branch = Some("main".into());
        window[0].git_sha = Some("def456".into());
        assert!(render_summary(&window).contains("<span class='aux'>· main@def456</span>"));
        assert!(render_trend_table(&window).contains("<td class='git'>main@def456</td>"));
    }

    #[test]
    fn dashboard_bars_are_shares_of_the_worst_file() {
        let ids = ["a.py@1:x->y", "a.py@2:x->y", "b.py@1:x->y"];
        let html = render_by_file(&[entry("2026-01-01T00:00:00Z", 50.0, Some(&ids))]);
        assert!(html.contains("style='width:100%'"), "{html}");
        assert!(html.contains("style='width:50%'"), "{html}");
    }

    #[test]
    fn dashboard_age_badge_grades_fresh_and_repeat_survivors() {
        let old = entry("2026-01-01T00:00:00Z", 50.0, Some(&["a"]));
        let new = entry("2026-01-02T00:00:00Z", 50.0, Some(&["a", "b"]));
        let html = render_survivors(&[old, new], None);
        assert!(html.contains("<span class='age'>age 2</span>"), "{html}");
        assert!(
            html.contains("<span class='age fresh'>age 1</span>"),
            "{html}"
        );
    }

    #[test]
    fn dashboard_errors_on_unreadable_report() {
        let tmp = tempfile::tempdir().unwrap();
        let hist = tmp.path().join("history.jsonl");
        history::append(&hist, &entry("2026-01-01T00:00:00Z", 50.0, Some(&[]))).unwrap();
        let err = dashboard(DashboardArgs {
            path: tmp.path().to_path_buf(),
            history_path: Some(hist),
            output: tmp.path().join("dash.html"),
            report: Some(tmp.path().join("missing.json")),
            limit: 10,
            open: false,
        });
        assert!(err.is_err());
        assert!(!tmp.path().join("dash.html").exists());
    }
}
