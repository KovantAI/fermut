//! The pytest and rstest commands `fermut coverage` runs: collecting ids,
//! measuring, and combining what pytest-cov left uncombined.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::shown;
use crate::coverage::fingerprints::{fingerprints_path, hide_fingerprints};
use crate::util::rel_to;

/// What one `fermut coverage` call measures, where and with what: shared by
/// every pytest process it starts.
pub(super) struct Session {
    /// The project root, where pytest runs. Node ids and recorded paths are
    /// relative to it.
    pub(super) base_dir: PathBuf,
    /// The source tree to measure.
    pub(super) source: PathBuf,
    pub(super) tests: Vec<PathBuf>,
    pub(super) db_path: PathBuf,
    /// `None`: whatever is on PATH.
    pub(super) python: Option<PathBuf>,
    /// `pytest` or `rstest`.
    pub(super) exe: &'static str,
    /// The user's extra pytest arguments.
    pub(super) extra: Vec<String>,
    /// Measure the tests' child Python processes too.
    pub(super) subprocess: bool,
}

impl Session {
    /// `exe` (`pytest` or `rstest`) run from `base_dir` with its coverage data
    /// going to `db_path`. With an interpreter, `<python> -m pytest` (or the
    /// venv's `rstest --python <python>`), so coverage runs on that interpreter's
    /// pytest-cov with no reliance on PATH; otherwise a bare console script. See
    /// [`crate::runner::pytest::framework_command`].
    fn command(&self, db_path: &Path) -> Command {
        let mut cmd = crate::runner::pytest::framework_command(self.python.as_deref(), self.exe);
        crate::runner::sanitize_python_env(&mut cmd);
        cmd.current_dir(&self.base_dir);
        cmd.env("COVERAGE_FILE", db_path);
        cmd
    }

