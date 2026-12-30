use super::*;
use crate::config::IsolationMode;
use crate::mutator::{Mutant, Operator};
use ruff_text_size::{TextRange, TextSize};
use std::fs;

#[test]
fn a_mirror_that_cant_be_restored_is_rebuilt() {
    use crate::config::IsolationMode;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(dir.join("pyproject.toml"), "").unwrap();
    std::fs::write(dir.join("mod.py"), "x = 1").unwrap();
    let tests = dir.join("tests");
    // Precompiling is best effort; `true` skips it.
    let py = std::path::Path::new("true");
    // A fresh thread: the mirror is thread-local.
    std::thread::spawn(move || {
        let run = |edit: bool| {
            super::with_worker_mirror(
                std::slice::from_ref(&tests),
                IsolationMode::Copy,
                Some(py),
                |m| {
                    if edit {
                        // Changed in the mirror, gone from the source: restore
                        // has nothing to copy back and fails.
                        std::fs::write(m.root.join("mod.py"), "x = 2").unwrap();
                        std::fs::remove_file(dir.join("mod.py")).unwrap();
                    }
                    Ok(m.root.clone())
                },
            )
            .unwrap()
        };
        let first = run(true);
        assert!(!first.exists(), "the broken mirror was dropped");
        assert_ne!(run(false), first);
    })
    .join()
    .unwrap();
}

pub(crate) fn make_mutant(file: std::path::PathBuf, start: u32, end: u32, repl: &str) -> Mutant {
    Mutant {
        id: format!("test-{start}-{end}"),
        file,
        operator: Operator::ArithOpSwap,
        range: TextRange::new(TextSize::from(start), TextSize::from(end)),
        original: "1".into(),
        replacement: repl.to_string(),
        line: 1,
        stmt_line: 1,
        body_line: 0,
        key: String::new(),
        site: None,
    }
}

#[test]
fn copy_keeps_source_and_dotfiles_but_prunes_junk() {
    let src = tempfile::tempdir().unwrap();
    let s = src.path();

    // Source + config we must keep.
    fs::create_dir_all(s.join("src")).unwrap();
    fs::write(s.join("src/app.py"), "x = 1\n").unwrap();
    fs::write(s.join("pyproject.toml"), "[project]\n").unwrap();
    // Hidden *file* — tiny config that can affect tests; must be kept.
    fs::write(s.join(".env"), "K=v\n").unwrap();

    // Non-junk hidden dir — tests may run scripts from it; must be kept.
    fs::create_dir_all(s.join(".github/scripts")).unwrap();
    fs::write(s.join(".github/scripts/tool.py"), "x = 1\n").unwrap();

    // Named junk directories — the bulk of the junk; must be pruned.
    fs::create_dir_all(s.join(".git/objects")).unwrap();
    fs::write(s.join(".git/objects/big"), "junk").unwrap();
    fs::create_dir_all(s.join(".venv/lib")).unwrap();
    fs::write(s.join(".venv/lib/big"), "junk").unwrap();
    fs::create_dir_all(s.join(".claude")).unwrap();
    fs::write(s.join(".claude/state"), "junk").unwrap();

    // Gitignored dir — must be pruned (honored without a git checkout).
    fs::write(s.join(".gitignore"), "node_modules/\n").unwrap();
    fs::create_dir_all(s.join("node_modules/pkg")).unwrap();
    fs::write(s.join("node_modules/pkg/index.js"), "junk").unwrap();

    // Compiled bytecode — must be pruned. A stale `.pyc` that still
    // validates against a patched `.py` would mask the mutation and falsely
    // report it survived (regression guard for the pyjwt false-survivor bug).
    fs::create_dir_all(s.join("src/__pycache__")).unwrap();
    fs::write(s.join("src/__pycache__/app.cpython-313.pyc"), "stale").unwrap();
    fs::write(s.join("src/legacy.pyc"), "stale").unwrap();

    let dst = tempfile::tempdir().unwrap();
    let mirror = dst.path().join("mirror");
    copy_dir_all(s, &mirror, IsolationMode::Copy).unwrap();

    assert!(mirror.join("src/app.py").exists(), "source must be copied");
    assert!(
        !mirror.join("src/__pycache__").exists(),
        "__pycache__ must be pruned (stale bytecode masks mutations)"
    );
    assert!(
        !mirror.join("src/legacy.pyc").exists(),
        "stray .pyc must be pruned"
    );
    assert!(
        mirror.join("pyproject.toml").exists(),
        "config must be copied"
    );
    assert!(
        mirror.join(".env").exists(),
        "hidden config file must be kept"
    );
    assert!(
        mirror.join(".github/scripts/tool.py").exists(),
        "non-junk hidden dir must be kept"
    );
    assert!(!mirror.join(".git").exists(), "junk dir must be pruned");
    assert!(!mirror.join(".venv").exists(), "hidden dir must be pruned");
    assert!(
        !mirror.join(".claude").exists(),
        "hidden dir must be pruned"
    );
    assert!(
        !mirror.join("node_modules").exists(),
        "gitignored dir must be pruned"
    );
}

