use std::collections::BTreeMap;
use std::process::Command;

use super::pytest::*;
use super::*;
use crate::coverage::fingerprints::{fingerprints_path, recorded_source, CURRENT_FP_V};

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
    let mut cmd = crate::runner::pytest::framework_command(None, "rstest");
    serial(&mut cmd, None, "rstest");
    assert!(cmd.get_program().to_string_lossy().ends_with("rstest"));
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["-n", "0"]);
}
use rusqlite::Connection;

use crate::coverage::db::tests::{count, make_db, make_db_with_files, write_sources};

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
    let (files, example) =
        files_with_dead_ids(&db, &live, tmp.path(), std::slice::from_ref(&tests)).unwrap();
    assert_eq!(files, ["tests/test_a.py"]);
    assert_eq!(example.as_deref(), Some("tests/test_a.py::test_y"));

    let live = ["tests/test_a.py::test_x", "tests/test_a.py::test_y"]
        .map(str::to_owned)
        .into();
    let (files, example) =
        files_with_dead_ids(&db, &live, tmp.path(), std::slice::from_ref(&tests)).unwrap();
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
    let (files, _) =
        files_with_dead_ids(&db, &live, tmp.path(), std::slice::from_ref(&tests)).unwrap();
    assert!(files.is_empty(), "{files:?}");
}

#[test]
fn dead_id_file_reruns_with_unchanged_fingerprints() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    std::fs::create_dir_all(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();
    let db = make_db(base);
    let same = current_fingerprints(&[base.join("tests")], &base.join("src"), base);
    let plan = plan_incremental(
        &same,
        &same,
        &db,
        base,
        &[base.join("tests")],
        &Collected {
            dead: vec!["tests/test_a.py".to_owned()],
            live: None,
        },
    )
    .unwrap()
    .expect("a dead id is a change");
    assert_eq!(plan.rerun, [base.join("tests/test_a.py")]);
    assert_eq!(plan.purge, ["tests/test_a.py"]);
}

#[test]
fn a_changed_helper_reruns_every_tests_path_files_included() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    for d in ["tests", "integration", "extra"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    for f in [
        "tests/helper.py",
        "integration/test_i.py",
        "extra/test_e.py",
    ] {
        std::fs::write(base.join(f), "def test_x(): pass\n").unwrap();
    }
    let db = make_db(base);
    let trees = ["tests", "integration", "extra/test_e.py"].map(|p| base.join(p));
    let now = || current_fingerprints(&trees, &base.join("src"), base);
    let prior = now();
    assert_eq!(prior.tests.len(), 3, "{:?}", prior.tests);
    std::fs::write(base.join("tests/helper.py"), "changed = 1\n").unwrap();
    let mut plan = plan_incremental(&now(), &prior, &db, base, &trees, &Collected::default())
        .unwrap()
        .expect("the helper changed");
    plan.rerun.sort();
    let mut expected = trees.to_vec();
    expected.sort();
    assert_eq!(plan.rerun, expected);
}

#[test]
fn an_uncollected_path_is_purged_but_not_rerun() {
    // Named on the command line, a path beats `--ignore`.
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    std::fs::create_dir_all(base.join("tests/slow")).unwrap();
    for f in ["test_a.py", "slow/test_s.py", "slow/conftest.py"] {
        std::fs::write(base.join("tests").join(f), "def test_x(): pass\n").unwrap();
    }
    let db = make_db(base);
    let trees = [base.join("tests")];
    let now = || current_fingerprints(&trees, &base.join("src"), base);
    let prior = now();
    let collected = Collected {
        dead: Vec::new(),
        live: Some(["tests/test_a.py".to_owned()].into()),
    };
    let plan = || {
        plan_incremental(&now(), &prior, &db, base, &trees, &collected)
            .unwrap()
            .expect("a test changed")
    };
    std::fs::write(base.join("tests/slow/test_s.py"), "def test_y(): pass\n").unwrap();
    std::fs::write(base.join("tests/test_a.py"), "def test_y(): pass\n").unwrap();
    let p = plan();
    assert_eq!(p.rerun, [base.join("tests/test_a.py")]);
    assert_eq!(p.purge, ["tests/slow/test_s.py", "tests/test_a.py"]);
    // Likewise the directory a changed conftest stands for.
    std::fs::write(base.join("tests/slow/conftest.py"), "x = 1\n").unwrap();
    let p = plan();
    assert_eq!(p.rerun, [base.join("tests/test_a.py")]);
    assert!(p.purge.contains(&"tests/slow/test_s.py".to_owned()));
}