    /// The node ids `pytest --collect-only` finds under the tests now, run the way
    /// [`run`](Self::run) runs the suite. `None` when collection didn't finish cleanly
    /// (an error, or nothing collected): then nothing tells a dead id from a live
    /// one. The reporter writes the ids, so `-q`/`-v` in `addopts` can't change
    /// the format.
    pub(super) fn collect_ids(&self) -> Result<Option<BTreeSet<String>>> {
        let scratch = tempfile::tempdir().context("creating collection scratch dir")?;
        let ids = scratch.path().join("collected.txt");
        // A `--cov` in `addopts` must not erase the real DB: `--no-cov` turns it
        // off, and the scratch `COVERAGE_FILE` catches anything left.
        let mut cmd = self.command(&scratch.path().join(".coverage"));
        inject_collect_context(&mut cmd, scratch.path(), &self.base_dir)?;
        cmd.env("FERMUT_COLLECTED", &ids);
        cmd.args(&self.extra);
        cmd.args(["--collect-only", "--no-cov", "-p", "no:cacheprovider"]);
        self.serial(&mut cmd);
        cmd.args(self.tests.iter().map(|t| self.relative(t)));
        // Can't spawn is no worse than a failed collection: a refresh with nothing
        // to re-run needs no pytest at all.
        let ok = cmd
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&ids).unwrap_or_default();
        let live: BTreeSet<String> = raw.lines().map(str::to_owned).collect();
        Ok((!live.is_empty()).then_some(live))
    }

    /// Invoke `pytest <targets> --cov=<target> --cov-context=test [--cov-append]`
    /// from `base_dir`, inheriting stdio so the user sees the live test run.
    /// Coverage data goes to `db_path` (via `COVERAGE_FILE`), the same file every
    /// purge, prune and sidecar step here operates on. Returns whether pytest
    /// exited 0, so the caller can decide whether to advance the fingerprint
    /// baseline.
    pub(super) fn run(&self, targets: &[PathBuf], append: bool) -> Result<bool> {
        let Self { db_path, exe, .. } = self;
        // Without `COVERAGE_FILE` pytest-cov writes `<base_dir>/.coverage` (or the
        // project's `[run] data_file`) whatever `--output` says, so the data and
        // the file we purge, append to and fingerprint drift apart. coverage.py
        // lets the env var override the config file's `data_file`.
        let mut cmd = self.command(db_path);
        set_coverage_core(&mut cmd, std::env::var_os("COVERAGE_CORE").as_deref());
        // pytest-cov takes `--cov=<path-or-module>`; a path relative to the run
        // dir keeps recorded file keys short and stable. Fall back to the
        // absolute path when source lives outside the project root. An empty
        // relative path (source IS the project root) must become `.` — pytest-cov
        // treats `--cov=` with an empty value as "measure nothing".
        let cov_target = match rel_to(&self.source, &self.base_dir) {
            Some(p) if p.as_os_str().is_empty() => PathBuf::from("."),
            Some(p) => p,
            None => self.source.clone(),
        };

        cmd.arg(format!("--cov={}", cov_target.display()));
        cmd.arg("--cov-context=test");
        // fermut's reporter plugin records import-time coverage under
        // `<test module>|collect` instead of the anonymous `""` context, so
        // mutants in module-level code get a test module to run. Must outlive
        // the pytest run.
        let plugin_dir = tempfile::tempdir().context("creating reporter plugin dir")?;
        inject_collect_context(&mut cmd, plugin_dir.path(), &self.base_dir)?;
        if self.subprocess {
            cmd.env("FERMUT_SUBPROCESS_COVERAGE", "1");
        }
        // Test outcomes, for when pytest's exit code can't say (see `combine`).
        let result_file = plugin_dir.path().join("result.jsonl");
        cmd.env(crate::runner::pytest_result::RESULT_ENV, &result_file);
        if append {
            cmd.arg("--cov-append");
        }
        cmd.args(&self.extra);
        // rstest's pool keeps per-test contexts, but its parallel combine doesn't
        // merge into an existing `.coverage`: an `--cov-append` refresh (a few
        // test files) runs in one session, where pytest-cov appends itself.
        if *exe != "rstest" || append {
            self.serial(&mut cmd);
        }
        for t in targets {
            // Pass targets relative to base_dir so recorded pytest node ids stay
            // relative — matches the purge prefixes and the reader's rebasing.
            cmd.arg(self.relative(t));
        }
        // Everything this command prints is progress, so pytest's output goes to
        // stderr too: stdout carries `baseline --format json` and the MCP
        // server's JSON-RPC stream, both of which run this in-process.
        cmd.stdout(std::process::Stdio::from(std::io::stderr()));
        let fragments_before = fragments(db_path);
        // Only for an append run: a full one starts with coverage.py erasing the
        // sidecar, which is what keeps a failed rebuild without a baseline.
        let hidden = append.then(|| hide_fingerprints(db_path));
        let status = crate::util::retry_etxtbsy(|| cmd.status())
            .with_context(|| format!("spawning {exe} (is {exe} + pytest-cov installed?)"))?;
        drop(hidden);
        // pytest exits non-zero when tests fail. Coverage data is still written for
        // the tests that ran, so warn rather than abort — the user wants the
        // `.coverage` either way. Returns whether it succeeded so the caller can
        // decide whether to advance the fingerprint baseline (a failed run must not
        // mark files as freshly measured).
        // An incremental re-run that collects nothing (a re-run directory or an
        // edited test file left with no tests) has nothing to re-measure: its stale
        // contexts are already purged, so the DB is current.
        if append && status.code() == Some(5) {
            eprintln!("no tests collected from the re-run paths; nothing to re-measure.");
            return Ok(true);
        }
        // 4: a target path doesn't exist; 5: nothing collected. Either way no
        // test ran, so there is no coverage to keep, only a wrong path to fix.
        if let Some(code @ (4 | 5)) = status.code() {
            bail!(
                "pytest exited {code} ({}) running from {} with {}; no coverage was \
                 recorded. Check `--tests` / `tests`",
                if code == 4 {
                    "a test path wasn't found"
                } else {
                    "no tests were collected"
                },
                self.base_dir.display(),
                targets
                    .iter()
                    .map(|t| t.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        // pytest-cov writes parallel fragments and combines them into `db_path`
        // at session end. A combine that raised (INTERNALERROR, exit 3) leaves
        // only fragments: `db_path` is missing or stale, and a run reading it
        // would silently lose per-test selection.
        let left: Vec<PathBuf> = fragments(db_path)
            .difference(&fragments_before)
            .cloned()
            .collect();
        if !left.is_empty() {
            combine(
                &left,
                db_path,
                &self.base_dir,
                self.python.as_deref(),
                plugin_dir.path(),
            )?;
            // Exit 3 is the combine's; the tests' own outcome is in the result.
            let passed = std::fs::read_to_string(&result_file)
                .ok()
                .and_then(|t| crate::runner::pytest_result::RunResult::parse(&t))
                .is_some_and(|r| {
                    !r.began.is_empty()
                        && r.unfinished.is_none()
                        && r.failures.is_empty()
                        && r.collect_errors.is_empty()
                        && !r.conftest_error
                        && r.config_error.is_none()
                });
            return Ok(warn_failed(
                passed,
                "tests failed; coverage was still recorded for the tests that ran.",
            ));
        }
        Ok(warn_failed(
            status.success(),
            "pytest exited with a failure status; coverage was still \
             recorded for the tests that ran.",
        ))
    }

    fn serial(&self, cmd: &mut Command) {
        serial(cmd, self.python.as_deref(), self.exe);
    }

    /// `path` as pytest gets it: relative to where it runs when under it.
    fn relative(&self, path: &Path) -> PathBuf {
        rel_to(path, &self.base_dir).unwrap_or_else(|| path.to_path_buf())
    }
}

/// Pick a coverage.py core that records per-test contexts.
///
/// On CPython >= 3.14 coverage.py defaults to `core=sysmon`, which doesn't
/// support dynamic contexts. It only falls back when its config asks for them;
/// pytest-cov's `--cov-context=test` switches contexts through the API instead,
/// so coverage.py keeps sysmon and credits each line to the first test that
/// ran it (warning `no-sysmon-context`). Fewer covering tests per line means
/// the real killer may never be selected: false survivors.
///
/// `current` is the caller's `COVERAGE_CORE`. Unset → `ctrace` (the default
/// before 3.14; coverage.py falls back to `pytrace` itself where the C tracer
/// is missing). Set → respected, with a warning for `sysmon`.
pub(super) fn set_coverage_core(cmd: &mut Command, current: Option<&std::ffi::OsStr>) {
    match current {
        None => {
            cmd.env("COVERAGE_CORE", "ctrace");
        }
        Some(core) if core == "sysmon" => eprintln!(
            "warning: COVERAGE_CORE=sysmon records only the first test that runs each \
             line, so per-test coverage will be incomplete and mutants may survive \
             tests that would kill them. Unset it (fermut then uses ctrace) or set \
             COVERAGE_CORE=ctrace."
        ),
        Some(_) => {}
    }
}

/// `--runner` / `coverage_runner` (CLI first) override the guess; `auto`
/// takes rstest when `rstest_found`.
pub(super) fn coverage_exe(
    chosen: Option<crate::config::CoverageRunner>,
    rstest_found: bool,
) -> &'static str {
    use crate::config::CoverageRunner::{Pytest, Rstest};
    match chosen {
        Some(Rstest) => "rstest",
        Some(Pytest) => "pytest",
        _ if rstest_found => "rstest",
        _ => "pytest",
    }
}

/// The venv's pytest predates 9. rstest runs its bundled pytest 9, where a
/// suite pinned below it can fail collection (removed internals, deprecations
/// turned errors) and leave a near-empty DB: click and flask both did. So
/// `auto` keeps pytest there; `coverage_runner = "rstest"` still forces it.
pub(super) fn pre9_pytest(python: Option<&Path>) -> bool {
    let out = crate::util::retry_etxtbsy(|| {
        Command::new(crate::runner::python::interpreter(python))
            .args([
                "-c",
                "import importlib.metadata as m; print(m.version('pytest'))",
            ])
            .output()
    });
    let version = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let old = version.as_deref().is_ok_and(major_below_9);
    if old {
        eprintln!(
            "rstest is installed, but pytest {} predates rstest's bundled pytest 9; \
             measuring with pytest (coverage_runner = \"rstest\" forces rstest).",
            version.as_deref().unwrap_or("?").trim()
        );
    }
    old
}

/// `8.4.2` → true, `9.1.1` → false; unparsable (no pytest) → false.
pub(super) fn major_below_9(version: &str) -> bool {
    version
        .trim()
        .split('.')
        .next()
        .and_then(|m| m.parse::<u32>().ok())
        .is_some_and(|m| m < 9)
}

/// Whether the interpreter's venv ships the `rstest` binary (beside it in
/// `bin/`/`Scripts/`). Not PATH: a global rstest may have no worker in this
/// interpreter.
pub(super) fn rstest_beside(python: Option<&Path>) -> bool {
    python.and_then(Path::parent).is_some_and(|d| {
        d.join("rstest")
            .with_extension(std::env::consts::EXE_EXTENSION)
            .is_file()
    })
}

/// One test process. pytest-xdist (`-n auto` in addopts) crashes
/// pytest-cov's per-test contexts (workers race on the data file: `no such
/// table: context`, INTERNALERROR) and leaves an empty `.coverage`. Last `-n`
/// wins over addopts and user args; for pytest only passed when xdist is
/// installed, or `-n` is unrecognized. rstest always owns `-n`.
pub(super) fn serial(cmd: &mut Command, python: Option<&Path>, exe: &str) {
    if exe == "rstest" {
        cmd.args(["-n", "0"]);
    } else if crate::runner::pytest::importable(python, "xdist") {
        cmd.arg("-n0");
    }
}

/// `passed`, after printing `warning` when it's false.
fn warn_failed(passed: bool, warning: &str) -> bool {
    if !passed {
        eprintln!("warning: {warning}");
    }
    passed
}

/// Combine the parallel data files pytest-cov failed to combine into `db_path`
/// (appending to it), under an empty config: the project's is what broke the
/// combine (a `[paths]` result path with a wildcard), and the files hold this
/// checkout's own paths, so nothing needs remapping.
fn combine(
    left: &[PathBuf],
    db_path: &Path,
    base_dir: &Path,
    python: Option<&Path>,
    scratch: &Path,
) -> Result<()> {
    let rc = scratch.join("combine.rc");
    std::fs::write(&rc, "").with_context(|| format!("writing {}", rc.display()))?;
    let mut cmd = Command::new(crate::runner::python::interpreter(python));
    crate::runner::sanitize_python_env(&mut cmd);
    cmd.current_dir(base_dir)
        .env("COVERAGE_FILE", db_path)
        .args(["-m", "coverage", "combine", "--append"])
        .arg(format!("--rcfile={}", rc.display()))
        .args(left);
    let out = cmd
        .output()
        .context("running `python -m coverage combine`")?;
    if !out.status.success() {
        bail!(
            "pytest-cov didn't combine its data into {}: {} parallel data file(s) \
             left behind, e.g. {}, and `coverage combine` without the project's \
             config failed too:\n{}\nSee the INTERNALERROR above. A known cause is a \
             `[paths]` (`[tool.coverage.paths]`) entry whose first path has a \
             wildcard; fix it, or point pytest-cov at a config without it with \
             `--pytest-arg=--cov-config=<file>`",
            shown(db_path),
            left.len(),
            left[0].display(),
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    eprintln!(
        "warning: pytest-cov failed to combine its data (the INTERNALERROR above; \
         often a `[paths]` entry with a wildcard in its first path). fermut combined \
         the {} data file(s) into {} itself, without the project's coverage config.",
        left.len(),
        shown(db_path),
    );
    Ok(())
}

/// coverage.py's parallel data files beside `db_path` (`.coverage.<host>.<pid>.<rand>`),
/// which a successful combine removes.
pub(super) fn fragments(db_path: &Path) -> BTreeSet<PathBuf> {
    let (Some(dir), Some(name)) = (db_path.parent(), db_path.file_name()) else {
        return Default::default();
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let sidecar = fingerprints_path(db_path);
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
                && p.file_name() != sidecar.file_name()
        })
        .collect()
}

/// Load fermut's reporter plugin (written into `plugin_dir`) with
/// `FERMUT_COLLECT_CONTEXT` set, so collecting a test module records the
/// lines its imports run as `<module>|collect`. The plugin dir goes last on
/// `PYTHONPATH` so it never shadows project modules.
fn inject_collect_context(cmd: &mut Command, plugin_dir: &Path, root: &Path) -> Result<()> {
    use crate::runner::pytest_result::{REPORTER_MODULE, REPORTER_SOURCE};
    let file = plugin_dir.join(format!("{REPORTER_MODULE}.py"));
    std::fs::write(&file, REPORTER_SOURCE)
        .with_context(|| format!("writing {}", file.display()))?;
    // The project first, as `fermut run` puts its mirror (`mirror_pythonpath`),
    // so a package that isn't installed still imports.
    let mut paths: Vec<PathBuf> = [root.join("src"), root.to_path_buf()]
        .into_iter()
        .filter(|p| p.is_dir())
        .collect();
    paths.extend(
        std::env::var_os("PYTHONPATH")
            .map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    paths.push(plugin_dir.to_path_buf());
    cmd.env(
        "PYTHONPATH",
        std::env::join_paths(paths).context("joining PYTHONPATH")?,
    );
    cmd.env("FERMUT_COLLECT_CONTEXT", "1");
    cmd.arg("-p").arg(REPORTER_MODULE);
    Ok(())
}
