use super::super::tests::write_doc;
use super::*;

/// `file.py → line → tests` from `(line, tests)` pairs.
fn line_map(lines: &[(u32, &[&str])]) -> HashMap<PathBuf, HashMap<u32, Vec<String>>> {
    let per_line = lines
        .iter()
        .map(|(l, ids)| (*l, ids.iter().map(|s| s.to_string()).collect()))
        .collect();
    HashMap::from([(PathBuf::from("m.py"), per_line)])
}

fn tests_named(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("tests/test_m.py::test_{i}"))
        .collect()
}

#[test]
fn one_test_per_line_flags_a_sysmon_shaped_db() {
    // 10 tests, each the only one on its lines: what core=sysmon leaves.
    let names = tests_named(10);
    let lines: Vec<(u32, Vec<&str>)> = names
        .iter()
        .enumerate()
        .map(|(i, t)| (i as u32 + 1, vec![t.as_str()]))
        .collect();
    let pairs: Vec<(u32, &[&str])> = lines.iter().map(|(l, v)| (*l, v.as_slice())).collect();
    assert!(one_test_per_line(&line_map(&pairs)));
}

#[test]
fn one_test_per_line_passes_a_shared_line_or_a_small_suite() {
    let names = tests_named(10);
    let all: Vec<&str> = names.iter().map(String::as_str).collect();
    // One line shared by two tests is enough.
    let shared = [(1, &all[..2]), (2, &all[2..3])];
    assert!(!one_test_per_line(&line_map(&shared)));
    // Nine tests: too few to judge.
    let small: Vec<(u32, &[&str])> = (0..9).map(|i| (i as u32 + 1, &all[i..=i])).collect();
    assert!(!one_test_per_line(&line_map(&small)));
    // Import-time contexts (no `::`) never count as sharing, nor as tests.
    let collect: Vec<(u32, Vec<&str>)> = (0..10)
        .map(|i| (i as u32 + 1, vec![all[i], "tests/test_m.py"]))
        .collect();
    let pairs: Vec<(u32, &[&str])> = collect.iter().map(|(l, v)| (*l, v.as_slice())).collect();
    assert!(one_test_per_line(&line_map(&pairs)));
}

#[test]
fn detect_coverage_cwd_absolute_keys_use_project_root() {
    // `.coverage` SQLite (and any coverage.py run with `relative_files`
    // off) records ABSOLUTE file keys. Those `exists()` regardless of the
    // dir we probe, so the relative-key join heuristic can't discriminate
    // — it would pick `source_root` (`.../src`) and hand back the wrong
    // cwd, prefixing every node id with `src/`. Assert we fall back to
    // `project_root` (pytest's rootdir) instead.
    // Keys must be genuinely absolute on the host platform: on Windows a
    // `/proj/...` path lacks a drive prefix, so `is_absolute()` is false and
    // the probe would (correctly) treat it as relative. Use a drive-rooted
    // path there so the "all keys absolute" branch is what we exercise.
    #[cfg(windows)]
    let (source_root, project_root, abs_keys) = (
        Path::new(r"C:\proj\src"),
        Path::new(r"C:\proj"),
        [r"C:\proj\src\calculator.py", r"C:\proj\src\util.py"],
    );
    #[cfg(not(windows))]
    let (source_root, project_root, abs_keys) = (
        Path::new("/proj/src"),
        Path::new("/proj"),
        ["/proj/src/calculator.py", "/proj/src/util.py"],
    );
    assert_eq!(
        detect_coverage_cwd(source_root, project_root, &abs_keys),
        project_root.to_path_buf()
    );
}

#[test]
fn detect_coverage_cwd_relative_keys_probe_ancestors() {
    // Relative keys still drive the join-probe: coverage run from the
    // project root records `src/calculator.py`, which resolves under the
    // parent of `source_root`, not `source_root` itself.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let src = proj.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("calculator.py"), "x = 1\n").unwrap();

    let cwd = detect_coverage_cwd(&src, proj, &["src/calculator.py"]);
    assert_eq!(cwd, proj.to_path_buf());
}

