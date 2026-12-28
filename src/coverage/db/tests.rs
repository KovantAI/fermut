use super::*;
use rusqlite::Connection;
use std::collections::HashMap;

pub(crate) fn make_db(dir: &Path) -> PathBuf {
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

/// A coverage DB where `src/foo.py` is covered by test_foo + test_both, and
/// `src/bar.py` by test_bar. Used to prove source-aware invalidation picks
/// exactly the tests that cover a changed source file.
pub(crate) fn make_db_with_files(dir: &Path) -> PathBuf {
    make_db_with_files_opts(dir, false)
}

/// [`make_db_with_files`], optionally with the branch-coverage `arc` table
/// and the `tracer` table populated for both files.
pub(crate) fn make_db_with_files_opts(dir: &Path, arcs_and_tracer: bool) -> PathBuf {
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

pub(crate) fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Lay out `src/foo.py` (and `src/bar.py` unless `bar_deleted`) on disk to
/// match [`make_db_with_files`].
pub(crate) fn write_sources(base: &Path, bar_deleted: bool) {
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

/// Encode line numbers into a coverage.py numbits blob (inverse of
/// `numbits_to_lines`), for building test fixtures.
pub(crate) fn lines_to_numbits(lines: &[u32]) -> Vec<u8> {
    let max = lines.iter().copied().max().unwrap_or(0);
    let mut blob = vec![0u8; (max as usize / 8) + 1];
    for &n in lines {
        blob[n as usize / 8] |= 1 << (n % 8);
    }
    blob
}

/// Write a minimal coverage.py v7 SQLite db with the given
/// (file_path, context, lines) rows.
pub(crate) fn write_cov_db(path: &Path, rows: &[(&str, &str, &[u32])]) {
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
