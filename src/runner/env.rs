//! Environment of every suite run fermut spawns: sanitized caller vars,
//! pinned hash seed, mirror `PYTHONPATH`, private home, per-worker DB suffix.

use std::path::Path;

use anyhow::Result;

use super::mirror::{mirror_pythonpath, shown_path};
use super::Mirror;
use crate::util::process_group;

/// Caller-shell variables that silently change how the suite runs — and so
/// can change verdicts — without appearing in the project's config.
/// `PYTEST_ADDOPTS` / `PYTEST_PLUGINS` inject flags or plugins (`-n auto`,
/// `--cov`, `-p ...`) into every spawned pytest; `PYTHONWARNINGS` can turn a
/// warning into a failure (a false kill); `PYTHONOPTIMIZE` strips `assert`
/// from the code under test; `PYTHONINSPECT` drops the child into a REPL that
/// blocks until the timeout. Project-level settings belong in `pytest_args`
/// or the project's pytest config, which still apply.
pub(crate) const SANITIZED_ENV_VARS: &[&str] = &[
    "PYTEST_ADDOPTS",
    "PYTEST_PLUGINS",
    "PYTHONWARNINGS",
    "PYTHONOPTIMIZE",
    "PYTHONINSPECT",
];

/// The `PYTHONHASHSEED` every Python process fermut starts runs under.
/// Python fixes it at interpreter start and forks inherit it, so a random seed
/// gives order-dependent mutants (iterating a set of str) a verdict that
/// changes from run to run, and under schemata all of them flip together.
/// Pinned, every run, the baseline, and served and spawned mutants alike see
/// one iteration order; finding order-dependent tests is the test tool's job.
/// A seed the user exports wins (`PYTHONHASHSEED=random` opts out).
/// Non-zero: `0` would switch hash randomization off, which a few suites check.
pub(crate) const DEFAULT_HASH_SEED: &str = "1";

/// The seed [`configure_mirror_cmd`] sets: the user's `PYTHONHASHSEED`, else
/// [`DEFAULT_HASH_SEED`]. Part of the cache key and the history config hash.
pub(crate) fn hash_seed() -> String {
    hash_seed_from(std::env::var_os("PYTHONHASHSEED").as_deref())
}

fn hash_seed_from(user: Option<&std::ffi::OsStr>) -> String {
    user.filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_HASH_SEED.to_string())
}

/// Set on every suite run fermut spawns. The `pytest --fermut` front-end
/// (`python/pytest_fermut/plugin.py`) stays inert when it sees this, so a
/// project with `--fermut` in its pytest `addopts` can't recurse into another
/// mutation run from inside fermut's own baseline, coverage, or mutant runs.
pub(crate) const CHILD_ENV: &str = "FERMUT_CHILD";

/// Strip [`SANITIZED_ENV_VARS`] from `cmd` so every suite run is reproducible
/// from the project alone, independent of the caller's shell, and mark it as
/// a fermut child ([`CHILD_ENV`]).
pub(crate) fn sanitize_python_env(cmd: &mut std::process::Command) {
    for var in SANITIZED_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env(CHILD_ENV, "1");
}

/// Apply the environment every per-mutant framework command against a mirror
/// needs: run from the mirror root, in a fresh process group (so a timeout kill
/// reaches child processes), with `PYTHONPATH` pinned to the mirror (beats an
/// editable install's `.pth` pointing at the original tree) and bytecode writes
/// disabled (a stale `.pyc` that still validates against the patched source
/// would mask the mutation and falsely report a survivor). Shared by the pytest
/// and unittest runners so these correctness-critical knobs can't drift apart.
pub(crate) fn configure_mirror_cmd(
    cmd: &mut std::process::Command,
    mirror: &Mirror,
    private_home: bool,
) -> Result<()> {
    cmd.current_dir(&mirror.root);
    process_group::with_new_process_group(cmd);
    cmd.env("PYTHONPATH", mirror_pythonpath(mirror)?);
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    cmd.env("PYTHONHASHSEED", hash_seed());
    sanitize_python_env(cmd);
    // A pytest temp root per mirror. Parallel sessions sharing
    // `$TMPDIR/pytest-of-$USER` race in its numbered-dir cleanup; the
    // "(rm_rf) error removing" / `FileNotFoundError` warnings that leaves fail
    // the run under `filterwarnings = error` (pallets, pyjwt): ~2% of runs of
    // a passing suite at 14 workers, each a false kill. A mirror runs one
    // pytest at a time, so its own root can't race.
    cmd.env("PYTEST_DEBUG_TEMPROOT", &mirror.pytest_temproot);
    // rstest keeps its cache (`flakes.json`, `durations.json`) in
    // `.rstest_cache` under the project, so every run with a failing test
    // changed the copy and fermut restored it, warning each time. Beside the
    // copy instead, per mirror; set over the user's own, so mutated runs never
    // write into their real flake history.
    cmd.env(
        "RSTEST_CACHE",
        mirror.pytest_temproot.with_file_name("rstest-cache"),
    );
    // Both roots, so the reporter plugin can give a parametrize value holding
    // the copy's path the id pytest gives it in the project (pytest 9.2 ids a
    // value over 100 characters by name, so the path's length can change it).
    cmd.env(MIRROR_ROOT_ENV, shown_path(&mirror.root));
    cmd.env(PROJECT_ROOT_ENV, &mirror.project_shown);
    // A private home per mirror, same reason: tests that create and delete
    // an app dir under `~` (typer's `get_app_dir`) fail each other's runs
    // across workers, each failure a false kill, and write into the real
    // home. The schemata template gives each fork its own (`PRIVATE_HOME_ENV`).
    if private_home {
        set_home(cmd, &mirror.home, cfg!(windows));
        cmd.env(PRIVATE_HOME_ENV, "1");
    }
    if let Some(suffix) = db_suffix() {
        cmd.env(DB_SUFFIX_ENV, suffix);
    }
    Ok(())
}