#[test]
fn parses_contexts_strips_phase_suffix_and_empties() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\n").unwrap();

    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": ["tests/test_a.py::test_x|run", "", "tests/test_a.py::test_x|teardown"],
                        "2": [""]
                    }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();

    let tests = ctx.tests_for(&py, 1).unwrap();
    assert_eq!(tests, &["tests/test_a.py::test_x".to_string()]);
    // Line 2 only had empty contexts → dropped entirely.
    assert!(ctx.tests_for(&py, 2).is_none());
}

#[test]
fn missing_coverage_file_gives_actionable_error() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("coverage.json");
    let err = CoverageContexts::from_path(&missing, tmp.path(), tmp.path()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("not found"), "got: {msg}");
    // Names the two generation commands and the opt-out.
    assert!(msg.contains("--cov-context=test"), "got: {msg}");
    assert!(msg.contains("coverage json"), "got: {msg}");
    assert!(msg.contains("--no-coverage"), "got: {msg}");
    // Must NOT leak the bare OS error.
    assert!(!msg.contains("os error"), "leaked raw OS error: {msg}");
}

#[test]
fn rejects_doc_with_no_contexts() {
    let tmp = tempfile::tempdir().unwrap();
    let doc = r#"{"files": { "foo.py": { "contexts": {} } }}"#;
    let path = write_doc(tmp.path(), doc);
    let err = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap_err();
    assert!(format!("{err:#}").contains("no per-test contexts"));
}

#[test]
fn rejects_when_all_contexts_outside_project_root() {
    // Sibling-package layout: project_root is `proj_a/`, but every test
    // node id points at `proj_b/tests/...`. Without the dedicated branch,
    // users get the misleading "regenerate with --show-contexts" message
    // even though the coverage file is well-formed.
    let tmp = tempfile::tempdir().unwrap();
    let proj_a = tmp.path().join("proj_a");
    let proj_b = tmp.path().join("proj_b");
    std::fs::create_dir_all(proj_a.join("src")).unwrap();
    std::fs::create_dir_all(proj_b.join("tests")).unwrap();
    std::fs::write(proj_a.join("src/foo.py"), "x = 1\n").unwrap();
    std::fs::write(proj_b.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();

    let doc = r#"{
            "files": {
                "src/foo.py": {
                    "contexts": {
                        "1": ["../proj_b/tests/test_a.py::test_x|run"]
                    }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let err = CoverageContexts::from_json(&path, &proj_a, &proj_a).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("fall outside project_root"),
        "unexpected error: {msg}"
    );
    assert!(!msg.contains("Regenerate with"), "wrong branch: {msg}");
}

#[test]
fn rebases_node_ids_when_coverage_ran_from_monorepo_root() {
    // Layout: monorepo/proj_a/{foo.py, tests/test_a.py}, coverage run
    // from monorepo/ so keys are `proj_a/foo.py` and node ids are
    // `proj_a/tests/test_a.py::test_x`. project_root = proj_a.
    let tmp = tempfile::tempdir().unwrap();
    let monorepo = tmp.path();
    let proj_a = monorepo.join("proj_a");
    let tests_dir = proj_a.join("tests");
    std::fs::create_dir_all(&tests_dir).unwrap();
    std::fs::write(proj_a.join("foo.py"), "x = 1\n").unwrap();
    std::fs::write(tests_dir.join("test_a.py"), "def test_x(): pass\n").unwrap();
    // pyproject.toml is what find_project_root keys on, but from_json
    // takes project_root directly — drop it so the test is hermetic.

    let doc = r#"{
            "files": {
                "proj_a/foo.py": {
                    "contexts": { "1": ["proj_a/tests/test_a.py::test_x|run"] }
                }
            }
        }"#;
    let path = write_doc(monorepo, doc);
    let ctx = CoverageContexts::from_json(&path, &proj_a, &proj_a).unwrap();

    let tests = ctx.tests_for(&proj_a.join("foo.py"), 1).unwrap();
    assert_eq!(tests, &["tests/test_a.py::test_x".to_string()]);
}

#[test]
fn drops_node_ids_outside_project_root() {
    // Tests that live outside the project (sibling package in a monorepo)
    // can't be invoked from inside the mirror — drop them.
    let tmp = tempfile::tempdir().unwrap();
    let monorepo = tmp.path();
    let proj_a = monorepo.join("proj_a");
    let proj_b_tests = monorepo.join("proj_b/tests");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::fs::create_dir_all(&proj_b_tests).unwrap();
    std::fs::write(proj_a.join("foo.py"), "x = 1\n").unwrap();
    std::fs::write(proj_b_tests.join("test_b.py"), "def test_y(): pass\n").unwrap();

    let doc = r#"{
            "files": {
                "proj_a/foo.py": {
                    "contexts": {
                        "1": [
                            "proj_a/tests/test_a.py::test_x|run",
                            "proj_b/tests/test_b.py::test_y|run"
                        ]
                    }
                }
            }
        }"#;
    // Only the proj_a test should survive; proj_b test lives outside
    // project_root and pytest in the mirror can't reach it.
    std::fs::create_dir_all(proj_a.join("tests")).unwrap();
    std::fs::write(proj_a.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();

    let path = write_doc(monorepo, doc);
    let ctx = CoverageContexts::from_json(&path, &proj_a, &proj_a).unwrap();
    let tests = ctx.tests_for(&proj_a.join("foo.py"), 1).unwrap();
    assert_eq!(tests, &["tests/test_a.py::test_x".to_string()]);
}

#[test]
fn handles_source_root_below_project_root() {
    // source_root is `proj/src/pkg` but project_root is `proj/`, and
    // coverage was run from `proj/`. Detection walks up from source_root
    // until file keys resolve, finding `proj/`.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let pkg = proj.join("src/pkg");
    let tests = proj.join("tests");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(pkg.join("foo.py"), "x = 1\n").unwrap();
    std::fs::write(tests.join("test_a.py"), "def test_x(): pass\n").unwrap();

    let doc = r#"{
            "files": {
                "src/pkg/foo.py": {
                    "contexts": { "1": ["tests/test_a.py::test_x|run"] }
                }
            }
        }"#;
    let path = write_doc(proj, doc);
    let ctx = CoverageContexts::from_json(&path, &pkg, proj).unwrap();

    let tests_for = ctx.tests_for(&pkg.join("foo.py"), 1).unwrap();
    assert_eq!(tests_for, &["tests/test_a.py::test_x".to_string()]);
}

