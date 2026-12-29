use super::*;
use crate::util::set_mtime;

#[test]
fn discover_coverage_db_finds_sqlite_at_root() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join(".coverage");
    // Minimal real SQLite DB (rusqlite writes the magic header on create).
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("CREATE TABLE coverage_schema (version integer)", [])
        .unwrap();
    drop(conn);
    assert_eq!(discover_coverage_db(tmp.path()), Some(db));
}

#[test]
fn discover_coverage_db_ignores_non_sqlite_file() {
    // A stray `.coverage` that isn't a SQLite DB must not be picked up.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(".coverage"), "not a database").unwrap();
    assert_eq!(discover_coverage_db(tmp.path()), None);
}

#[test]
fn discover_coverage_db_none_when_absent() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(discover_coverage_db(tmp.path()), None);
}

#[test]
fn freshness_none_when_coverage_newer_than_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let py = src.join("a.py");
    std::fs::write(&py, "x = 1\n").unwrap();
    let cov = tmp.path().join(".coverage");
    std::fs::write(&cov, "db").unwrap();
    set_mtime(&py, 1000);
    set_mtime(&cov, 2000); // coverage recorded after the source → fresh
    assert_eq!(newer_source_than_coverage(&cov, &src, &[], &src), None);
}

#[test]
fn freshness_flags_source_edited_after_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let py = src.join("a.py");
    std::fs::write(&py, "x = 1\n").unwrap();
    let cov = tmp.path().join(".coverage");
    std::fs::write(&cov, "db").unwrap();
    set_mtime(&cov, 1000);
    set_mtime(&py, 2000); // source edited after coverage → stale
    assert_eq!(newer_source_than_coverage(&cov, &src, &[], &src), Some(py));
}

#[test]
fn freshness_flags_new_test_after_coverage() {
    // A test added after coverage was recorded isn't reflected in the
    // contexts → its would-be kills become false survivors. Detected via
    // the separate tests dir.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let tests = tmp.path().join("tests");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&tests).unwrap();
    let s = src.join("a.py");
    std::fs::write(&s, "x = 1\n").unwrap();
    let cov = tmp.path().join(".coverage");
    std::fs::write(&cov, "db").unwrap();
    set_mtime(&s, 500);
    set_mtime(&cov, 1000);
    let t = tests.join("test_a.py");
    std::fs::write(&t, "def test(): pass\n").unwrap();
    set_mtime(&t, 2000); // new test after coverage → stale
    assert_eq!(
        newer_source_than_coverage(&cov, &src, std::slice::from_ref(&tests), &src),
        Some(t)
    );
}

#[test]
fn freshness_flags_new_test_via_project_root_when_tests_unset() {
    // No configured tests dir: a test added anywhere under the project after
    // coverage was recorded must still be caught by walking project_root.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let tests = tmp.path().join("tests");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&tests).unwrap();
    let s = src.join("a.py");
    std::fs::write(&s, "x = 1\n").unwrap();
    let cov = tmp.path().join(".coverage");
    std::fs::write(&cov, "db").unwrap();
    set_mtime(&s, 500);
    set_mtime(&cov, 1000);
    let t = tests.join("test_a.py");
    std::fs::write(&t, "def test(): pass\n").unwrap();
    set_mtime(&t, 2000); // new test after coverage, tests dir unknown → stale
    assert_eq!(
        newer_source_than_coverage(&cov, &src, &[], tmp.path()),
        Some(t)
    );
}

#[test]
fn freshness_prunes_vendored_dirs() {
    // A newer `.py` inside a pruned dir (e.g. .venv/site-packages) must not
    // trip the guard — those are dependencies, not the code under test.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let venv = tmp.path().join(".venv");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&venv).unwrap();
    let s = src.join("a.py");
    std::fs::write(&s, "x = 1\n").unwrap();
    let cov = tmp.path().join(".coverage");
    std::fs::write(&cov, "db").unwrap();
    set_mtime(&s, 500);
    set_mtime(&cov, 1000);
    let dep = venv.join("dep.py");
    std::fs::write(&dep, "y = 2\n").unwrap();
    set_mtime(&dep, 2000); // newer, but vendored → pruned
    assert_eq!(
        newer_source_than_coverage(&cov, &src, &[], tmp.path()),
        None
    );
}

#[test]
fn freshness_ignores_non_python_files() {
    // A newer README/data file must not trip the guard — only `.py` counts.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let py = src.join("a.py");
    std::fs::write(&py, "x = 1\n").unwrap();
    let cov = tmp.path().join(".coverage");
    std::fs::write(&cov, "db").unwrap();
    set_mtime(&py, 500);
    set_mtime(&cov, 1000);
    let readme = src.join("notes.md");
    std::fs::write(&readme, "hi\n").unwrap();
    set_mtime(&readme, 2000); // newer, but not .py → ignored
    assert_eq!(newer_source_than_coverage(&cov, &src, &[], &src), None);
}
