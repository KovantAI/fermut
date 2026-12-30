//! `fermut hook ...` — the Claude Code plugin's hooks. Each reads the hook's
//! JSON on stdin and prints nothing when it doesn't apply: a hook that gets in
//! the way gets uninstalled.
//!
//! - `claude-stop` (Stop): when the agent finishes a turn, mutation-test the
//!   lines it changed since the last commit and, if mutants survive, block the
//!   stop with a list of them so the agent writes the missing tests. Opt-in
//!   (`FERMUT_STOP_HOOK=1`) and time-capped.
//! - `claude-pre-tool` (PreToolUse): ask the user before the agent raises the
//!   score without tests — an ignore pragma, a ledger entry, or a config edit
//!   that drops mutants or lowers the gate. On unless `FERMUT_GUARD=0`.
//! - `claude-session-start` (SessionStart): one line on the project's last
//!   score, from `.fermut/history.jsonl`.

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
/// `--config` for the run, relative to the project root. The plugin's hook
/// command is fixed, so the environment is where a project can say it.
const CONFIG_ENV: &str = "FERMUT_STOP_HOOK_CONFIG";
/// Survivors listed in the message; the rest are counted.
const LISTED: usize = 10;

// The `claude-` prefix is the CLI name `hooks.json` calls; other agents' hooks
// would sit beside them.
#[allow(clippy::enum_variant_names)]
#[derive(clap::Subcommand, Debug)]
pub(crate) enum HookCmd {
    /// Claude Code Stop hook.
    ClaudeStop,
    /// Claude Code PreToolUse hook (Edit, Write, MultiEdit, Bash).
    ClaudePreTool,
    /// Claude Code SessionStart hook.
    ClaudeSessionStart,
}

#[derive(Deserialize, Default)]
struct StopInput {
    #[serde(default)]
    stop_hook_active: bool,
    #[serde(default)]
    cwd: Option<PathBuf>,
}

pub(crate) fn run(cmd: HookCmd) -> Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let out = match cmd {
        HookCmd::ClaudeStop => {
            let input: StopInput = serde_json::from_str(&raw).unwrap_or_default();
            let enabled =
                std::env::var(ENABLE_ENV).is_ok_and(|v| matches!(v.as_str(), "1" | "true"));
            claude_stop(&input, enabled)
        }
        HookCmd::ClaudePreTool => {
            let off = std::env::var(GUARD_ENV).is_ok_and(|v| matches!(v.as_str(), "0" | "false"));
            let input: PreToolInput = serde_json::from_str(&raw).unwrap_or_default();
            if off {
                None
            } else {
                claude_pre_tool(&input)
            }
        }
        HookCmd::ClaudeSessionStart => {
            let input: StopInput = serde_json::from_str(&raw).unwrap_or_default();
            let cwd = input.cwd.or_else(|| std::env::current_dir().ok());
            cwd.and_then(|c| session_start(&c))
        }
    };
    if let Some(out) = out {
        println!("{out}");
    }
    Ok(())
}

/// `FERMUT_GUARD=0` turns the PreToolUse guard off.
const GUARD_ENV: &str = "FERMUT_GUARD";

use crate::report::suppressions::GUARDED_KEYS;

#[derive(Deserialize, Default)]
struct PreToolInput {
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    tool_input: serde_json::Value,
}

