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
//! covers all kills. With `.coverage`, every measured line some test runs
//! joins the cover too, so dropping the rest loses no measured line either.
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
/// fewest kills, then name. `lines` holds, per covered line, the tests that
/// run it (see [`coverage_lines`]); empty without `.coverage`.
pub fn per_test(records: &[Record], lines: &[Vec<String>]) -> Vec<TestRow> {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for r in records.iter().filter(|r| r.status == "killed") {
        let sole = r.kill_set.len() == 1;
        for t in &r.kill_set {
            let c = counts.entry(t.as_str()).or_default();
            c.0 += 1;
            c.1 += usize::from(sole);
        }
    }
    for t in lines.iter().flatten() {
        counts.entry(t.as_str()).or_default();
    }
    let mut sets: Vec<Vec<String>> = super::analyze(records)
        .classes
        .into_iter()
        .filter(|c| c.dominator)
        .map(|c| c.kill_set)
        .collect();
    sets.extend_from_slice(lines);
    let keep = cover(sets);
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

/// Greedy set cover: repeatedly keep the test in the most still-open sets
/// (ties: name order) until every set holds a kept test. Within ln(n) of the
/// smallest cover; a test alone in some set always lands in it.
// ponytail: unweighted; weight by per-test duration once runs record it.
fn cover(mut open: Vec<Vec<String>>) -> BTreeSet<String> {
    open.retain(|s| !s.is_empty());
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
            .expect("open sets are non-empty");
        open.retain(|k| !k.contains(&best));
        keep.insert(best);
    }
    keep
}

/// For each line (and, under branch coverage, each arc) that some test runs,
/// the sorted pytest node ids running it; identical sets collapse into one.
///
/// Lines of files the recording scored (killed or survived mutants) all
/// count. A line of any other file counts only when every test running it is
/// already reported, through a kill or a scored file: a test of unrecorded
/// code alone isn't reported as killing nothing, and since it is never listed
/// for removal, the lines it runs are safe.
pub fn coverage_lines(coverage: &Path, records: &[Record]) -> Result<Vec<Vec<String>>> {
    let files: BTreeSet<String> = records
        .iter()
        .filter(|r| matches!(r.status.as_str(), "killed" | "survived"))
        .filter_map(|r| id_file(&r.mutant_id))
        .map(|f| f.replace('\\', "/"))
        .collect();
    let read = || format!("reading test contexts from {}", coverage.display());
    let lines = crate::filter::coverage::db::executed_lines(coverage).with_context(read)?;
    // Branch coverage: an arc whose lines other tests also run is lost
    // unless the arc itself is a cover set.
    let arcs = crate::filter::coverage::db::executed_arcs(coverage).with_context(read)?;
    let per_file = lines
        .into_iter()
        .map(|(f, by_line)| (f, by_line.into_values().collect::<Vec<_>>()))
        .chain(
            arcs.into_iter()
                .map(|(f, by_arc)| (f, by_arc.into_values().collect())),
        );
    let mut out: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut unrecorded: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut matched = false;
    for (stored, sets) in per_file {
        let stored = stored.replace('\\', "/");
        let recorded = files.iter().any(|f| same_file(&stored, f));
        matched |= recorded;
        let into = if recorded { &mut out } else { &mut unrecorded };
        for contexts in sets {
            let tests: BTreeSet<String> = contexts.iter().filter_map(|c| test_id(c)).collect();
            if !tests.is_empty() {
                into.insert(tests.into_iter().collect());
            }
        }
    }
    if !matched && !files.is_empty() {
        tracing::warn!(
            "no file in {} matches a recorded mutant's file (e.g. {}); \
             tests that kill nothing can't be listed",
            coverage.display(),
            files.first().expect("non-empty")
        );
    }
    let reported: BTreeSet<String> = records
        .iter()
        .filter(|r| r.status == "killed")
        .flat_map(|r| &r.kill_set)
        .chain(out.iter().flatten())
        .cloned()
        .collect();
    out.extend(
        unrecorded
            .into_iter()
            .filter(|tests| tests.iter().all(|t| reported.contains(t))),
    );
    Ok(out.into_iter().collect())
}

/// One path names the other's file: equal, or one ends with the other on a
/// `/` boundary. Mutant ids may be absolute while `.coverage` is relative,
/// or the other way round.
fn same_file(a: &str, b: &str) -> bool {
    let tail = |long: &str, short: &str| {
        long.strip_suffix(short)
            .is_some_and(|head| head.ends_with('/'))
    };
    a == b || tail(a, b) || tail(b, a)
}

