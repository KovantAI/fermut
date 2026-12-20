use super::*;

#[test]
fn coverage_runner_setting_overrides_detection() {
    use crate::config::CoverageRunner::*;
    assert_eq!(coverage_exe(Some(Pytest), true), "pytest");
    assert_eq!(coverage_exe(Some(Rstest), false), "rstest");
    assert_eq!(coverage_exe(Some(Auto), true), "rstest");
    assert_eq!(coverage_exe(None, false), "pytest");
    let file: crate::config::file::FileConfig =
        toml::from_str("coverage_runner = \"pytest\"").unwrap();
    assert_eq!(file.coverage_runner, Some(Pytest));
}

#[test]
fn pre9_pytest_detects_major_below_9() {
    assert!(major_below_9("8.4.2\n"));
    assert!(!major_below_9("9.1.1"));
    assert!(!major_below_9("10.0"));
    assert!(!major_below_9(""));
}

#[test]
fn rstest_beside_finds_only_the_venv_binary() {
    let venv = tempfile::tempdir().unwrap();
    let py = venv.path().join("python");
    assert!(!rstest_beside(Some(&py)));
    assert!(!rstest_beside(None));
    let rs = venv
        .path()
        .join("rstest")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::write(&rs, "").unwrap();
    assert!(rstest_beside(Some(&py)));
}

#[test]
fn rstest_coverage_launches_rstest_and_serial_pins_one_worker() {
    let mut cmd = pytest_command(Path::new("."), Path::new(".coverage"), None, "rstest");
    serial(&mut cmd, None, "rstest");
    assert!(cmd.get_program().to_string_lossy().ends_with("rstest"));
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["-n", "0"]);
}
use rusqlite::Connection;

fn make_db(dir: &Path) -> PathBuf {
    let db = dir.join(".coverage");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO context (id, context) VALUES
                (1, 'tests/test_a.py::test_x|run'),
                (2, 'tests/test_a.py::test_y|run'),
                (3, 'tests/test_b.py::test_z|run'),
                (4, 'tests/test_a.py|collect'),
                (5, 'tests/test_a.pyx|collect')",
        (),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO line_bits (file_id, context_id, numbits) VALUES \
             (1,1,x'02'),(1,2,x'04'),(1,3,x'08'),(1,4,x'01'),(1,5,x'01')",
        (),
    )
    .unwrap();
    db
}

#[test]
fn dead_ids_name_their_existing_test_files() {
    // test_a.py's `test_y` is no longer collected (a data-driven id moved);
    // test_b.py was deleted, which the fingerprint diff already handles.
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tests.join("test_a.py"), "").unwrap();
    let db = make_db(tmp.path());
    let live = ["tests/test_a.py::test_x".to_owned()].into();
    let (files, example) = files_with_dead_ids(&db, &live, tmp.path(), &tests).unwrap();
    assert_eq!(files, ["tests/test_a.py"]);
    assert_eq!(example.as_deref(), Some("tests/test_a.py::test_y"));

    let live = ["tests/test_a.py::test_x", "tests/test_a.py::test_y"]
        .map(str::to_owned)
        .into();
    let (files, example) = files_with_dead_ids(&db, &live, tmp.path(), &tests).unwrap();
    assert!(files.is_empty() && example.is_none());
}

#[test]
fn dead_id_with_a_pipe_in_its_param_is_matched_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tests.join("test_a.py"), "").unwrap();
    let db = tmp.path().join(".coverage");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE context (id integer primary key, context text);
             INSERT INTO context (context) VALUES ('tests/test_a.py::t[a|b]|run');",
    )
    .unwrap();
    let live = ["tests/test_a.py::t[a|b]".to_owned()].into();
    let (files, _) = files_with_dead_ids(&db, &live, tmp.path(), &tests).unwrap();
    assert!(files.is_empty(), "{files:?}");
}

#[test]
fn dead_id_file_reruns_with_unchanged_fingerprints() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    std::fs::create_dir_all(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();
    let db = make_db(base);
    let same = current_fingerprints(&base.join("tests"), &base.join("src"), base);
    let plan = plan_incremental(
        &same,
        &same,
        &db,
        base,
        &base.join("tests"),
        &["tests/test_a.py".to_owned()],
    )
    .unwrap()
    .expect("a dead id is a change");
    assert_eq!(plan.rerun, [base.join("tests/test_a.py")]);
    assert_eq!(plan.purge, ["tests/test_a.py"]);
}

#[test]
fn purge_removes_only_matching_file_contexts() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db(tmp.path());

    let removed = purge_contexts(&db, &["tests/test_a.py".to_string()]).unwrap();
    assert_eq!(removed, 3); // test_x, test_y and the module's collect context

    let conn = Connection::open(&db).unwrap();
    let remaining: Vec<String> = conn
        .prepare("SELECT context FROM context ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    assert_eq!(
        remaining,
        vec!["tests/test_b.py::test_z|run", "tests/test_a.pyx|collect"]
    );

    // line_bits for purged contexts gone; the others' bits remain.
    let bits: i64 = conn
        .query_row("SELECT count(*) FROM line_bits", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bits, 2);
}

#[test]
fn purge_is_noop_for_unknown_file() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db(tmp.path());
    let removed = purge_contexts(&db, &["tests/nope.py".to_string()]).unwrap();
    assert_eq!(removed, 0);
}

#[test]
fn fingerprint_tree_tracks_content_not_mtime() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let tests = base.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();

    let a = fingerprint_tree(&tests, base);
    assert!(a.contains_key("tests/test_a.py"));

    // Rewrite identical bytes, newer mtime → hash must not move (the CI case
    // where checkout rewrites every mtime).
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();
    assert_eq!(
        a,
        fingerprint_tree(&tests, base),
        "content-stable across mtime"
    );

    // Real content change moves it.
    std::fs::write(tests.join("test_a.py"), "def test_a(): assert True\n").unwrap();
    let c = fingerprint_tree(&tests, base);
    assert_ne!(a["tests/test_a.py"], c["tests/test_a.py"]);
}