#[test]
fn patch_guard_restores_original_on_drop() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.py");
    fs::write(&file, b"x = 1\n").unwrap();

    {
        let _g = PatchGuard {
            path: file.clone(),
            original: Some(fs::read(&file).unwrap()),
        };
        fs::write(&file, b"x = 2\n").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"x = 2\n");
    }
    assert_eq!(fs::read(&file).unwrap(), b"x = 1\n");
}

#[test]
fn patch_guard_restores_after_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.py");
    fs::write(&file, b"orig\n").unwrap();

    let file_for_thread = file.clone();
    let _ = std::panic::catch_unwind(move || {
        let _g = PatchGuard {
            path: file_for_thread.clone(),
            original: Some(fs::read(&file_for_thread).unwrap()),
        };
        fs::write(&file_for_thread, b"patched\n").unwrap();
        panic!("boom");
    });
    assert_eq!(fs::read(&file).unwrap(), b"orig\n");
}

/// Build a fake project: pyproject.toml + a source file + tests dir.
/// Returns (project_root, tests_dir, source_file).
pub(crate) fn fake_project() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    fs::write(root.join("pyproject.toml"), "[project]\n").unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    let src = root.join("app.py");
    fs::write(&src, b"x = 1\n").unwrap();
    let tests = root.join("tests");
    (tmp, root, tests, src)
}

#[test]
fn hardlink_mode_preserves_source_when_patched() {
    let (_tmp, root, tests, src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Hardlink).unwrap();
    let mirrored_src = mirror.root.join("app.py");
    // Hardlink should share inode with the source.
    assert!(mirrored_src.exists());

    let m = make_mutant(src.clone(), 4, 5, "2");
    let _guard = apply_patch(&mirror, &m).unwrap();

    // Patched file in mirror reflects the mutation.
    assert_eq!(fs::read(&mirrored_src).unwrap(), b"x = 2\n");
    // Source must NOT have been touched.
    assert_eq!(
        fs::read(&src).unwrap(),
        b"x = 1\n",
        "source must stay untouched under hardlink isolation"
    );

    // Guard drop restores patched file in mirror.
    drop(_guard);
    assert_eq!(fs::read(&mirrored_src).unwrap(), b"x = 1\n");
    assert_eq!(fs::read(&src).unwrap(), b"x = 1\n");
    // Avoid unused warning on root.
    let _ = root;
}

