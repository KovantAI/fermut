//! Per-test effectiveness over recorded kill-sets (`fermut subsume --tests`).
//!
//! For each test: how many recorded mutants it kills, and how many of those
//! only it kills (a *sole* kill: `K(m) = {t}`). That sorts tests into:
//!
//! - **sole killer**: at least one sole kill; dropping it loses a kill.
//! - **redundant**: kills, but every kill is shared with another test. Judged
//!   one test at a time: two tests redundant with each other can't both go.
//!
//! The *cover* answers the joint question: a small set of tests that still
//! kills every attributed mutant (`keep`). Everything outside it can go
//! together. Greedy set cover over the dominator kill-sets: a test killing a
//! dominator also kills every mutant it subsumes, so covering the dominators
//! covers all kills.
//! - **no kills**: covers a recorded file (from `.coverage` contexts) yet
//!   kills nothing. Kill-sets list only failing tests, so this class needs
//!   the coverage join.
//!
//! "Redundant for mutation", not "safe to delete": a test may assert things
//! no operator mutates (I/O, side effects), and a sampled or cached recording
//! misses kills.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use super::{id_file, Record};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    NoKills,
    Redundant,
    SoleKiller,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestRow {
    pub test: String,
    /// Recorded mutants this test fails on.
    pub kills: usize,
    /// Of those, mutants no other test kills.
    pub sole_kills: usize,
    pub verdict: Verdict,
    /// In the cover: dropping every test with `keep == false` loses no kill.
    pub keep: bool,
}

/// Rows sorted weakest first: verdict (no kills, redundant, sole killer), then
/// fewest kills, then name.
pub fn per_test(records: &[Record], covering: &BTreeSet<String>) -> Vec<TestRow> {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for r in records.iter().filter(|r| r.status == "killed") {
        let sole = r.kill_set.len() == 1;
        for t in &r.kill_set {
            let c = counts.entry(t.as_str()).or_default();
            c.0 += 1;
            c.1 += usize::from(sole);
        }
    }
    for t in covering {
        counts.entry(t.as_str()).or_default();
    }
    let keep = cover(records);
    let mut rows: Vec<TestRow> = counts
        .into_iter()
        .map(|(t, (kills, sole_kills))| TestRow {
            test: t.to_string(),
            kills,
            sole_kills,
            verdict: match (kills, sole_kills) {
                (0, _) => Verdict::NoKills,
                (_, 0) => Verdict::Redundant,
                _ => Verdict::SoleKiller,
            },
            keep: keep.contains(t),
        })
        .collect();
    rows.sort_by(|a, b| (a.verdict, a.kills, &a.test).cmp(&(b.verdict, b.kills, &b.test)));
    rows
}

/// Greedy set cover of the dominator kill-sets: repeatedly keep the test that
/// kills the most still-uncovered dominators (ties: name order). Within ln(n)
/// of the smallest cover; sole killers always land in it.
// ponytail: unweighted; weight by per-test duration once runs record it.
fn cover(records: &[Record]) -> BTreeSet<String> {
    let mut open: Vec<Vec<String>> = super::analyze(records)
        .classes
        .into_iter()
        .filter(|c| c.dominator)
        .map(|c| c.kill_set)
        .collect();
    let mut keep = BTreeSet::new();
    while !open.is_empty() {
        let mut hits: BTreeMap<&str, usize> = BTreeMap::new();
        for t in open.iter().flatten() {
            *hits.entry(t.as_str()).or_default() += 1;
        }
        // Most hits; on a tie the reversed name order makes the first name win.
        let best = hits
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(t, _)| t.to_string())
            .expect("open kill-sets are non-empty");
        open.retain(|k| !k.contains(&best));
        keep.insert(best);
    }
    keep
}