/// Encode line numbers into a coverage.py numbits blob (inverse of
/// `numbits_to_lines`), for building test fixtures.
fn lines_to_numbits(lines: &[u32]) -> Vec<u8> {
    let max = lines.iter().copied().max().unwrap_or(0);
    let mut blob = vec![0u8; (max as usize / 8) + 1];
    for &n in lines {
        blob[n as usize / 8] |= 1 << (n % 8);
    }
    blob
}

/// Write a minimal coverage.py v7 SQLite db with the given
/// (file_path, context, lines) rows.
fn write_cov_db(path: &Path, rows: &[(&str, &str, &[u32])]) {
    use rusqlite::Connection;
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob,
                 unique(file_id, context_id));",
    )
    .unwrap();
    let mut next_file = 1i64;
    let mut next_ctx = 1i64;
    let mut files: HashMap<&str, i64> = HashMap::new();
    let mut ctxs: HashMap<&str, i64> = HashMap::new();
    for (file, ctx, lines) in rows {
        let fid = *files.entry(file).or_insert_with(|| {
            let id = next_file;
            next_file += 1;
            conn.execute("INSERT INTO file (id, path) VALUES (?1, ?2)", (id, file))
                .unwrap();
            id
        });
        let cid = *ctxs.entry(ctx).or_insert_with(|| {
            let id = next_ctx;
            next_ctx += 1;
            conn.execute(
                "INSERT INTO context (id, context) VALUES (?1, ?2)",
                (id, ctx),
            )
            .unwrap();
            id
        });
        conn.execute(
            "INSERT INTO line_bits (file_id, context_id, numbits) VALUES (?1, ?2, ?3)",
            (fid, cid, lines_to_numbits(lines)),
        )
        .unwrap();
    }
}

#[test]
fn numbits_roundtrips() {
    for lines in [vec![0u32], vec![1, 7, 8, 9, 22, 23, 31], vec![100, 255]] {
        assert_eq!(numbits_to_lines(&lines_to_numbits(&lines)), lines);
    }
}

