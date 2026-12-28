//! GitLab Code Quality report: a JSON array of CodeClimate-style issues that
//! `artifacts:reports:codequality` shows in the merge request widget.
//!
//! One issue per survived (`major`) or errored (`minor`) mutant. Killed,
//! timed-out, equivalent and skipped mutants need no action and are left out.
//! Paths are relative to the git repository top, as GitLab requires, so a
//! package inside a monorepo still points at the right file. The fingerprint
//! hashes the mutant's key, which is anchored to its enclosing `def`, so an
//! edit elsewhere in the file doesn't turn a known survivor into a "new" one
//! (module-level keys are byte offsets, so there it can).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::report::{MutantOutcome, Report};

impl Report {
    /// Write the GitLab Code Quality JSON. `root` is the project root: the
    /// repository top is found from it, and it is the fallback base when the
    /// project isn't in a git checkout.
    pub fn write_codequality(&self, path: &Path, root: &Path) -> Result<()> {
        let s = serde_json::to_string_pretty(&self.codequality(root))
            .context("serializing Code Quality JSON")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(path, s).with_context(|| format!("writing {}", path.display()))
    }

    fn codequality(&self, root: &Path) -> Value {
        let base = repo_top(root);
        Value::Array(
            self.outcomes
                .iter()
                .filter_map(|o| issue(o, &base))
                .collect(),
        )
    }
}

/// The git top of `root`, else `root`; canonical so it strips cleanly from
/// canonical file paths (macOS `/var` vs `/private/var`).
pub(super) fn repo_top(root: &Path) -> PathBuf {
    let top = crate::report::suppressions::git(root, &["rev-parse", "--show-toplevel"])
        .map(|s| PathBuf::from(s.trim()))
        .unwrap_or_else(|_| root.to_path_buf());
    top.canonicalize().unwrap_or(top)
}

/// A mutant that needs action, as the Code Quality and SARIF reports show it.
pub(super) struct Finding {
    /// Errored rather than survived.
    pub errored: bool,
    /// Relative to the repository top, `/`-separated.
    pub path: String,
    pub fingerprint: String,
    pub message: String,
}

/// `None` for a mutant that needs no action. `base` is from [`repo_top`].
pub(super) fn finding(o: &MutantOutcome, base: &Path) -> Option<Finding> {
    let m = o.mutant();
    let (errored, what) = match o {
        MutantOutcome::Survived { .. } => (false, "survived: no test failed".to_string()),
        MutantOutcome::Error { message, .. } => {
            let first = message.lines().next().unwrap_or("").trim();
            let first: String = first.chars().take(200).collect();
            (true, format!("errored: {first}"))
        }
        _ => return None,
    };
    let file = m.file.canonicalize().unwrap_or_else(|_| m.file.clone());
    let rel = file
        .strip_prefix(base)
        .unwrap_or(&m.file)
        .to_string_lossy()
        .replace('\\', "/");
    // The key starts with the absolute file path; swap in the repo-relative
    // one so the fingerprint is the same at any checkout location.
    let key = m.key_or_id();
    let rest = key.strip_prefix(&*m.file.to_string_lossy()).unwrap_or(key);
    let fingerprint = hex::encode(Sha256::digest(format!("{rel}{rest}")));
    Some(Finding {
        errored,
        path: rel,
        fingerprint,
        message: format!(
            "Mutant {what} (`{}` → `{}`, {})",
            m.original,
            m.replacement,
            m.operator.name()
        ),
    })
}

fn issue(o: &MutantOutcome, base: &Path) -> Option<Value> {
    let f = finding(o, base)?;
    let m = o.mutant();
    Some(json!({
        "description": f.message,
        "check_name": format!("fermut/{}", m.operator.name()),
        "fingerprint": f.fingerprint,
        "severity": if f.errored { "minor" } else { "major" },
        "location": { "path": f.path, "lines": { "begin": m.line } },
    }))
}

#[cfg(test)]
mod tests;