/// Pytest node ids whose coverage contexts executed a file the recording
/// scored (killed or survived mutants). Files outside the recording are left
/// out, so a test of unrecorded code isn't reported as killing nothing.
pub fn covering_tests(coverage: &Path, records: &[Record]) -> Result<BTreeSet<String>> {
    let files: BTreeSet<String> = records
        .iter()
        .filter(|r| matches!(r.status.as_str(), "killed" | "survived"))
        .filter_map(|r| id_file(&r.mutant_id))
        .map(|f| f.replace('\\', "/"))
        .collect();
    let files: Vec<String> = files.into_iter().collect();
    let contexts = crate::filter::coverage::db::contexts_covering_sources(coverage, &files)
        .with_context(|| format!("reading test contexts from {}", coverage.display()))?;
    // `<nodeid>|<phase>` → `<nodeid>`; `""` and `<file>|collect` aren't tests.
    Ok(contexts
        .iter()
        .map(|c| c.rsplit_once('|').map_or(c.as_str(), |(l, _)| l))
        .filter(|id| id.contains("::"))
        .map(|id| id.trim_start_matches("./").to_string())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, status: &str, kills: &[&str]) -> Record {
        Record {
            mutant_id: id.into(),
            status: status.into(),
            kill_set: kills.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn classifies_sole_redundant_and_no_kill_tests() {
        let records = [
            rec("a.py@1:x:a->b", "killed", &["t::sole"]),
            rec("a.py@2:x:a->b", "killed", &["t::sole", "t::shared"]),
            rec("a.py@3:x:a->b", "killed", &["t::shared", "t::other"]),
            rec("a.py@4:x:a->b", "killed", &["t::other"]),
            rec("a.py@5:x:a->b", "survived", &[]),
            rec("a.py@6:x:a->b", "killed", &[]),
        ];
        let covering: BTreeSet<String> = ["t::sole", "t::idle"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let rows = per_test(&records, &covering);
        let got: Vec<(&str, usize, usize, Verdict, bool)> = rows
            .iter()
            .map(|r| (r.test.as_str(), r.kills, r.sole_kills, r.verdict, r.keep))
            .collect();
        assert_eq!(
            got,
            vec![
                ("t::idle", 0, 0, Verdict::NoKills, false),
                ("t::shared", 2, 0, Verdict::Redundant, false),
                ("t::other", 2, 1, Verdict::SoleKiller, true),
                ("t::sole", 2, 1, Verdict::SoleKiller, true),
            ]
        );
    }

    /// m1 {a,b}, m2 {b,c}: all three are redundant one at a time, but only
    /// `b` must stay; dropping a and c together loses nothing.
    #[test]
    fn cover_keeps_one_of_mutually_redundant_tests() {
        let records = [
            rec("a.py@1:x:a->b", "killed", &["t::a", "t::b"]),
            rec("a.py@2:x:a->b", "killed", &["t::b", "t::c"]),
            // Subsumed by m1: covered through it.
            rec("a.py@3:x:a->b", "killed", &["t::a", "t::b", "t::c"]),
        ];
        let rows = per_test(&records, &BTreeSet::new());
        assert!(rows.iter().all(|r| r.verdict == Verdict::Redundant));
        let kept: Vec<&str> = rows
            .iter()
            .filter(|r| r.keep)
            .map(|r| r.test.as_str())
            .collect();
        assert_eq!(kept, ["t::b"]);
    }

    #[test]
    fn cover_breaks_ties_by_name_and_covers_every_dominator() {
        // Disjoint {a,b} and {c}: a wins the tie, c is forced.
        let records = [
            rec("a.py@1:x:a->b", "killed", &["t::b", "t::a"]),
            rec("a.py@2:x:a->b", "killed", &["t::c"]),
        ];
        let keep = cover(&records);
        assert_eq!(keep.into_iter().collect::<Vec<_>>(), ["t::a", "t::c"]);
        assert!(cover(&[rec("a.py@1:x:a->b", "survived", &[])]).is_empty());
    }

    #[test]
    fn covering_tests_keeps_recorded_files_and_strips_phases() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1,'tests/t.py::a|run'),(2,'tests/t.py::a|setup'),
                 (3,'tests/t.py|collect'),(4,''),(5,'tests/t.py::b|run'),
                 (6,'./tests/t.py::c');
             INSERT INTO file VALUES (10,'/abs/src/pkg/a.py'),(11,'/abs/src/pkg/b.py');
             INSERT INTO line_bits VALUES (10,1,x'02'),(10,2,x'02'),(10,3,x'02'),
                 (10,4,x'02'),(11,5,x'02'),(10,6,x'02');",
        )
        .unwrap();
        drop(conn);
        let records = [
            rec("src/pkg/a.py@1:x:a->b", "survived", &[]),
            // b.py only timed out: not part of the recording's scope.
            rec("src/pkg/b.py@1:x:a->b", "timed_out", &[]),
        ];
        let got = covering_tests(&db, &records).unwrap();
        // `./` stripped; a phase-less context is kept whole.
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            vec!["tests/t.py::a", "tests/t.py::c"]
        );
    }

    #[test]
    fn covering_tests_errors_on_unreadable_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        std::fs::write(&db, "not sqlite").unwrap();
        let records = [rec("a.py@1:x:a->b", "killed", &["t::a"])];
        let err = covering_tests(&db, &records).unwrap_err();
        assert!(
            format!("{err:#}").contains("reading test contexts from"),
            "{err:#}"
        );
    }

    #[test]
    fn verdicts_serialize_kebab_case() {
        let row = TestRow {
            test: "t::a".into(),
            kills: 0,
            sole_kills: 0,
            verdict: Verdict::NoKills,
            keep: false,
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["verdict"], "no-kills");
        assert_eq!(
            serde_json::to_value(Verdict::SoleKiller).unwrap(),
            "sole-killer"
        );
    }
}