#[cfg(unix)]
#[test]
fn patch_through_symlinked_path_lands_in_mirror_not_source() {
    // macOS `/var` -> `/private/var`: the mutant's path and the mirror's
    // project root name the same tree through different prefixes. The
    // patch must still hit the mirror, never the real source.
    let (_tmp, _root, tests, src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    let alias_dir = tempfile::tempdir().unwrap();
    let alias = alias_dir.path().join("alias");
    std::os::unix::fs::symlink(&mirror.project_root, &alias).unwrap();
    let mirrored_src = mirror.root.join("app.py");

    let m = make_mutant(alias.join("app.py"), 4, 5, "2");
    let guard = apply_patch(&mirror, &m).unwrap();
    assert_eq!(fs::read(&mirrored_src).unwrap(), b"x = 2\n");
    assert_eq!(
        fs::read(&src).unwrap(),
        b"x = 1\n",
        "source must stay untouched"
    );
    drop(guard);
    assert_eq!(fs::read(&mirrored_src).unwrap(), b"x = 1\n");
}

#[test]
fn patch_outside_project_root_is_refused() {
    let (_tmp, _root, tests, _src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    let other = tempfile::tempdir().unwrap();
    let outside = other.path().join("elsewhere.py");
    fs::write(&outside, b"x = 1\n").unwrap();

    let m = make_mutant(outside.clone(), 4, 5, "2");
    let err = apply_patch(&mirror, &m).err().expect("must refuse");
    assert!(format!("{err:#}").contains("outside the mirrored project root"));
    assert_eq!(fs::read(&outside).unwrap(), b"x = 1\n");
}

#[test]
fn auto_mode_mirror_contents_match_source() {
    let (_tmp, _root, tests, src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
    let mirrored = mirror.root.join("app.py");
    assert_eq!(fs::read(&mirrored).unwrap(), fs::read(&src).unwrap());
}

/// werkzeug parametrizes on absolute paths, so the recorded id carries the
/// project's path; in the mirror pytest names the same test with the
/// mirror's path. Ids go in rewritten and results come back mapped.
#[test]
fn node_ids_with_an_embedded_project_path_round_trip_through_the_mirror() {
    let (_tmp, root, tests, _src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
    let real = root.canonicalize().unwrap();
    let recorded = format!(
        "tests/test_f.py::test_dir[{}/tests/res-a.txt]",
        super::id_path(&real)
    );
    let in_mirror = mirror.id_into_mirror(&recorded);
    assert_eq!(
        in_mirror,
        format!(
            "tests/test_f.py::test_dir[{}/tests/res-a.txt]",
            super::id_path(&mirror.root)
        )
    );
    assert_eq!(
        mirror.text_from_mirror(&format!("FAILED {in_mirror} - boom")),
        format!("FAILED {recorded} - boom")
    );
    // Ids without the path, and the file part, are left alone.
    assert_eq!(
        mirror.id_into_mirror("tests/test_f.py::test_x[1]"),
        "tests/test_f.py::test_x[1]"
    );
    assert_eq!(mirror.id_into_mirror("-x"), "-x");
    // A sibling directory sharing the prefix is not the project.
    let sibling = format!(
        "tests/test_f.py::test_dir[{}2/a.txt]",
        super::id_path(&real)
    );
    assert_eq!(mirror.id_into_mirror(&sibling), sibling);
}

/// Only whole paths are mapped: not a sibling sharing the prefix, not a
/// relative path that happens to contain it.
#[test]
fn replace_path_maps_whole_paths_only() {
    let r = |t: &str| replace_path(t, "/app", "/m");
    assert_eq!(r("t::k[/app/x]"), "t::k[/m/x]");
    assert_eq!(r("t::k[1-/app/x]"), "t::k[1-/m/x]");
    assert_eq!(r("/app"), "/m");
    assert_eq!(
        r("t::k[fixtures/app/cfg.json]"),
        "t::k[fixtures/app/cfg.json]"
    );
    assert_eq!(r("t::k[/app2/x]"), "t::k[/app2/x]");
    assert_eq!(r("t::k[x/app]"), "t::k[x/app]");
}

#[test]
fn shown_path_drops_the_windows_verbatim_prefix() {
    let s = |p: &str| shown_path(std::path::Path::new(p));
    assert_eq!(s(r"\\?\C:\proj"), r"C:\proj");
    assert_eq!(s(r"\\?\UNC\host\share\proj"), r"\\host\share\proj");
    assert_eq!(s("/private/var/proj"), "/private/var/proj");
}

/// Node ids carry string params `unicode_escape`d, so the mapped paths
/// must be too (Windows separators, non-ASCII home dirs).
#[test]
fn id_paths_are_escaped_like_pytest_ids() {
    assert_eq!(py_unicode_escape(r"C:\proj"), r"C:\\proj");
    assert_eq!(py_unicode_escape("/Users/José"), r"/Users/Jos\xe9");
    assert_eq!(py_unicode_escape("a\tΩ😀"), r"a\t\u03a9\U0001f600");
    assert_eq!(py_unicode_escape("a\r\nb"), r"a\r\nb");
    assert_eq!(py_unicode_escape("/repo/x y'\""), "/repo/x y'\"");
    // Width switches at U+0100 and U+10000.
    assert_eq!(
        py_unicode_escape("\u{ff}\u{100}\u{ffff}\u{10000}"),
        r"\xff\u0100\uffff\U00010000"
    );
}

/// pytest prints test ids relative to its resolved cwd, so a mirror path
/// behind a symlink (macOS `/var`) would leak the temp dir into every id.
#[test]
fn mirror_paths_are_resolved() {
    let (_tmp, _root, tests, _src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
    assert_eq!(mirror.root, mirror.root.canonicalize().unwrap());
    assert!(mirror.tests[0].starts_with(&mirror.root));
}

#[test]
fn mirror_copies_gitignored_native_extensions_but_not_ignored_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("pkg")).unwrap();
    fs::create_dir_all(src.join("venv/lib")).unwrap();
    fs::write(src.join(".gitignore"), "*.so\nvenv/\n").unwrap();
    fs::write(src.join("pkg/_ext.cpython-313-darwin.so"), "elf").unwrap();
    fs::write(src.join("venv/lib/dep.so"), "elf").unwrap();
    let dst = tmp.path().join("dst");
    copy_dir_all(&src, &dst, IsolationMode::Copy).unwrap();
    assert!(dst.join("pkg/_ext.cpython-313-darwin.so").is_file());
    assert!(!dst.join("venv").exists());
}

/// flaskbb compiles `*.mo` catalogues into its package and gitignores
/// them; without them its translation test fails in the mirror only.
#[test]
fn mirror_copies_gitignored_files_inside_packages_only() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    for d in ["pkg/tr/de/LC_MESSAGES", "pkg/build", "tests"] {
        fs::create_dir_all(src.join(d)).unwrap();
    }
    fs::write(src.join(".gitignore"), "*.mo\n*.log\n*.pyc\nbuild/\n").unwrap();
    fs::write(src.join("pkg/__init__.py"), "").unwrap();
    fs::write(src.join("pkg/tr/de/LC_MESSAGES/m.po"), "po").unwrap();
    fs::write(src.join("pkg/tr/de/LC_MESSAGES/m.mo"), "mo").unwrap();
    fs::write(src.join("pkg/stale.pyc"), "pyc").unwrap();
    fs::write(src.join("pkg/build/out.mo"), "mo").unwrap();
    fs::write(src.join("run.log"), "log").unwrap();
    fs::write(src.join("tests/data.mo"), "mo").unwrap();
    let dst = tmp.path().join("dst");
    copy_dir_all(&src, &dst, IsolationMode::Copy).unwrap();
    assert!(dst.join("pkg/tr/de/LC_MESSAGES/m.mo").is_file());
    assert!(dst.join("pkg/tr/de/LC_MESSAGES/m.po").is_file());
    assert!(!dst.join("pkg/stale.pyc").exists());
    assert!(!dst.join("pkg/build").exists(), "ignored dir stays pruned");
    assert!(!dst.join("run.log").exists(), "root-level ignored file");
    assert!(!dst.join("tests/data.mo").exists(), "not inside a package");
}

/// black tracks `tests/data/.../dont_exclude/` although a nested `.gitignore`
/// lists it, and its tests read it. The cache key must see such a file too, or
/// an edit to it would serve stale verdicts.
#[test]
fn tracked_files_are_mirrored_and_hashed_even_when_gitignored() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    for d in ["tests/data/kept", "tests/data/local", "tests/data/.venv"] {
        fs::create_dir_all(src.join(d)).unwrap();
        fs::write(src.join(d).join("a.py"), "x = 1\n").unwrap();
    }
    fs::write(src.join("tests/data/kept/a.pyc"), "pyc").unwrap();
    fs::write(src.join("tests/data/.gitignore"), "kept/\nlocal/\n.venv/\n").unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(&src)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    let tree = || {
        crate::test_tree::TestTree::walk(&[src.join("tests")])
            .whole()
            .to_string()
    };
    let sources = || crate::util::fingerprint_tree(&src, &src);
    let before = tree();
    git(&["init", "-q"]);
    assert_eq!(tree(), before, "nothing tracked: the key stays the same");
    git(&["add", "-f", "tests/data/kept", "tests/data/.venv"]);

    let dst = tmp.path().join("dst");
    copy_dir_all(&src, &dst, IsolationMode::Copy).unwrap();
    assert!(dst.join("tests/data/kept/a.py").is_file());
    assert!(!dst.join("tests/data/kept/a.pyc").exists(), "bytecode");
    assert!(!dst.join("tests/data/local").exists(), "untracked");
    assert!(!dst.join("tests/data/.venv").exists(), "junk directory");

    let (tests, py) = (tree(), sources());
    assert_ne!(tests, before);
    assert!(py.contains_key("tests/data/kept/a.py"), "{py:?}");
    assert!(!py.contains_key("tests/data/local/a.py"), "{py:?}");
    fs::write(src.join("tests/data/kept/a.py"), "x = 2\n").unwrap();
    assert_ne!(tree(), tests);
    assert_ne!(sources(), py);

    // Several tests paths: only files under them count, not the rest of the
    // directory they share.
    fs::create_dir_all(src.join("more_tests")).unwrap();
    let both = || {
        crate::test_tree::TestTree::walk(&[src.join("tests"), src.join("more_tests")])
            .whole()
            .to_string()
    };
    let before = both();
    fs::write(src.join(".gitignore"), "gen.py\n").unwrap();
    fs::write(src.join("gen.py"), "x = 1\n").unwrap();
    git(&["add", "-f", "gen.py"]);
    assert_eq!(both(), before, "outside the tests paths");
    fs::write(src.join("tests/data/kept/a.py"), "x = 3\n").unwrap();
    assert_ne!(both(), before);

    // Tracked but deleted from the working tree.
    fs::remove_file(src.join("tests/data/kept/a.py")).unwrap();
    copy_dir_all(&src, &tmp.path().join("dst2"), IsolationMode::Copy).unwrap();
}

/// A baseline that ran without the `__pycache__` the mutant mirrors get
/// would pass a package-listing test that every mutant run then fails.
#[test]
fn baseline_mirror_is_precompiled_like_worker_mirrors() {
    let py = crate::runner::interpreter(None);
    if std::process::Command::new(&py)
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no Python on this box
    }
    let (_tmp, root, tests, _src) = fake_project();
    fs::write(root.join("m.py"), "X = 1\n").unwrap();
    let mirror =
        super::build_baseline_mirror(std::slice::from_ref(&tests), IsolationMode::Copy, Some(&py))
            .unwrap();
    assert!(mirror.root.join("__pycache__").is_dir());
}

