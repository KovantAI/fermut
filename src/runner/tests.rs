use super::{
    apply_patch, copy_dir_all, py_unicode_escape, replace_path, sanitize_python_env, shown_path,
    tail_lines, Mirror, PatchGuard, CHILD_ENV, SANITIZED_ENV_VARS,
};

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
            super::with_worker_mirror(&tests, IsolationMode::Copy, Some(py), |m| {
                if edit {
                    // Changed in the mirror, gone from the source: restore
                    // has nothing to copy back and fails.
                    std::fs::write(m.root.join("mod.py"), "x = 2").unwrap();
                    std::fs::remove_file(dir.join("mod.py")).unwrap();
                }
                Ok(m.root.clone())
            })
            .unwrap()
        };
        let first = run(true);
        assert!(!first.exists(), "the broken mirror was dropped");
        assert_ne!(run(false), first);
    })
    .join()
    .unwrap();
}

#[test]
fn hash_seed_is_pinned_unless_the_user_sets_one() {
    use crate::runner::{hash_seed_from, DEFAULT_HASH_SEED};
    use std::ffi::OsStr;
    assert_eq!(hash_seed_from(None), DEFAULT_HASH_SEED);
    assert_eq!(hash_seed_from(Some(OsStr::new(""))), DEFAULT_HASH_SEED);
    assert_eq!(hash_seed_from(Some(OsStr::new("123"))), "123");
    assert_eq!(hash_seed_from(Some(OsStr::new("random"))), "random");
}

#[test]
fn sanitize_python_env_removes_caller_overrides() {
    let mut cmd = std::process::Command::new("python");
    cmd.env("PYTEST_ADDOPTS", "-n auto");
    cmd.env("PYTHONPATH", "/mirror");
    sanitize_python_env(&mut cmd);
    let envs: std::collections::HashMap<_, _> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_owned())))
        .collect();
    // Every listed var is explicitly unset (`None`), not just left unset,
    // so it is stripped from the inherited parent environment too.
    for var in SANITIZED_ENV_VARS {
        assert_eq!(envs.get(*var), Some(&None), "{var} not removed");
    }
    // fermut's own pins are untouched.
    assert_eq!(
        envs.get("PYTHONPATH"),
        Some(&Some(std::ffi::OsString::from("/mirror")))
    );
    // Marked as a fermut child so `pytest --fermut` can't recurse.
    assert_eq!(
        envs.get(CHILD_ENV),
        Some(&Some(std::ffi::OsString::from("1")))
    );
}

#[test]
fn baseline_status_displays_its_verdict() {
    use super::BaselineStatus;
    let wall = std::time::Duration::ZERO;
    assert_eq!(BaselineStatus::Passed { wall }.to_string(), "passed");
    let output = String::new();
    assert_eq!(BaselineStatus::Failed { output }.to_string(), "failed");
}

#[cfg(unix)]
#[test]
fn baseline_run_reports_pass_fail_timeout_and_missing_runner() {
    use super::BaselineStatus;
    use super::{process_group::with_new_process_group, run_baseline_with_timeout};
    use std::time::Duration;
    let sh = |script: &str| {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", script]);
        with_new_process_group(&mut c);
        c
    };
    let secs = Duration::from_secs;

    let ok = run_baseline_with_timeout(sh("exit 0"), secs(30)).unwrap();
    assert!(matches!(ok, BaselineStatus::Passed { .. }), "{ok:?}");

    let red = run_baseline_with_timeout(sh("echo out; echo err >&2; exit 1"), secs(30));
    match red.unwrap() {
        BaselineStatus::Failed { output } => assert_eq!(output, "out\nerr"),
        other => panic!("{other:?}"),
    }

    let hung = run_baseline_with_timeout(sh("echo started; sleep 30"), secs(1));
    match hung.unwrap() {
        BaselineStatus::TimedOut { output } => {
            assert!(
                output.contains("exceeded --baseline-timeout (1s)"),
                "{output}"
            );
            assert!(output.ends_with("started"), "{output}");
        }
        other => panic!("{other:?}"),
    }

    let missing = std::process::Command::new("fermut-no-such-runner");
    let err = run_baseline_with_timeout(missing, secs(30)).unwrap_err();
    assert!(
        err.to_string()
            .contains("`fermut-no-such-runner` was not found"),
        "{err}"
    );
}

#[test]
fn tail_lines_keeps_all_when_under_limit() {
    let s = "a\nb\nc";
    assert_eq!(tail_lines(s, 40), "a\nb\nc");
}