#[test]
fn config_pytest_args_drop_no_cov_and_unittest() {
    let tmp = tempfile::tempdir().unwrap();
    let args = |toml: &str| {
        std::fs::write(tmp.path().join("fermut.toml"), toml).unwrap();
        config_pytest_args(&LoadedConfig::load(tmp.path()).unwrap())
    };
    let set = "pytest_args = [\"--no-cov\", \"--ignore=tests/slow\"]\n";
    assert_eq!(args(set), ["--ignore=tests/slow"]);
    assert!(args(&format!("{set}runner = \"unittest\"\n")).is_empty());
    assert!(args("").is_empty());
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
        config_args: None,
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
        &[tmp.path().join("tests")],
        &Collected::default()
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
        &[tmp.path().join("tests")],
        &Collected::default(),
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

    let plan = plan_incremental(
        &current,
        &prior,
        &db,
        base,
        &[base.join("tests")],
        &Collected::default(),
    )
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

    let plan = plan_incremental(
        &current,
        &prior,
        &db,
        base,
        &[base.join("tests")],
        &Collected::default(),
    )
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
        let plan = plan_incremental(
            &current,
            &prior,
            &db,
            base,
            &[base.join("tests")],
            &Collected::default(),
        )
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
        tests: vec![proj.join("tests")],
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
        tests: vec![proj.join("tests")],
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

#[test]
fn fragments_of_a_rootless_or_bare_db_path() {
    assert!(fragments(Path::new("/")).is_empty());
    // A bare name lists the cwd; the crate root holds no `.fermut-no-such.*`.
    assert!(fragments(Path::new(".fermut-no-such")).is_empty());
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
        tests: vec![root.join("tests")],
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
            "#!/bin/sh\necho \"$@\" > '{}'\nls -a '{}' > '{}'\nexit 1\n",
            args_log.display(),
            root.display(),
            root.join("seen.txt").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();

    let got = coverage(CoverageArgs {
        path: root.clone(),
        source: Some(root.join("src")),
        tests: vec![root.join("tests")],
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
    let seen = std::fs::read_to_string(root.join("seen.txt")).unwrap();
    assert!(
        !seen.lines().any(|f| f.starts_with(".coverage.")),
        "coverage.py would try to combine the sidecar: {seen}"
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
        tests: vec![root.join("tests")],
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
        tests: vec![base.join("tests")],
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
        tests: Vec::new(),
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
        current_fingerprints(&[base.join("tests")], &base.join("src"), &base).tests,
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
        tests: Vec::new(),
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
        tests: Vec::new(),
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
        tests: vec![root.join("tests")],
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

#[test]
fn a_full_rebuild_says_why() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing");
    let db = tmp.path().join("db");
    std::fs::write(&db, "").unwrap();
    let plain = "Running full test suite under coverage…";
    let other = Some(("lib", "src"));
    assert_eq!(rebuild_notice(&db, true, true, other, true), plain);
    assert_eq!(rebuild_notice(&missing, false, false, None, true), plain);
    let why = rebuild_notice(&db, false, true, other, false);
    assert!(why.contains("measured without --subprocess"), "{why}");
    let why = rebuild_notice(&db, false, false, other, false);
    assert!(why.contains("measured over lib, not src"), "{why}");
    let why = rebuild_notice(&db, false, false, None, true);
    assert!(
        why.contains("no current fermut fingerprint sidecar"),
        "{why}"
    );
}

#[test]
fn a_refresh_announces_only_the_parts_it_has() {
    let plan = |sources: &[&str], reimported: &[&str], rerun: &[&str]| IncrementalPlan {
        changed_sources: sources.iter().map(|s| s.to_string()).collect(),
        deleted_tests: Vec::new(),
        deleted_sources: Vec::new(),
        tests_for_sources: Vec::new(),
        reimported: reimported.iter().map(|s| s.to_string()).collect(),
        rerun: rerun.iter().map(PathBuf::from).collect(),
        purge: Vec::new(),
    };
    let db = Path::new("/x/.coverage");
    assert!(refresh_notices(&plan(&["a.py"], &["a.py"], &[]), db).is_empty());

    let got = refresh_notices(&plan(&["a.py", "b.py", "c.py"], &["a.py"], &[]), db);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].starts_with("warning: 2 source file(s) changed but no re-runnable test"),
        "{got:?}"
    );
    assert!(got[0].contains("/x/.coverage"), "{got:?}");

    let mut p = plan(&["a.py"], &["a.py"], &["/x/t1.py", "/x/t2.py"]);
    p.deleted_sources = vec!["d.py".into(), "e.py".into()];
    p.tests_for_sources = vec!["/x/t1.py".into()];
    p.deleted_tests = vec!["t3.py".into()];
    assert_eq!(
        refresh_notices(&p, db),
        [
            "3 changed or removed source file(s); re-measuring the 1 test file(s) that cover them.",
            "appending coverage for 2 test path(s):\n  /x/t1.py\n  /x/t2.py",
            "purging contexts for 1 removed test file(s).",
        ]
    );
}

#[test]
fn purges_and_prunes_are_announced_when_there_were_any() {
    assert_eq!(purged_notice(0), None);
    assert_eq!(
        purged_notice(1).as_deref(),
        Some("Purged 1 stale context(s).")
    );

    let paths = |n: usize| -> Vec<String> { (0..n).map(|i| format!("m{i}.py")).collect() };
    assert_eq!(pruned_notice(&[], true), None);
    let short = pruned_notice(&paths(10), false).unwrap();
    assert!(short.starts_with("dropping 10 removed source file(s):\n  m0.py"));
    assert!(short.ends_with("\n  m9.py"));
    assert_eq!(
        pruned_notice(&paths(11), false).unwrap(),
        "dropping 11 removed source file(s):",
        "a long list stays out of a log"
    );
    assert!(pruned_notice(&paths(11), true).unwrap().contains("m10.py"));
}

#[test]
fn the_summary_names_what_a_refresh_did() {
    // Canonical (`\\?\` on Windows), as the command resolves an existing DB.
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let db = cwd.join("sub").join(".coverage");
    let sub = Path::new("sub").join(".coverage").display().to_string();
    assert_eq!(done_notice(&db, &Done::Full), format!("Wrote {sub}."));
    let outside = cwd.parent().unwrap().join(".coverage");
    assert_eq!(shown(&outside), outside.display().to_string());

    let done = |reran, removed, pruned_files| {
        done_notice(
            &db,
            &Done::Incremental {
                reran,
                removed,
                pruned_files,
            },
        )
    };
    assert_eq!(
        done(0, 0, 0),
        "Coverage baseline updated (nothing to re-run)."
    );
    assert_eq!(
        done(1, 2, 3),
        "Refreshed coverage — re-ran 1 test file(s), dropped 2 removed test file(s), \
         dropped 3 removed source file(s)."
    );
    assert_eq!(
        done(0, 1, 0),
        "Refreshed coverage — dropped 1 removed test file(s)."
    );
}

/// A project whose DB and sidecar are current: `src/foo.py` covered by
/// `tests/test_foo.py`. `script` becomes the stand-in interpreter afterwards.
#[cfg(unix)]
fn measured_project(script: &str) -> (tempfile::TempDir, PathBuf, impl Fn() -> Result<Refreshed>) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::fs::write(
        base.join("fermut.toml"),
        "source_root = \"src\"\ntests = \"tests\"\n",
    )
    .unwrap();
    make_db_with_files(&base);
    write_sources(&base, false);
    std::fs::create_dir(base.join("tests")).unwrap();
    std::fs::write(base.join("tests/test_foo.py"), "def t(): pass\n").unwrap();
    let py = base.join("python");
    fake_python(&py, 0);
    let path = base.clone();
    let run = move |full: bool| {
        coverage(CoverageArgs {
            path: path.clone(),
            source: None,
            tests: Vec::new(),
            full,
            output: None,
            python: Some(path.join("python")),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        })
    };
    assert!(run(true).unwrap().passed);
    std::fs::write(
        &py,
        format!("#!/bin/sh\ncd '{}'\n{script}\n", base.display()),
    )
    .unwrap();
    (tmp, base, move || run(false))
}

/// Nothing changed on disk, but pytest now collects other ids from a file
/// (parametrized from data): that file is measured again.
#[cfg(unix)]
#[test]
fn a_file_whose_recorded_ids_are_gone_is_remeasured() {
    let script = |live: &str| {
        format!(
            r#"case "$*" in
  *--collect-only*) echo "$FERMUT_COLLECT_CONTEXT $*" > collect.txt; echo '{live}' > "$FERMUT_COLLECTED";;
  *--cov=*) echo "$FERMUT_COLLECT_CONTEXT $*" > run.txt;;
esac"#
        )
    };
    let (_tmp, base, refresh) = measured_project(&script("tests/test_foo.py::t"));
    assert!(refresh().unwrap().passed);
    assert!(
        !base.join("run.txt").exists(),
        "every id is still collected"
    );
    let collected = std::fs::read_to_string(base.join("collect.txt")).unwrap();
    let plugin = format!("-p {}", crate::runner::pytest_result::REPORTER_MODULE);
    assert!(
        collected.starts_with("1 ") && collected.contains(&plugin),
        "loads the reporter: {collected}"
    );

    let (_tmp, base, refresh) = measured_project(&script("tests/test_foo.py::renamed"));
    assert!(refresh().unwrap().passed);
    let ran = std::fs::read_to_string(base.join("run.txt")).unwrap();
    assert!(ran.contains("--cov-append"), "{ran}");
    assert!(ran.trim_end().ends_with(" tests/test_foo.py"), "{ran}");
    assert!(ran.starts_with("1 ") && ran.contains(&plugin), "{ran}");

    // A failed collection says nothing about which ids are gone.
    let failing = format!("{}\nexit 1", script("tests/test_foo.py::renamed"));
    let (_tmp, base, refresh) = measured_project(&failing);
    assert!(refresh().unwrap().passed);
    assert!(!base.join("run.txt").exists());
}