/// black lists `tests/data` and treats every entry as a test case, so
/// `precompile` must not add a `__pycache__` there. Packages keep theirs.
#[test]
fn precompile_leaves_no_pycache_in_test_data_dirs() {
    let py = crate::runner::interpreter(None);
    if std::process::Command::new(&py)
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no Python on this box
    }
    let (_tmp, root, tests, _src) = fake_project();
    for dir in ["tests/data/cases", "tests/helpers", "app_pkg"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("m.py"), "X = 1\n").unwrap();
    }
    fs::write(tests.join("test_app.py"), "def test_x(): pass\n").unwrap();
    fs::write(root.join("tests/helpers/__init__.py"), "").unwrap();

    // The tests path as a directory and as a single file.
    for tests in [tests.clone(), tests.join("test_app.py")] {
        let mirror =
            super::build_baseline_mirror(&[tests], IsolationMode::Copy, Some(&py)).unwrap();
        let cached = |dir: &str| mirror.root.join(dir).join("__pycache__").is_dir();
        assert!(!cached("tests/data/cases"));
        assert!(!cached("tests"));
        assert!(cached("tests/helpers"), "a package under tests");
        assert!(cached("app_pkg"), "source, even without __init__.py");
        assert!(mirror.root.join("tests/data/cases/m.py").is_file());
    }
}