#[test]
fn fingerprint_tree_prunes_gitignored_and_pycache() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let src = base.join("src");
    std::fs::create_dir_all(src.join("__pycache__")).unwrap();
    std::fs::create_dir_all(src.join("vendored")).unwrap();
    std::fs::write(src.join("foo.py"), "x = 1\n").unwrap();
    // gitignored subtree (stands in for `.venv`/site-packages).
    std::fs::write(src.join(".gitignore"), "vendored/\n").unwrap();
    std::fs::write(src.join("vendored").join("huge.py"), "y = 2\n").unwrap();
    // stray bytecode + a .py under __pycache__ — never part of the run.
    std::fs::write(src.join("__pycache__").join("foo.cpython.py"), "z = 3\n").unwrap();

    let fp = fingerprint_tree(&src, base);
    assert_eq!(
        fp.keys().cloned().collect::<Vec<_>>(),
        vec!["src/foo.py".to_string()],
        "only the tracked source file, not gitignored/__pycache__ trees"
    );
}

#[test]
fn source_fingerprint_excludes_tests_living_under_source() {
    // source_root ".", tests nested under it — a test file must count once,
    // as a test, not also as a "changed source".
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let src = base.join("src");
    let tests = src.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(src.join("foo.py"), "x = 1\n").unwrap();
    std::fs::write(tests.join("test_x.py"), "def test_x(): pass\n").unwrap();

    let fp = current_fingerprints(&tests, &src, base);
    assert!(fp.tests.contains_key("src/tests/test_x.py"));
    assert!(fp.sources.contains_key("src/foo.py"));
    assert!(
        !fp.sources.contains_key("src/tests/test_x.py"),
        "a test under the source tree must not double-count as source"
    );
}

#[test]
fn changed_keys_detects_new_and_modified() {
    let prior = BTreeMap::from([
        ("a.py".to_string(), "h1".to_string()),
        ("b.py".to_string(), "h2".to_string()),
    ]);
    let current = BTreeMap::from([
        ("a.py".to_string(), "h1".to_string()),  // unchanged
        ("b.py".to_string(), "h2b".to_string()), // modified
        ("c.py".to_string(), "h3".to_string()),  // new
    ]);
    let mut changed = changed_keys(&current, &prior);
    changed.sort();
    assert_eq!(changed, vec!["b.py".to_string(), "c.py".to_string()]);
}

#[test]
fn load_rejects_sidecar_with_mismatched_version() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join(".coverage");
    // A sidecar from a future schema version must be discarded (→ full
    // rebuild), not deserialized into today's semantics.
    std::fs::write(
        fingerprints_path(&db),
        format!(
            r#"{{"v":{},"tests":{{}},"sources":{{}}}}"#,
            CURRENT_FP_V + 1
        ),
    )
    .unwrap();
    assert!(load_fingerprints(&db).is_none());

    // The current version loads fine.
    std::fs::write(
        fingerprints_path(&db),
        format!(r#"{{"v":{CURRENT_FP_V},"tests":{{}},"sources":{{}}}}"#),
    )
    .unwrap();
    assert!(load_fingerprints(&db).is_some());
}

fn core_env(current: Option<&str>) -> Option<String> {
    let mut cmd = Command::new("pytest");
    set_coverage_core(&mut cmd, current.map(std::ffi::OsStr::new));
    cmd.get_envs()
        .find(|(k, _)| *k == "COVERAGE_CORE")
        .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
}

#[test]
fn coverage_core_defaults_to_ctrace() {
    // sysmon (coverage.py's default on Python 3.14) drops per-test contexts.
    assert_eq!(core_env(None).as_deref(), Some("ctrace"));
}

#[test]
fn coverage_core_respects_an_explicit_choice() {
    // Not overridden: the child inherits the caller's value unchanged.
    for core in ["sysmon", "pytrace", "ctrace"] {
        assert_eq!(core_env(Some(core)), None, "{core}");
    }
}

