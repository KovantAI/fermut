//! `fermut subsume` — derive dominator mutants from recorded kill-sets.
//!
//! Reads a `fermut run --record-kill-sets` JSONL, groups killed mutants into
//! kill-set equivalence classes, keeps the ⊆-minimal ones (the dominators), and
//! writes the class map to `.fermut/dominators.json`. Prints the reduction and
//! the dominator score. Offline: runs no tests. The analysis lives in
//! [`crate::subsume`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;

use crate::cli::Format;
use crate::subsume::per_test::{self, Unproven, Verdict};
use crate::subsume::{self, DominatorStore, Stats};

/// `fermut subsume` arguments.
#[derive(clap::Args, Debug)]
pub(crate) struct SubsumeArgs {
    /// Kill-set JSONL written by `fermut run --record-kill-sets`.
    pub(crate) kill_sets: PathBuf,

    /// Where to write the dominator store. Default:
    /// `<project root>/.fermut/dominators.json`, where `fermut run` reads it.
    #[arg(short, long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,

    /// Output format for the summary on stdout.
    #[arg(long, value_enum, default_value_t = Format::Human)]
    pub(crate) format: Format,

    /// Report per-test effectiveness instead: kills, sole kills, and which
    /// tests are redundant for mutation. Writes no store.
    #[arg(long)]
    pub(crate) tests: bool,

    /// With `--tests`: the `.coverage` database, to also list tests that cover
    /// a recorded file but kill nothing.
    #[arg(long, value_name = "PATH", requires = "tests")]
    pub(crate) coverage: Option<PathBuf>,
}

pub(crate) fn run(args: SubsumeArgs) -> Result<()> {
    let SubsumeArgs {
        kill_sets,
        output,
        format,
        tests,
        coverage,
    } = args;
    let records = subsume::load_records(&kill_sets)?;
    if let Some(w) = mostly_errors(&records) {
        tracing::warn!("{w}");
    }
    let root = crate::util::root::resolve_root(&std::env::current_dir().unwrap_or_default());
    let changed = crate::runner::kill_sets::changed_tests(&kill_sets, &root);
    if let Some(w) = stale_tests(&changed.unwrap_or_default()) {
        tracing::warn!("{w}");
    }
    if tests {
        return run_tests(&records, coverage.as_deref(), format);
    }
    let hashes = subsume::file_hashes(&records);
    let store = DominatorStore::new(subsume::analyze(&records), &kill_sets, hashes);

    let output = output.unwrap_or_else(|| subsume::default_dominators_path(&root));
    store.save(&output)?;

    match format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&store.stats)?),
        Format::Human => print_human(&store.stats, &output),
    }
    if store.file_hashes.is_empty() && store.stats.records > 0 {
        tracing::warn!(
            "no mutated source files found from {}, so `fermut run` will never treat \
             this store as fresh (run `fermut subsume` from the project root of a \
             checkout of the recorded commit; in CI, add a checkout step)",
            std::env::current_dir().unwrap_or_default().display()
        );
    }
    Ok(())
}

fn run_tests(
    records: &[subsume::Record],
    coverage: Option<&std::path::Path>,
    format: Format,
) -> Result<()> {
    let cov = match coverage {
        Some(db) => per_test::read_coverage(db, records)?,
        None => per_test::Coverage::default(),
    };
    let rows = per_test::per_test(records, &cov);
    let broad = coverage.map(|_| per_test::broad_unresolved(&cov, rows.len()));
    if let Some(note) = unresolved_note(records, broad) {
        tracing::warn!("{note}");
    }
    if let Some(note) = uncredited_note(cov.uncredited) {
        tracing::warn!("{note}");
    }
    match format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
        Format::Human => {
            println!("{}", status_line(records));
            print_tests_human(&rows, coverage.is_some());
        }
    }
    Ok(())
}

fn count(records: &[subsume::Record], status: &str) -> usize {
    records.iter().filter(|r| r.status == status).count()
}