#[test]
fn tail_lines_truncates_and_marks_elision() {
    let s = (1..=10)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let out = tail_lines(&s, 3);
    assert!(out.starts_with("… (7 earlier lines elided)\n"));
    assert!(out.ends_with("8\n9\n10"));
}
use crate::config::IsolationMode;
use crate::mutator::{Mutant, Operator};
use ruff_text_size::{TextRange, TextSize};
use std::fs;

fn make_mutant(file: std::path::PathBuf, start: u32, end: u32, repl: &str) -> Mutant {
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
fn fake_project() -> (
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
    let mirror = Mirror::build(&tests, IsolationMode::Hardlink).unwrap();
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
    let mirror = Mirror::build(&tests, IsolationMode::Copy).unwrap();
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
    let mirror = Mirror::build(&tests, IsolationMode::Copy).unwrap();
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
    let mirror = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    let mirrored = mirror.root.join("app.py");
    assert_eq!(fs::read(&mirrored).unwrap(), fs::read(&src).unwrap());
}

/// Parallel pytest sessions sharing one temp root race in its cleanup, a
/// false kill under `filterwarnings = error`; each mirror gets its own.
#[test]
fn mirror_commands_get_a_private_pytest_temp_root() {
    let (_tmp, _root, tests, _src) = fake_project();
    let a = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    let b = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    let mut cmd = std::process::Command::new("true");
    crate::runner::configure_mirror_cmd(&mut cmd, &a, true).unwrap();
    let env: std::collections::HashMap<_, _> = cmd.get_envs().collect();
    let root = env[std::ffi::OsStr::new("PYTEST_DEBUG_TEMPROOT")].unwrap();
    assert_eq!(std::path::Path::new(root), a.pytest_temproot);
    assert!(a.pytest_temproot.is_dir(), "pytest needs the root to exist");
    assert!(
        !a.pytest_temproot.starts_with(&a.root),
        "outside the project copy"
    );
    assert_ne!(a.pytest_temproot, b.pytest_temproot);
    // rstest's cache too: out of the copy, so no run changes it.
    let cache = std::path::Path::new(env[std::ffi::OsStr::new("RSTEST_CACHE")].unwrap());
    assert!(
        cache.is_absolute() && !cache.starts_with(&a.root),
        "{cache:?}"
    );
    let seed = env[std::ffi::OsStr::new("PYTHONHASHSEED")].unwrap();
    assert_eq!(
        seed,
        crate::runner::hash_seed().as_str(),
        "every run, one order"
    );
}

/// Tests creating app dirs under `~` race across workers (typer's
/// `get_app_dir`); each mirror gets its own home unless opted out.
#[test]
fn mirror_commands_get_a_private_home_unless_opted_out() {
    let (_tmp, _root, tests, _src) = fake_project();
    let a = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    let b = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    let env_of = |m: &Mirror, private: bool| {
        let mut cmd = std::process::Command::new("true");
        crate::runner::configure_mirror_cmd(&mut cmd, m, private).unwrap();
        cmd.get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
            .collect::<std::collections::HashMap<_, _>>()
    };
    let var = |env: &std::collections::HashMap<_, Option<std::ffi::OsString>>, k: &str| {
        env.get(std::ffi::OsStr::new(k)).cloned().flatten()
    };
    let on = env_of(&a, true);
    assert_eq!(var(&on, "HOME"), Some(a.home.clone().into()));
    assert!(a.home.is_dir() && !a.home.starts_with(&a.root));
    assert_eq!(
        var(&on, "XDG_CONFIG_HOME"),
        Some(a.home.join(".config").into())
    );
    assert_eq!(
        var(&on, "XDG_STATE_HOME"),
        Some(a.home.join(".local/state").into())
    );
    assert_eq!(
        var(&on, crate::runner::PRIVATE_HOME_ENV).as_deref(),
        Some(std::ffi::OsStr::new("1"))
    );
    assert_ne!(var(&on, "HOME"), var(&env_of(&b, true), "HOME"));
    let off = env_of(&a, false);
    assert_eq!(var(&off, "HOME"), None, "inherits the real home");
    assert_eq!(var(&off, crate::runner::PRIVATE_HOME_ENV), None);
}

#[test]
fn db_suffix_is_per_worker_after_the_users_own() {
    use super::db_suffix_from as f;
    assert_eq!(f(None, Some(2)).as_deref(), Some("fm2"));
    assert_eq!(f(Some("py313"), Some(0)).as_deref(), Some("py313_fm0"));
    assert_eq!(f(Some(""), Some(1)).as_deref(), Some("fm1"));
    assert_eq!(f(Some("py313"), None).as_deref(), Some("py313"));
    assert_eq!(f(None, None), None, "baseline: as a cold run");
}

/// Windows moves `USERPROFILE` and the AppData dirs too; elsewhere they
/// stay untouched.
#[test]
fn set_home_moves_windows_dirs_only_on_windows() {
    let home = std::path::Path::new("/h");
    let env_of = |windows: bool| {
        let mut cmd = std::process::Command::new("true");
        super::set_home(&mut cmd, home, windows);
        cmd.get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
            .collect::<std::collections::HashMap<_, _>>()
    };
    let win = env_of(true);
    let get = |k: &str| win.get(std::ffi::OsStr::new(k)).cloned().flatten();
    assert_eq!(get("HOME"), Some(home.into()));
    assert_eq!(get("USERPROFILE"), Some(home.into()));
    assert_eq!(get("APPDATA"), Some(home.join(r"AppData\Roaming").into()));
    assert_eq!(
        get("LOCALAPPDATA"),
        Some(home.join(r"AppData\Local").into())
    );
    let unix = env_of(false);
    for k in ["USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        assert!(!unix.contains_key(std::ffi::OsStr::new(k)), "{k} set");
    }
}

/// Python on Windows takes `~` from `USERPROFILE`, not `HOME`; the
/// private home must still be where `Path.home()` lands.
#[cfg(windows)]
#[test]
fn python_home_resolves_into_the_private_home_on_windows() {
    let Ok(py) = which::which("python") else {
        eprintln!("skipping: no python on PATH");
        return;
    };
    let (_tmp, _root, tests, _src) = fake_project();
    let m = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    let mut cmd = std::process::Command::new(py);
    cmd.args([
        "-c",
        "import os, pathlib; print(pathlib.Path.home()); print(os.path.expanduser('~'))",
    ]);
    crate::runner::configure_mirror_cmd(&mut cmd, &m, true).unwrap();
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let home = m.home.canonicalize().unwrap();
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        assert_eq!(
            std::path::Path::new(line).canonicalize().unwrap(),
            home,
            "`~` escaped the private home"
        );
    }
}