/// The stale-`.pyc` false survivor, against a precompiled mirror: a
/// same-size mutation with the original mtime would still validate a
/// timestamp `.pyc`, so Python would run the original bytecode. The
/// checked-hash `.pyc` from `precompile` must miss and compile the patch.
#[test]
fn precompiled_mirror_still_applies_same_size_same_mtime_mutation() {
    let py = crate::runner::interpreter(None);
    if std::process::Command::new(&py)
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no Python on this box
    }
    let (_tmp, root, tests, _src) = fake_project();
    let module = root.join("m.py");
    fs::write(&module, "def f(a, b):\n    return a < b\n").unwrap();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    super::precompile(&mirror, &py);

    let pyc = fs::read_dir(mirror.root.join("__pycache__"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("m."))
        .expect("precompile wrote m's .pyc");
    let header = fs::read(&pyc).unwrap();
    assert_eq!(header[4..8], [3, 0, 0, 0], "flags must be checked-hash");

    let target = mirror.root.join("m.py");
    let mtime = fs::metadata(&target).unwrap().modified().unwrap();
    let f_of_1_2 = || {
        std::process::Command::new(&py)
            .args(["-c", "import sys, m; sys.exit(0 if m.f(1, 2) else 1)"])
            .current_dir(&mirror.root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .status()
            .unwrap()
            .code()
    };
    {
        let _guard = apply_patch(&mirror, &make_mutant(module, 26, 27, ">")).unwrap();
        fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(
            f_of_1_2(),
            Some(1),
            "mutation must apply, not the cached original"
        );
    }
    assert_eq!(f_of_1_2(), Some(0), "restored original runs from its .pyc");
}

#[test]
fn mirror_without_project_marker_roots_at_the_tests_parent() {
    // No project marker anywhere up the temp path: the tests dir's
    // parent is the project.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join("app.py"), "x = 1\n").unwrap();
    if crate::util::project_root(&root).is_some() {
        return; // a marker above the temp dir; nothing to test here
    }
    let mirror = Mirror::build(&[root.join("tests")], IsolationMode::Copy).unwrap();
    assert_eq!(fs::read(mirror.root.join("app.py")).unwrap(), b"x = 1\n");
    assert!(mirror.tests[0].ends_with("tests"));
}

#[test]
fn time_mirror_build_builds_and_drops_the_mirror() {
    let (_tmp, _root, tests, _src) = fake_project();
    let elapsed = super::time_mirror_build(&tests, IsolationMode::Copy).unwrap();
    assert!(elapsed > std::time::Duration::ZERO);
}

#[test]
fn patch_guard_restore_failure_does_not_panic() {
    // The mirror file's directory is gone: both restore attempts fail and
    // drop only logs (a panic in drop during unwinding would abort).
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gone/app.py");
    let log = crate::util::logged(|| {
        drop(PatchGuard {
            path: path.clone(),
            original: Some(b"x = 1\n".to_vec()),
        })
    });
    assert!(!path.exists());
    assert!(log.contains("failed to restore mirror file"), "{log}");
    assert!(log.contains("app.py"), "{log}");
}

#[test]
fn precompile_is_best_effort() {
    let (_tmp, root, tests, _src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    // An interpreter that exits non-zero, and one that can't be spawned.
    let log = crate::util::logged(|| {
        super::precompile(&mirror, std::path::Path::new("false"));
        super::precompile(&mirror, &root.join("no-such-python"));
    });
    assert!(!mirror.root.join("__pycache__").exists());
    assert!(log.contains("compileall exited"), "{log}");
    assert!(log.contains("can't run"), "{log}");
}

#[test]
fn patch_of_a_missing_or_non_utf8_mirror_file_errors() {
    let (_tmp, root, tests, src) = fake_project();
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    let rel = src.strip_prefix(&root).unwrap();
    let in_mirror = mirror.root.join(rel);

    fs::write(&in_mirror, b"\xff\xfe").unwrap();
    let err = apply_patch(&mirror, &make_mutant(src.clone(), 0, 1, "x"))
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("not utf8"), "{err:#}");

    fs::remove_file(&in_mirror).unwrap();
    let err = apply_patch(&mirror, &make_mutant(src, 0, 1, "x"))
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("reading mirror file"),
        "{err:#}"
    );
}