#[test]
fn sidecar_from_another_version_is_stale() {
    // A v2 sidecar may describe a DB that lost per-test contexts on Python
    // 3.14: stale (auto mode rebuilds it), not "no sidecar" (mtime check).
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (src, tests) = (base.join("src"), base.join("tests"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();
    let db = base.join(".coverage");
    std::fs::write(&db, "").unwrap();
    assert_eq!(
        content_staleness(&db, &src, &tests, base),
        None,
        "no sidecar"
    );

    seed_fingerprints(&db, &tests, &src, base);
    assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

    let sidecar = fingerprints_path(&db);
    let raw = std::fs::read_to_string(&sidecar).unwrap();
    let old = raw.replace(&format!("\"v\": {CURRENT_FP_V}"), "\"v\": 2");
    assert_ne!(raw, old, "sidecar layout changed: {raw}");
    std::fs::write(&sidecar, old).unwrap();
    assert_eq!(
        content_staleness(&db, &src, &tests, base),
        Some(Some(sidecar))
    );
}

#[test]
fn fingerprints_roundtrip_through_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join(".coverage");
    assert!(load_fingerprints(&db).is_none());
    let fp = Fingerprints {
        v: CURRENT_FP_V,
        tests: BTreeMap::from([("tests/t.py".to_string(), "h".to_string())]),
        sources: BTreeMap::from([("src/s.py".to_string(), "h2".to_string())]),
        source: Some("src".to_string()),
        subprocess: true,
    };
    save_fingerprints(&db, &fp).unwrap();
    assert!(fingerprints_path(&db).exists());
    let loaded = load_fingerprints(&db).unwrap();
    assert_eq!(loaded.tests, fp.tests);
    assert_eq!(loaded.sources, fp.sources);
    assert!(loaded.subprocess);
}

#[test]
fn content_staleness_ignores_mtime_and_names_changed_file() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (src, tests) = (base.join("src"), base.join("tests"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
    std::fs::write(tests.join("test_m.py"), "def test(): pass\n").unwrap();
    let db = base.join(".coverage");
    assert_eq!(
        content_staleness(&db, &src, &tests, base),
        None,
        "no sidecar"
    );

    save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
    assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

    // A checkout restoring identical bytes (newer mtime) is not a change.
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
    assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

    std::fs::write(src.join("m.py"), "x = 2\n").unwrap();
    assert_eq!(
        content_staleness(&db, &src, &tests, base),
        Some(Some(src.join("m.py")))
    );

    // A sidecar tracking no tests can't vouch for them: defer to mtime.
    save_fingerprints(&db, &current_fingerprints(&base.join("nope"), &src, base)).unwrap();
    assert_eq!(content_staleness(&db, &src, &tests, base), None);

    // Nor can one keyed against another base dir (every key would look
    // deleted, and a refresh would purge the whole DB).
    save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
    assert_eq!(content_staleness(&db, &src, &tests, &src), None);
}

/// A coverage DB where `src/foo.py` is covered by test_foo + test_both, and
/// `src/bar.py` by test_bar. Used to prove source-aware invalidation picks
/// exactly the tests that cover a changed source file.
fn make_db_with_files(dir: &Path) -> PathBuf {
    make_db_with_files_opts(dir, false)
}

/// [`make_db_with_files`], optionally with the branch-coverage `arc` table
/// and the `tracer` table populated for both files.
fn make_db_with_files_opts(dir: &Path, arcs_and_tracer: bool) -> PathBuf {
    let db = dir.join(".coverage");
    let conn = Connection::open(&db).unwrap();
    if arcs_and_tracer {
        conn.execute_batch(
            "CREATE TABLE arc (file_id integer, context_id integer, fromno integer, tono integer);
                 CREATE TABLE tracer (file_id integer primary key, tracer text);
                 INSERT INTO arc VALUES (10,1,1,2),(10,3,1,2),(11,2,1,2);
                 INSERT INTO tracer VALUES (10,''),(11,'');",
        )
        .unwrap();
    }
    conn.execute_batch(
        "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO context (id, context) VALUES
                (1, 'tests/test_foo.py::t|run'),
                (2, 'tests/test_bar.py::t|run'),
                (3, 'tests/test_both.py::t|run')",
        (),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO file (id, path) VALUES (10, 'src/foo.py'), (11, 'src/bar.py')",
        (),
    )
    .unwrap();
    // foo covered by test_foo(1) + test_both(3); bar covered by test_bar(2).
    conn.execute(
        "INSERT INTO line_bits (file_id, context_id, numbits) VALUES
                (10,1,x'02'),(10,3,x'02'),(11,2,x'02')",
        (),
    )
    .unwrap();
    db
}

#[test]
fn tests_covering_sources_selects_only_covering_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with_files(tmp.path());

    let mut got: Vec<String> = tests_covering_sources(&db, &["src/foo.py".to_string()])
        .unwrap()
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    got.sort();
    // foo's coverers, not test_bar.
    assert_eq!(
        got,
        vec![
            "tests/test_foo.py".to_string(),
            "tests/test_both.py".to_string()
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
    );

    // A source nothing covers → no tests.
    let none = tests_covering_sources(&db, &["src/unknown.py".to_string()]).unwrap();
    assert!(none.is_empty());
}

#[test]
fn tests_covering_sources_treats_underscore_literally() {
    // `_` is a LIKE wildcard; a source `my_module.py` must not match a
    // sibling `myXmodule.py` and drag in its unrelated test.
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join(".coverage");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO context (id, context) VALUES
                (1, 'tests/test_mine.py::t|run'),
                (2, 'tests/test_other.py::t|run')",
        (),
    )
    .unwrap();
    // Two absolute source paths differing only at the `_` position.
    conn.execute(
        "INSERT INTO file (id, path) VALUES
                (10, '/abs/proj/src/my_module.py'),
                (11, '/abs/proj/src/myXmodule.py')",
        (),
    )
    .unwrap();
    conn.execute("INSERT INTO line_bits VALUES (10,1,x'02'),(11,2,x'02')", ())
        .unwrap();

    let got = tests_covering_sources(&db, &["src/my_module.py".to_string()]).unwrap();
    assert_eq!(
        got,
        vec![PathBuf::from("tests/test_mine.py")],
        "underscore must match literally, not myXmodule.py's test"
    );
}

#[test]
fn tests_covering_sources_matches_absolute_stored_paths() {
    // coverage.py stores absolute source paths when relative_files is off;
    // the suffix match must still find them.
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join(".coverage");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO context (id, context) VALUES (1, 'tests/test_x.py::t|run')",
        (),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO file (id, path) VALUES (10, '/home/runner/work/proj/src/foo.py')",
        (),
    )
    .unwrap();
    conn.execute("INSERT INTO line_bits VALUES (10,1,x'02')", ())
        .unwrap();

    let got = tests_covering_sources(&db, &["src/foo.py".to_string()]).unwrap();
    assert_eq!(got, vec![PathBuf::from("tests/test_x.py")]);
}