/// werkzeug parametrizes on absolute paths, so the recorded id carries the
/// project's path; in the mirror pytest names the same test with the
/// mirror's path. Ids go in rewritten and results come back mapped.
#[test]
fn node_ids_with_an_embedded_project_path_round_trip_through_the_mirror() {
    let (_tmp, root, tests, _src) = fake_project();
    let mirror = Mirror::build(&tests, IsolationMode::Auto).unwrap();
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
    let mirror = Mirror::build(&tests, IsolationMode::Auto).unwrap();
    assert_eq!(mirror.root, mirror.root.canonicalize().unwrap());
    assert!(mirror.tests.starts_with(&mirror.root));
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

#[test]
fn baseline_exit_status_decides_passed_or_failed() {
    use super::{run_baseline_with_timeout, BaselineStatus};
    let py = super::interpreter(None);
    let run = |code: &str| {
        let mut cmd = std::process::Command::new(&py);
        cmd.args(["-c", code]);
        run_baseline_with_timeout(cmd, std::time::Duration::from_secs(60)).unwrap()
    };
    if std::process::Command::new(&py)
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no Python on this box
    }
    assert!(matches!(run("pass"), BaselineStatus::Passed { .. }));
    match run("import sys; print('boom'); sys.exit(3)") {
        BaselineStatus::Failed { output } => assert!(output.contains("boom"), "{output}"),
        other => panic!("exit 3 must fail the baseline, got {other:?}"),
    }
}

/// A baseline that ran without the `__pycache__` the mutant mirrors get
/// would pass a package-listing test that every mutant run then fails.
#[test]
fn baseline_mirror_is_precompiled_like_worker_mirrors() {
    let py = super::interpreter(None);
    if std::process::Command::new(&py)
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no Python on this box
    }
    let (_tmp, root, tests, _src) = fake_project();
    fs::write(root.join("m.py"), "X = 1\n").unwrap();
    let mirror = super::build_baseline_mirror(&tests, IsolationMode::Copy, Some(&py)).unwrap();
    assert!(mirror.root.join("__pycache__").is_dir());
}

