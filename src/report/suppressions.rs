//! Suppressions a diff adds: changes that raise the score without a test.
//! The Claude Code guard hook (`fermut hook claude-pre-tool`) asks before an
//! agent makes one; this lists them for the reviewer of any author's change,
//! on `--diff-only`/`--since` runs (in the run summary, the Markdown report
//! and so `fermut pr-comment`).
//!
//! Counted: `# fermut: ignore` markers added to any file, entries added to a
//! `.fermut/ledger.toml`, and any change to a guarded setting
//! ([`GUARDED_KEYS`], at any depth so `[[overrides]]` count) in a
//! `fermut.toml` or a `pyproject.toml`'s `[tool.fermut]`. Untracked files are
//! not seen (like `git diff`); in CI the change is committed.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::report::MutantOutcome;

/// Config keys whose change can raise the score without a test: they drop
/// mutants or lower the gate. Shared with the guard hook.
pub const GUARDED_KEYS: &[&str] = &[
    "ops",
    "skip_ops",
    "operators",
    "include",
    "exclude",
    "ignore_patterns",
    "custom_ops",
    "fail_under",
    "fail-under",
    "sample",
];

const MARKER: &str = "fermut: ignore";

/// One line per suppression the diff from `commit` to the working tree adds,
/// paths relative to the repository top.
pub fn added(commit: &str, cwd: &Path) -> Result<Vec<String>> {
    let top = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(top.trim());
    let diff = git(
        top,
        &["diff", "--unified=0", "--no-color", "--no-ext-diff", commit],
    )?;
    // A `--config` file can have any name, so the scan has to be told.
    let explicit = crate::config::explicit_config().and_then(|p| {
        let rel = p.strip_prefix(top.canonicalize().ok()?).ok()?;
        Some(rel.to_string_lossy().replace('\\', "/"))
    });
    let scan = scan(&diff, explicit.as_deref());
    let mut out = Vec::new();
    for (file, n) in &scan.ignores {
        if *n > 0 {
            out.push(format!("`{file}`: {n} `# {MARKER}` marker(s) added"));
        }
    }
    for (file, n) in &scan.ledger {
        if *n > 0 {
            out.push(format!("`{file}`: {n} ledger entr(y/ies) added"));
        }
    }
    for file in &scan.configs {
        let old = git(top, &["show", &format!("{commit}:{file}")]).unwrap_or_default();
        let new = std::fs::read_to_string(top.join(file)).unwrap_or_default();
        let pyproject = file.ends_with("pyproject.toml");
        let (old, new) = (guarded(&old, pyproject), guarded(&new, pyproject));
        let keys: std::collections::BTreeSet<_> = old.keys().chain(new.keys()).collect();
        for k in keys {
            let (a, b) = (old.get(k), new.get(k));
            if a != b {
                let show = |v: Option<&String>| v.map_or("(unset)".into(), |v| format!("`{v}`"));
                out.push(format!("`{file}`: `{k}` {} → {}", show(a), show(b)));
            }
        }
    }
    Ok(out)
}

/// Mutants a `.fermut/ledger.toml` entry took out of the score.
pub fn ledger_excluded(outcomes: &[MutantOutcome]) -> usize {
    outcomes
        .iter()
        .filter(|o| matches!(o, MutantOutcome::Equivalent { source, .. } if source.starts_with("ledger:")))
        .count()
}

#[derive(Default, Debug)]
struct Scan {
    /// Net `fermut: ignore` markers added, per file.
    ignores: BTreeMap<String, i64>,
    /// Net ledger `key =` lines added, per ledger file.
    ledger: BTreeMap<String, i64>,
    /// fermut.toml / pyproject.toml files the diff touches, and the `--config` one.
    configs: Vec<String>,
}

/// Reads a `git diff --unified=0` (no `--relative`: paths from the top).
/// `config`: the `--config` file, spelled the same way.
fn scan(diff: &str, config: Option<&str>) -> Scan {
    let mut s = Scan::default();
    let mut file = String::new();
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            // `/dev/null` for a deleted file: nothing it adds.
            file = path.strip_prefix("b/").unwrap_or("").to_string();
            let name = file.rsplit('/').next().unwrap_or("");
            if matches!(name, "fermut.toml" | "pyproject.toml") || config == Some(file.as_str()) {
                s.configs.push(file.clone());
            }
            continue;
        }
        if line.starts_with("--- ") || file.is_empty() {
            continue;
        }
        let sign = match line.as_bytes().first() {
            Some(b'+') => 1,
            Some(b'-') => -1,
            _ => continue,
        };
        let body = &line[1..];
        if body.contains(MARKER) {
            *s.ignores.entry(file.clone()).or_default() += sign;
        }
        if file.ends_with(".fermut/ledger.toml")
            && body
                .trim_start()
                .strip_prefix("key")
                .is_some_and(|r| r.trim_start().starts_with('='))
        {
            *s.ledger.entry(file.clone()).or_default() += sign;
        }
    }
    s
}

