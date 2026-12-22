//! `fermut subsume` — derive dominator mutants from recorded kill-sets.
//!
//! Reads a `fermut run --record-kill-sets` JSONL, groups killed mutants into
//! kill-set equivalence classes, keeps the ⊆-minimal ones (the dominators), and
//! writes the class map to `.fermut/dominators.json`. Prints the reduction and
//! the dominator score. Offline: runs no tests. The analysis lives in
//! [`crate::subsume`].

use std::path::PathBuf;

use anyhow::Result;

use crate::cli::Format;
use crate::subsume::per_test::{self, Verdict};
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
    if tests {
        return run_tests(&records, coverage.as_deref(), format);
    }
    let hashes = subsume::file_hashes(&records);
    let store = DominatorStore::new(subsume::analyze(&records), &kill_sets, hashes);

    let output = output.unwrap_or_else(|| {
        let root = crate::history::resolve_root(&std::env::current_dir().unwrap_or_default());
        subsume::default_dominators_path(&root)
    });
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
    let lines = match coverage {
        Some(db) => per_test::coverage_lines(db, records)?,
        None => Vec::new(),
    };
    let rows = per_test::per_test(records, &lines);
    match format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
        Format::Human => print_tests_human(&rows, coverage.is_some()),
    }
    Ok(())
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
    let kept = rows.iter().filter(|r| r.keep).count();
    println!(
        "cover: keep {kept} to keep every kill{}; the other {} can go together:",
        if with_coverage {
            " and covered line"
        } else {
            ""
        },
        rows.len() - kept
    );
    for r in rows.iter().filter(|r| !r.keep) {
        match r.verdict {
            Verdict::NoKills => println!("  no kills   {}", r.test),
            _ => println!("  redundant  {} ({} kills, all shared)", r.test, r.kills),
        }
    }
    let kept_redundant = rows
        .iter()
        .filter(|r| r.keep && r.verdict == Verdict::Redundant)
        .count();
    if kept_redundant > 0 {
        println!(
            "  ({kept_redundant} redundant tests kept: dropping them too would lose {})",
            if with_coverage {
                "kills or lines"
            } else {
                "kills"
            }
        );
    }
    if !with_coverage {
        println!(
            "(pass --coverage .coverage to list tests that kill nothing and keep line coverage)"
        );
    }
    println!("redundant for mutation, not proof a test can go: re-record after tests change");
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