#[test]
fn sqlite_sniffer_distinguishes_db_from_json() {
    let tmp = tempfile::tempdir().unwrap();
    let json = tmp.path().join("coverage.json");
    std::fs::write(&json, r#"{"files": {}}"#).unwrap();
    assert!(!is_sqlite(&json).unwrap());

    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\n").unwrap();
    let db = tmp.path().join(".coverage");
    write_cov_db(&db, &[("foo.py", "t.py::test_x|run", &[1])]);
    assert!(is_sqlite(&db).unwrap());
}

#[test]
fn reads_coverage_sqlite_db() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\ny = 2\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
    std::fs::write(tmp.path().join("tests/test_a.py"), "def test_x(): pass\n").unwrap();

    let db = tmp.path().join(".coverage");
    write_cov_db(
        &db,
        &[
            ("foo.py", "tests/test_a.py::test_x|run", &[1]),
            ("foo.py", "tests/test_a.py::test_x|setup", &[1]),
            ("foo.py", "", &[2]), // import-time context, dropped
        ],
    );

    // from_path sniffs SQLite and routes to from_coverage_db.
    let ctx = CoverageContexts::from_path(&db, tmp.path(), tmp.path()).unwrap();
    assert_eq!(
        ctx.tests_for(&py, 1).unwrap(),
        &["tests/test_a.py::test_x".to_string()]
    );
    // Line 2 only had the empty import-time context -> no selectable test.
    assert!(ctx.tests_for(&py, 2).is_none());
}

#[test]
fn collect_context_selects_the_importing_test_module() {
    // `fermut coverage` records import-time lines under `<module>|collect`.
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "X = 1\ndef f():\n    return X\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
    std::fs::write(tmp.path().join("tests/test_a.py"), "def test_x(): pass\n").unwrap();

    let db = tmp.path().join(".coverage");
    write_cov_db(
        &db,
        &[
            ("foo.py", "tests/test_a.py|collect", &[1, 2]),
            ("foo.py", "tests/test_a.py::test_x|run", &[3]),
            // Imported foo first, so it alone got the collect context.
            ("foo.py", "tests/test_z.py|collect", &[1]),
            // Runs foo at runtime but never collected its import.
            ("foo.py", "tests/test_b.py::test_y|run", &[3]),
        ],
    );
    let ctx = CoverageContexts::from_path(&db, tmp.path(), tmp.path()).unwrap();
    // Import-time lines also select every module exercising foo at runtime.
    assert_eq!(
        ctx.tests_for(&py, 1).unwrap(),
        &["tests/test_a.py", "tests/test_b.py", "tests/test_z.py"]
    );
    assert_eq!(
        ctx.tests_for(&py, 2).unwrap(),
        &["tests/test_a.py", "tests/test_b.py"]
    );
    // Runtime lines keep their own tests only.
    assert_eq!(
        ctx.tests_for(&py, 3).unwrap(),
        &["tests/test_a.py::test_x", "tests/test_b.py::test_y"]
    );
}

#[test]
fn reads_branch_coverage_arcs() {
    // `branch = true`: coverage.py leaves `line_bits` empty and records
    // `arc(fromno, tono)` instead. Executed lines are the positive arc
    // endpoints; negatives mark code-object entry/exit.
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(
        &py,
        "def f(x):\n    if x:\n        return 1\n    return 2\n",
    )
    .unwrap();
    let db = tmp.path().join(".coverage");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob,
                 unique(file_id, context_id));
             CREATE TABLE arc (file_id integer, context_id integer, fromno integer,
                 tono integer, unique(file_id, context_id, fromno, tono));
             INSERT INTO file VALUES (1, 'foo.py');
             INSERT INTO context VALUES (1, 'tests/test_a.py::test_t|run'),
                                        (2, 'tests/test_a.py::test_f|run'),
                                        (3, '');
             -- test_t: 2 -> 3 -> exit; test_f: 2 -> 4 -> exit.
             INSERT INTO arc VALUES (1,1,-1,2),(1,1,2,3),(1,1,3,-1),
                                    (1,2,-1,2),(1,2,2,4),(1,2,4,-1),
                                    (1,3,-1,1),(1,3,1,-1);",
    )
    .unwrap();
    drop(conn);

    let ctx = CoverageContexts::from_path(&db, tmp.path(), tmp.path()).unwrap();
    assert_eq!(
        ctx.tests_for(&py, 2).unwrap(),
        &[
            "tests/test_a.py::test_f".to_string(),
            "tests/test_a.py::test_t".to_string()
        ]
    );
    assert_eq!(
        ctx.tests_for(&py, 3).unwrap(),
        &["tests/test_a.py::test_t".to_string()]
    );
    assert_eq!(
        ctx.tests_for(&py, 4).unwrap(),
        &["tests/test_a.py::test_f".to_string()]
    );
    // Line 1 only ran at import time (`""` context) -> no selectable test.
    assert!(ctx.tests_for(&py, 1).is_none());
}

