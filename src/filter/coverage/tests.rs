use super::*;

pub(super) fn write_doc(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("coverage.json");
    std::fs::write(&p, body).unwrap();
    p
}

pub(super) fn make_mutant(file: PathBuf, line: u32) -> Mutant {
    crate::mutator::Mutant {
        id: "id".into(),
        file,
        operator: crate::mutator::Operator::ArithOpSwap,
        range: ruff_text_size::TextRange::new(0u32.into(), 1u32.into()),
        original: "+".into(),
        replacement: "-".into(),
        line,
        stmt_line: line,
        body_line: 0,
        key: String::new(),
        site: None,
    }
}

#[test]
fn breadth_map_counts_lines_per_test() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("foo.py"), "a = 1\nb = 2\nc = 3\n").unwrap();
    // test_wide covers 3 lines; test_narrow covers 1.
    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": ["tests/t.py::test_wide|run"],
                        "2": ["tests/t.py::test_wide|run", "tests/t.py::test_narrow|run"],
                        "3": ["tests/t.py::test_wide|run"]
                    }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();
    let breadth = ctx.breadth_map();
    assert_eq!(breadth.get("tests/t.py::test_wide"), Some(&3));
    assert_eq!(breadth.get("tests/t.py::test_narrow"), Some(&1));
    // A test not in the coverage map has no breadth.
    assert_eq!(breadth.get("tests/t.py::test_absent"), None);
}

fn ctx_with_breadth(dir: &Path) -> Arc<CoverageContexts> {
    std::fs::write(dir.join("foo.py"), "a = 1\nb = 2\nc = 3\n").unwrap();
    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": ["tests/t.py::wide|run"],
                        "2": ["tests/t.py::wide|run", "tests/t.py::narrow|run"],
                        "3": ["tests/t.py::wide|run", "tests/t.py::mid|run"]
                    }
                }
            }
        }"#;
    // wide→3 lines, mid→1, narrow→1.
    let path = write_doc(dir, doc);
    CoverageContexts::from_json(&path, dir, dir).unwrap()
}

#[test]
fn order_by_breadth_puts_the_most_specific_test_first() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with_breadth(tmp.path());
    // Input in an arbitrary order; wide (breadth 3) must sink, the two
    // breadth-1 tests keep their relative input order (stable).
    let input: Vec<String> = ["tests/t.py::wide", "tests/t.py::narrow", "tests/t.py::mid"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let out: Vec<String> = ctx.order_by_breadth(&input).into_iter().cloned().collect();
    assert_eq!(
        out,
        vec![
            "tests/t.py::narrow".to_string(),
            "tests/t.py::mid".to_string(),
            "tests/t.py::wide".to_string(),
        ]
    );
}

#[test]
fn order_by_breadth_unknown_ids_sort_last_and_keep_order() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with_breadth(tmp.path());
    // `ghost` isn't in the coverage map → treated as maximally broad → last;
    // `narrow` (breadth 1) leads.
    let input: Vec<String> = ["tests/t.py::ghost", "tests/t.py::narrow"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let out: Vec<String> = ctx.order_by_breadth(&input).into_iter().cloned().collect();
    assert_eq!(out[0], "tests/t.py::narrow");
    assert_eq!(out[1], "tests/t.py::ghost");
}

#[test]
fn order_by_breadth_is_always_a_permutation() {
    // Verdict-invariance: ordering only permutes the set. pytest `-x` exits
    // non-zero iff any selected test fails — independent of order — so an
    // identical set is an identical kill/survive verdict.
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with_breadth(tmp.path());
    for raw in [
        vec![],
        vec!["tests/t.py::wide"],
        vec!["tests/t.py::wide", "tests/t.py::narrow", "tests/t.py::mid"],
        vec!["ghost", "tests/t.py::wide", "dup", "dup"],
    ] {
        let input: Vec<String> = raw.iter().map(|s| s.to_string()).collect();
        let out: Vec<String> = ctx.order_by_breadth(&input).into_iter().cloned().collect();
        let mut a = input.clone();
        let mut b = out.clone();
        a.sort();
        b.sort();
        assert_eq!(a, b, "must be a permutation of {input:?}, got {out:?}");
    }
}

