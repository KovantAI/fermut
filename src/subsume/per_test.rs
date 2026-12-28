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
//!
//! A test outside the cover is droppable only if the recording says something
//! about it. Otherwise it is kept and marked [`Unproven`]: it never ran, kills
//! nothing of its own, or reaches a mutant that errored or timed out.
//!
//! "Redundant for mutation", not "safe to delete": a test may assert things
//! no operator mutates (I/O, side effects), and a sampled or cached recording
//! misses kills.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
    /// False when droppable: dropping every test with `keep == false` loses
    /// no recorded kill (and no covered line, given `.coverage`).
    pub keep: bool,
    /// Outside the cover, but kept because the recording can't vouch for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unproven: Option<Unproven>,
}

/// Why a test outside the cover isn't droppable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Unproven {
    /// Set up or torn down but never called: skipped, or its setup failed.
    NotRun,
    /// Kills nothing, or only [`broad`] mutants.
    NoOwnKills,
    /// Runs the line of a mutant that errored or timed out, so has no kill-set.
    UnresolvedMutants,
}

/// What `.coverage` adds to the kill-sets. Empty without `--coverage`.
#[derive(Debug, Default)]
pub struct Coverage {
    /// Per covered line or arc, the tests that run it.
    pub lines: Vec<Vec<String>>,
    /// Per errored or timed-out mutant, the tests that run its line.
    pub unresolved: Vec<Vec<String>>,
    /// Tests with a setup or teardown phase but no run phase.
    pub not_run: BTreeSet<String>,
    /// Lines inside functions of recorded files that ran with no test to
    /// credit: in a child process, or while importing. No cover guards them.
    pub uncredited: usize,
}

/// Most of the suite is in `tests`: says something about the code (or about a
/// runner that is itself measured), nothing about any one test.
// ponytail: fixed cut-offs. Below 20 tests, sharing with half is normal.
fn broad(tests: &[String], suite: usize) -> bool {
    suite >= 20 && tests.len() * 2 > suite
}

/// Errored or timed-out mutants on lines most tests run. They hold no test
/// back: that would hold back the whole suite.
pub fn broad_unresolved(cov: &Coverage, suite: usize) -> usize {
    cov.unresolved.iter().filter(|t| broad(t, suite)).count()
}

