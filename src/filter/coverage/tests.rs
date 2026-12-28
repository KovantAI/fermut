use super::*;
use crate::coverage::select::tests::{ctx, set};
use crate::coverage::tests::{continuation_mutant, make_mutant, write_doc};
use crate::util::logged;
use std::path::PathBuf;

#[test]
fn filter_admits_covered_skips_uncovered() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\n").unwrap();

    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": { "1": ["tests/test_a.py::test_x|run"] }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();
    let f = CoverageFilter::new(ctx);

    assert!(f.admits(&make_mutant(py.clone(), 1)).unwrap());
    assert!(!f.admits(&make_mutant(py.clone(), 99)).unwrap());
}

#[test]
fn filter_admits_mutant_on_continuation_line_of_covered_statement() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    // DEFAULT_ITEMS = [        <- line 1, the head the fold attributes to
    //     "read",             <- lines 2-4, where the mutants land; three
    //     "write",               constant elements, so CPython folds them
    //     "admin",               onto line 1 and they get no context
    // ]
    std::fs::write(
        &py,
        "DEFAULT_ITEMS = [\n    \"read\",\n    \"write\",\n    \"admin\",\n]\n",
    )
    .unwrap();

    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": { "1": ["tests/test_a.py::test_x|run"] }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();
    let f = CoverageFilter::new(ctx.clone());

    let m = continuation_mutant(py.clone(), 2, 1);
    assert!(
        f.admits(&m).unwrap(),
        "mutant on a continuation line of a covered statement must not be dropped"
    );
    // Selection must agree with the filter, or the admitted mutant would
    // run against an empty test set.
    assert_eq!(
        ctx.tests_for_mutant(&m).unwrap(),
        &["tests/test_a.py::test_x".to_string()]
    );
}

#[test]
fn filter_still_skips_when_the_statement_head_is_uncovered() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\n").unwrap();

    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": { "1": ["tests/test_a.py::test_x|run"] }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();
    let f = CoverageFilter::new(ctx.clone());

    // Statement spans lines 40-41; neither is covered.
    let m = continuation_mutant(py.clone(), 41, 40);
    let log = logged(|| assert!(!f.admits(&m).unwrap()));
    assert!(log.contains("no test context for line"), "{log}");
    assert!(log.contains("foo.py line=41 stmt_line=40"), "{log}");
    assert!(ctx.tests_for_mutant(&m).is_none());
}

#[test]
fn selection_filter_skips_covered_but_unselected() {
    let full = ctx(&[(1, &["t/a.py::x"]), (2, &["t/b.py::z"])]);
    let full = Arc::new(full);
    let f = SelectionFilter::new(full.clone(), full.select(&set(&["t/b.py::z"])));
    let at = |line| make_mutant(PathBuf::from("/p/src/m.py"), line);
    let log = logged(|| assert!(!f.admits(&at(1)).unwrap()));
    assert!(log.contains("no selected test covers mutant"), "{log}");
    assert!(log.contains("m.py line=1"), "{log}");
    assert!(f.admits(&at(2)).unwrap());
    assert_eq!(f.name(), "selection");
}

#[test]
fn selection_filter_ignores_statement_line_of_a_dropped_line() {
    // `sorted(items,\n    key=lambda v: v.x)`: line 2 (the lambda) runs
    // only under unselected t/a.py::x; line 1 under selected t/b.py::z.
    let full = Arc::new(ctx(&[
        (1, &["t/a.py::x", "t/b.py::z"]),
        (2, &["t/a.py::x"]),
    ]));
    let f = SelectionFilter::new(full.clone(), full.select(&set(&["t/b.py::z"])));
    let mut m = make_mutant(PathBuf::from("/p/src/m.py"), 2);
    m.stmt_line = 1;
    assert!(!f.admits(&m).unwrap(), "t/b.py::z never runs line 2");
    // A line the full contexts don't cover still falls back to its statement.
    let mut m = make_mutant(PathBuf::from("/p/src/m.py"), 3);
    m.stmt_line = 1;
    assert!(f.admits(&m).unwrap());
}