/// `kill-sets: N mutants (k killed, s survived, e errored, t timed out)`.
fn status_line(records: &[subsume::Record]) -> String {
    format!(
        "kill-sets: {} mutants ({} killed, {} survived, {} errored, {} timed out)",
        records.len(),
        count(records, "killed"),
        count(records, "survived"),
        count(records, "error"),
        count(records, "timed_out"),
    )
}

/// A warning when more than half the records errored: errored mutants carry
/// no kill-set, so every verdict rests on the few kills left, and code only
/// errored mutants touched drops out of the coverage scope.
// ponytail: fixed 50% threshold; add a --max-errored flag if CI needs to fail on it.
fn mostly_errors(records: &[subsume::Record]) -> Option<String> {
    let errored = count(records, "error");
    (errored * 2 > records.len()).then(|| {
        format!(
            "{errored}/{} records errored; verdicts rest on {} kills \
             (fix the errors and re-record for a trustworthy result)",
            records.len(),
            count(records, "killed"),
        )
    })
}

/// A warning when test files changed after the recording: their kills, and
/// every verdict resting on them, may no longer hold.
fn stale_tests(changed: &[String]) -> Option<String> {
    changed.first().map(|first| {
        format!(
            "test files edited or deleted since this recording: {} (e.g. {first}); \
             re-record before acting on it",
            changed.len()
        )
    })
}

/// A warning for covered lines no test is credited with: the cover can't keep
/// a test for them.
fn uncredited_note(lines: usize) -> Option<String> {
    (lines > 0).then(|| {
        format!(
            "{lines} lines inside functions ran with no test credited (in a child process or \
             at import), so dropping tests may lose them; `fermut coverage --full --subprocess` \
             credits child processes to their test"
        )
    })
}

/// Split `file::func[case]` into `(file::func, [case])`; `None` when not
/// parametrized.
fn split_case(test: &str) -> Option<(&str, &str)> {
    let open = test.find('[')?;
    test.ends_with(']').then(|| test.split_at(open))
}

/// Report lines for `listed`, some of `rows`. Parametrized cases are grouped
/// under their function: pytest's `argname<index>` ids renumber once an
/// earlier case is deleted, so a function's cases must go in one pass.
fn test_lines(
    rows: &[per_test::TestRow],
    listed: impl Fn(&per_test::TestRow) -> bool,
    noun: &str,
) -> Vec<String> {
    let line = |name: &str, r: &per_test::TestRow| match r.verdict {
        Verdict::NoKills => format!("no kills   {name}"),
        _ => format!("redundant  {name} ({} kills, all shared)", r.kills),
    };
    let mut cases: BTreeMap<&str, usize> = BTreeMap::new();
    for (func, _) in rows.iter().filter_map(|r| split_case(&r.test)) {
        *cases.entry(func).or_default() += 1;
    }
    let mut out = Vec::new();
    let mut groups: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for r in rows.iter().filter(|r| listed(r)) {
        match split_case(&r.test) {
            Some((func, case)) => groups.entry(func).or_default().push(line(case, r)),
            None => out.push(format!("  {}", line(&r.test, r))),
        }
    }
    for (func, lines) in &groups {
        out.push(format!(
            "  {func}: {}/{} cases {noun}",
            lines.len(),
            cases[func]
        ));
        out.extend(lines.iter().map(|l| format!("    {l}")));
    }
    out
}