#[test]
fn dedupes_repeated_test_ids_across_phases() {
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("foo.py");
    std::fs::write(&py, "x = 1\n").unwrap();

    let doc = r#"{
            "files": {
                "foo.py": {
                    "contexts": {
                        "1": [
                            "tests/test_a.py::test_x|run",
                            "tests/test_a.py::test_x|setup",
                            "tests/test_a.py::test_x|teardown"
                        ]
                    }
                }
            }
        }"#;
    let path = write_doc(tmp.path(), doc);
    let ctx = CoverageContexts::from_json(&path, tmp.path(), tmp.path()).unwrap();
    assert_eq!(ctx.tests_for(&py, 1).unwrap().len(), 1);
}

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

#[test]
fn clean_test_ids_strips_only_the_last_phase_suffix() {
    let raw = strings(&[
        "  t.py::test_a|run ",
        "t.py::test_p[a|b]|setup",
        "t.py::test_a|teardown",
        "t.py",
        "|run",
        "   ",
    ]);
    assert_eq!(
        clean_test_ids(&raw),
        ["t.py", "t.py::test_a", "t.py::test_p[a|b]"]
    );
}

#[test]
fn widen_import_time_adds_runtime_modules_to_import_only_lines() {
    let mut per_line: HashMap<u32, Vec<String>> = HashMap::from([
        (1, strings(&["tests/test_z.py"])),
        // Mixed line: a runtime test already selects it, left alone.
        (2, strings(&["tests/test_z.py", "tests/test_a.py::test_x"])),
        (3, strings(&["tests/test_b.py::test_y"])),
    ]);
    widen_import_time(&mut per_line);
    assert_eq!(
        per_line[&1],
        ["tests/test_a.py", "tests/test_b.py", "tests/test_z.py"]
    );
    assert_eq!(per_line[&2], ["tests/test_z.py", "tests/test_a.py::test_x"]);
    assert_eq!(per_line[&3], ["tests/test_b.py::test_y"]);

    // No runtime test at all: nothing to widen with, order kept.
    let mut import_only = HashMap::from([(1, strings(&["b.py", "a.py"]))]);
    widen_import_time(&mut import_only);
    assert_eq!(import_only[&1], ["b.py", "a.py"]);
}

#[test]
fn rebase_node_id_handles_absolute_module_and_outside_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let proj = root.join("proj");
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    // Real files, so canonicalize resolves them (and `/` on Windows).
    std::fs::write(proj.join("tests/t.py"), "").unwrap();
    std::fs::write(root.join("other/t.py"), "").unwrap();
    let mut cache = HashMap::new();

    // Relative to the coverage cwd, with and without `::`.
    assert_eq!(
        rebase_node_id("proj/tests/t.py::test_x", &root, &proj, &mut cache).as_deref(),
        Some("tests/t.py::test_x")
    );
    assert_eq!(
        rebase_node_id("proj/tests/t.py", &root, &proj, &mut cache).as_deref(),
        Some("tests/t.py")
    );
    // Absolute path ignores the coverage cwd.
    let abs = format!("{}::test_y", proj.join("tests/t.py").display());
    assert_eq!(
        rebase_node_id(&abs, Path::new("/nowhere"), &proj, &mut cache).as_deref(),
        Some("tests/t.py::test_y")
    );
    // Outside the project: dropped, and the miss is cached.
    assert_eq!(
        rebase_node_id("other/t.py::test_z", &root, &proj, &mut cache),
        None
    );
    assert_eq!(cache.get("other/t.py"), Some(&None));
    assert_eq!(
        rebase_node_id("other/t.py::test_w", &root, &proj, &mut cache),
        None
    );
}