/// Rows sorted weakest first: verdict (no kills, redundant, sole killer), then
/// fewest kills, then name. `cov` comes from [`read_coverage`].
pub fn per_test(records: &[Record], cov: &Coverage) -> Vec<TestRow> {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for r in records.iter().filter(|r| r.status == "killed") {
        let sole = r.kill_set.len() == 1;
        for t in &r.kill_set {
            let c = counts.entry(t.as_str()).or_default();
            c.0 += 1;
            c.1 += usize::from(sole);
        }
    }
    for t in cov.lines.iter().flatten() {
        counts.entry(t.as_str()).or_default();
    }
    let suite = counts.len();
    let own_kills: BTreeSet<&str> = records
        .iter()
        .filter(|r| r.status == "killed" && !broad(&r.kill_set, suite))
        .flat_map(|r| &r.kill_set)
        .map(String::as_str)
        .collect();
    let unresolved: BTreeSet<&str> = cov
        .unresolved
        .iter()
        .filter(|tests| !broad(tests, suite))
        .flatten()
        .map(String::as_str)
        .collect();
    // A test that didn't run can't stand in for one that did.
    let ran = |tests: &[String]| -> Vec<String> {
        let ran = tests.iter().filter(|t| !cov.not_run.contains(*t));
        ran.cloned().collect()
    };
    let ran_records: Vec<Record> = records
        .iter()
        .map(|r| Record {
            kill_set: ran(&r.kill_set),
            ..r.clone()
        })
        .collect();
    let mut sets: Vec<Vec<String>> = super::analyze(&ran_records)
        .classes
        .into_iter()
        .filter(|c| c.dominator)
        .map(|c| c.kill_set)
        .collect();
    sets.extend(cov.lines.iter().map(|l| ran(l)));
    let cover = cover(sets);
    let unproven = |t: &str| {
        if cover.contains(t) {
            None
        } else if cov.not_run.contains(t) {
            Some(Unproven::NotRun)
        } else if !own_kills.contains(t) {
            Some(Unproven::NoOwnKills)
        } else if unresolved.contains(t) {
            Some(Unproven::UnresolvedMutants)
        } else {
            None
        }
    };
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
            keep: cover.contains(t) || unproven(t).is_some(),
            unproven: unproven(t),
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

/// Read `.coverage` into a [`Coverage`].
///
/// `lines`: for each line (and, under branch coverage, each arc) that some
/// test runs, the sorted pytest node ids running it; identical sets collapse into one.
///
/// Lines of files the recording scored (killed or survived mutants) all
/// count. A line of any other file counts only when every test running it is
/// already reported, through a kill or a scored file: a test of unrecorded
/// code alone isn't reported as killing nothing, and since it is never listed
/// for removal, the lines it runs are safe.
pub fn read_coverage(coverage: &Path, records: &[Record]) -> Result<Coverage> {
    let files: BTreeSet<String> = records
        .iter()
        .filter(|r| matches!(r.status.as_str(), "killed" | "survived"))
        .filter_map(|r| id_file(&r.mutant_id))
        .map(|f| f.replace('\\', "/"))
        .collect();
    let read = || format!("reading test contexts from {}", coverage.display());
    let lines = crate::coverage::db::executed_lines(coverage).with_context(read)?;
    // Branch coverage: an arc whose lines other tests also run is lost
    // unless the arc itself is a cover set.
    let arcs = crate::coverage::db::executed_arcs(coverage).with_context(read)?;
    let not_run = not_run(
        lines
            .values()
            .flat_map(|by_line| by_line.values().flatten()),
    );
    let unresolved = unresolved(&lines, records);
    let uncredited = files.iter().map(|f| uncredited(&lines, f)).sum();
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
        matched |= recorded && !sets.is_empty();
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
    Ok(Coverage {
        lines: out.into_iter().collect(),
        unresolved,
        not_run,
        uncredited,
    })
}

/// [`Coverage::uncredited`] of one recorded file; 0 when its source can't be
/// read.
fn uncredited(lines: &HashMap<String, HashMap<u32, Vec<String>>>, file: &str) -> usize {
    let Ok(source) = std::fs::read_to_string(file) else {
        return 0;
    };
    let body = crate::ast_hash::function_body_lines(&source);
    lines
        .iter()
        .filter(|(stored, _)| same_file(&stored.replace('\\', "/"), file))
        .flat_map(|(_, by_line)| by_line)
        .filter(|(line, contexts)| {
            body.contains(line)
                && !contexts
                    .iter()
                    .any(|c| test_id(c).is_some() || c.ends_with("|collect"))
        })
        .count()
}

/// Tests whose contexts show a setup or teardown but no call. One whose call
/// runs no measured code looks the same, and is as little proven.
fn not_run<'a>(contexts: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
    let (mut around, mut called) = (BTreeSet::new(), BTreeSet::new());
    for c in contexts.collect::<BTreeSet<_>>() {
        let only_around = c.ends_with("|setup") || c.ends_with("|teardown");
        let into = if only_around {
            &mut around
        } else {
            &mut called
        };
        into.extend(test_id(c));
    }
    &around - &called
}

