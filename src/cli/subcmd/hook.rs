//! `fermut hook claude-stop` — the Claude Code plugin's Stop hook.
//!
//! When the agent finishes a turn, mutation-test the lines it changed since
//! the last commit and, if mutants survive, block the stop with a list of
//! them so the agent writes the missing tests. Opt-in (`FERMUT_STOP_HOOK=1`),
//! time-capped, and silent when nothing applies: a hook that gets in the way
//! gets uninstalled.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use serde::Deserialize;

use crate::report::MutantOutcome;

/// Opt-in switch, set in the environment Claude Code runs hooks with (e.g.
/// `"env"` in `.claude/settings.json`).
const ENABLE_ENV: &str = "FERMUT_STOP_HOOK";
/// `--max-time` for the run, in seconds. Keep it under the hook's timeout in
/// `hooks.json`.
const MAX_TIME_ENV: &str = "FERMUT_STOP_HOOK_MAX_TIME";
const DEFAULT_MAX_TIME: u64 = 240;
/// Survivors listed in the message; the rest are counted.
const LISTED: usize = 10;

#[derive(clap::Subcommand, Debug)]
pub(crate) enum HookCmd {
    /// Claude Code Stop hook: reads the hook's JSON on stdin.
    ClaudeStop,
}

#[derive(Deserialize, Default)]
struct StopInput {
    #[serde(default)]
    stop_hook_active: bool,
    #[serde(default)]
    cwd: Option<PathBuf>,
}

pub(crate) fn run(cmd: HookCmd) -> Result<()> {
    match cmd {
        HookCmd::ClaudeStop => {
            let mut raw = String::new();
            std::io::stdin().read_to_string(&mut raw)?;
            let input: StopInput = serde_json::from_str(&raw).unwrap_or_default();
            let enabled =
                std::env::var(ENABLE_ENV).is_ok_and(|v| matches!(v.as_str(), "1" | "true"));
            if let Some(out) = claude_stop(&input, enabled) {
                println!("{out}");
            }
            Ok(())
        }
    }
}

/// The hook's stdout JSON, or `None` to let the stop go ahead silently.
fn claude_stop(input: &StopInput, enabled: bool) -> Option<String> {
    // Already continuing because of a Stop hook: never block twice in a row,
    // or an unkillable survivor would loop the agent forever.
    if !enabled || input.stop_hook_active {
        return None;
    }
    let cwd = input.cwd.clone().or_else(|| std::env::current_dir().ok())?;
    if !python_changed(&cwd) {
        return None;
    }
    let max_time = std::env::var(MAX_TIME_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MAX_TIME);
    let dir = tempfile::tempdir().ok()?;
    let report_path = dir.path().join("report.json");
    let ran = Command::new(std::env::current_exe().ok()?)
        .current_dir(&cwd)
        .args([
            "run",
            "--since",
            "HEAD",
            "--fail-under",
            "0",
            "--no-history",
        ])
        .args(["--max-time", &max_time.to_string(), "--json"])
        .arg(&report_path)
        .output();
    let report = match ran {
        Ok(o) if o.status.success() => crate::report::load(&report_path).ok(),
        _ => None,
    };
    let Some(report) = report else {
        return Some(
            serde_json::json!({
                "systemMessage": "fermut stop hook: `fermut run --since HEAD` failed; run it by hand to see why.",
            })
            .to_string(),
        );
    };
    block_on_survivors(&report, &crate::history::resolve_root(&cwd))
}

/// Uncommitted changes (staged, unstaged or untracked) to a `.py` file.
fn python_changed(cwd: &Path) -> bool {
    Command::new("git")
        .current_dir(cwd)
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.trim_end().ends_with(".py"))
        })
}

fn block_on_survivors(report: &crate::report::Report, root: &Path) -> Option<String> {
    let survivors: Vec<_> = report
        .outcomes
        .iter()
        .filter(|o| matches!(o, MutantOutcome::Survived { .. }))
        .map(|o| o.mutant())
        .collect();
    if survivors.is_empty() {
        return None;
    }
    let mut reason = format!(
        "fermut: {} mutant(s) in the lines you changed survive the tests, so the tests don't check that behavior. \
         Add or tighten tests until they fail on each mutant (fermut explain <key> shows one), \
         or tell the user why a mutant can't be told apart from the original.\n",
        survivors.len()
    );
    for m in survivors.iter().take(LISTED) {
        reason.push_str(&format!(
            "- {}:{} [{}] `{}` -> `{}`  key: {}\n",
            m.file.strip_prefix(root).unwrap_or(&m.file).display(),
            m.line,
            m.operator.name(),
            m.original,
            m.replacement,
            m.relative_key(root),
        ));
    }
    if survivors.len() > LISTED {
        reason.push_str(&format!(
            "- … and {} more (fermut show)\n",
            survivors.len() - LISTED
        ));
    }
    Some(serde_json::json!({ "decision": "block", "reason": reason }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::{Mutant, Operator};
    use crate::report::Report;
    use ruff_text_size::TextRange;
    use std::sync::Arc;

    fn mutant(root: &Path, line: u32) -> Arc<Mutant> {
        Arc::new(Mutant {
            id: format!("m{line}"),
            file: root.join("pkg/m.py"),
            operator: Operator::ArithOpSwap,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line,
            stmt_line: line,
            body_line: 0,
            key: String::new(),
            site: None,
        })
    }

    #[test]
    fn off_or_already_active_never_runs() {
        let active = StopInput {
            stop_hook_active: true,
            cwd: None,
        };
        assert!(claude_stop(&active, true).is_none());
        assert!(claude_stop(&StopInput::default(), false).is_none());
    }

    #[test]
    fn survivors_block_with_a_bounded_list_and_kills_pass() {
        let root = Path::new("/repo");
        let mut outcomes: Vec<MutantOutcome> = (1..=12)
            .map(|l| MutantOutcome::survived(mutant(root, l)))
            .collect();
        outcomes.push(MutantOutcome::killed(mutant(root, 99)));
        let out = block_on_survivors(&Report::new(outcomes), root).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["decision"], "block");
        let reason = v["reason"].as_str().unwrap();
        assert!(reason.contains("12 mutant(s)"), "{reason}");
        assert!(
            reason.contains("- pkg/m.py:1 [arith-op-swap] `+` -> `-`"),
            "{reason}"
        );
        assert!(reason.contains("and 2 more"), "{reason}");
        assert!(!reason.contains(":99 "), "{reason}");

        let all_killed = Report::new(vec![MutantOutcome::killed(mutant(root, 1))]);
        assert!(block_on_survivors(&all_killed, root).is_none());
    }
}
