use super::*;

#[test]
fn explain_args_conversion_is_pure_and_threads_project_root() {
    // Regression for the impure-From fix: the conversion must NOT read the
    // cwd. It takes the project root as an argument and copies it verbatim,
    // so the caller controls it and the mapping is deterministic — including
    // the `context` → `context_lines` rename.
    let args = ExplainArgs {
        report: Some(PathBuf::from("r.json")),
        target: Some("3".into()),
        context: 7,
        tests: None,
        coverage: None,
        llm: false,
        model: None,
        no_cache: false,
        cache_path: None,
        format: Format::Json,
    };
    let root = PathBuf::from("/nowhere/project");
    let opts: ExplainOpts = (args, root.clone()).into();
    assert_eq!(
        opts.project_root, root,
        "project root must be threaded, not cwd"
    );
    assert_eq!(opts.context_lines, 7, "context maps to context_lines");
    assert_eq!(opts.report, PathBuf::from("r.json"));
}

#[test]
fn omitted_tests_defaults_to_existing_tests_dir() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(tests_or_default(None, tmp.path()), None, "no tests/ → None");
    std::fs::create_dir(tmp.path().join("tests")).unwrap();
    assert_eq!(
        tests_or_default(None, tmp.path()),
        Some(tmp.path().join("tests"))
    );
    let explicit = PathBuf::from("spec");
    assert_eq!(
        tests_or_default(Some(explicit.clone()), tmp.path()),
        Some(explicit)
    );
}
use crate::mutator::Operator;
use ruff_text_size::TextRange;
use std::path::PathBuf;

fn write_tmp(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "fermut-explain-test-{}-{}",
        std::process::id(),
        name
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

fn make_mutant(file: PathBuf, line: u32) -> Mutant {
    Mutant {
        id: format!("{}:{}:boundary:0", file.display(), line),
        file,
        operator: Operator::BoundaryShift,
        range: TextRange::new(0u32.into(), 1u32.into()),
        original: ">=".into(),
        replacement: ">".into(),
        line,
        stmt_line: line,
        body_line: 0,
        key: String::new(),
        site: None,
    }
}

/// Write a minimal coverage.py SQLite DB recording `src` line 2 under
/// `context` (`""` = recorded without per-test contexts).
fn write_cov_db(db: &Path, src: &Path, context: &str) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "CREATE TABLE file (id integer primary key, path text);
             CREATE TABLE context (id integer primary key, context text);
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO file (id, path) VALUES (1, ?1)",
        [src.display().to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO context (id, context) VALUES (1, ?1)",
        [context],
    )
    .unwrap();
    // numbits: line 2 → byte 0, bit 2.
    conn.execute(
        "INSERT INTO line_bits (file_id, context_id, numbits) VALUES (1, 1, ?1)",
        [vec![0b100u8]],
    )
    .unwrap();
}

#[test]
fn coverage_signal_reads_sqlite_db() {
    // Regression: explain used to call `from_json` only, so a `.coverage`
    // SQLite DB failed to parse and was silently reported as uncovered.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "def f(x):\n    return x >= 1\n").unwrap();
    let db = tmp.path().join(".coverage");
    write_cov_db(&db, &src, "tests/test_calc.py::test_f|run");

    let sig = build_coverage_signal(&db, &make_mutant(src, 2)).unwrap();
    assert!(
        !sig.note.contains("could not load coverage"),
        "SQLite DB must load: {}",
        sig.note
    );
    assert!(sig.covered, "line 2 is covered: {:?}", sig.tests);
}

#[test]
fn auto_discovered_coverage_without_contexts_is_dropped() {
    // A plain `pytest --cov` DB has no per-test contexts. Auto-discovery
    // must not turn that into a false "NO test executes" verdict; an
    // explicit `--coverage` still reports the load error.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "def f(x):\n    return x >= 1\n").unwrap();
    let db = tmp.path().join(".coverage");
    write_cov_db(&db, &src, "");
    // Keep the DB fresh so the staleness guard isn't what drops it.
    for f in [&src, &tmp.path().join("pyproject.toml")] {
        std::fs::File::options()
            .write(true)
            .open(f)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
            .unwrap();
    }
    let m = make_mutant(src, 2);
    assert!(resolve_coverage(None, None, &m).unwrap().is_none());
    let explicit = resolve_coverage(Some(&db), None, &m).unwrap().unwrap();
    assert!(explicit.error.is_some(), "explicit load error must surface");
}

