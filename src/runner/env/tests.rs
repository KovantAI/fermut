use super::*;
use crate::config::IsolationMode;
use crate::runner::mirror::tests::fake_project;
use crate::runner::Mirror;

#[test]
fn hash_seed_is_pinned_unless_the_user_sets_one() {
    use super::{hash_seed_from, DEFAULT_HASH_SEED};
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

/// Parallel pytest sessions sharing one temp root race in its cleanup, a
/// false kill under `filterwarnings = error`; each mirror gets its own.
#[test]
fn mirror_commands_get_a_private_pytest_temp_root() {
    let (_tmp, _root, tests, _src) = fake_project();
    let a = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
    let b = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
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
    let a = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
    let b = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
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
    let m = Mirror::build(std::slice::from_ref(&tests), IsolationMode::Auto).unwrap();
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