#[test]
fn clone_file_error_names_both_paths_and_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("missing.py");
    let dst = tmp.path().join("out.py");
    for mode in [IsolationMode::Copy, IsolationMode::Hardlink] {
        let err = super::clone_file(&src, &dst, mode).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("missing.py -> "), "{msg}");
        assert!(msg.contains(&format!("(mode={mode})")), "{msg}");
    }
}

#[test]
fn mirror_without_project_root_uses_the_tests_parent() {
    // No pyproject.toml/setup.cfg anywhere above: the tests dir's parent
    // is the project root.
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    fs::create_dir_all(&tests).unwrap();
    fs::write(tmp.path().join("app.py"), "x = 1\n").unwrap();
    if crate::util::project_root(&tests).is_some() {
        return; // a project marker above the temp dir; can't test here
    }
    let mirror = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
    assert!(mirror.root.join("app.py").is_file());
    assert!(super::time_mirror_build(&tests, IsolationMode::Copy).is_ok());
}

#[test]
fn patch_guard_without_original_does_not_touch_the_path() {
    let tmp = tempfile::tempdir().unwrap();
    let gone = tmp.path().join("missing-dir").join("a.py");
    // Nothing to restore.
    drop(PatchGuard {
        path: gone.clone(),
        original: None,
    });
    assert!(!gone.exists());
}

#[test]
fn copy_dir_all_reports_a_file_it_cannot_materialize() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    fs::write(src.path().join("a.py"), "x = 1\n").unwrap();
    // A directory squatting on the target path makes the copy fail while
    // the source still exists: that's a real error, not a mid-walk delete.
    fs::create_dir_all(dst.path().join("a.py")).unwrap();
    let err = copy_dir_all(src.path(), dst.path(), IsolationMode::Copy).unwrap_err();
    assert!(format!("{err:#}").contains("materializing"), "{err:#}");
}