#[test]
fn tests_covering_sources_reads_branch_arcs() {
    // `branch = true` DBs keep coverage in `arc`, leaving `line_bits`
    // empty; the coverers must still be found.
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with_files_opts(tmp.path(), true);
    let conn = Connection::open(&db).unwrap();
    conn.execute("DELETE FROM line_bits", ()).unwrap();
    drop(conn);

    let got = tests_covering_sources(&db, &["src/foo.py".to_string()]).unwrap();
    assert_eq!(
        got,
        vec![
            PathBuf::from("tests/test_both.py"),
            PathBuf::from("tests/test_foo.py")
        ]
    );
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Lay out `src/foo.py` (and `src/bar.py` unless `bar_deleted`) on disk to
/// match [`make_db_with_files`].
fn write_sources(base: &Path, bar_deleted: bool) {
    std::fs::create_dir_all(base.join("src")).unwrap();
    std::fs::write(base.join("src/foo.py"), "x = 1\n").unwrap();
    if !bar_deleted {
        std::fs::write(base.join("src/bar.py"), "y = 1\n").unwrap();
    }
}

/// Add `n` more live, covered files so a single deletion stays under the
/// prune safety valve's majority threshold.
fn add_live_files(db: &Path, base: &Path, n: i64) {
    let conn = Connection::open(db).unwrap();
    for i in 0..n {
        let rel = format!("src/live{i}.py");
        std::fs::write(base.join(&rel), "z = 1\n").unwrap();
        conn.execute(
            "INSERT INTO file (id, path) VALUES (?1, ?2)",
            (100 + i, &rel),
        )
        .unwrap();
        conn.execute("INSERT INTO line_bits VALUES (?1, 1, x'02')", [100 + i])
            .unwrap();
    }
}

#[test]
fn prune_removes_orphan_file_and_children() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files_opts(base, true);
    write_sources(base, true); // src/bar.py deleted
    add_live_files(&db, base, 1);

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(got, Prune::Pruned(vec!["src/bar.py".to_string()]));

    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 11"), 0);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM line_bits WHERE file_id = 11"),
        0
    );
    assert_eq!(
        count(&conn, "SELECT count(*) FROM arc WHERE file_id = 11"),
        0
    );
    assert_eq!(
        count(&conn, "SELECT count(*) FROM tracer WHERE file_id = 11"),
        0
    );
    // Live foo.py untouched.
    assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 10"), 1);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM line_bits WHERE file_id = 10"),
        2
    );
    assert_eq!(
        count(&conn, "SELECT count(*) FROM arc WHERE file_id = 10"),
        2
    );
    assert_eq!(
        count(&conn, "SELECT count(*) FROM tracer WHERE file_id = 10"),
        1
    );
    // test_bar's context only had bar.py data → dropped; the others stay.
    assert_eq!(count(&conn, "SELECT count(*) FROM context WHERE id = 2"), 0);
    assert_eq!(count(&conn, "SELECT count(*) FROM context"), 2);
}

#[test]
fn prune_tolerates_line_only_db() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base); // no arc / tracer tables
    write_sources(base, true);
    add_live_files(&db, base, 1);

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(got, Prune::Pruned(vec!["src/bar.py".to_string()]));
    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM file"), 2);
}

#[test]
fn prune_is_noop_when_nothing_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    write_sources(base, false);

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(got, Prune::Pruned(Vec::new()));
    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM file"), 2);
    assert_eq!(count(&conn, "SELECT count(*) FROM context"), 3);
}

#[test]
fn prune_keeps_paths_outside_source_root() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    write_sources(base, false);
    // Missing, but outside the measured `src/` tree (and a `..` escape).
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO file (id, path) VALUES (20, 'other/gone.py'), (21, '../gone.py')",
        (),
    )
    .unwrap();

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(got, Prune::Pruned(Vec::new()));
    assert_eq!(count(&conn, "SELECT count(*) FROM file"), 4);
}

#[test]
fn prune_skips_when_all_paths_missing() {
    // Simulates a CI cache restored onto a different checkout: every
    // recorded path under the root is "missing". Must not wipe the DB.
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files_opts(base, true);
    std::fs::create_dir_all(base.join("src")).unwrap(); // no files on disk

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(
        got,
        Prune::Skipped {
            missing: 2,
            total: 2
        }
    );
    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM file"), 2);
    assert_eq!(count(&conn, "SELECT count(*) FROM line_bits"), 3);
    assert_eq!(count(&conn, "SELECT count(*) FROM context"), 3);
}

#[test]
fn prune_skips_when_majority_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    std::fs::create_dir_all(base.join("src")).unwrap();
    add_live_files(&db, base, 1); // 1 live of 3 → 2/3 missing

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(
        got,
        Prune::Skipped {
            missing: 2,
            total: 3
        }
    );
}

#[test]
fn prune_resolves_absolute_stored_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    write_sources(base, false);
    add_live_files(&db, base, 2);
    // coverage.py records realpath'd absolute keys (`/private/var/...` on
    // macOS), so store the canonical form of a missing file under base.
    let canon_base = base.canonicalize().unwrap();
    let gone = canon_base.join("src/gone.py");
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO file (id, path) VALUES (30, ?1), (31, '/home/runner/work/proj/src/foo.py')",
        [gone.to_str().unwrap()],
    )
    .unwrap();

    let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
    assert_eq!(got, Prune::Pruned(vec!["src/gone.py".to_string()]));
    // The foreign-root path is kept: it can't be placed under our root.
    assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 31"), 1);
    assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 30"), 0);
}

#[test]
fn sidecar_records_the_measured_source_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (src, tests) = (base.join("src/pkg"), base.join("tests"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
    let db = base.join(".coverage");
    assert_eq!(recorded_source(&db, base), None, "no sidecar");
    save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
    assert_eq!(recorded_source(&db, base), Some(base.join("src/pkg")));
    // The project root itself is recorded as `.`.
    save_fingerprints(&db, &current_fingerprints(&tests, base, base)).unwrap();
    assert_eq!(recorded_source(&db, base), Some(base.to_path_buf()));
}

fn fp(tests: &[&str], sources: &[&str]) -> Fingerprints {
    let m = |ks: &[&str]| {
        ks.iter()
            .map(|k| (k.to_string(), "h".to_string()))
            .collect::<BTreeMap<_, _>>()
    };
    Fingerprints {
        v: CURRENT_FP_V,
        tests: m(tests),
        sources: m(sources),
        source: None,
        subprocess: false,
    }
}

#[test]
fn unchanged_tree_is_up_to_date() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with_files(tmp.path());
    let same = fp(&["tests/test_foo.py"], &["src/foo.py"]);
    assert!(plan_incremental(
        &same,
        &same,
        &db,
        tmp.path(),
        &tmp.path().join("tests"),
        &[]
    )
    .unwrap()
    .is_none());
}

#[test]
fn deleted_source_only_is_not_up_to_date() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with_files(tmp.path());
    let prior = fp(&[], &["src/foo.py", "src/bar.py"]);
    let current = fp(&[], &["src/foo.py"]);
    let plan = plan_incremental(
        &current,
        &prior,
        &db,
        tmp.path(),
        &tmp.path().join("tests"),
        &[],
    )
    .unwrap()
    .expect("a deletion-only change must not short-circuit as up to date");
    assert_eq!(plan.deleted_sources, vec!["src/bar.py".to_string()]);
    assert!(plan.changed_sources.is_empty());
}