#[test]
fn order_by_breadth_in_scopes_to_the_mutated_file() {
    // `big` covers 2 lines of foo.py and nothing else → global breadth 2.
    // `small` covers 1 line of foo.py but all 3 lines of bar.py → global 4.
    // Global ordering would put `big` first (2 < 4); scoped-to-foo ordering
    // must put `small` first (1 foo-line < 2), because `small` is the test
    // most focused on the mutated file — the fix for the "broad-but-relevant
    // killer sinks" misrank.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("foo.py"), "a = 1\nb = 2\n").unwrap();
    std::fs::write(tmp.path().join("bar.py"), "x = 1\ny = 2\nz = 3\n").unwrap();
    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": ["tests/t.py::big|run"],
                        "2": ["tests/t.py::big|run", "tests/t.py::small|run"]
                    }
                },
                "bar.py": {
                    "contexts": {
                        "1": ["tests/t.py::small|run"],
                        "2": ["tests/t.py::small|run"],
                        "3": ["tests/t.py::small|run"]
                    }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();

    let input: Vec<String> = ["tests/t.py::big", "tests/t.py::small"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    // Global ordering: big (2) before small (4).
    let global: Vec<String> = ctx.order_by_breadth(&input).into_iter().cloned().collect();
    assert_eq!(global[0], "tests/t.py::big");

    // Scoped to foo.py: small (1 foo-line) before big (2 foo-lines).
    let foo = tmp.path().join("foo.py");
    let scoped: Vec<String> = ctx
        .order_by_breadth_in(&foo, &input)
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(
        scoped,
        vec![
            "tests/t.py::small".to_string(),
            "tests/t.py::big".to_string()
        ],
        "scoped ordering prefers the test narrowest in the mutated file"
    );
}

#[test]
fn order_by_breadth_in_unknown_file_falls_back_to_global() {
    // A mutated file with no coverage entry → no per-file breadth → the
    // scoped method must fall back to global breadth, not scramble the order.
    // wide→3 global, narrow/mid→1 global → narrow, mid, wide.
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with_breadth(tmp.path());
    let input: Vec<String> = ["tests/t.py::wide", "tests/t.py::narrow", "tests/t.py::mid"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let out: Vec<String> = ctx
        .order_by_breadth_in(Path::new("/nonexistent/nope.py"), &input)
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(
        out,
        vec![
            "tests/t.py::narrow".to_string(),
            "tests/t.py::mid".to_string(),
            "tests/t.py::wide".to_string(),
        ],
        "no per-file breadth → global tie-breaker orders the set"
    );
}

#[test]
fn order_by_breadth_in_unknown_ids_sort_last_and_keep_order() {
    // `ghost` is in neither the per-file nor the global breadth map → both
    // keys u32::MAX → sorts last; the known narrow test leads.
    let tmp = tempfile::tempdir().unwrap();
    let ctx = ctx_with_breadth(tmp.path());
    let foo = tmp.path().join("foo.py");
    let input: Vec<String> = ["tests/t.py::ghost", "tests/t.py::narrow"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let out: Vec<String> = ctx
        .order_by_breadth_in(&foo, &input)
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(out[0], "tests/t.py::narrow");
    assert_eq!(out[1], "tests/t.py::ghost");
}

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
fn header_mutant_takes_the_tests_that_covered_the_body() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "def f(x=False):\n    return x\n").unwrap();
    // Line 1 ran only at import; line 2 ran in the test that calls f.
    let doc = r#"{"files": {"foo.py": {"contexts": {
            "1": ["tests/test_a.py"], "2": ["tests/test_a.py::test_calls_f|run"]
        }}}}"#;
    let ctx =
        CoverageContexts::from_json(&write_doc(tmp.path(), doc), tmp.path(), tmp.path()).unwrap();
    let header = Mutant {
        body_line: 2,
        key: String::new(),
        ..make_mutant(py.clone(), 1)
    };
    assert_eq!(
        ctx.tests_for_mutant(&header).unwrap(),
        ["tests/test_a.py::test_calls_f"]
    );
    // Body never ran: fall back to the header's own line.
    let cold = Mutant {
        body_line: 9,
        key: String::new(),
        ..make_mutant(py.clone(), 1)
    };
    assert_eq!(ctx.tests_for_mutant(&cold).unwrap(), ["tests/test_a.py"]);
}

/// A mutant on a continuation line whose own line carries no context, so a
/// strict per-line lookup drops it and no test can rescue it.
fn continuation_mutant(file: PathBuf, line: u32, stmt_line: u32) -> Mutant {
    Mutant {
        stmt_line,
        body_line: 0,
        key: String::new(),
        ..make_mutant(file, line)
    }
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
fn own_line_context_wins_over_the_statement_head() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\n").unwrap();

    // Both lines carry contexts, and the head's set is the looser one: a
    // test that short-circuits before the continuation line still records
    // the head. The tighter own-line set must win, or selection silently
    // widens to every test that merely entered the statement.
    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": ["tests/test_a.py::test_head|run",
                              "tests/test_a.py::test_elt|run"],
                        "2": ["tests/test_a.py::test_elt|run"]
                    }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();

    let m = continuation_mutant(py.clone(), 2, 1);
    assert_eq!(
        ctx.tests_for_mutant(&m).unwrap(),
        &["tests/test_a.py::test_elt".to_string()],
        "the fallback must not be reached when the mutated line has contexts"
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
    assert!(!f.admits(&m).unwrap());
    assert!(ctx.tests_for_mutant(&m).is_none());
}

#[test]
fn absent_stmt_line_disables_the_fallback() {
    // `stmt_line: 0` is what a report written before the field existed
    // deserializes to. It must behave exactly like a per-line lookup
    // rather than resolving to line 1.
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

    assert!(ctx
        .tests_for_mutant(&continuation_mutant(py.clone(), 2, 0))
        .is_none());
}