/// The tests that can go, then the ones that only look like it, by reason.
fn report_lines(rows: &[per_test::TestRow], with_coverage: bool) -> Vec<String> {
    let guarded = if with_coverage {
        "recorded kill or covered line"
    } else {
        "recorded kill"
    };
    let mut out = vec![format!(
        "droppable: {} tests can go together without losing a {guarded}",
        rows.iter().filter(|r| !r.keep).count()
    )];
    let droppable = test_lines(rows, |r| !r.keep, "can go");
    let grouped = droppable.iter().any(|l| l.ends_with("cases can go"));
    out.extend(droppable);
    if grouped {
        out.push(
            "  (delete each function's cases in one pass: index-based ids like `kind2` \
             renumber after the first deletion)"
                .to_string(),
        );
    }
    let unproven = rows.iter().filter(|r| r.unproven.is_some()).count();
    if unproven > 0 {
        out.push(format!(
            "unproven: {unproven} more tests look droppable, but this recording can't tell; keep them"
        ));
    }
    for (why, text) in [
        (
            Unproven::NotRun,
            "never ran (skipped, or setup failed): fix that and re-record",
        ),
        (
            Unproven::NoOwnKills,
            "no kill of its own: a weak test, or one checking what no mutant changes",
        ),
        (
            Unproven::UnresolvedMutants,
            "runs a line whose mutant errored or timed out: it may be the only one to catch it",
        ),
    ] {
        let lines = test_lines(rows, |r| r.unproven == Some(why), "unproven");
        if !lines.is_empty() {
            out.push(format!("  {text}:"));
            out.extend(lines.iter().map(|l| format!("  {l}")));
        }
    }
    out
}

/// What errored and timed-out mutants leave unsaid even after the per-test
/// marks: all of them without `.coverage`, else those most tests reach.
fn unresolved_note(records: &[subsume::Record], cov: Option<usize>) -> Option<String> {
    match cov {
        None => {
            let n = count(records, "error") + count(records, "timed_out");
            (n > 0).then(|| {
                format!(
                    "{n} mutants errored or timed out; pass --coverage to hold back the tests \
                     that reach them"
                )
            })
        }
        Some(n) => (n > 0).then(|| {
            format!(
                "{n} errored or timed-out mutants sit on lines most tests run, so no test is \
                 held back for them (is the test runner itself being measured?)"
            )
        }),
    }
}

fn print_tests_human(rows: &[per_test::TestRow], with_coverage: bool) {
    let n = |v: Verdict| rows.iter().filter(|r| r.verdict == v).count();
    println!(
        "tests: {} ({} sole killers, {} redundant, {} no kills)",
        rows.len(),
        n(Verdict::SoleKiller),
        n(Verdict::Redundant),
        n(Verdict::NoKills)
    );
    for line in report_lines(rows, with_coverage) {
        println!("{line}");
    }
    if with_coverage {
        println!("covered line = a line in this .coverage: code it doesn't measure isn't guarded");
    } else {
        println!(
            "(pass --coverage .coverage to list tests that kill nothing and keep line coverage)"
        );
    }
    println!("droppable for mutation only: re-run with the tests deselected before deleting");
}