/// The stale-`.pyc` false survivor, against a precompiled mirror: a
/// same-size mutation with the original mtime would still validate a
/// timestamp `.pyc`, so Python would run the original bytecode. The
/// checked-hash `.pyc` from `precompile` must miss and compile the patch.
#[test]
fn precompiled_mirror_still_applies_same_size_same_mtime_mutation() {
    let py = super::interpreter(None);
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
    let mirror = Mirror::build(&tests, IsolationMode::Copy).unwrap();
    super::precompile(&mirror.root, &py);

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

/// The trait defaults are what test doubles and the unittest runner get:
/// no deselection, no learned kills or kill-sets, no single-test audit.
#[test]
fn runner_trait_defaults_are_inert() {
    use super::{BaselineStatus, Runner};
    use crate::report::MutantOutcome;
    struct Bare;
    impl Runner for Bare {
        fn run(&self, m: &std::sync::Arc<Mutant>) -> anyhow::Result<MutantOutcome> {
            Ok(MutantOutcome::killed(m.clone()))
        }
        fn baseline(&self) -> anyhow::Result<BaselineStatus> {
            Ok(BaselineStatus::Passed {
                wall: std::time::Duration::ZERO,
            })
        }
    }
    let mut r = Bare;
    let m = std::sync::Arc::new(make_mutant("a.py".into(), 0, 1, "y"));
    r.prepare(std::slice::from_ref(&m)).unwrap();
    r.set_timeout(std::time::Duration::from_secs(1));
    r.set_memory_cap(1 << 20);
    assert_eq!(r.baseline_deselection(), None);
    assert!(r.take_kill_records().is_empty());
    assert!(r.take_kill_sets().is_empty());
    assert!(r.audit(&m, "tests/test_a.py::test_a").unwrap().is_none());
}

#[test]
fn project_root_stops_at_any_marker_before_an_outer_pyproject() {
    // #76: a Django app with only `pytest.ini` (or tox.ini / setup.py /
    // a worktree's `.git` file) under a dir holding `pyproject.toml` used
    // to resolve to the outer dir and mirror the wrong tree.
    for marker in ["pytest.ini", ".pytest.ini", "tox.ini", "setup.py", ".git"] {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        let app = tmp.path().join("app");
        fs::create_dir_all(app.join("tests")).unwrap();
        fs::write(app.join(marker), "").unwrap();
        assert_eq!(
            super::find_project_root(&app.join("tests")),
            Some(app),
            "{marker}"
        );
    }
}

#[test]
fn mirror_without_project_marker_roots_at_the_tests_parent() {
    // No project marker anywhere up the temp path: the tests dir's
    // parent is the project.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join("app.py"), "x = 1\n").unwrap();
    if super::find_project_root(&root).is_some() {
        return; // a marker above the temp dir; nothing to test here
    }
    let mirror = Mirror::build(&root.join("tests"), IsolationMode::Copy).unwrap();
    assert_eq!(fs::read(mirror.root.join("app.py")).unwrap(), b"x = 1\n");
    assert!(mirror.tests.ends_with("tests"));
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
    drop(PatchGuard {
        path: path.clone(),
        original: Some(b"x = 1\n".to_vec()),
    });
    assert!(!path.exists());
}

#[test]
fn precompile_is_best_effort() {
    let (_tmp, root, _tests, _src) = fake_project();
    // An interpreter that exits non-zero, and one that can't be spawned.
    super::precompile(&root, std::path::Path::new("false"));
    super::precompile(&root, &root.join("no-such-python"));
    assert!(!root.join("__pycache__").exists());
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

#[cfg(unix)]
#[test]
fn baseline_spawn_failure_other_than_not_found_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("not-executable");
    fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    let err = super::run_baseline_with_timeout(
        std::process::Command::new(&script),
        std::time::Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("spawning baseline test process"),
        "{err}"
    );
}

#[test]
fn mirror_without_project_root_uses_the_tests_parent() {
    // No pyproject.toml/setup.cfg anywhere above: the tests dir's parent
    // is the project root.
    let tmp = tempfile::tempdir().unwrap();
    let tests = tmp.path().join("tests");
    fs::create_dir_all(&tests).unwrap();
    fs::write(tmp.path().join("app.py"), "x = 1\n").unwrap();
    if super::find_project_root(&tests).is_some() {
        return; // a project marker above the temp dir; can't test here
    }
    let mirror = Mirror::build(&tests, IsolationMode::Copy).unwrap();
    assert!(mirror.root.join("app.py").is_file());
    assert!(super::time_mirror_build(&tests, IsolationMode::Copy).is_ok());
}

#[test]
fn patch_guard_without_original_and_with_unwritable_path_does_not_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let gone = tmp.path().join("missing-dir").join("a.py");
    // Nothing to restore.
    drop(PatchGuard {
        path: gone.clone(),
        original: None,
    });
    // Both restore attempts fail (parent dir missing): logged, not raised.
    drop(PatchGuard {
        path: gone.clone(),
        original: Some(b"x = 1\n".to_vec()),
    });
    assert!(!gone.exists());
}

#[test]
fn precompile_failure_is_best_effort() {
    let tmp = tempfile::tempdir().unwrap();
    // `false` runs but exits non-zero: only costs the speedup.
    super::precompile(tmp.path(), std::path::Path::new("false"));
    assert!(!tmp.path().join("__pycache__").exists());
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
