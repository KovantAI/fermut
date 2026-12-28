//! Per-mutant kill-set records (`--record-kill-sets`), the input to
//! `fermut subsume` and `--only-dominators`.
//!
//! Normal `fermut run` keeps only a Killed/Survived verdict per mutant — under
//! `-x` that is all pytest reveals (it stops at the first failing test).
//! Subsumption needs the *kill-set* `K(m)`: the full set of covering tests that
//! fail on the mutant. Mutant `a` subsumes `b` when `K(a) ⊆ K(b)`.
//!
//! When `--record-kill-sets <path>` is set the pytest runner drops `-x`, runs
//! every coverage-selected test, and emits one [`KillSetRecord`] per mutant it
//! actually runs (cache hits are skipped — pair with `--no-cache`). Failures
//! come from the reporter plugin's result, or the `-rfE` summary when the
//! plugin is off or failed to load. The engine drains the records after the
//! run and writes them as JSONL to `path`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

/// One mutant's kill-set, as recorded by a no-`-x` run.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KillSetRecord {
    /// The mutant's stable id (as in the normal report), so records join back to
    /// the mutant catalogue.
    pub mutant_id: String,
    /// `source_root`-relative file path (forward-slashed), matching the
    /// kill-order key convention so records are portable across checkouts.
    pub file: String,
    /// Mutation operator name (e.g. `arith-op-swap`).
    pub operator: String,
    /// 1-based line of the mutated token.
    pub line: u32,
    /// Verdict this run produced: `killed`, `survived`, `timed_out`, or `error`.
    /// `kill_set` is only meaningful when `killed`; the others carry it empty and
    /// exist so the analysis can tell "survived (K=∅)" from "not measured".
    pub status: &'static str,
    /// Covering tests that failed on this mutant — its kill-set `K(m)`. Empty
    /// unless `status == "killed"`. Deduped, in first-seen order.
    pub kill_set: Vec<String>,
}

/// Append kill-set records to `path` as JSONL (one JSON object per line),
/// creating or truncating the file. Called once by the engine after the run.
pub fn write_jsonl(path: &Path, records: &[KillSetRecord]) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating kill-set dir {}", parent.display()))?;
        }
    }
    let file = std::fs::File::create(path)
        .with_context(|| format!("creating kill-set file {}", path.display()))?;
    let mut w = std::io::BufWriter::new(file);
    for r in records {
        let line = serde_json::to_string(r).context("serializing kill-set record")?;
        writeln!(w, "{line}").context("writing kill-set record")?;
    }
    w.flush().context("flushing kill-set file")?;
    Ok(())
}

/// `<kill-sets>.tests.json`: hashes of the test files as recorded, so
/// `fermut subsume` can tell the recording from the tests it no longer matches.
fn test_hashes_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tests.json");
    PathBuf::from(s)
}

/// Write `hashes` (project-root-relative test file → sha256) beside `path`.
pub(crate) fn save_test_hashes(path: &Path, hashes: &BTreeMap<String, String>) -> Result<()> {
    let raw = serde_json::to_string_pretty(hashes).context("serializing test hashes")?;
    crate::util::file::atomic_write(&test_hashes_path(path), raw)
}

/// Test files edited or deleted since `path` was recorded. Files added since
/// aren't listed: they take nothing away from the recorded kills. `None` when
/// that can't be told: no readable sidecar (an older fermut), or none of its
/// files under `root`.
pub(crate) fn changed_tests(path: &Path, root: &Path) -> Option<Vec<String>> {
    let raw = std::fs::read_to_string(test_hashes_path(path)).ok()?;
    let recorded: BTreeMap<String, String> = serde_json::from_str(&raw).ok()?;
    if !recorded.keys().any(|k| root.join(k).is_file()) {
        return None;
    }
    let same = |k: &str, hash: &str| {
        std::fs::read(root.join(k)).is_ok_and(|b| crate::util::sha256_hex(&b) == hash)
    };
    Some(
        recorded
            .into_iter()
            .filter(|(k, hash)| !same(k, hash))
            .map(|(k, _)| k)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_tests_lists_edited_and_deleted_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ks = root.join("ks.jsonl");
        std::fs::create_dir(root.join("tests")).unwrap();
        for f in ["same", "edited", "gone"] {
            std::fs::write(root.join(format!("tests/test_{f}.py")), "x = 1\n").unwrap();
        }
        assert_eq!(changed_tests(&ks, root), None, "no sidecar");
        let hashes = crate::util::fingerprint_tree(&root.join("tests"), root);
        save_test_hashes(&ks, &hashes).unwrap();
        assert_eq!(changed_tests(&ks, root), Some(vec![]));

        std::fs::write(root.join("tests/test_edited.py"), "x = 2\n").unwrap();
        std::fs::remove_file(root.join("tests/test_gone.py")).unwrap();
        std::fs::write(root.join("tests/test_added.py"), "x = 1\n").unwrap();
        assert_eq!(
            changed_tests(&ks, root),
            Some(vec![
                "tests/test_edited.py".to_string(),
                "tests/test_gone.py".to_string()
            ])
        );
        assert_eq!(changed_tests(&ks, &root.join("elsewhere")), None);
    }

    #[test]
    fn writes_one_json_object_per_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested/kill-sets.jsonl");
        let records = vec![
            KillSetRecord {
                mutant_id: "m1".into(),
                file: "src/a.py".into(),
                operator: "arith-op-swap".into(),
                line: 7,
                status: "killed",
                kill_set: vec!["tests/t.py::test_x".into(), "tests/t.py::test_y".into()],
            },
            KillSetRecord {
                mutant_id: "m2".into(),
                file: "src/a.py".into(),
                operator: "compare-op-swap".into(),
                line: 9,
                status: "survived",
                kill_set: vec![],
            },
        ];
        write_jsonl(&path, &records).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "one line per record");
        // Round-trips as JSON with the fields the analysis reads.
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["mutant_id"], "m1");
        assert_eq!(v["status"], "killed");
        assert_eq!(v["kill_set"].as_array().unwrap().len(), 2);
        let v2: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v2["status"], "survived");
        assert!(v2["kill_set"].as_array().unwrap().is_empty());
    }

    #[test]
    fn unwritable_parent_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let err = write_jsonl(&blocker.join("sub/ks.jsonl"), &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("creating kill-set dir"),
            "{err:#}"
        );
    }
}