/// Why this tool call can raise the score without a test, if it can.
fn gaming_reason(input: &PreToolInput) -> Option<String> {
    let ti = &input.tool_input;
    let s = |k: &str| ti.get(k).and_then(|v| v.as_str()).unwrap_or("");
    if input.tool_name == "Bash" {
        return s("command").contains("fermut ledger add").then(|| {
            "command adds mutants to the fermut ledger, which drops them from the score".into()
        });
    }
    let path = Path::new(s("file_path"));
    let (old, new) = match input.tool_name.as_str() {
        // A Write replaces whatever is on disk.
        "Write" => (
            std::fs::read_to_string(path).unwrap_or_default(),
            s("content").to_string(),
        ),
        "Edit" => (s("old_string").to_string(), s("new_string").to_string()),
        "MultiEdit" => {
            let edits = ti.get("edits").and_then(|e| e.as_array());
            let join = |k: &str| {
                edits
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.get(k)?.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            (join("old_string"), join("new_string"))
        }
        _ => return None,
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == "ledger.toml" && path.parent().is_some_and(|p| p.ends_with(".fermut")) {
        return Some("edit changes the fermut ledger, which drops mutants from the score".into());
    }
    if new.matches("fermut: ignore").count() > old.matches("fermut: ignore").count() {
        return Some(
            "edit adds a `# fermut: ignore` marker, which drops mutants from the score".into(),
        );
    }
    // pyproject.toml: only edits that touch `[tool.fermut]` (an Edit's
    // old_string around it, or a Write of a file that has it), so a ruff
    // `exclude` alone doesn't ask.
    let is_config = || match name {
        "fermut.toml" => true,
        "pyproject.toml" => old.contains("tool.fermut") || new.contains("tool.fermut"),
        // Whole files only: an Edit's fragment (`exclude = []`) fits any tool.
        // Before or after, so an edit that breaks or repairs the file counts.
        _ => {
            let disk = std::fs::read_to_string(path).unwrap_or_default();
            is_config_text(&disk) || is_config_text(&after_edit(input, disk))
        }
    };
    if guarded_lines(&old) != guarded_lines(&new) && is_config() {
        return Some(format!(
            "edit changes a fermut setting that can drop mutants or lower the gate ({})",
            GUARDED_KEYS.join(", ")
        ));
    }
    None
}

/// The file's text once the tool call is applied to `disk`.
fn after_edit(input: &PreToolInput, disk: String) -> String {
    let ti = &input.tool_input;
    let s = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or("").to_string();
    let apply = |text: String, e: &serde_json::Value| {
        let all = e["replace_all"].as_bool().unwrap_or(false);
        let count = if all { usize::MAX } else { 1 };
        text.replacen(&s(e, "old_string"), &s(e, "new_string"), count)
    };
    match input.tool_name.as_str() {
        "Write" => s(ti, "content"),
        "MultiEdit" => ti["edits"]
            .as_array()
            .into_iter()
            .flatten()
            .fold(disk, apply),
        _ => apply(disk, ti),
    }
}

/// Whether `text` is a fermut config. A `--config` file can have any name and
/// the hook isn't told which, so go by content: the schema rejects unknown
/// keys, which rules out nearly every other TOML file.
fn is_config_text(text: &str) -> bool {
    !text.trim().is_empty() && toml::from_str::<crate::config::file::FileConfig>(text).is_ok()
}

/// Lines setting a guarded key or an entry of the `custom_ops` table, trimmed,
/// in order. An edit may not show the table's header, so its entries are told
/// by their `"module:function"` value.
fn guarded_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            let value = l.split_once('=').map(|(_, v)| v.trim());
            let custom_op = value
                .and_then(|v| v.split(['"', '\'']).nth(1)?.split_once(':'))
                .is_some_and(|(module, function)| {
                    let dotted = |s: &str| {
                        s.split('.')
                            .all(|p| p.starts_with(|c: char| c.is_alphabetic() || c == '_'))
                    };
                    dotted(module) && dotted(function)
                });
            custom_op
                || GUARDED_KEYS.iter().any(|k| {
                    l.strip_prefix(k)
                        .is_some_and(|rest| rest.trim_start().starts_with('='))
                })
        })
        .collect()
}

fn claude_pre_tool(input: &PreToolInput) -> Option<String> {
    let why = gaming_reason(input)?;
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "ask",
                "permissionDecisionReason": format!(
                    "fermut: this {why}. Approve only if no test can catch the mutant."
                ),
            }
        })
        .to_string(),
    )
}

/// One line of context for a new session, from the last history entry.
fn session_start(cwd: &Path) -> Option<String> {
    let root = crate::util::root::resolve_root(cwd);
    let entries = crate::history::load(&root.join(".fermut").join("history.jsonl")).ok()?;
    let last = entries.last()?;
    let mut line = format!(
        "fermut (mutation testing) is set up here. Last run {}: score {:.1}%, {} survived, {} killed.",
        last.timestamp, last.mutation_score, last.survived, last.killed
    );
    if let Some(top) = last
        .survivor_ids
        .as_deref()
        .and_then(|ids| top_file(ids, &root))
    {
        line.push_str(&format!(" Most survivors: {top}."));
    }
    line.push_str(
        " `fermut next` (or the fermut MCP tools) gives the next survivor to kill; \
         the fermut-mutation-testing skill has the workflow.",
    );
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": line,
            }
        })
        .to_string(),
    )
}

