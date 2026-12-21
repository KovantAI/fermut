//! Python interpreter discovery for the pytest runner.
//!
//! fermut historically spawned a bare `pytest` resolved from `PATH`. That
//! breaks in environments that won't let you put the venv's `bin/` on PATH
//! (locked-down agent sandboxes, some CI), and is ambiguous when several
//! interpreters are around. `--python` (or the `python` config key) lets the
//! caller name an interpreter or a virtualenv; fermut then invokes
//! `<python> -m pytest` with an absolute interpreter, no PATH dependency.
//!
//! Discovery is deliberately lightweight — venvs only, no version grammar or
//! managed-toolchain scan (cf. rstest's richer resolver). The rule: only
//! surface an interpreter that almost certainly has `pytest` installed, so an
//! auto-picked one won't fail under `-m pytest`. A bare system `python3` may
//! lack pytest, so it's left to the existing `pytest`-on-PATH fallback
//! (`resolve_python` returns `None`).

use std::path::{Path, PathBuf};

/// Resolve the interpreter to run pytest with, or `None` to fall back to a
/// bare `pytest` on `PATH` (the historical behavior).
///
/// `explicit` is the `--python` value / `python` config key: either an
/// interpreter path or a virtualenv directory. It is **authoritative** — once
/// given, we resolve it (a venv dir maps to its interpreter) and return it
/// even if it looks wrong, so a typo surfaces as a clear spawn error instead
/// of a silent fallback to a different interpreter.
///
/// Without `explicit`, discover a virtualenv whose interpreter is very likely
/// to have pytest: the active `VIRTUAL_ENV`, then a `.venv` found walking up
/// from `scope` (stopping at a repo root). Returns `None` when none is found.
pub fn resolve_python(scope: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(resolve_explicit(p));
    }
    if let Some(venv) = std::env::var_os("VIRTUAL_ENV") {
        if let Some(py) = venv_python(Path::new(&venv)) {
            return Some(py);
        }
    }
    discover_dot_venv(scope)
}

/// Resolve an executable `name` (e.g. `ty`, `ruff`) to an absolute path,
/// preferring the project's virtualenv `bin/` — derived from `scope` via
/// [`resolve_python`] — and falling back to the ambient `PATH`.
///
/// This is the single tool-resolution used by both the filter runners
/// (`filter::ty`, `filter::ruff`) and `fermut doctor`, so doctor's verdict
/// ("ty ok") matches what a real run resolves. Previously the filters shelled
/// out to `which <name>` (searching ambient PATH only) while doctor prepended
/// the venv `bin/`, so doctor could report a tool present that the run then
/// failed to find. It also fixes Windows, where there is no `which` binary —
/// the `which` crate handles `.exe`/`PATHEXT` and the platform PATH split.
pub fn resolve_tool(name: &str, scope: &Path) -> Option<PathBuf> {
    let venv_bin = resolve_python(scope, None)
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    resolve_tool_in(name, venv_bin.as_deref())
}

/// Env-free core of [`resolve_tool`]: search `venv_bin` (when given) ahead of
/// the ambient `PATH`. Split out so the precedence is unit-testable without
/// mutating process-global `VIRTUAL_ENV`/`PATH`.
fn resolve_tool_in(name: &str, venv_bin: Option<&Path>) -> Option<PathBuf> {
    let ambient = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(bin) = venv_bin {
        dirs.push(bin.to_path_buf());
    }
    dirs.extend(std::env::split_paths(&ambient));
    let search = std::env::join_paths(dirs).ok()?;
    let cwd = std::env::current_dir().ok()?;
    which::which_in(name, Some(search), cwd).ok()
}