/// A re-imported source loses its old import-time lines (the `""` context);
/// an untouched one keeps them.
#[cfg(unix)]
#[test]
fn a_refresh_drops_import_time_lines_of_the_changed_source_only() {
    let (_tmp, base, refresh) = measured_project("exit 0");
    let conn = Connection::open(base.join(".coverage")).unwrap();
    conn.execute_batch(
        "INSERT INTO context (id, context) VALUES (9, '');
         INSERT INTO line_bits VALUES (10, 9, x'02'), (11, 9, x'02');",
    )
    .unwrap();
    std::fs::write(base.join("src/foo.py"), "x = 2\n").unwrap();
    assert!(refresh().unwrap().passed);
    let left = |file: u32| {
        count(
            &conn,
            &format!("SELECT count(*) FROM line_bits WHERE context_id = 9 AND file_id = {file}"),
        )
    };
    assert_eq!((left(10), left(11)), (0, 1));
}

/// A source root that is the project root measures `.`: `--cov=` alone means
/// "nothing" to pytest-cov.
#[cfg(unix)]
#[test]
fn a_source_that_is_the_project_root_is_measured_as_dot() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().canonicalize().unwrap();
    layout(&proj);
    let (got, log) = run_in_project(&proj, proj.clone(), Some(proj.clone()), 0);
    assert!(got.unwrap().passed);
    assert!(log.contains(" --cov=. "), "{log}");
}