/// Per errored or timed-out mutant, the tests that run its line. A token on a
/// continuation line coverage didn't record counts as the closest recorded
/// line above it.
fn unresolved(
    lines: &HashMap<String, HashMap<u32, Vec<String>>>,
    records: &[Record],
) -> Vec<Vec<String>> {
    let mut per_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for r in records {
        if r.line > 0 && matches!(r.status.as_str(), "error" | "timed_out") {
            if let Some(f) = id_file(&r.mutant_id) {
                let f = f.replace('\\', "/");
                per_file.entry(f).or_default().push(r.line);
            }
        }
    }
    let mut out = Vec::new();
    for (file, at) in per_file {
        for (stored, by_line) in lines {
            if !same_file(&stored.replace('\\', "/"), &file) {
                continue;
            }
            for line in &at {
                let Some(ran) = by_line.keys().filter(|l| *l <= line).max() else {
                    continue;
                };
                let tests: BTreeSet<String> =
                    by_line[ran].iter().filter_map(|c| test_id(c)).collect();
                out.push(tests.into_iter().collect());
            }
        }
    }
    out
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
            line: 0,
        }
    }

    fn lines(sets: &[&[&str]]) -> Coverage {
        Coverage {
            lines: sets.iter().map(|s| names(s)).collect(),
            ..Coverage::default()
        }
    }

    fn names(ts: &[&str]) -> Vec<String> {
        ts.iter().map(|t| t.to_string()).collect()
    }

    /// `(keep, unproven)` of one test.
    fn fate(rows: &[TestRow], test: &str) -> (bool, Option<Unproven>) {
        let r = rows.iter().find(|r| r.test == test).expect(test);
        (r.keep, r.unproven)
    }

    /// `a` and `b` share a kill, so `b` can go, until an errored mutant sits
    /// on a line `b` runs: whether only `b` catches it is unknown.
    #[test]
    fn a_test_reaching_an_unresolved_mutant_is_unproven() {
        let records = [rec("a.py@1:x:a->b", "killed", &["t::a", "t::b"])];
        let mut cov = lines(&[&["t::a", "t::b"]]);
        assert_eq!(fate(&per_test(&records, &cov), "t::b"), (false, None));
        cov.unresolved = vec![names(&["t::b"])];
        let rows = per_test(&records, &cov);
        assert_eq!(
            fate(&rows, "t::b"),
            (true, Some(Unproven::UnresolvedMutants))
        );
        assert_eq!(fate(&rows, "t::a"), (true, None), "in the cover");
    }

    /// 20 tests all fail on m1. That shared kill proves nothing about `t03`;
    /// `t01` also shares a real one with `t00`, so it can go. An unresolved
    /// mutant every test reaches holds nobody back.
    #[test]
    fn kills_and_errors_most_tests_share_are_not_evidence() {
        let all: Vec<String> = (0..20).map(|i| format!("t::t{i:02}")).collect();
        let suite: Vec<&str> = all.iter().map(String::as_str).collect();
        let records = [
            rec("a.py@1:x:a->b", "killed", &suite),
            rec("a.py@2:x:a->b", "killed", &["t::t00", "t::t01"]),
        ];
        let cov = Coverage {
            unresolved: vec![all.clone()],
            ..Coverage::default()
        };
        let rows = per_test(&records, &cov);
        assert_eq!(fate(&rows, "t::t00"), (true, None));
        assert_eq!(fate(&rows, "t::t01"), (false, None));
        assert_eq!(fate(&rows, "t::t03"), (true, Some(Unproven::NoOwnKills)));
        assert_eq!(broad_unresolved(&cov, 20), 1);
        // One test fewer: too small a suite to call a shared kill noise.
        assert!(!broad(&all[1..], 19));
        // Exactly half isn't most.
        assert!(!broad(&all[10..], 20));
        assert!(broad(&all[9..], 20));
    }

    /// `a` was skipped, yet its setup ran the line and its error counted as a
    /// kill. By name order it would be the keeper and let `b` go.
    #[test]
    fn a_test_that_did_not_run_covers_for_nobody() {
        let records = [rec("a.py@1:x:a->b", "killed", &["t::a", "t::b"])];
        let mut cov = lines(&[&["t::a", "t::b"]]);
        cov.not_run.insert("t::a".to_string());
        let rows = per_test(&records, &cov);
        assert_eq!(fate(&rows, "t::a"), (true, Some(Unproven::NotRun)));
        assert_eq!(fate(&rows, "t::b"), (true, None));
    }

    /// Line 1 is the import, 2 is a test's, 3 ran only in a child process, 4
    /// while a test module was collected.
    #[test]
    fn uncredited_counts_function_lines_no_test_ran() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.py");
        std::fs::write(&src, "def f():\n    a = 1\n    b = 2\n    c = 3\n").unwrap();
        let file = src.to_string_lossy().replace('\\', "/");
        let ran = |c: &str| vec![c.to_string()];
        let by_line = HashMap::from([
            (1, ran("")),
            (2, vec![String::new(), "t.py::a|run".to_string()]),
            (3, ran("")),
            (4, ran("t.py|collect")),
        ]);
        let lines = HashMap::from([(file.clone(), by_line)]);
        assert_eq!(uncredited(&lines, &file), 1);
        assert_eq!(uncredited(&lines, "/gone/a.py"), 0);
    }

    #[test]
    fn read_coverage_finds_skipped_tests_and_unresolved_mutants() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        // `a` runs lines 1 and 3; `skip` only sets up and tears down on line
        // 1; `plain` has no phase suffix, which counts as run.
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1,'t.py::a|run'),(2,'t.py::a|setup'),
                 (3,'t.py::skip|setup'),(4,'t.py::skip|teardown'),(5,'t.py::plain');
             INSERT INTO file VALUES (10,'src/a.py');
             INSERT INTO line_bits VALUES (10,1,x'0A'),(10,2,x'02'),(10,3,x'02'),
                 (10,4,x'02'),(10,5,x'02');",
        )
        .unwrap();
        drop(conn);
        let at = |id: &str, status: &str, line| Record {
            line,
            ..rec(id, status, &[])
        };
        let records = [
            at("/r/src/a.py@1:x:a->b", "error", 3),
            // Line 4 continues the statement on line 3.
            at("/r/src/a.py@2:x:a->b", "timed_out", 4),
            at("/r/src/a.py@3:x:a->b", "survived", 1),
            at("/r/src/other.py@1:x:a->b", "error", 1),
            at("/r/src/a.py@4:x:a->b", "error", 0),
        ];
        let cov = read_coverage(&db, &records).unwrap();
        assert_eq!(cov.unresolved, [names(&["t.py::a"]), names(&["t.py::a"])]);
        assert_eq!(cov.not_run.into_iter().collect::<Vec<_>>(), ["t.py::skip"]);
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
        // A line both run: kept `t::sole` covers it, so `t::idle` isn't in the
        // cover, but killing nothing doesn't prove it checks nothing.
        let rows = per_test(&records, &lines(&[&["t::idle", "t::sole"]]));
        assert_eq!(fate(&rows, "t::idle"), (true, Some(Unproven::NoOwnKills)));
        let got: Vec<(&str, usize, usize, Verdict, bool)> = rows
            .iter()
            .map(|r| (r.test.as_str(), r.kills, r.sole_kills, r.verdict, r.keep))
            .collect();
        assert_eq!(
            got,
            vec![
                ("t::idle", 0, 0, Verdict::NoKills, true),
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
        let rows = per_test(&records, &Coverage::default());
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
        let kept = |sets: &[&[&str]]| -> Vec<String> {
            per_test(&records, &lines(sets))
                .into_iter()
                .filter(|r| r.keep)
                .map(|r| r.test)
                .collect()
        };
        assert_eq!(kept(&[]), ["t::a"]);
        assert_eq!(kept(&[&["t::b"]]), ["t::b"]);
    }

    #[test]
    fn read_coverage_keeps_recorded_files_and_strips_phases() {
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
        let got = read_coverage(&db, &records).unwrap();
        // Line 1: phases folded, `./` stripped, collect/import-time dropped.
        // Line 2: `b` alone. Line 3 (import-time only) can't be lost.
        assert_eq!(
            got.lines,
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
        let got = read_coverage(&db, &records).unwrap();
        let rows = per_test(&records, &got);
        let keep: Vec<(&str, bool)> = rows.iter().map(|r| (r.test.as_str(), r.keep)).collect();
        assert_eq!(keep, [("t.py::x", false), ("t.py::y", true)]);
    }

    /// Mutant ids absolute, `.coverage` relative: the file still matches.
    #[test]
    fn read_coverage_matches_absolute_ids_to_relative_paths() {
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
        let got = read_coverage(&db, &records).unwrap();
        assert_eq!(got.lines, vec![vec!["tests/t.py::a".to_string()]]);
    }

    /// Lines 1 and 2 run by both tests; only `b` takes the 1->-1 early exit.
    /// Lines alone would let `b` go; the arc keeps it.
    #[test]
    fn read_coverage_adds_one_set_per_branch_arc() {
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
        let got = read_coverage(&db, &records).unwrap();
        assert!(got.lines.contains(&vec!["t.py::b".to_string()]), "{got:?}");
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
    fn read_coverage_errors_on_unreadable_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        std::fs::write(&db, "not sqlite").unwrap();
        let records = [rec("a.py@1:x:a->b", "killed", &["t::a"])];
        let err = read_coverage(&db, &records).unwrap_err();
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
            keep: true,
            unproven: Some(Unproven::NoOwnKills),
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["verdict"], "no-kills");
        assert_eq!(v["unproven"], "no-own-kills");
        assert_eq!(
            serde_json::to_value(Verdict::SoleKiller).unwrap(),
            "sole-killer"
        );
    }
}