#[test]
fn deleted_source_reruns_its_coverers() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    std::fs::create_dir_all(base.join("tests")).unwrap();
    for t in ["test_foo.py", "test_bar.py", "test_both.py"] {
        std::fs::write(base.join("tests").join(t), "def test_t(): pass\n").unwrap();
    }
    let tests = [
        "tests/test_foo.py",
        "tests/test_bar.py",
        "tests/test_both.py",
    ];
    let prior = fp(&tests, &["src/foo.py", "src/bar.py"]);
    let current = fp(&tests, &["src/foo.py"]);

    let plan = plan_incremental(&current, &prior, &db, base, &base.join("tests"), &[])
        .unwrap()
        .unwrap();
    let rerun: Vec<String> = plan
        .rerun
        .iter()
        .filter_map(|f| rel_to(f, base))
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    // bar.py's coverer only — foo.py is unchanged.
    assert_eq!(rerun, vec!["tests/test_bar.py".to_string()]);
}

#[test]
fn purge_import_time_drops_only_target_files_empty_context() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with_files_opts(tmp.path(), true);
    let conn = Connection::open(&db).unwrap();
    // Import-time bits for both files under the shared `""` context.
    conn.execute_batch(
        "INSERT INTO context (id, context) VALUES (4, '');
             INSERT INTO line_bits VALUES (10,4,x'ff'),(11,4,x'ff');
             INSERT INTO arc VALUES (10,4,-1,1),(11,4,-1,1);",
    )
    .unwrap();

    let removed = purge_import_time(&db, &["src/foo.py".to_string()]).unwrap();
    assert_eq!(removed, 1);
    // foo's import-time bits gone; bar's kept.
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM line_bits WHERE context_id = 4 AND file_id = 10"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM arc WHERE context_id = 4 AND file_id = 10"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM line_bits WHERE context_id = 4 AND file_id = 11"
        ),
        1
    );
    // Per-test bits for foo untouched; the shared `""` context row survives.
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM line_bits WHERE context_id IN (1,3)"
        ),
        2
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM context WHERE id = 4"), 1);
}

#[test]
fn purge_import_time_tolerates_line_only_db() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with_files(tmp.path()); // no arc table, no `""` context
    assert_eq!(
        purge_import_time(&db, &["src/foo.py".to_string()]).unwrap(),
        0
    );
}

#[test]
fn reimported_covers_changed_tests_and_rerun_sources_only() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    std::fs::create_dir_all(base.join("tests")).unwrap();
    for t in ["test_foo.py", "test_bar.py", "test_both.py", "test_new.py"] {
        std::fs::write(base.join("tests").join(t), "def test_t(): pass\n").unwrap();
    }
    let prior = fp(
        &[
            "tests/test_foo.py",
            "tests/test_bar.py",
            "tests/test_both.py",
        ],
        &["src/foo.py", "src/orphan.py"],
    );
    let mut current = fp(
        &[
            "tests/test_foo.py",
            "tests/test_bar.py",
            "tests/test_both.py",
            "tests/test_new.py",
        ],
        &["src/foo.py", "src/orphan.py"],
    );
    // foo.py has coverers in the DB; orphan.py has none.
    current.sources.insert("src/foo.py".into(), "h2".into());
    current.sources.insert("src/orphan.py".into(), "h2".into());

    let plan = plan_incremental(&current, &prior, &db, base, &base.join("tests"), &[])
        .unwrap()
        .unwrap();
    let mut got = plan.reimported.clone();
    got.sort();
    // The new test re-runs (so re-imports); foo.py's coverers re-run; nothing
    // re-imports orphan.py, so its import-time bits must be left alone.
    assert_eq!(
        got,
        vec!["src/foo.py".to_string(), "tests/test_new.py".to_string()]
    );
}