/// rstest measures when the venv has it, on its worker pool for a full run
/// and one process for an append; a pytest older than 9 keeps pytest unless
/// the project runs on rstest anyway.
#[cfg(unix)]
#[test]
fn the_venvs_rstest_measures_unless_pytest_is_older_than_nine() {
    for (pytest, config, by_rstest) in [
        ("9.1.0", "", true),
        ("8.4.2", "", false),
        ("8.4.2", "runner = \"rstest\"\n", true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().canonicalize().unwrap();
        layout(&proj);
        std::fs::write(proj.join("fermut.toml"), config).unwrap();
        let make_db = proj.join("seed");
        std::fs::create_dir(&make_db).unwrap();
        let seed = make_db_with_files(&make_db);
        let bin = proj.join("venv/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for exe in ["python", "rstest"] {
            fake_python(&bin.join(exe), 0);
            std::fs::write(
                bin.join(exe),
                format!(
                    r#"#!/bin/sh
case "$*" in
  *"version('pytest')"*) echo {pytest};;
  *--cov=*) echo "{exe} $*" >> '{log}'; [ -e "$COVERAGE_FILE" ] || cp '{seed}' "$COVERAGE_FILE";;
esac
"#,
                    log = proj.join("runs.txt").display(),
                    seed = seed.display()
                ),
            )
            .unwrap();
        }
        let run = || {
            let got = coverage(CoverageArgs {
                path: proj.clone(),
                source: Some(proj.join("src")),
                tests: vec![proj.join("tests")],
                full: false,
                output: None,
                python: Some(bin.join("python")),
                pytest_args: vec![],
                runner: None,
                subprocess: false,
            });
            assert!(got.unwrap().passed);
            let runs = std::fs::read_to_string(proj.join("runs.txt")).unwrap();
            runs.lines().last().unwrap().to_string()
        };
        let exe = if by_rstest { "rstest " } else { "python " };
        let full = run();
        assert!(full.starts_with(exe), "pytest {pytest} {config}: {full}");
        assert!(!full.contains("--cov-append"), "{full}");
        assert!(!full.contains("-n 0"), "{full}");

        std::fs::write(proj.join("tests/test_a.py"), "def test_b(): pass\n").unwrap();
        let append = run();
        assert!(append.starts_with(exe), "{append}");
        assert!(append.contains("--cov-append"), "{append}");
        assert_eq!(append.contains("-n 0"), by_rstest, "{append}");
    }
}