#[test]
fn auto_discovered_stale_coverage_is_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "def f(x):\n    return x >= 1\n").unwrap();
    let db = tmp.path().join(".coverage");
    write_cov_db(&db, &src, "tests/test_calc.py::test_f|run");
    let m = make_mutant(src, 2);
    // Fresh: loads. Then backdate the DB below the source: dropped.
    assert!(resolve_coverage(None, None, &m).unwrap().unwrap().covered);
    std::fs::File::options()
        .write(true)
        .open(&db)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
        .unwrap();
    assert!(resolve_coverage(None, None, &m).unwrap().is_none());
}

#[test]
fn locate_accepts_printed_offset_form() {
    // The `file:line@offset` form printed by `run`/`show` (the `@offset`
    // is not in this mutant's id) must select via the describe() fallback.
    let m = make_mutant(PathBuf::from("calc.py"), 14);
    let report = Report::new(vec![MutantOutcome::survived(m)]);
    assert!(
        locate_outcome(&report, "@0").is_ok(),
        "bare @offset selector should match"
    );
    assert!(
        locate_outcome(&report, "calc.py:14@0").is_ok(),
        "printed `file:line@offset` row should be a valid selector"
    );
    assert!(
        locate_outcome(&report, "nope:9@99").is_err(),
        "non-matching selector must miss"
    );
}

#[test]
fn ambiguous_selector_errors_instead_of_picking_first() {
    // Two operators at the same offset → the printed `file:line@offset`
    // prefix matches both. Must error (listing candidates), not silently
    // return the first (which could be a killed mutant).
    let f = PathBuf::from("calc.py");
    let mut killed = make_mutant(f.clone(), 14);
    killed.id = "calc.py@216:compare-op-swap:<=->>=".into();
    killed.range = TextRange::new(216u32.into(), 218u32.into());
    let mut survived = make_mutant(f, 14);
    survived.id = "calc.py@216:boundary-shift:<=-><".into();
    survived.range = TextRange::new(216u32.into(), 218u32.into());

    let report = Report::new(vec![
        MutantOutcome::killed(killed),
        MutantOutcome::survived(survived.clone()),
    ]);

    let err = locate_outcome(&report, "calc.py:14@216").unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("ambiguous"), "got: {msg}");
    assert!(
        msg.contains("compare-op-swap"),
        "should list candidates: {msg}"
    );

    // The full id still resolves to exactly the survivor.
    let hit = locate_outcome(&report, &survived.id).unwrap();
    assert_eq!(hit.mutant().id, survived.id);
}

#[test]
fn key_selects_absolute_or_relative_to_the_project() {
    let mut m = make_mutant(PathBuf::from("/p/src/calc.py"), 14);
    m.id = "/p/src/calc.py@216:boundary-shift:<=-><".into();
    m.key = "/p/src/calc.py::f@12:boundary-shift:<=-><".into();
    // A sibling whose key ends the same way but not at a path boundary.
    let mut other = make_mutant(PathBuf::from("/p/src/xcalc.py"), 14);
    other.id = "/p/src/xcalc.py@216:boundary-shift:<=-><".into();
    other.key = "/p/src/xcalc.py::f@12:boundary-shift:<=-><".into();
    let report = Report::new(vec![
        MutantOutcome::survived(other),
        MutantOutcome::survived(m.clone()),
    ]);
    for sel in [m.key.as_str(), "src/calc.py::f@12:boundary-shift:<=-><"] {
        assert_eq!(locate_outcome(&report, sel).unwrap().mutant().id, m.id);
    }
}

#[test]
fn enclosing_symbol_finds_def() {
    let src = "def outer():\n    pass\n\ndef target(x):\n    if x >= 0:\n        return x\n";
    let path = write_tmp("encl_def.py", src);
    let m = make_mutant(path, 5);
    let sym = enclosing_symbol(&m).expect("found");
    assert_eq!(sym.kind, "def");
    assert_eq!(sym.name, "target");
}

#[test]
fn enclosing_symbol_finds_class_when_no_def() {
    let src = "class C:\n    x = 1\n    y = 2\n";
    let path = write_tmp("encl_class.py", src);
    let m = make_mutant(path, 3);
    let sym = enclosing_symbol(&m).expect("found");
    assert_eq!(sym.kind, "class");
    assert_eq!(sym.name, "C");
}