/// `<nodeid>|<phase>` → `<nodeid>`; `""` and `<file>|collect` aren't tests.
fn test_id(context: &str) -> Option<String> {
    let id = context.rsplit_once('|').map_or(context, |(l, _)| l);
    id.contains("::")
        .then(|| id.trim_start_matches("./").to_string())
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
        // A line both run: kept `t::sole` covers it, `t::idle` can go.
        let lines = [vec!["t::idle".to_string(), "t::sole".to_string()]];
        let rows = per_test(&records, &lines);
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
        let rows = per_test(&records, &[]);
        assert!(rows.iter().all(|r| r.verdict == Verdict::Redundant));
        let kept: Vec<&str> = rows
            .iter()
            .filter(|r| r.keep)
            .map(|r| r.test.as_str())
            .collect();
        assert_eq!(kept, ["t::b"]);
    }

    #[test]
    fn cover_breaks_ties_by_name_and_covers_every_set() {
        let set = |ts: &[&str]| ts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        // Disjoint {a,b} and {c}: a wins the tie, c is forced.
        let keep = cover(vec![set(&["t::a", "t::b"]), set(&["t::c"])]);
        assert_eq!(keep.into_iter().collect::<Vec<_>>(), ["t::a", "t::c"]);
        assert!(cover(vec![set(&[])]).is_empty());
    }

    /// m1 {a,b}: by kills alone `a` (tie, name order) is kept and `b` goes.
    /// A line only `b` runs makes `b` the keeper and lets `a` go instead.
    #[test]
    fn cover_keeps_the_only_test_running_a_line() {
        let records = [rec("a.py@1:x:a->b", "killed", &["t::a", "t::b"])];
        let kept = |lines: &[Vec<String>]| -> Vec<String> {
            per_test(&records, lines)
                .into_iter()
                .filter(|r| r.keep)
                .map(|r| r.test)
                .collect()
        };
        assert_eq!(kept(&[]), ["t::a"]);
        assert_eq!(kept(&[vec!["t::b".to_string()]]), ["t::b"]);
    }

    #[test]
    fn coverage_lines_keeps_recorded_files_and_strips_phases() {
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
                 (10,4,x'02'),(11,5,x'02'),(10,6,x'02'),(10,5,x'04'),(10,4,x'08');",
        )
        .unwrap();
        drop(conn);
        let records = [
            rec("src/pkg/a.py@1:x:a->b", "survived", &[]),
            // b.py only timed out: not part of the recording's scope.
            rec("src/pkg/b.py@1:x:a->b", "timed_out", &[]),
        ];
        let got = coverage_lines(&db, &records).unwrap();
        // Line 1: phases folded, `./` stripped, collect/import-time dropped.
        // Line 2: `b` alone. Line 3 (import-time only) can't be lost.
        assert_eq!(
            got,
            vec![
                vec!["tests/t.py::a".to_string(), "tests/t.py::c".to_string()],
                vec!["tests/t.py::b".to_string()],
            ]
        );
    }

    /// b.py has no recorded mutant. `x` and `y` share every kill in a.py, so
    /// kills alone keep `x`; only `y` runs b.py line 1, so `y` stays instead.
    /// b.py line 2 is also run by `z`, which has no row: no set, no row for it.
    #[test]
    fn cover_keeps_the_only_test_running_a_line_of_an_unrecorded_file() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1,'t.py::x|run'),(2,'t.py::y|run'),(3,'t.py::z|run');
             INSERT INTO file VALUES (10,'a.py'),(11,'b.py');
             INSERT INTO line_bits VALUES (10,1,x'02'),(10,2,x'02'),
                 (11,2,x'06'),(11,3,x'04');",
        )
        .unwrap();
        drop(conn);
        let records = [rec("a.py@1:x:a->b", "killed", &["t.py::x", "t.py::y"])];
        let got = coverage_lines(&db, &records).unwrap();
        let rows = per_test(&records, &got);
        let keep: Vec<(&str, bool)> = rows.iter().map(|r| (r.test.as_str(), r.keep)).collect();
        assert_eq!(keep, [("t.py::x", false), ("t.py::y", true)]);
    }

    /// Mutant ids absolute, `.coverage` relative: the file still matches.
    #[test]
    fn coverage_lines_matches_absolute_ids_to_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1,'tests/t.py::a|run');
             INSERT INTO file VALUES (10,'src/pkg/a.py');
             INSERT INTO line_bits VALUES (10,1,x'02');",
        )
        .unwrap();
        drop(conn);
        let records = [rec(
            "/home/u/proj/src/pkg/a.py@1:x:a->b",
            "killed",
            &["t::a"],
        )];
        let got = coverage_lines(&db, &records).unwrap();
        assert_eq!(got, vec![vec!["tests/t.py::a".to_string()]]);
    }

    /// Lines 1 and 2 run by both tests; only `b` takes the 1->-1 early exit.
    /// Lines alone would let `b` go; the arc keeps it.
    #[test]
    fn coverage_lines_adds_one_set_per_branch_arc() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             CREATE TABLE arc (file_id integer, context_id integer, fromno integer, tono integer);
             INSERT INTO context VALUES (1,'t.py::a|run'),(2,'t.py::b|run');
             INSERT INTO file VALUES (10,'a.py');
             INSERT INTO arc VALUES (10,1,-1,1),(10,1,1,2),(10,1,2,-1),
                 (10,2,-1,1),(10,2,1,-1),(10,2,2,-1),(10,2,1,2);",
        )
        .unwrap();
        drop(conn);
        let records = [rec("a.py@1:x:a->b", "killed", &["t.py::a"])];
        let got = coverage_lines(&db, &records).unwrap();
        assert!(got.contains(&vec!["t.py::b".to_string()]), "{got:?}");
        let kept: Vec<String> = per_test(&records, &got)
            .into_iter()
            .filter(|r| r.keep)
            .map(|r| r.test)
            .collect();
        assert_eq!(kept, ["t.py::b", "t.py::a"]);
    }

    #[test]
    fn same_file_matches_on_a_slash_boundary_either_way() {
        assert!(same_file("src/a.py", "src/a.py"));
        assert!(same_file("/abs/src/a.py", "src/a.py"));
        assert!(same_file("src/a.py", "/abs/src/a.py"));
        assert!(!same_file("/abs/src/xa.py", "a.py"));
        assert!(!same_file("a.py", "/abs/src/xa.py"));
    }

    #[test]
    fn coverage_lines_errors_on_unreadable_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        std::fs::write(&db, "not sqlite").unwrap();
        let records = [rec("a.py@1:x:a->b", "killed", &["t::a"])];
        let err = coverage_lines(&db, &records).unwrap_err();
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