/// A changed `conftest.py` or helper holds no tests: re-run the directory it
/// scopes (the conftest's, or the whole tree for a helper), never the file.
#[test]
fn changed_support_file_reruns_its_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let db = make_db_with_files(base);
    std::fs::create_dir_all(base.join("tests/sub")).unwrap();
    let files = [
        "tests/conftest.py",
        "tests/_helpers.py",
        "tests/test_a.py",
        "tests/sub/conftest.py",
        "tests/sub/test_b.py",
    ];
    for f in files {
        std::fs::write(base.join(f), "\n").unwrap();
    }
    let prior = fp(&files, &[]);
    let plan_for = |changed: &[&str]| {
        let mut current = fp(&files, &[]);
        for f in changed {
            current.tests.insert(f.to_string(), "h2".into());
        }
        let plan = plan_incremental(&current, &prior, &db, base, &base.join("tests"), &[])
            .unwrap()
            .unwrap();
        let rel = |p: &PathBuf| {
            rel_to(p, base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        let mut purge = plan.purge.clone();
        purge.sort();
        (plan.rerun.iter().map(rel).collect::<Vec<_>>(), purge)
    };

    // The issue's case: only a conftest changed.
    let (rerun, purge) = plan_for(&["tests/sub/conftest.py"]);
    assert_eq!(rerun, vec!["tests/sub"]);
    assert_eq!(purge, vec!["tests/sub/conftest.py", "tests/sub/test_b.py"]);
    // A test file inside a re-run directory isn't passed twice.
    let (rerun, _) = plan_for(&[
        "tests/sub/conftest.py",
        "tests/sub/test_b.py",
        "tests/test_a.py",
    ]);
    assert_eq!(rerun, vec!["tests/sub", "tests/test_a.py"]);
    // A helper's importers are unknown: the whole tree, nested dirs collapsed.
    let (rerun, purge) = plan_for(&["tests/_helpers.py", "tests/sub/conftest.py"]);
    assert_eq!(rerun, vec!["tests"]);
    assert_eq!(purge.len(), files.len());
}

/// `coverage(path, source)` on a project whose root is `proj` (it has the
/// `pyproject.toml`), with a stand-in interpreter exiting `code` that logs
/// its working directory and arguments. Returns the result and the log.
#[cfg(unix)]
fn run_in_project(
    proj: &Path,
    path: PathBuf,
    source: Option<PathBuf>,
    code: u8,
) -> (Result<Refreshed>, String) {
    use std::os::unix::fs::PermissionsExt;
    let log = proj.join("log");
    let py = proj.join("python");
    std::fs::write(
            &py,
            format!(
                "#!/bin/sh\ncase \"$*\" in *pytest*) {{ pwd; echo \"$@\"; }} >> '{}';; esac\nexit {code}\n",
                log.display()
            ),
        )
        .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let got = coverage(CoverageArgs {
        path,
        source,
        tests: Some(proj.join("tests")),
        full: false,
        output: None,
        python: Some(py),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    });
    (got, std::fs::read_to_string(&log).unwrap_or_default())
}

fn layout(proj: &Path) {
    std::fs::create_dir_all(proj.join("src/pkg")).unwrap();
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(proj.join("pyproject.toml"), "").unwrap();
    std::fs::write(proj.join("src/pkg/a.py"), "x = 1\n").unwrap();
    std::fs::write(proj.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();
}

/// No config, PATH = `src` (as `fermut run src`): pytest still runs from
/// the project root `run` uses, and the DB lands where `run` looks.
#[cfg(unix)]
#[test]
fn without_config_coverage_runs_from_the_project_root() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap();
    layout(&proj);
    let (got, log) = run_in_project(&proj, proj.join("src"), None, 0);
    assert_eq!(got.unwrap().path, proj.join(".coverage"));
    let mut lines = log.lines();
    assert_eq!(lines.next(), Some(proj.to_str().unwrap()), "{log}");
    assert!(lines.next().unwrap().contains("--cov=src"), "{log}");
}

/// A monorepo-root config with a package below it: pytest runs from the
/// package, as `fermut run packages/b/src` does, so node ids match.
#[cfg(unix)]
#[test]
fn a_root_config_runs_each_package_from_its_own_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    let pkg = root.join("packages/b");
    layout(&pkg);
    let (got, log) = run_in_project(&pkg, root.clone(), Some(pkg.join("src")), 0);
    assert_eq!(got.unwrap().path, pkg.join(".coverage"));
    assert_eq!(log.lines().next(), Some(pkg.to_str().unwrap()), "{log}");
}

/// pytest found nothing to run: an error naming where it ran, not a
/// "Wrote .coverage" for an empty file.
#[cfg(unix)]
#[test]
fn no_tests_collected_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap();
    layout(&proj);
    let (got, _) = run_in_project(&proj, proj.join("src"), None, 5);
    let err = got.err().expect("exit 5 fails").to_string();
    assert!(err.contains("no tests were collected"), "{err}");
}

/// A stand-in interpreter for a session whose pytest-cov combine raised
/// (a `[paths]` result path with a wildcard): it leaves one parallel
/// fragment, reports `failed` tests to fermut's reporter and exits 3. As
/// `-m coverage combine` it exits `combine_exit`, writing `.coverage` and
/// removing the fragment on success; its argv goes to `combine.log`.
#[cfg(unix)]
fn uncombined(failed: &str, combine_exit: u8) -> (tempfile::TempDir, PathBuf, Result<Refreshed>) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap();
    layout(&proj);
    let py = proj.join("python");
    let fail = if failed.is_empty() {
        String::new()
    } else {
        format!(r#"echo '{{"ev":"test","nodeid":"{failed}","when":"call"}}' >> "$FERMUT_RESULT""#)
    };
    std::fs::write(
        &py,
        format!(
            r#"#!/bin/sh
case "$*" in
  *"coverage combine"*)
    echo "$@" > '{log}'
    [ {combine_exit} = 0 ] || exit {combine_exit}
    for a in "$@"; do case "$a" in *.XyZ) rm "$a";; esac; done
    touch "$COVERAGE_FILE"; exit 0;;
esac
[ -n "$COVERAGE_FILE" ] || exit 0
touch "$COVERAGE_FILE.host.123.XyZ"
echo '{{"v":1,"ev":"start","pid":1}}' >> "$FERMUT_RESULT"
echo '{{"ev":"begin","nodeid":"tests/test_a.py::test_a","pid":1}}' >> "$FERMUT_RESULT"
{fail}
echo '{{"ev":"finish","exit":0,"pid":1}}' >> "$FERMUT_RESULT"
exit 3
"#,
            log = proj.join("combine.log").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let got = coverage(CoverageArgs {
        path: proj.clone(),
        source: Some(proj.join("src")),
        tests: Some(proj.join("tests")),
        full: false,
        output: None,
        python: Some(py),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    });
    (tmp, proj, got)
}

#[cfg(unix)]
#[test]
fn fragments_pytest_cov_failed_to_combine_are_combined_without_the_project_config() {
    let (_tmp, proj, got) = uncombined("", 0);
    let got = got.unwrap();
    assert!(got.passed, "every test passed; only the combine broke");
    assert!(proj.join(".coverage").exists());
    assert!(!proj.join(".coverage.host.123.XyZ").exists());
    assert!(fingerprints_path(&proj.join(".coverage")).exists());
    let argv = std::fs::read_to_string(proj.join("combine.log")).unwrap();
    assert!(
        argv.contains("--append") && argv.contains("--rcfile="),
        "{argv}"
    );
    assert!(argv.contains(".coverage.host.123.XyZ"), "{argv}");
}

#[cfg(unix)]
#[test]
fn a_combined_run_with_failing_tests_is_not_a_baseline() {
    let (_tmp, proj, got) = uncombined("tests/test_a.py::test_a", 0);
    assert!(!got.unwrap().passed);
    assert!(proj.join(".coverage").exists());
    assert!(!fingerprints_path(&proj.join(".coverage")).exists());
}