#[test]
fn enclosing_symbol_handles_async_def() {
    let src = "async def fetch(u):\n    return await go(u)\n";
    let path = write_tmp("encl_async.py", src);
    let m = make_mutant(path, 2);
    let sym = enclosing_symbol(&m).expect("found");
    assert_eq!(sym.kind, "def");
    assert_eq!(sym.name, "fetch");
}

#[test]
fn enclosing_symbol_none_at_module_scope() {
    let src = "x = 1\ny = 2\n";
    let path = write_tmp("encl_module.py", src);
    let m = make_mutant(path, 1);
    assert!(enclosing_symbol(&m).is_none());
}

#[test]
fn grep_symbol_finds_match() {
    let dir = std::env::temp_dir().join(format!("fermut-grep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("test_a.py"),
        "def test_target_thing():\n    assert target(1)\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("test_b.py"),
        "def test_unrelated():\n    assert other()\n",
    )
    .unwrap();
    let hits = grep_symbol(&dir, "target", DEFAULT_GREP_MATCH_LIMIT).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].0.ends_with("test_a.py"));
}

/// Regression: large test trees used to scan every file. With the
/// limit honored, the walk stops once `limit` distinct matches have
/// been collected.
#[test]
fn grep_symbol_honors_limit() {
    let dir = std::env::temp_dir().join(format!("fermut-grep-limit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..20 {
        std::fs::write(
            dir.join(format!("test_{i}.py")),
            "def test_x():\n    assert target()\n",
        )
        .unwrap();
    }
    let hits = grep_symbol(&dir, "target", 5).unwrap();
    assert_eq!(hits.len(), 5, "limit was not respected: {hits:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn grep_symbol_limit_zero_returns_empty_without_walking() {
    let dir = std::env::temp_dir().join(format!("fermut-grep-zero-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("t.py"), "target\n").unwrap();
    let hits = grep_symbol(&dir, "target", 0).unwrap();
    assert!(hits.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn operator_hint_covers_every_variant() {
    for &op in Operator::all() {
        assert!(!operator_hint(op).is_empty(), "missing hint for {op:?}");
        assert!(!operator_slug(op).is_empty(), "missing slug for {op:?}");
    }
}

#[test]
fn source_snippet_marks_the_line_and_tolerates_bad_input() {
    let path = write_tmp("snippet.py", "a\nb\nc\n");
    let snip = render_source_snippet(&make_mutant(path.clone(), 2), 0);
    assert_eq!(snip, "► b\n");
    let snip = render_source_snippet(&make_mutant(path.clone(), 1), 5);
    assert_eq!(snip, "► a\n  b\n  c\n");
    assert_eq!(render_source_snippet(&make_mutant(path, 4), 1), "");
    let missing = PathBuf::from("/nonexistent/snippet.py");
    assert_eq!(render_source_snippet(&make_mutant(missing, 1), 1), "");
}

#[test]
fn sample_tests_dedupe_cap_and_truncate() {
    let dir = tempfile::tempdir().unwrap();
    let big = format!(
        "def test_a():\n    in_range()\n    in_range()\n{}",
        "é".repeat(3_000)
    );
    std::fs::write(dir.path().join("test_a.py"), &big).unwrap();
    std::fs::write(dir.path().join("test_b.py"), "in_range()\n").unwrap();
    let got = sample_tests_for_symbol(Some(dir.path()), Some("in_range"));
    assert_eq!(got.len(), 2, "one entry per file: {got:?}");
    let a = got.iter().find(|t| t.path.ends_with("test_a.py")).unwrap();
    assert!(a.body.ends_with("\n# ... (truncated)"));
    assert!(a.body.len() < big.len());

    std::fs::write(dir.path().join("test_c.py"), "in_range()\n").unwrap();
    let got = sample_tests_for_symbol(Some(dir.path()), Some("in_range"));
    assert_eq!(got.len(), 2, "capped at two files");
    assert!(sample_tests_for_symbol(None, Some("in_range")).is_empty());
    assert!(sample_tests_for_symbol(Some(dir.path()), None).is_empty());
}

#[test]
fn safe_boundary_backs_off_to_a_char_boundary() {
    assert_eq!(safe_boundary("aé", 2), 1);
    assert_eq!(safe_boundary("aé", 3), 3);
    assert_eq!(safe_boundary("", 0), 0);
}

#[test]
fn test_matches_report_file_and_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("test_x.py"), "x\nin_range(1)\n").unwrap();
    let sig = build_test_matches(dir.path(), "in_range").unwrap();
    assert_eq!(sig.symbol, "in_range");
    assert_eq!(sig.matches.len(), 1);
    assert_eq!(sig.matches[0].line, 2);
    assert!(sig.matches[0].file.ends_with("test_x.py"));
}

#[test]
fn build_skeleton_uses_enclosing_and_operator_slug() {
    let m = make_mutant(PathBuf::from("x.py"), 1);
    let enc = EnclosingSymbol {
        kind: "def",
        name: "in_range".into(),
    };
    let skel = build_skeleton(&m, Some(&enc));
    assert_eq!(skel.name, "test_in_range_boundary");
    assert!(skel.code.contains("def test_in_range_boundary()"));
}

fn summary_report(
    coverage: Option<CoverageSignal>,
    test_matches: Option<TestMatchesSignal>,
    llm: Option<LlmBlock>,
) -> ExplainReport {
    ExplainReport {
        mutant: MutantSummary {
            id: "x.py@0".into(),
            key: String::new(),
            file: "x.py".into(),
            line: 2,
            operator: "boundary-shift".into(),
            original: ">=".into(),
            replacement: ">".into(),
        },
        status: "error".into(),
        filter: Some("coverage".into()),
        error: Some("boom".into()),
        source_context: SourceContext {
            start_line: 1,
            mutant_line: 2,
            lines: vec!["def f(x):".into(), "    return x >= 1".into()],
        },
        enclosing: Some(EnclosingSummary {
            kind: "def".into(),
            name: "f".into(),
        }),
        hint: "hint".into(),
        coverage,
        test_matches,
        skeleton: TestSkeleton {
            name: "test_f".into(),
            code: "def test_f():\n    ...\n".into(),
        },
        llm,
    }
}

fn signal(covered: bool, n_tests: usize, error: Option<&str>) -> CoverageSignal {
    CoverageSignal {
        covered,
        tests: (0..n_tests).map(|i| format!("t{i}")).collect(),
        note: "note".into(),
        error: error.map(str::to_string),
    }
}

#[test]
fn render_human_handles_every_optional_block() {
    // Exercises each renderer branch; output goes to stdout, so the
    // assertion is that no combination panics (e.g. on slicing/widths).
    let many = TestMatchesSignal {
        symbol: "f".into(),
        matches: (0..12)
            .map(|i| TestMatch {
                file: "t.py".into(),
                line: i,
            })
            .collect(),
    };
    let none = TestMatchesSignal {
        symbol: "f".into(),
        matches: Vec::new(),
    };
    let llm = LlmBlock {
        model: "m".into(),
        cached: true,
        response: "r".into(),
        extracted_code: None,
    };
    render_human(&summary_report(
        Some(signal(true, 12, None)),
        Some(many),
        Some(llm),
    ));
    render_human(&summary_report(
        Some(signal(false, 0, None)),
        Some(none),
        None,
    ));
    render_human(&summary_report(
        Some(signal(false, 0, Some("bad db"))),
        None,
        None,
    ));
    let mut unreadable = summary_report(None, None, None);
    unreadable.source_context.lines.clear();
    unreadable.enclosing = None;
    render_human(&unreadable);
    render_json(&unreadable).unwrap();
}

fn explain_opts(
    report: PathBuf,
    target: &str,
    coverage: Option<PathBuf>,
    format: Format,
) -> ExplainOpts {
    ExplainOpts {
        report,
        target: target.into(),
        context_lines: 2,
        tests: None,
        coverage,
        llm: false,
        model: None,
        no_cache: false,
        cache_path: None,
        project_root: PathBuf::from("."),
        format,
    }
}

#[test]
fn explain_reports_skipped_filter_error_message_and_uncovered_line() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "def f(x):\n    return x >= 1\n\nY = 3\n").unwrap();
    let db = tmp.path().join(".coverage");
    write_cov_db(&db, &src, "tests/test_calc.py::test_f|run");
    let report = tmp.path().join("r.json");
    Report::new(vec![
        MutantOutcome::skipped(make_mutant(src.clone(), 2), "ty"),
        MutantOutcome::error(make_mutant(src.clone(), 4), "exploded".into()),
    ])
    .write_json(&report)
    .unwrap();

    let skipped =
        build_explain_report(&explain_opts(report.clone(), "1", None, Format::Json)).unwrap();
    assert_eq!(skipped.status, "skipped");
    assert_eq!(skipped.filter.as_deref(), Some("ty"));
    assert!(skipped.error.is_none());

    let errored = build_explain_report(&explain_opts(
        report.clone(),
        "2",
        Some(db.clone()),
        Format::Json,
    ))
    .unwrap();
    assert_eq!(errored.error.as_deref(), Some("exploded"));
    assert!(errored.filter.is_none());
    let cov = errored.coverage.unwrap();
    assert!(!cov.covered, "line 4 is not in the DB");
    assert!(cov.note.contains("no test executes"), "{}", cov.note);

    // Both renderers run end to end through the public entry point.
    explain(explain_opts(report.clone(), "1", None, Format::Human)).unwrap();
    explain(explain_opts(report.clone(), "2", None, Format::Json)).unwrap();
    // Index past the end is a clear error, not a panic.
    let err = locate_outcome(&crate::report::load(&report).unwrap(), "9").unwrap_err();
    assert!(err.to_string().contains("no outcome at index 9"), "{err}");
}

#[test]
fn line_past_eof_yields_empty_context_and_no_enclosing() {
    let path = write_tmp("past_eof.py", "def f():\n    pass\n");
    let m = make_mutant(path, 9);
    let ctx = build_source_context(&m, 2);
    assert!(ctx.lines.is_empty());
    assert!(enclosing_symbol(&m).is_none());
}

#[test]
fn enclosing_symbol_skips_headers_without_an_identifier() {
    // `def (`, `async def (`, `class :` have no name to extract; the scan
    // walks past them to the real enclosing def.
    let src = "def outer():\n  def (:\n   async def (:\n    class :\n     x = 1\n";
    let path = write_tmp("encl_noident.py", src);
    let sym = enclosing_symbol(&make_mutant(path, 5)).expect("found outer");
    assert_eq!(sym.name, "outer");
}

#[test]
fn build_source_context_marks_mutant_line() {
    let src = "a\nb\nc\nd\ne\n";
    let path = write_tmp("src_ctx.py", src);
    let m = make_mutant(path, 3);
    let ctx = build_source_context(&m, 1);
    // Start at line 2, three lines b/c/d.
    assert_eq!(ctx.start_line, 2);
    assert_eq!(ctx.mutant_line, 3);
    assert_eq!(ctx.lines, vec!["b".to_string(), "c".into(), "d".into()]);
}

fn opts_for(report: PathBuf, target: &str, root: &Path, format: Format) -> ExplainOpts {
    ExplainOpts {
        report,
        target: target.into(),
        context_lines: 1,
        tests: None,
        coverage: None,
        llm: false,
        model: None,
        no_cache: false,
        cache_path: None,
        project_root: root.to_path_buf(),
        format,
    }
}

#[test]
fn explain_surfaces_skip_filter_and_error_message() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "def f(x):\n    return x >= 1\n").unwrap();
    let mut skipped = make_mutant(src.clone(), 2);
    skipped.id = "skipped".into();
    let mut errored = make_mutant(src.clone(), 2);
    errored.id = "errored".into();
    let report_path = tmp.path().join("last.json");
    Report::new(vec![
        MutantOutcome::skipped(skipped, "ty"),
        MutantOutcome::error(errored, "boom".into()),
    ])
    .write_json(&report_path)
    .unwrap();
    // An explicit (missing) coverage file is reported, not dropped.
    let mut o = opts_for(report_path.clone(), "skipped", tmp.path(), Format::Human);
    o.coverage = Some(tmp.path().join("missing.coverage"));
    let r = build_explain_report(&o).unwrap();
    assert_eq!(r.filter.as_deref(), Some("ty"));
    assert!(r.error.is_none());
    assert_eq!(r.enclosing.as_ref().unwrap().name, "f");
    assert!(r.coverage.as_ref().unwrap().error.is_some());
    explain(o).unwrap();

    let o = opts_for(report_path, "errored", tmp.path(), Format::Json);
    let r = build_explain_report(&o).unwrap();
    assert_eq!(r.error.as_deref(), Some("boom"));
    assert!(r.filter.is_none());
    explain(o).unwrap();
}