/// pytest-django appends this variable's value to every test database name
/// (`test_hc` → `test_hc_fm2`; in-memory SQLite is left alone). Without it,
/// concurrent workers all create the same Postgres/MySQL test DB: the losers
/// fail `database "test_hc" already exists`, every test errors, and each of
/// those mutants is a false kill (healthchecks `--jobs 4`: 100 % vs 81.9 %).
pub(crate) const DB_SUFFIX_ENV: &str = "TOX_PARALLEL_ENV";

/// This worker's test-DB suffix: `fm<rayon worker index>`, after the user's
/// own `TOX_PARALLEL_ENV` (inside `tox -p`) when set. Per worker, not per
/// mutant: a worker runs one suite at a time on either path (the schemata
/// template is sent it per request), and a DB a killed run leaves behind is
/// clobbered by that worker's next run instead of piling up. None outside the
/// worker pool (baseline): the user's value, unchanged.
pub(crate) fn db_suffix() -> Option<String> {
    db_suffix_from(
        std::env::var(DB_SUFFIX_ENV).ok().as_deref(),
        rayon::current_thread_index(),
    )
}

fn db_suffix_from(user: Option<&str>, worker: Option<usize>) -> Option<String> {
    let user = user.filter(|u| !u.is_empty());
    match (user, worker) {
        (Some(u), Some(k)) => Some(format!("{u}_fm{k}")),
        (None, Some(k)) => Some(format!("fm{k}")),
        (u, None) => u.map(str::to_string),
    }
}

/// Tells the schemata template to give each fork its own home.
pub(crate) const PRIVATE_HOME_ENV: &str = "FERMUT_PRIVATE_HOME";

/// The mirror's root and the real project's, as Python prints them; read by
/// `_fermut_reporter` (see its `_stable_long_str_ids`).
pub(crate) const MIRROR_ROOT_ENV: &str = "FERMUT_MIRROR_ROOT";
pub(crate) const PROJECT_ROOT_ENV: &str = "FERMUT_PROJECT_ROOT";

/// `HOME` and the XDG base dirs, all inside `home`. Setting the XDG dirs
/// (not just removing them) matters: an exported `XDG_CONFIG_HOME` would
/// otherwise stay shared. On Windows Python resolves `~` from `USERPROFILE`
/// (it ignores `HOME`), and click/typer's `get_app_dir` reads `APPDATA` /
/// `LOCALAPPDATA`, so those move too. `windows` is a parameter, not a
/// `cfg!`, so the Windows branch is testable on any host.
fn set_home(cmd: &mut std::process::Command, home: &Path, windows: bool) {
    cmd.env("HOME", home);
    for (var, rel) in XDG_DIRS {
        cmd.env(var, home.join(rel));
    }
    if windows {
        cmd.env("USERPROFILE", home);
        for (var, rel) in WINDOWS_DIRS {
            cmd.env(var, home.join(rel));
        }
    }
}

/// Windows' per-user app dirs and their defaults under `USERPROFILE`.
const WINDOWS_DIRS: [(&str, &str); 2] = [
    ("APPDATA", r"AppData\Roaming"),
    ("LOCALAPPDATA", r"AppData\Local"),
];

/// XDG base dirs and their spec defaults under `HOME`; kept in step with the
/// schemata helper's per-fork copy (`Template.child`).
const XDG_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_CACHE_HOME", ".cache"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_STATE_HOME", ".local/state"),
];

#[cfg(test)]
mod tests;