/// Walk up from `scope` looking for a `.venv` interpreter, stopping at the
/// repo root so we never reach a `.venv` outside the project. Env-free, so
/// it's unit-testable without touching `VIRTUAL_ENV`.
fn discover_dot_venv(scope: &Path) -> Option<PathBuf> {
    for dir in scope.ancestors() {
        if let Some(py) = venv_python(&dir.join(".venv")) {
            return Some(py);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// Map an explicit `--python` value to an interpreter path. A virtualenv
/// directory resolves to its interpreter; anything else is taken verbatim.
/// A relative path that exists (e.g. `--python .venv`) is anchored to the cwd
/// first: the runner spawns from the mirror, where a relative path would
/// resolve elsewhere. Bare names like `python3.12` don't exist in the cwd and
/// stay as-is for a PATH lookup.
fn resolve_explicit(p: &Path) -> PathBuf {
    let p = match std::env::current_dir() {
        Ok(cwd) if p.is_relative() && p.exists() => cwd.join(p),
        _ => p.to_path_buf(),
    };
    venv_python(&p).unwrap_or(p)
}

/// `<venv>/bin/python[3]` (unix) or `<venv>/Scripts/python.exe` (Windows), if
/// it exists. `None` when `venv` isn't a virtualenv (or doesn't exist).
fn venv_python(venv: &Path) -> Option<PathBuf> {
    for rel in ["bin/python", "bin/python3", "Scripts/python.exe"] {
        let p = venv.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Program to invoke `<interp> -m <module>` with for contexts that have no
/// console-script equivalent — `unittest` and `coverage`. Unlike
/// [`resolve_python`] (which returns `None` to signal the bare-`pytest`-on-PATH
/// fallback), this ALWAYS yields something to spawn.
///
/// `explicit` is an already-resolved interpreter (typically the output of
/// [`resolve_python`], i.e. `--python` / the `python` key / an auto-discovered
/// venv). When `None`, probe `PATH` for `python3` then `python` — so a
/// `python3`-only system (no bare `python`) still works — and fall back to
/// `python3` when neither is found, so a genuine missing-interpreter faceplant
/// names a real program instead of a stale hardcoded `python`.
pub fn interpreter(explicit: Option<&Path>) -> PathBuf {
    interpreter_in(explicit, std::env::var_os("PATH").as_deref())
}

/// [`interpreter`] with `PATH` injected, so the probe is unit-testable without
/// mutating the process-global environment (which would race other tests).
fn interpreter_in(explicit: Option<&Path>, path: Option<&std::ffi::OsStr>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    for name in ["python3", "python"] {
        if program_on_path(name, path) {
            return PathBuf::from(name);
        }
    }
    PathBuf::from("python3")
}

/// Whether `name` resolves to an executable file on `path` (a `PATH`-style
/// value). On Windows also accepts a `.exe` sibling. Read-only.
fn program_on_path(name: &str, path: Option<&std::ffi::OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    std::env::split_paths(&path)
        // An empty PATH element means "current directory" in shell lore. Probing
        // it would make interpreter discovery depend on the process CWD — a
        // stray `./python3` file would masquerade as the interpreter — so skip
        // empty elements and consider only real directories.
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| {
            let candidate = dir.join(name);
            is_executable_file(&candidate) || is_executable_file(&candidate.with_extension("exe"))
        })
}

/// `program` as a path that still names the same file after the runner
/// changes into the mirror. A bare name is looked up on `PATH` here, because
/// the child resolves it only after `current_dir`, against the mirror, so a
/// relative `PATH` entry (`../venv/bin`) would miss. A name not found is
/// returned as-is for the spawn to report.
pub(crate) fn absolute_program(program: &Path) -> PathBuf {
    match std::env::current_dir() {
        Ok(cwd) => absolute_program_in(program, std::env::var_os("PATH").as_deref(), &cwd),
        Err(_) => program.to_path_buf(),
    }
}

fn absolute_program_in(program: &Path, path: Option<&std::ffi::OsStr>, cwd: &Path) -> PathBuf {
    if program.is_absolute() {
        return program.to_path_buf();
    }
    if program.components().count() > 1 {
        return cwd.join(program);
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| {
            let c = cwd.join(dir).join(program);
            let exe = c.with_extension("exe");
            [c, exe]
        })
        .find(|c| is_executable_file(c))
        .unwrap_or_else(|| program.to_path_buf())
}

/// Whether `path` is a regular file that is actually runnable: on Unix it must
/// carry an executable bit (matching `which` semantics, so a non-executable
/// file named `python3` on PATH isn't mistaken for an interpreter); on other
/// platforms existence as a file suffices.
fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The interpreter `cfg`'s runner runs the tests on.
pub(crate) fn run_interpreter(cfg: &crate::config::Config) -> PathBuf {
    use crate::config::RunnerKind;
    match cfg.exec.runner {
        RunnerKind::Pytest => pytest_interpreter(cfg.exec.python.as_deref()),
        RunnerKind::Rstest => {
            rstest_interpreter(cfg.exec.python.as_deref()).unwrap_or_else(|| interpreter(None))
        }
        RunnerKind::Unittest => interpreter(cfg.exec.python.as_deref()),
    }
}

/// The interpreter the spawn path's pytest runs on: `--python` when given,
/// else the one in the shebang of the `pytest` the spawn path would find on
/// `PATH` (a different interpreter may not even have pytest installed).
pub(crate) fn pytest_interpreter(python: Option<&Path>) -> PathBuf {
    if let Some(p) = python {
        return p.to_path_buf();
    }
    which::which("pytest")
        .ok()
        .and_then(|script| std::fs::read(script).ok())
        .and_then(|bytes| shebang_interpreter(&bytes))
        .unwrap_or_else(|| interpreter(None))
}

/// The interpreter rstest runs the suite on: the `python` beside the
/// `rstest` binary fermut launches (beside `python` when there is one there,
/// else the one on `PATH`; see `pytest::framework_command`). rstest is a
/// native binary, so there's no shebang to read, and it needs its worker
/// installed in the interpreter it runs. `python` when there's none.
pub(crate) fn rstest_interpreter(python: Option<&Path>) -> Option<PathBuf> {
    rstest_interpreter_in(python, std::env::var_os("PATH").as_deref())
}

fn rstest_interpreter_in(python: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let exe = |dir: &Path, name: &str| {
        dir.join(name)
            .with_extension(std::env::consts::EXE_EXTENSION)
    };
    let beside = python
        .and_then(Path::parent)
        .map(|d| exe(d, "rstest"))
        .filter(|p| p.is_file());
    let rstest = beside.or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        which::which_in("rstest", path, cwd).ok()
    });
    rstest
        .and_then(|r| Some(exe(r.parent()?, "python")))
        .filter(|py| is_executable_file(py))
        .or_else(|| python.map(Path::to_path_buf))
}

/// A stable name for interpreter `p`, for cache keys: the canonical directory
/// it sits in plus the canonical file it resolves to. The directory keeps two
/// venvs on the same base Python apart (their `bin/python` symlinks resolve
/// to the same file); the file makes `bin/python` and `bin/python3.13`, or
/// `x/../.venv` and `.venv`, one interpreter. Unresolvable parts fall back to
/// the path as given. Parts under the project `root` (a repo-local `.venv`)
/// are written relative to it, so another checkout of the repo with its own
/// `.venv` shares the cache.
pub(crate) fn interpreter_identity(p: &Path, root: &Path) -> String {
    let abs = absolute_program(p);
    let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
    let rel = |q: PathBuf| q.strip_prefix(root).map(Path::to_path_buf).unwrap_or(q);
    let dir = abs.parent().map(canon).unwrap_or_default();
    format!("{}|{}", rel(dir).display(), rel(canon(&abs)).display())
}

/// `/path/to/python` from a `#!/path/to/python` first line, when it exists.
/// pip writes a `#!/bin/sh` trampoline instead for very long paths; that and
/// `#!/usr/bin/env python3` (no single interpreter path) give `None`.
fn shebang_interpreter(script: &[u8]) -> Option<PathBuf> {
    let first = script.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(first.strip_prefix(b"#!")?).ok()?.trim();
    let path = PathBuf::from(line.split_whitespace().next()?);
    let name = path.file_name()?.to_string_lossy();
    (name.starts_with("python") && path.is_file()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn interpreter_identity_merges_spellings_and_keeps_venvs_apart() {
        let d = tmp("identity");
        fs::create_dir_all(d.join("base")).unwrap();
        fs::write(d.join("base/python3.13"), "").unwrap();
        for venv in ["a", "b"] {
            let bin = d.join(venv).join("bin");
            fs::create_dir_all(&bin).unwrap();
            std::os::unix::fs::symlink(d.join("base/python3.13"), bin.join("python3.13")).unwrap();
            std::os::unix::fs::symlink("python3.13", bin.join("python")).unwrap();
        }
        let id = |p: &str| interpreter_identity(&d.join(p), Path::new("/no/root"));
        let a = id("a/bin/python");
        assert_eq!(a, id("a/bin/python3.13"));
        assert_eq!(a, id("b/../a/bin/python"));
        assert_ne!(a, id("b/bin/python"));
        // A venv inside the project root reads the same from any checkout.
        let d = d.canonicalize().unwrap();
        assert_eq!(
            interpreter_identity(&d.join("a/bin/python"), &d.join("a")),
            interpreter_identity(&d.join("b/bin/python"), &d.join("b")),
        );
        let _ = fs::remove_dir_all(&d);
    }

    fn tmp(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fermut-py-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn make_venv(dir: &Path) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let py = bin.join("python");
        fs::write(&py, "").unwrap();
        py
    }

    #[test]
    fn explicit_interpreter_path_passthrough() {
        // A path that isn't a venv dir is taken verbatim — even if absent, so
        // the spawn error names it.
        let p = Path::new("/opt/py/bin/python3.12");
        assert_eq!(
            resolve_python(Path::new("/scope"), Some(p)),
            Some(p.to_path_buf())
        );
    }

    #[test]
    fn explicit_venv_dir_resolves_to_interpreter() {
        let root = tmp("explicit-venv");
        let venv = root.join("myenv");
        let py = make_venv(&venv);
        assert_eq!(resolve_python(&root, Some(&venv)), Some(py));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn explicit_relative_venv_dir_is_anchored_to_cwd() {
        // `--python .venv` must survive the runner spawning from the mirror.
        let rel = PathBuf::from(format!(".fermut-py-rel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&rel);
        make_venv(&rel);
        let got = resolve_python(Path::new("/scope"), Some(&rel)).unwrap();
        assert!(got.is_absolute(), "{got:?}");
        assert_eq!(
            got,
            std::env::current_dir()
                .unwrap()
                .join(&rel)
                .join("bin/python")
        );
        fs::remove_dir_all(&rel).unwrap();
    }

    #[test]
    fn discovers_dot_venv_walking_up_and_stops_at_repo_root() {
        let root = tmp("walk");
        let repo = root.join("repo");
        let nested = repo.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        let py = make_venv(&repo.join(".venv"));
        // A .venv above the repo root must NOT be reached.
        make_venv(&root.join(".venv"));

        assert_eq!(discover_dot_venv(&nested), Some(py));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dot_venv_walk_stops_at_repo_root_returns_none() {
        let root = tmp("walk-none");
        let repo = root.join("repo");
        let nested = repo.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        // Only a .venv ABOVE the repo root exists — the walk must stop at .git
        // and never reach it.
        make_venv(&root.join(".venv"));

        assert_eq!(discover_dot_venv(&nested), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn interpreter_explicit_passthrough() {
        // An explicit resolved interpreter is used verbatim — never PATH-probed.
        let p = Path::new("/opt/py/bin/python3.12");
        assert_eq!(interpreter(Some(p)), p.to_path_buf());
    }

    #[test]
    fn interpreter_probes_path_and_finds_python3() {
        // A PATH dir holding only `python3` (the `python3`-only system) must
        // resolve to `python3`, not the stale hardcoded `python`.
        let root = tmp("interp-py3");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        make_exe(&bin.join("python3"));
        let path = std::ffi::OsString::from(&bin);
        assert_eq!(interpreter_in(None, Some(&path)), PathBuf::from("python3"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn absolute_program_resolves_relative_path_entries_against_cwd() {
        let root = tmp("abs-prog");
        let bin = root.join("venv/bin");
        fs::create_dir_all(&bin).unwrap();
        make_exe(&bin.join("pytest"));
        let cwd = root.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let path = std::ffi::OsString::from("../venv/bin");
        let found = absolute_program_in(Path::new("pytest"), Some(&path), &cwd);
        assert_eq!(found, cwd.join("../venv/bin/pytest"));
        assert!(found.is_absolute());
        // Not found → unchanged, so the spawn error still names it.
        let none = absolute_program_in(Path::new("nope"), Some(&path), &cwd);
        assert_eq!(none, PathBuf::from("nope"));
        // A relative path with a separator is anchored to cwd; absolute passes.
        assert_eq!(
            absolute_program_in(Path::new("x/python"), None, &cwd),
            cwd.join("x/python")
        );
        assert_eq!(absolute_program_in(&bin, None, &cwd), bin);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Write an executable file at `path` (0o755 on Unix so `which` accepts it).
    fn make_exe(path: &Path) {
        fs::write(path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn resolve_tool_prefers_venv_bin_over_path() {
        let root = tmp("resolve-venv-first");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // On Windows `which` needs the executable extension.
        let exe = if cfg!(windows) {
            "faketool.exe"
        } else {
            "faketool"
        };
        let tool = bin.join(exe);
        make_exe(&tool);

        assert_eq!(resolve_tool_in("faketool", Some(&bin)), Some(tool));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn interpreter_prefers_python3_over_python() {
        // Both present → `python3` wins (probe order), so we never regress to a
        // Python-2 `python` on a mixed system.
        let root = tmp("interp-both");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        make_exe(&bin.join("python"));
        make_exe(&bin.join("python3"));
        let path = std::ffi::OsString::from(&bin);
        assert_eq!(interpreter_in(None, Some(&path)), PathBuf::from("python3"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn interpreter_falls_back_to_python3_when_none_on_path() {
        // Neither program on PATH → `python3` so the spawn error names a real
        // program rather than silently doing nothing.
        assert_eq!(
            interpreter_in(None, Some(std::ffi::OsStr::new(""))),
            PathBuf::from("python3")
        );
        assert_eq!(interpreter_in(None, None), PathBuf::from("python3"));
    }

    /// Regression (review #1): a non-executable file named `python`/`python3` on
    /// PATH must NOT be treated as an interpreter — otherwise the spawn later
    /// faceplants with `permission denied` instead of falling through. Unix-only
    /// because the exec bit is meaningless on other platforms.
    #[test]
    #[cfg(unix)]
    fn interpreter_requires_executable_bit() {
        let root = tmp("interp-execbit");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let py = bin.join("python");
        fs::write(&py, "").unwrap(); // present but NOT executable
        let path = std::ffi::OsString::from(&bin);
        // Non-exec `python`, no `python3` → nothing matches → fallback `python3`.
        assert_eq!(interpreter_in(None, Some(&path)), PathBuf::from("python3"));
        // Flip the exec bit → `python` is now a runnable match.
        make_exe(&py);
        assert_eq!(interpreter_in(None, Some(&path)), PathBuf::from("python"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn rstest_runs_on_the_python_beside_it() {
        let root = tmp("rstest-interp");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let rstest = bin.join("rstest");
        fs::write(&rstest, "").unwrap();
        make_exe(&rstest);
        let path = std::ffi::OsString::from(&bin);
        assert_eq!(rstest_interpreter_in(None, Some(&path)), None);
        let py = bin.join("python");
        fs::write(&py, "").unwrap();
        make_exe(&py);
        assert_eq!(rstest_interpreter_in(None, Some(&path)), Some(py.clone()));
        // A project venv without rstest: rstest from PATH, and its python.
        let venv = root.join("venv/bin");
        fs::create_dir_all(&venv).unwrap();
        let project = venv.join("python");
        fs::write(&project, "").unwrap();
        make_exe(&project);
        assert_eq!(rstest_interpreter_in(Some(&project), Some(&path)), Some(py));
        // rstest in the project venv: that one.
        fs::write(venv.join("rstest"), "").unwrap();
        assert_eq!(
            rstest_interpreter_in(Some(&project), Some(&path)),
            Some(project.clone())
        );
        // No rstest anywhere: the configured interpreter stands.
        let empty = std::ffi::OsString::from(root.join("nowhere"));
        fs::remove_file(venv.join("rstest")).unwrap();
        assert_eq!(
            rstest_interpreter_in(Some(&project), Some(&empty)),
            Some(project)
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// Regression (review #2): an empty PATH element (shell lore's "current
    /// directory") must be skipped, so interpreter discovery never depends on
    /// the process CWD. A PATH of only empty elements matches nothing and falls
    /// back — even though `dir.join("python3")` for an empty dir is the relative
    /// `python3`, which `is_file()` would resolve against CWD if not filtered.
    #[test]
    fn interpreter_skips_empty_path_elements() {
        // Bare empty string, and a leading/trailing/interior empty element.
        for raw in ["", ":", "::"] {
            assert_eq!(
                interpreter_in(None, Some(std::ffi::OsStr::new(raw))),
                PathBuf::from("python3"),
                "empty PATH elements in {raw:?} must not be probed"
            );
        }
        // And an empty element next to a real bin still finds the real one —
        // the empty element neither short-circuits nor panics the walk.
        let root = tmp("interp-empty-plus-real");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        make_exe(&bin.join("python3"));
        // Build `<empty>{sep}<bin>` with the platform's PATH separator.
        let path = std::env::join_paths([std::path::PathBuf::new(), bin.clone()]).unwrap();
        assert_eq!(interpreter_in(None, Some(&path)), PathBuf::from("python3"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_tool_missing_returns_none() {
        // A name that exists in neither the (empty) venv bin nor PATH.
        let root = tmp("resolve-missing");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();

        assert_eq!(
            resolve_tool_in("fermut-nonexistent-tool-xyz", Some(&bin)),
            None
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn shebang_names_the_interpreter_only_when_it_is_a_python_path() {
        let dir = tempfile::tempdir().unwrap();
        let python = dir.path().join("python3.12");
        std::fs::write(&python, "").unwrap();
        let script = format!("#!{}\nimport pytest\n", python.display());
        assert_eq!(shebang_interpreter(script.as_bytes()), Some(python.clone()));
        let with_flag = format!("#!{} -E\n", python.display());
        assert_eq!(shebang_interpreter(with_flag.as_bytes()), Some(python));
        assert_eq!(shebang_interpreter(b"#!/usr/bin/env python3\n"), None);
        assert_eq!(shebang_interpreter(b"#!/bin/sh\n'''exec' x\n"), None);
        assert_eq!(shebang_interpreter(b"#!/no/such/python3\n"), None);
        assert_eq!(shebang_interpreter(b"import pytest\n"), None);
    }
}