#[test]
fn coverage_signal_reports_uncovered_line() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "x = 1\ny = 2\nz = 3\n").unwrap();
    let db = tmp.path().join(".coverage");
    write_cov_db(&db, &src, "tests/test_calc.py::test_f|run");
    // Only line 2 is recorded; line 3 is not.
    let sig = build_coverage_signal(&db, &make_mutant(src, 3)).unwrap();
    assert!(!sig.covered);
    assert!(sig.tests.is_empty());
    assert!(sig.note.starts_with("no test executes"));
}

#[test]
fn call_llm_serves_a_cache_hit_without_a_client() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("calc.py");
    std::fs::write(&src, "def f(x):\n    return x >= 1\n").unwrap();
    let tests = tmp.path().join("tests");
    std::fs::create_dir(&tests).unwrap();
    std::fs::write(tests.join("test_a.py"), "def test_f():\n    f(1)\n").unwrap();
    std::fs::write(tests.join("test_b.py"), "def test_g():\n    f(2)\n").unwrap();
    std::fs::write(tests.join("test_c.py"), "def test_h():\n    f(3)\n").unwrap();
    let m = make_mutant(src, 2);
    let enc = enclosing_symbol(&m).unwrap();
    // Rebuild the exact prompt key call_llm computes, then seed the cache.
    let ctx = PromptContext {
        source_snippet: render_source_snippet(&m, 1),
        enclosing_symbol: Some(enc.name.clone()),
        sample_tests: sample_tests_for_symbol(Some(&tests), Some(&enc.name)),
        hint: None,
    };
    // At most 2 sample tests, one per file.
    assert_eq!(ctx.sample_tests.len(), 2);
    let req = build_explain_prompt(&m, &ctx, "model-x");
    let key = cache_key(&m.id, &file_sha256(&m.file).unwrap(), &req.user);
    let cache_path = tmp.path().join("llm-cache.json");
    let mut cache = LlmCache::default();
    cache.insert(key, "why\n```python\ndef test_k(): ...\n```\n".into());
    cache.save(&cache_path).unwrap();

    let opts = LlmCallOpts {
        model: "model-x".into(),
        no_cache: false,
        cache_path,
    };
    let block = call_llm(&m, 1, Some(&tests), Some(&enc), &opts).unwrap();
    assert!(block.cached);
    assert_eq!(block.model, "model-x");
    assert!(block.extracted_code.unwrap().contains("def test_k"));
}

