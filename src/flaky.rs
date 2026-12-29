//! Tests fermut has seen flake, so a kill by one of them is re-checked before
//! it stands.
//!
//! A test that fails at random while a mutant is applied scores a kill the
//! mutant didn't cause. Re-checking every kill would cost a run per kill, so
//! fermut only re-checks kills whose killer it has watched flake before:
//! - a schemata fork kill that didn't happen again (`Schema::reproduces`);
//! - a no-mutant check that failed once and passed on retry
//!   (`PytestRunner::confirms`);
//! - a cached kill that didn't reproduce against its killer alone;
//! - a kill re-checked here that didn't happen again.
//!
//! Stored as `{ nodeid: last_seen_unix_secs }` in `.fermut/flaky.json`,
//! beside the kill-order sidecar. Advisory like it: a missing or bad file is
//! an empty set, a failed write only forfeits the re-checks. A test not seen to
//! flake for [`TEST_MEMORY_SECS`] is forgotten, so a fixed one stops costing
//! re-checks. `fermut clean` removes the file.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::sync::lock_recover;
use crate::util::{unix_now, TEST_MEMORY_SECS};

/// The flake record beside the kill-order sidecar.
#[must_use]
pub fn path_beside(kill_order_path: &Path) -> PathBuf {
    kill_order_path.with_file_name("flaky.json")
}

/// The tests known to flake when the run started, plus the ones seen to flake
/// during it (saved at the end).
#[derive(Debug, Default)]
pub struct Flaky {
    known: HashSet<String>,
    seen: Mutex<Vec<String>>,
}

impl Flaky {
    #[must_use]
    pub fn load(path: &Path) -> Self {
        Self {
            known: read(path).into_keys().collect(),
            seen: Mutex::default(),
        }
    }

    /// Whether `nodeid` flaked in an earlier run or earlier in this one.
    pub fn contains(&self, nodeid: &str) -> bool {
        self.known.contains(nodeid) || lock_recover(&self.seen).iter().any(|s| s == nodeid)
    }

    pub fn add(&self, nodeids: impl IntoIterator<Item = String>) {
        lock_recover(&self.seen).extend(nodeids);
    }

    /// Merge the tests seen this run into the file at `path`. No-op when none.
    pub fn save(&self, path: &Path) -> Result<()> {
        let seen = std::mem::take(&mut *lock_recover(&self.seen));
        if seen.is_empty() {
            return Ok(());
        }
        let now = unix_now();
        let mut all = read(path);
        for id in seen {
            all.insert(id, now);
        }
        let raw = serde_json::to_string_pretty(&all).context("serializing flaky tests")?;
        crate::util::file::atomic_write(path, raw)
    }
}

/// Union the flake records at `inputs` into `output`, keeping each test's
/// latest sighting. Writes nothing when none of them holds any.
pub fn merge_files<'a>(output: &Path, inputs: impl IntoIterator<Item = &'a Path>) -> Result<()> {
    let mut all = BTreeMap::new();
    for path in inputs {
        for (id, at) in read(path) {
            let t: &mut u64 = all.entry(id).or_default();
            *t = (*t).max(at);
        }
    }
    if all.is_empty() {
        return Ok(());
    }
    let raw = serde_json::to_string_pretty(&all).context("serializing flaky tests")?;
    crate::util::file::atomic_write(output, raw)
}

/// The sightings at `path` recent enough to still count.
fn read(path: &Path) -> BTreeMap<String, u64> {
    let mut all: BTreeMap<String, u64> = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let cutoff = unix_now().saturating_sub(TEST_MEMORY_SECS);
    all.retain(|_, at| *at >= cutoff);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_tests_are_merged_into_the_file_and_known_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".fermut").join("flaky.json");
        let first = Flaky::load(&path);
        assert!(!first.contains("t::a"));
        first.add(["t::a".to_string()]);
        assert!(first.contains("t::a"), "known within the run that saw it");
        first.save(&path).unwrap();

        let second = Flaky::load(&path);
        assert!(second.contains("t::a"));
        second.add(["t::b".to_string()]);
        second.save(&path).unwrap();
        let third = Flaky::load(&path);
        assert!(third.contains("t::a") && third.contains("t::b"));
    }

    #[test]
    fn a_test_not_seen_to_flake_for_long_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flaky.json");
        let now = unix_now();
        let old = now - TEST_MEMORY_SECS - 60;
        let recent = now - TEST_MEMORY_SECS + 60;
        std::fs::write(&path, format!(r#"{{"t::old":{old},"t::recent":{recent}}}"#)).unwrap();

        let f = Flaky::load(&path);
        assert!(!f.contains("t::old") && f.contains("t::recent"));
        f.add(["t::new".to_string()]);
        f.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("t::old") && raw.contains("t::recent"),
            "{raw}"
        );
    }

    #[test]
    fn a_bad_file_is_an_empty_set_and_nothing_seen_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flaky.json");
        std::fs::write(&path, "not json").unwrap();
        let f = Flaky::load(&path);
        assert!(!f.contains("t::a"));
        f.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
    }
}