#[cfg(unix)]
#[test]
fn fragments_fermut_cannot_combine_either_are_an_error() {
    let (_tmp, proj, got) = uncombined("", 1);
    let err = format!("{:#}", got.err().expect("uncombined data fails"));
    assert!(err.contains(".coverage.host.123.XyZ"), "{err}");
    assert!(err.contains("combine"), "{err}");
    assert!(!fingerprints_path(&proj.join(".coverage")).exists());
}

/// Full rebuild of a sidecar-less `.coverage` with a stand-in interpreter
/// exiting `code`. Returns whether the fingerprint baseline was written.
#[cfg(unix)]
fn full_rebuild_with_exit(code: u8) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();
    // A DB with no sidecar: the "rebuild fully" path.
    std::fs::write(root.join(".coverage"), "").unwrap();
    let py = root.join("python");
    std::fs::write(&py, format!("#!/bin/sh\nexit {code}\n")).unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    coverage(CoverageArgs {
        path: root.to_path_buf(),
        source: Some(root.to_path_buf()),
        tests: Some(root.join("tests")),
        full: false,
        output: None,
        python: Some(py),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    })
    .unwrap();
    fingerprints_path(&root.join(".coverage")).exists()
}

/// Incremental refresh where every recorded source is gone (a DB restored
/// onto another checkout), a new uncovered source appeared, and the re-run
/// pytest fails: contexts of the re-run tests are purged, the file rows are
/// kept (prune refuses), and the baseline sidecar is NOT advanced.
#[cfg(unix)]
#[test]
fn incremental_failed_rerun_keeps_baseline_and_skips_mass_prune() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    let db = make_db_with_files(&root);
    std::fs::create_dir_all(root.join("tests")).unwrap();
    for t in ["test_foo", "test_bar", "test_both"] {
        std::fs::write(root.join(format!("tests/{t}.py")), "def test(): pass\n").unwrap();
    }
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/new.py"), "z = 1\n").unwrap();
    // Prior baseline: stale test hashes (all re-run), foo/bar present.
    let prior = fp(
        &[
            "tests/test_foo.py",
            "tests/test_bar.py",
            "tests/test_both.py",
        ],
        &["src/foo.py", "src/bar.py"],
    );
    save_fingerprints(&db, &prior).unwrap();
    let sidecar_before = std::fs::read(fingerprints_path(&db)).unwrap();

    let args_log = root.join("args.txt");
    let py = root.join("python");
    std::fs::write(
        &py,
        format!(
            "#!/bin/sh\necho \"$@\" > '{}'\nexit 1\n",
            args_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();

    let got = coverage(CoverageArgs {
        path: root.clone(),
        source: Some(root.join("src")),
        tests: Some(root.join("tests")),
        full: false,
        output: None,
        python: Some(py),
        pytest_args: vec!["--extra-flag".into()],
        runner: None,
        subprocess: false,
    })
    .unwrap();
    assert!(!got.passed);
    assert_eq!(
        std::fs::read(fingerprints_path(&db)).unwrap(),
        sidecar_before,
        "a failed re-run must not advance the baseline"
    );
    let args = std::fs::read_to_string(&args_log).unwrap();
    assert!(args.contains("--cov=src"), "{args}");
    assert!(args.contains("--cov-append"), "{args}");
    assert!(args.contains("--extra-flag"), "{args}");
    let conn = Connection::open(&db).unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM context"), 0);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM file"),
        2,
        "all-missing sources look like a checkout move: not pruned"
    );
}

#[test]
fn full_rebuild_surfaces_an_unspawnable_interpreter() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    let err = coverage(CoverageArgs {
        path: root.to_path_buf(),
        source: Some(root.to_path_buf()),
        tests: Some(root.join("tests")),
        full: true,
        output: None,
        python: Some(root.join("no-such-python")),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    });
    assert!(err.is_err());
    assert!(!fingerprints_path(&root.join(".coverage")).exists());
}

#[cfg(unix)]
#[test]
fn full_rebuild_writes_baseline_only_when_pytest_passes() {
    assert!(full_rebuild_with_exit(0));
    assert!(!full_rebuild_with_exit(1));
}

/// Stand-in interpreter that ignores its args and exits `code`.
#[cfg(unix)]
fn fake_python(path: &Path, code: u8) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\nexit {code}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A DB measured over one source tree is rebuilt, not refreshed in place,
/// when asked for another: an append run would only record the new tree.
#[cfg(unix)]
#[test]
fn other_source_tree_forces_full_rebuild() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::fs::write(base.join("fermut.toml"), "").unwrap();
    let db = make_db_with_files(&base);
    write_sources(&base, false);
    std::fs::create_dir_all(base.join("src/sub")).unwrap();
    std::fs::create_dir(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
    let py = base.join("python");
    fake_python(&py, 0);
    let args = |source: &str, full: bool| CoverageArgs {
        path: base.clone(),
        source: Some(base.join(source)),
        tests: Some(base.join("tests")),
        full,
        output: None,
        python: Some(py.clone()),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    };
    coverage(args("src", true)).unwrap();
    assert_eq!(recorded_source(&db, &base), Some(base.join("src")));

    coverage(args("src/sub", false)).unwrap();
    assert_eq!(recorded_source(&db, &base), Some(base.join("src/sub")));
}