/// The file with the most survivor ids (`file@...` or `file::...`),
/// relative to `root` when under it.
fn top_file(ids: &[String], root: &Path) -> Option<String> {
    let prefix = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR);
    let mut counts: std::collections::HashMap<&str, usize> = Default::default();
    for id in ids {
        let id = id.strip_prefix(&prefix).unwrap_or(id);
        // Not `:`: a Windows drive letter has one.
        let file = id.split(['@']).next().unwrap_or(id);
        let file = file.split("::").next().unwrap_or(file);
        *counts.entry(file).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
        .map(|(f, n)| format!("{f} ({n})"))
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
    let root = crate::util::root::resolve_root(&cwd);
    let config = stop_config(std::env::var_os(CONFIG_ENV), &root);
    let dir = tempfile::tempdir().ok()?;
    let report_path = dir.path().join("report.json");
    let mut cmd = Command::new(std::env::current_exe().ok()?);
    if let Some(config) = &config {
        cmd.arg("--config").arg(config);
    }
    let ran = cmd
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
        let flag = config.map_or(String::new(), |c| format!(" --config {}", c.display()));
        return Some(
            serde_json::json!({
                "systemMessage": format!(
                    "fermut stop hook: `fermut run --since HEAD{flag}` failed; run it by hand to see why."
                ),
            })
            .to_string(),
        );
    };
    block_on_survivors(&report, &root)
}

/// The config file for the stop hook's run: the hook's own `--config`, else
/// [`CONFIG_ENV`] against the project root (the agent may be in a subfolder).
fn stop_config(env: Option<std::ffi::OsString>, root: &Path) -> Option<PathBuf> {
    crate::config::explicit_config()
        .map(Path::to_path_buf)
        .or_else(|| env.filter(|v| !v.is_empty()).map(|v| root.join(v)))
}