fn print_human(s: &Stats, output: &std::path::Path) {
    println!(
        "kill-sets: {} mutants ({} killed, {} survived)",
        s.records,
        s.killed + s.killed_unattributed,
        s.survived
    );
    if s.killed_unattributed + s.other > 0 {
        println!(
            "  left out: {} killed without a kill-set, {} timed out/errored",
            s.killed_unattributed, s.other
        );
    }
    println!("classes:   {} distinct kill-sets", s.classes);
    println!(
        "dominators: {} ({:.1}% fewer mutants to certify the {} killed)",
        s.dominators, s.reduction_pct, s.killed
    );
    match s.dominator_score {
        Some(score) => println!(
            "dominator score: {score:.1}% ({} dominators / {} dominators + {} survivors)",
            s.dominators, s.dominators, s.survived
        ),
        None => println!("dominator score: N/A (nothing killed or survived)"),
    }
    println!("wrote {}", output.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recs(statuses: &[&str]) -> Vec<subsume::Record> {
        statuses
            .iter()
            .map(|s| subsume::Record {
                mutant_id: "a.py@1:x:a->b".into(),
                status: s.to_string(),
                kill_set: Vec::new(),
                line: 0,
            })
            .collect()
    }

    #[test]
    fn mostly_errors_warns_only_above_half() {
        assert_eq!(mostly_errors(&recs(&["error", "killed"])), None);
        assert_eq!(
            mostly_errors(&recs(&["error", "error", "killed"])).unwrap(),
            "2/3 records errored; verdicts rest on 1 kills \
             (fix the errors and re-record for a trustworthy result)"
        );
        assert_eq!(mostly_errors(&[]), None);
    }

    #[test]
    fn report_separates_droppable_from_unproven() {
        let row = |test: &str, verdict, keep, unproven| per_test::TestRow {
            test: test.into(),
            kills: if verdict == Verdict::NoKills { 0 } else { 2 },
            sole_kills: 0,
            verdict,
            keep,
            unproven,
        };
        let why = Some(Unproven::UnresolvedMutants);
        let rows = [
            row(
                "t.py::test_idle",
                Verdict::NoKills,
                true,
                Some(Unproven::NoOwnKills),
            ),
            row("t.py::test_plain", Verdict::Redundant, false, None),
            row("t.py::test_p[kind0]", Verdict::Redundant, false, None),
            row("t.py::test_p[kind2]", Verdict::Redundant, true, why),
            row("t.py::test_p[kind1]", Verdict::SoleKiller, true, None),
        ];
        assert_eq!(
            report_lines(&rows, true),
            [
                "droppable: 2 tests can go together without losing a recorded kill or covered line",
                "  redundant  t.py::test_plain (2 kills, all shared)",
                "  t.py::test_p: 1/3 cases can go",
                "    redundant  [kind0] (2 kills, all shared)",
                "  (delete each function's cases in one pass: index-based ids like `kind2` \
                 renumber after the first deletion)",
                "unproven: 2 more tests look droppable, but this recording can't tell; keep them",
                "  no kill of its own: a weak test, or one checking what no mutant changes:",
                "    no kills   t.py::test_idle",
                "  runs a line whose mutant errored or timed out: it may be the only one to \
                 catch it:",
                "    t.py::test_p: 1/3 cases unproven",
                "      redundant  [kind2] (2 kills, all shared)",
            ]
        );
        assert_eq!(
            report_lines(&rows[4..], false),
            ["droppable: 0 tests can go together without losing a recorded kill"]
        );
        assert_eq!(split_case("t.py::f[x[1]]"), Some(("t.py::f", "[x[1]]")));
        assert_eq!(split_case("t.py::f"), None);
    }

    #[test]
    fn stale_and_uncredited_warn_only_when_there_is_something() {
        assert_eq!(stale_tests(&[]), None);
        let w = stale_tests(&["tests/a.py".to_string(), "tests/b.py".to_string()]).unwrap();
        assert!(w.contains("recording: 2 (e.g. tests/a.py)"), "{w}");
        assert_eq!(uncredited_note(0), None);
        assert!(uncredited_note(3).unwrap().starts_with("3 lines"));
    }

    #[test]
    fn unresolved_note_only_when_something_is_unsaid() {
        let r = recs(&["killed", "error", "timed_out"]);
        let note = unresolved_note(&r, None).unwrap();
        assert!(note.starts_with("2 mutants errored or timed out; pass --coverage"));
        assert_eq!(unresolved_note(&r, Some(0)), None);
        assert!(unresolved_note(&r, Some(1)).unwrap().starts_with("1 "));
        assert_eq!(unresolved_note(&recs(&["killed"]), None), None);
    }

    #[test]
    fn status_line_counts_each_status() {
        let r = recs(&["killed", "survived", "error", "error", "timed_out"]);
        assert_eq!(
            status_line(&r),
            "kill-sets: 5 mutants (1 killed, 1 survived, 2 errored, 1 timed out)"
        );
    }

    fn write_kill_sets(dir: &std::path::Path) -> PathBuf {
        let src = dir.join("a.py");
        std::fs::write(&src, "x = 1\n").unwrap();
        // JSON-escape Windows backslashes.
        let s = src.display().to_string().replace('\\', "\\\\");
        let ks = dir.join("ks.jsonl");
        std::fs::write(
            &ks,
            format!(
                "{{\"mutant_id\":\"{s}@0:number-shift:1->2\",\"status\":\"killed\",\"kill_set\":[\"t1\"]}}\n\
                 {{\"mutant_id\":\"{s}@0:number-shift:1->0\",\"status\":\"killed\",\"kill_set\":[\"t1\",\"t2\"]}}\n\
                 {{\"mutant_id\":\"{s}@0:number-shift:1->3\",\"status\":\"survived\"}}\n\
                 {{\"mutant_id\":\"{s}@0:number-shift:1->4\",\"status\":\"killed\"}}\n\
                 {{\"mutant_id\":\"{s}@0:number-shift:1->5\",\"status\":\"timeout\"}}\n"
            ),
        )
        .unwrap();
        ks
    }

    #[test]
    fn run_writes_store_with_dominators_and_file_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let ks = write_kill_sets(dir.path());
        for (format, name) in [(Format::Human, "h.json"), (Format::Json, "j.json")] {
            let out = dir.path().join("nested").join(name);
            run(SubsumeArgs {
                kill_sets: ks.clone(),
                output: Some(out.clone()),
                format,
                tests: false,
                coverage: None,
            })
            .unwrap();
            let store = DominatorStore::load(&out).unwrap().expect("store written");
            assert_eq!(store.stats.records, 5);
            assert_eq!(store.stats.killed, 2);
            assert_eq!(store.stats.killed_unattributed, 1);
            assert_eq!(store.stats.survived, 1);
            assert_eq!(store.stats.other, 1);
            // {t1} ⊂ {t1,t2}: one dominator of two classes.
            assert_eq!(store.stats.classes, 2);
            assert_eq!(store.stats.dominators, 1);
            assert_eq!(store.file_hashes.len(), 1, "a.py hashed for freshness");
        }
    }

    #[test]
    fn run_tolerates_unreadable_sources_and_empty_scores() {
        let dir = tempfile::tempdir().unwrap();
        let ks = dir.path().join("ks.jsonl");
        // Source file absent: no hashes (warns), and nothing killed/survived
        // leaves the dominator score undefined.
        std::fs::write(
            &ks,
            "{\"mutant_id\":\"/gone/a.py@0:number-shift:1->2\",\"status\":\"error\"}\n",
        )
        .unwrap();
        let out = dir.path().join("d.json");
        run(SubsumeArgs {
            kill_sets: ks,
            output: Some(out.clone()),
            format: Format::Human,
            tests: false,
            coverage: None,
        })
        .unwrap();
        let store = DominatorStore::load(&out).unwrap().unwrap();
        assert!(store.file_hashes.is_empty());
        assert_eq!(store.stats.dominator_score, None);
    }

    #[test]
    fn run_tests_prints_report_and_writes_no_store() {
        let dir = tempfile::tempdir().unwrap();
        let ks = write_kill_sets(dir.path());
        for format in [Format::Human, Format::Json] {
            let out = dir.path().join("d.json");
            run(SubsumeArgs {
                kill_sets: ks.clone(),
                output: Some(out.clone()),
                format,
                tests: true,
                coverage: None,
            })
            .unwrap();
            assert!(!out.exists(), "--tests is report-only");
        }
    }

    /// `.coverage` whose contexts ran `src`: `t1` (a killer) and `idle`.
    fn write_coverage(dir: &std::path::Path, src: &std::path::Path) -> PathBuf {
        let db = dir.join(".coverage");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);
             INSERT INTO context VALUES (1,'tests/t.py::t1|run'),(2,'tests/t.py::idle|run');
             INSERT INTO line_bits VALUES (10,1,x'02'),(10,2,x'02');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file VALUES (10, ?1)",
            [src.display().to_string()],
        )
        .unwrap();
        db
    }

    #[test]
    fn run_tests_with_coverage_reports_no_kill_tests() {
        let dir = tempfile::tempdir().unwrap();
        let ks = write_kill_sets(dir.path());
        let db = write_coverage(dir.path(), &dir.path().join("a.py"));
        for format in [Format::Human, Format::Json] {
            run(SubsumeArgs {
                kill_sets: ks.clone(),
                output: None,
                format,
                tests: true,
                coverage: Some(db.clone()),
            })
            .unwrap();
        }
    }

    #[test]
    fn run_tests_errors_on_unreadable_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let ks = write_kill_sets(dir.path());
        let db = dir.path().join(".coverage");
        std::fs::write(&db, "not sqlite").unwrap();
        assert!(run(SubsumeArgs {
            kill_sets: ks,
            output: None,
            format: Format::Human,
            tests: true,
            coverage: Some(db),
        })
        .is_err());
    }

    #[test]
    fn run_rejects_missing_kill_sets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run(SubsumeArgs {
            kill_sets: dir.path().join("nope.jsonl"),
            output: Some(dir.path().join("d.json")),
            format: Format::Json,
            tests: false,
            coverage: None,
        })
        .is_err());
    }

    fn write_kill_set_lines(dir: &std::path::Path, lines: &[&str]) -> PathBuf {
        let p = dir.join("kill-sets.jsonl");
        std::fs::write(&p, lines.join("\n")).unwrap();
        p
    }

    #[test]
    fn run_writes_store_to_explicit_output_in_both_formats() {
        let tmp = tempfile::tempdir().unwrap();
        let ks = write_kill_set_lines(
            tmp.path(),
            &[
                r#"{"mutant_id":"a.py@1:x","status":"killed","kill_set":["t1"]}"#,
                r#"{"mutant_id":"a.py@2:x","status":"killed","kill_set":["t1","t2"]}"#,
                r#"{"mutant_id":"a.py@3:x","status":"killed","kill_set":[]}"#,
                r#"{"mutant_id":"a.py@4:x","status":"timed_out"}"#,
                r#"{"mutant_id":"a.py@5:x","status":"survived"}"#,
            ],
        );
        for format in [Format::Human, Format::Json] {
            let out = tmp.path().join(format!("{format:?}/dominators.json"));
            run(SubsumeArgs {
                kill_sets: ks.clone(),
                output: Some(out.clone()),
                format,
                tests: false,
                coverage: None,
            })
            .unwrap();
            let store = DominatorStore::load(&out).unwrap().unwrap();
            assert_eq!(store.stats.records, 5);
            assert_eq!(store.stats.killed, 2);
            assert_eq!(store.stats.killed_unattributed, 1);
            assert_eq!(store.stats.other, 1);
            assert_eq!(store.stats.dominators, 1);
            assert_eq!(store.stats.dominator_score, Some(50.0));
        }
    }

    #[test]
    fn run_with_nothing_killed_or_survived_has_no_dominator_score() {
        let tmp = tempfile::tempdir().unwrap();
        let ks = write_kill_set_lines(
            tmp.path(),
            &[r#"{"mutant_id":"a.py@1:x","status":"error"}"#],
        );
        let out = tmp.path().join("dominators.json");
        run(SubsumeArgs {
            kill_sets: ks,
            output: Some(out.clone()),
            format: Format::Human,
            tests: false,
            coverage: None,
        })
        .unwrap();
        let store = DominatorStore::load(&out).unwrap().unwrap();
        assert_eq!(store.stats.dominator_score, None);
    }

    #[test]
    fn run_errors_on_missing_kill_sets() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(run(SubsumeArgs {
            kill_sets: tmp.path().join("nope.jsonl"),
            output: Some(tmp.path().join("d.json")),
            format: Format::Json,
            tests: false,
            coverage: None,
        })
        .is_err());
    }
}