/// Guarded settings in a fermut config, by dotted path. A file that doesn't
/// parse reads as empty: the change still shows, as keys appearing.
fn guarded(text: &str, pyproject: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(doc) = text.parse::<toml::Table>() else {
        return out;
    };
    let root = if pyproject {
        match doc.get("tool").and_then(|t| t.get("fermut")) {
            Some(v) => v.clone(),
            None => return out,
        }
    } else {
        toml::Value::Table(doc)
    };
    walk("", &root, &mut out);
    out
}

fn walk(prefix: &str, v: &toml::Value, out: &mut BTreeMap<String, String>) {
    match v {
        toml::Value::Table(t) => {
            for (k, v) in t {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if GUARDED_KEYS.contains(&k.as_str()) {
                    out.insert(path, v.to_string());
                } else {
                    walk(&path, v, out);
                }
            }
        }
        toml::Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                walk(&format!("{prefix}[{i}]"), v, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .context("could not run `git`")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_counts_net_markers_ledger_keys_and_configs() {
        let diff = "\
diff --git a/src/a.py b/src/a.py
--- a/src/a.py
+++ b/src/a.py
@@ -1 +1,2 @@
-x = 1  # fermut: ignore
+x = 1  # fermut: ignore
+y = 2  # fermut: ignore[ror]
--- a/src/b.py
+++ b/src/b.py
@@ -1 +1 @@
-z = 3  # fermut: ignore
+z = 3
--- a/.fermut/ledger.toml
+++ b/.fermut/ledger.toml
@@ -0,0 +1,3 @@
+[[mutant]]
+key = \"src/a.py::f@1:ror:<-><=\"
+reason = \"bounds\"
--- a/fermut.toml
+++ b/fermut.toml
@@ -1 +1 @@
-fail_under = 90
+fail_under = 80
--- a/gone.py
+++ /dev/null
@@ -1 +0,0 @@
-w = 1  # fermut: ignore
";
        let s = scan(diff, None);
        assert_eq!(s.ignores.get("src/a.py"), Some(&1));
        assert_eq!(s.ignores.get("src/b.py"), Some(&-1));
        assert_eq!(s.ignores.get("gone.py"), None);
        assert_eq!(s.ledger.get(".fermut/ledger.toml"), Some(&1));
        assert_eq!(s.configs, vec!["fermut.toml".to_string()]);

        let diff = "--- a/ci/pr.toml\n+++ b/ci/pr.toml\n@@ -1 +1 @@\n-a = 1\n+a = 2\n";
        assert!(scan(diff, None).configs.is_empty());
        assert_eq!(scan(diff, Some("ci/pr.toml")).configs, vec!["ci/pr.toml"]);
    }

    #[test]
    fn guarded_reads_nested_overrides_and_only_tool_fermut() {
        let g = guarded(
            "fail_under = 90\njobs = 4\n[[overrides]]\npath = \"x\"\nskip_ops = [\"ror\"]\n",
            false,
        );
        assert_eq!(g.get("fail_under").map(String::as_str), Some("90"));
        assert_eq!(
            g.get("overrides[0].skip_ops").map(String::as_str),
            Some("[\"ror\"]")
        );
        assert!(!g.contains_key("jobs"));

        let p = guarded(
            "[tool.ruff]\nexclude = [\"a\"]\n[tool.fermut]\nexclude = [\"b\"]\n",
            true,
        );
        assert_eq!(p.len(), 1);
        assert_eq!(p.get("exclude").map(String::as_str), Some("[\"b\"]"));
    }

    #[test]
    fn added_reports_a_real_repo_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(d)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "git {args:?}");
        };
        let write = |f: &str, text: &str| {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), text).unwrap();
        };
        run(&["init", "-q"]);
        write("fermut.toml", "exclude = [\"a\"]\nfail_under = 90\n");
        write("pyproject.toml", "[project]\nname = \"a\"\n");
        write("m.py", "x = 1\n");
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ]);
        // Changed: a guarded key (an unchanged one beside it is not listed).
        write("fermut.toml", "exclude = [\"a\"]\nfail_under = 80\n");
        // Changed, but no [tool.fermut]: nothing guarded.
        write("pyproject.toml", "[project]\nname = \"b\"\n");
        // New and unparseable: reads as empty.
        write("sub/fermut.toml", "fail_under = [\n");
        write("m.py", "x = 1  # fermut: ignore\n");
        write(".fermut/ledger.toml", "[[mutant]]\nkey = \"m.py::x\"\n");
        run(&["add", "."]);
        let got = added("HEAD", d).unwrap();
        assert_eq!(
            got,
            vec![
                "`m.py`: 1 `# fermut: ignore` marker(s) added".to_string(),
                "`.fermut/ledger.toml`: 1 ledger entr(y/ies) added".to_string(),
                "`fermut.toml`: `fail_under` `90` → `80`".to_string(),
            ]
        );
        let err = added("no-such-rev", d).unwrap_err().to_string();
        assert!(err.starts_with("git diff"), "{err}");
    }
}