/// A changed `conftest.py` re-runs its directory, never the conftest as a
/// test path; a re-run that collects nothing (exit 5) has nothing left to
/// measure, so it passes and advances the baseline rather than failing.
#[cfg(unix)]
#[test]
fn incremental_conftest_change_collecting_nothing_passes() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::fs::write(
        base.join("fermut.toml"),
        "source_root = \"src\"\ntests = \"tests\"\ncoverage = \".coverage\"\n",
    )
    .unwrap();
    let db = make_db_with_files(&base);
    write_sources(&base, false);
    std::fs::create_dir(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/conftest.py"), "\n").unwrap();
    std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
    let py = base.join("python");
    fake_python(&py, 0);
    let args = |full: bool| CoverageArgs {
        path: base.clone(),
        source: None,
        tests: None,
        full,
        output: None,
        python: Some(py.clone()),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    };
    assert!(coverage(args(true)).unwrap().passed);

    std::fs::write(base.join("tests/conftest.py"), "# autouse fixture\n").unwrap();
    let log = base.join("args.txt");
    std::fs::write(
        &py,
        format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 5\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(coverage(args(false)).unwrap().passed);
    let ran = std::fs::read_to_string(&log).unwrap();
    assert!(ran.contains("--cov-append"), "{ran}");
    assert!(ran.trim_end().ends_with(" tests"), "{ran}");
    assert!(!ran.contains("conftest.py"), "{ran}");
    assert_eq!(
        load_fingerprints(&db).unwrap().tests,
        current_fingerprints(&base.join("tests"), &base.join("src"), &base).tests,
        "baseline advanced"
    );
}

#[cfg(unix)]
#[test]
fn subprocess_flag_rebuilds_once_then_sticks_until_full() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::fs::write(
        base.join("fermut.toml"),
        "source_root = \"src\"\ntests = \"tests\"\ncoverage = \".coverage\"\n",
    )
    .unwrap();
    let db = make_db_with_files(&base);
    write_sources(&base, false);
    std::fs::create_dir(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
    let py = base.join("python");
    let log = base.join("runs.txt");
    // One line per pytest run under coverage: the opt-in env, then argv.
    std::fs::write(
            &py,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--cov=*) echo \"[$FERMUT_SUBPROCESS_COVERAGE] $*\" >> '{}';; esac\n",
                log.display()
            ),
        )
        .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
    let args = |full: bool, subprocess: bool| CoverageArgs {
        path: base.clone(),
        source: None,
        tests: None,
        full,
        output: None,
        python: Some(py.clone()),
        pytest_args: vec![],
        runner: None,
        subprocess,
    };
    let last = || {
        let runs = std::fs::read_to_string(&log).unwrap();
        runs.lines().last().unwrap().to_string()
    };

    coverage(args(true, false)).unwrap();
    assert!(last().starts_with("[] "), "{}", last());
    assert!(!load_fingerprints(&db).unwrap().subprocess);

    // Turning it on rebuilds: tests not re-run would have no child lines.
    coverage(args(false, true)).unwrap();
    assert!(last().starts_with("[1] "), "{}", last());
    assert!(!last().contains("--cov-append"), "{}", last());
    assert!(load_fingerprints(&db).unwrap().subprocess);

    // A refresh without the flag keeps measuring children.
    std::fs::write(base.join("tests/test_foo.py"), "def test_u(): pass\n").unwrap();
    coverage(args(false, false)).unwrap();
    assert!(last().starts_with("[1] "), "{}", last());
    assert!(last().contains("--cov-append"), "{}", last());

    // A full rebuild without it turns it off.
    coverage(args(true, false)).unwrap();
    assert!(last().starts_with("[] "), "{}", last());
    assert!(!load_fingerprints(&db).unwrap().subprocess);
}

#[cfg(unix)]
#[test]
fn incremental_refresh_uncovered_change_then_failed_rerun() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    std::fs::write(
        base.join("fermut.toml"),
        "source_root = \"src\"\ntests = \"tests\"\ncoverage = \".coverage\"\n",
    )
    .unwrap();
    let db = make_db_with_files(base);
    write_sources(base, false);
    std::fs::write(base.join("src/baz.py"), "b = 1\n").unwrap();
    std::fs::create_dir(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
    let py = base.join("python");
    fake_python(&py, 0);
    let args = |full: bool| CoverageArgs {
        path: base.to_path_buf(),
        source: None,
        tests: None,
        full,
        output: None,
        python: Some(py.clone()),
        pytest_args: vec!["-q".into()],
        runner: None,
        subprocess: false,
    };

    // 1. Forced full rebuild seeds the baseline.
    assert!(coverage(args(true)).unwrap().passed);
    let seeded = load_fingerprints(&db).unwrap();
    assert!(seeded.sources.contains_key("src/baz.py"));

    // 2. A source no DB context covers changes: nothing to re-run, but the
    //    baseline advances so it isn't re-detected forever.
    std::fs::write(base.join("src/baz.py"), "b = 2\n").unwrap();
    assert!(coverage(args(false)).unwrap().passed);
    let advanced = load_fingerprints(&db).unwrap();
    assert_ne!(advanced.sources["src/baz.py"], seeded.sources["src/baz.py"]);

    // 3. Both DB-recorded sources deleted: prune is skipped (all missing →
    //    likely a moved checkout) and their surviving coverer re-runs; the
    //    re-run fails, so the baseline must NOT advance.
    std::fs::remove_file(base.join("src/foo.py")).unwrap();
    std::fs::remove_file(base.join("src/bar.py")).unwrap();
    fake_python(&py, 1);
    assert!(!coverage(args(false)).unwrap().passed);
    let kept = load_fingerprints(&db).unwrap();
    assert!(
        kept.sources.contains_key("src/foo.py"),
        "baseline not advanced"
    );
    let conn = Connection::open(&db).unwrap();
    assert_eq!(
        count(&conn, "SELECT count(*) FROM file"),
        2,
        "prune skipped"
    );
}

#[cfg(unix)]
#[test]
fn full_rebuild_measures_source_outside_project_root() {
    let proj = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = proj.path();
    std::fs::write(root.join("fermut.toml"), "").unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(outside.path().join("m.py"), "x = 1\n").unwrap();
    let py = root.join("python");
    fake_python(&py, 0);
    // No `.coverage` yet → the plain "run full suite" path.
    let out = coverage(CoverageArgs {
        path: root.to_path_buf(),
        source: Some(outside.path().to_path_buf()),
        tests: Some(root.join("tests")),
        full: false,
        output: None,
        python: Some(py),
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    })
    .unwrap();
    assert!(out.passed);
    let fp = load_fingerprints(&root.join(".coverage")).unwrap();
    assert!(
        fp.sources.is_empty(),
        "outside-root sources have no rel key"
    );
}