#[test]
fn render_human_walks_every_optional_block() {
    let mutant = MutantSummary {
        id: "id".into(),
        key: String::new(),
        file: "calc.py".into(),
        line: 2,
        operator: "boundary".into(),
        original: ">=".into(),
        replacement: ">".into(),
    };
    let skeleton = || TestSkeleton {
        name: "test_x".into(),
        code: "def test_x():\n    ...\n".into(),
    };
    // Full report: filter, error, source, enclosing, >10 covering
    // tests, >8 matches, cached LLM block.
    render_human(&ExplainReport {
        mutant,
        status: "skipped".into(),
        filter: Some("ty".into()),
        error: Some("boom".into()),
        source_context: SourceContext {
            start_line: 1,
            mutant_line: 2,
            lines: vec!["def f(x):".into(), "    return x >= 1".into()],
        },
        enclosing: Some(EnclosingSummary {
            kind: "def".into(),
            name: "f".into(),
        }),
        hint: "h".into(),
        coverage: Some(CoverageSignal {
            covered: true,
            tests: (0..12).map(|i| format!("t{i}")).collect(),
            note: "n".into(),
            error: None,
        }),
        test_matches: Some(TestMatchesSignal {
            symbol: "f".into(),
            matches: (0..9)
                .map(|i| TestMatch {
                    file: "t.py".into(),
                    line: i,
                })
                .collect(),
        }),
        skeleton: skeleton(),
        llm: Some(LlmBlock {
            model: "m".into(),
            cached: true,
            response: "r".into(),
            extracted_code: None,
        }),
    });
    // Sparse report: unreadable source, coverage load error, no matches.
    let sparse = |coverage| ExplainReport {
        mutant: MutantSummary {
            id: "id".into(),
            key: String::new(),
            file: "calc.py".into(),
            line: 2,
            operator: "boundary".into(),
            original: ">=".into(),
            replacement: ">".into(),
        },
        status: "survived".into(),
        filter: None,
        error: None,
        source_context: SourceContext {
            start_line: 2,
            mutant_line: 2,
            lines: Vec::new(),
        },
        enclosing: None,
        hint: "h".into(),
        coverage: Some(coverage),
        test_matches: Some(TestMatchesSignal {
            symbol: "f".into(),
            matches: Vec::new(),
        }),
        skeleton: skeleton(),
        llm: None,
    };
    render_human(&sparse(CoverageSignal {
        covered: false,
        tests: Vec::new(),
        note: "n".into(),
        error: Some("bad db".into()),
    }));
    render_human(&sparse(CoverageSignal {
        covered: false,
        tests: Vec::new(),
        note: "n".into(),
        error: None,
    }));
}