/// Uncommitted changes (staged, unstaged or untracked) to a `.py` file. By
/// default git lists a new folder as `new/` only, and quotes unusual names.
fn python_changed(cwd: &Path) -> bool {
    Command::new("git")
        .current_dir(cwd)
        .args(["status", "--porcelain", "-z", "--untracked-files=all"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split('\0')
                .any(|entry| entry.ends_with(".py"))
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

    fn pre(tool: &str, input: serde_json::Value) -> Option<String> {
        gaming_reason(&PreToolInput {
            tool_name: tool.into(),
            tool_input: input,
        })
    }

    #[test]
    fn guard_asks_on_score_gaming_edits_only() {
        use serde_json::json;
        // Ignore markers, added but not kept or removed.
        assert!(pre("Edit", json!({"file_path": "a.py", "old_string": "x = 1", "new_string": "x = 1  # fermut: ignore"})).is_some());
        assert!(pre("Edit", json!({"file_path": "a.py", "old_string": "x = 1  # fermut: ignore", "new_string": "x = 2  # fermut: ignore"})).is_none());
        assert!(pre("MultiEdit", json!({"file_path": "a.py", "edits": [{"old_string": "a", "new_string": "b"}, {"old_string": "c", "new_string": "c  # fermut: ignore-start"}]})).is_some());
        // Ledger, by file and by command.
        assert!(pre(
            "Write",
            json!({"file_path": "/r/.fermut/ledger.toml", "content": "[[mutant]]"})
        )
        .is_some());
        assert!(pre(
            "Bash",
            json!({"command": "fermut ledger add k --kind equivalent --reason x"})
        )
        .is_some());
        assert!(pre("Bash", json!({"command": "fermut run"})).is_none());
        // Config: guarded keys only, and pyproject only around [tool.fermut].
        assert!(pre("Edit", json!({"file_path": "fermut.toml", "old_string": "fail_under = 80", "new_string": "fail_under = 60"})).is_some());
        assert!(pre(
            "Edit",
            json!({"file_path": "fermut.toml", "old_string": "jobs = 4", "new_string": "jobs = 8"})
        )
        .is_none());
        assert!(pre("Edit", json!({"file_path": "fermut.toml", "old_string": "x", "new_string": "x\nskip_ops = [\"number-shift\"]"})).is_some());
        assert!(pre("Edit", json!({"file_path": "pyproject.toml", "old_string": "[tool.ruff]\nexclude = []", "new_string": "[tool.ruff]\nexclude = [\"a\"]"})).is_none());
        assert!(pre("Edit", json!({"file_path": "pyproject.toml", "old_string": "[tool.fermut]\nexclude = []", "new_string": "[tool.fermut]\nexclude = [\"a/**\"]"})).is_some());
        // An entry of `[custom_ops]`, its header out of sight; not other strings.
        assert!(pre("Edit", json!({"file_path": "fermut.toml", "old_string": "drop-timeout = \"acme.ops:drop\"", "new_string": ""})).is_some());
        assert!(pre("Edit", json!({"file_path": "fermut.toml", "old_string": "python = \"C:/a\"", "new_string": "python = \"C:/b\""})).is_none());
        // Ordinary edits.
        assert!(pre("Edit", json!({"file_path": "tests/test_a.py", "old_string": "a", "new_string": "assert f() == 2"})).is_none());
        assert!(pre("Read", json!({"file_path": ".fermut/ledger.toml"})).is_none());
    }

    #[test]
    fn guard_compares_a_write_with_the_file_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.py");
        std::fs::write(&path, "x = 1  # fermut: ignore\n").unwrap();
        let write = |content: &str| {
            pre(
                "Write",
                serde_json::json!({"file_path": path, "content": content}),
            )
        };
        // Same marker count as on disk: fine; one more: asks.
        assert!(write("x = 2  # fermut: ignore\n").is_none());
        assert!(write("x = 2  # fermut: ignore\ny = 3  # fermut: ignore\n").is_some());
    }

    #[test]
    fn guard_knows_a_config_file_of_any_name_by_its_content() {
        let tmp = tempfile::tempdir().unwrap();
        let edit = |name: &str, body: &str, old: &str, new: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, body).unwrap();
            pre(
                "Edit",
                serde_json::json!({"file_path": path, "old_string": old, "new_string": new}),
            )
        };
        let cfg = "source_root = \"../src\"\nfail_under = 80\njobs = 4\n";
        assert!(edit("pr.toml", cfg, "fail_under = 80", "fail_under = 60").is_some());
        assert!(edit("pr.toml", cfg, "jobs = 4", "jobs = 8").is_none());
        // Another tool's TOML, with a key fermut also guards.
        let ruff = "line-length = 100\nexclude = []\n";
        assert!(edit("ruff.toml", ruff, "exclude = []", "exclude = [\"a\"]").is_none());
        // Broken on disk, valid after the edit; and the other way round.
        let broken = "fail_under = 80\njobs = \n";
        assert!(edit("pr.toml", broken, broken, "fail_under = 60\n").is_some());
        assert!(edit("pr.toml", cfg, "fail_under = 80", "fail_under = ").is_some());
        // An Edit that creates the file, and a MultiEdit.
        let new = tmp.path().join("created.toml");
        assert!(pre("Edit", serde_json::json!({"file_path": new, "old_string": "", "new_string": "fail_under = 10\n"})).is_some());
        std::fs::write(&new, broken).unwrap();
        let edits = serde_json::json!([
            {"old_string": "jobs = \n", "new_string": ""},
            {"old_string": "80", "new_string": "60"},
            {"old_string": "fail_under = 60", "new_string": "fail_under = 50"},
        ]);
        assert!(pre(
            "MultiEdit",
            serde_json::json!({"file_path": new, "edits": edits})
        )
        .is_some());

        // A new file: only the written content can tell.
        let write = |content: &str| {
            pre(
                "Write",
                serde_json::json!({"file_path": tmp.path().join("new.toml"), "content": content}),
            )
        };
        assert!(write("fail_under = 10\n").is_some());
        assert!(write(ruff).is_none());
    }

    #[test]
    fn python_changed_sees_new_folders_and_quoted_names() {
        let changed = |file: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let init = Command::new("git")
                .args(["init", "-q"])
                .current_dir(tmp.path())
                .status();
            assert!(init.unwrap().success());
            std::fs::write(tmp.path().join(".gitignore"), "ignored/\n").unwrap();
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x = 1\n").unwrap();
            python_changed(tmp.path())
        };
        assert!(changed("new/deep/a.py"));
        assert!(changed("my file.py"));
        assert!(!changed("new/notes.md"));
        assert!(!changed("ignored/a.py"));
    }

    #[test]
    fn stop_config_resolves_against_the_project_root() {
        let root = Path::new("/repo");
        assert_eq!(
            stop_config(Some("ci/pr.toml".into()), root),
            Some(root.join("ci/pr.toml"))
        );
        assert_eq!(stop_config(Some("".into()), root), None);
        assert_eq!(stop_config(None, root), None);
    }

    #[test]
    fn guard_output_asks() {
        let input = PreToolInput {
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({"command": "fermut ledger add k"}),
        };
        let v: serde_json::Value = serde_json::from_str(&claude_pre_tool(&input).unwrap()).unwrap();
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "ask");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    }

    #[test]
    fn session_start_is_silent_without_history_and_summarizes_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        assert!(session_start(tmp.path()).is_none());
        let dir = tmp.path().join(".fermut");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("history.jsonl"),
            r#"{"schema_version":1,"timestamp":"2026-12-18T10:00:00Z","mutation_score":84.2,"killed":80,"survived":15,"timed_out":0,"skipped":0,"errored":0,"survivor_ids":["pkg/a.py@1:x","pkg/a.py@2:x","pkg/b.py@3:x"]}"#,
        )
        .unwrap();
        let out = session_start(tmp.path()).expect("summary");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("score 84.2%, 15 survived"), "{ctx}");
        assert!(ctx.contains("Most survivors: pkg/a.py (2)"), "{ctx}");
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