#[test]
fn the_use_hint_suggests_the_flag_only_when_run_would_not_find_the_database() {
    let root = Path::new("/repo/pkg");
    let config_dir = Path::new("/repo");
    let default_db = root.join(".coverage");
    let other = root.join("build/cov.db");
    let found = "`fermut run` will use it.";
    let hint = |db: &Path, wired| use_notice(db, wired, root, config_dir);

    assert_eq!(hint(&default_db, None), found);
    assert_eq!(hint(&default_db, Some(&default_db)), found);
    assert_eq!(hint(&other, Some(&other)), found);

    // Written somewhere `run` doesn't look, or the config names another file.
    let flag = hint(&other, None);
    assert!(flag.contains("fermut run --coverage "), "{flag}");
    assert!(flag.contains("coverage = \"pkg/build/cov.db\""), "{flag}");
    assert!(hint(&default_db, Some(&other)).contains("fermut run --coverage "));
}

/// What `coverage` would measure for a `--source` / `source_root` of `source`.
fn session_for(root: &Path, source: Option<&str>) -> Result<Session> {
    let opts = CoverageArgs {
        path: root.to_path_buf(),
        source: source.map(|s| root.join(s)),
        tests: vec![],
        full: false,
        output: None,
        python: None,
        pytest_args: vec![],
        runner: None,
        subprocess: false,
    };
    session(&opts, &LoadedConfig::load(root)?)
}

#[test]
fn a_single_file_source_measures_its_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src/tests")).unwrap();
    std::fs::write(root.join("src/mod.py"), "").unwrap();
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    std::fs::write(root.join("fermut.toml"), "source_root = \"src/mod.py\"\n").unwrap();
    for source in [None, Some("src/mod.py")] {
        let s = session_for(&root, source).unwrap();
        assert_eq!(s.source, root.join("src"));
        assert_eq!(s.tests, [root.join("src/tests")]);
        assert_eq!(s.db_path, root.join(".coverage"));
    }
}

#[test]
fn a_missing_source_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "").unwrap();
    let err = session_for(tmp.path(), Some("missing")).err().unwrap();
    assert!(err.to_string().contains("doesn't exist"), "{err:#}");
}
