//! unittest runner.
//!
//! Invokes `<python> -m unittest discover -s <tests> -p <pattern>` per mutant,
//! inside the per-worker project mirror. `unittest`'s `TestProgram` exits
//! `not wasSuccessful()`, so a *verdict* run is exit 0 (passed → mutant
//! survived) or exit 1 (a test failed/errored, incl. a mutant that broke a
//! test module's import → killed). Any other exit code is NOT a unittest
//! verdict — exit 2 is an argparse *usage error*, and a stray `os._exit(n)`
//! from code under test bypasses unittest's SystemExit handling — so it's
//! surfaced as [`MutantOutcome::Error`], excluded from the score, instead of
//! being miscounted as a kill. Signal death (segfault/OOM-kill) → killed, the
//! same call the pytest runner makes. Timeout → timed out.
//!
//! Three parity fixes over the naive `python -m unittest` invocation, matching
//! what the pytest runner already does:
//! - **PYTHONPATH** ([`mirror_pythonpath`]) so the mirror's mutated package
//!   wins over an editable install's `.pth` (`pip install -e .` / `src/`
//!   layout); without it every mutation is a no-op and every mutant a false
//!   survivor.
//! - a **resolved interpreter** (the venv / `--python`, else PATH `python3`),
//!   so `python3`-only systems don't crash on a hardcoded `python`.
//! - a **configurable discovery pattern** with a zero-collection guard, so a
//!   pattern that matches no tests errors instead of exiting 0 and reporting
//!   every mutant as surviving. The guard's message names the actual cause
//!   ([`zero_collection_hint`]) — most often not the pattern but a pytest-style
//!   tree whose subdirectories lack `__init__.py`, which `discover` won't enter.
//!
//! [`Discovery`] also carries `-t` (`unittest_top_level`, for a tests package
//! with relative imports) and the working directory (`unittest_cwd`, for tests
//! that open data files relative to it). The per-mutant run, the zero-test
//! count and the schemata template all apply them the same way.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use wait_timeout::ChildExt;

use super::exit::{anomaly_message, classify_exit, ExitVerdict, TestTool};
use super::pristine::{record_clean_run, Pristine};
use super::{
    build_baseline_mirror, configure_mirror_cmd, mirror_pythonpath, run_baseline_with_timeout,
    run_patched, sanitize_python_env, BaselineStatus, Mirror, RunLimits, Runner,
};
use crate::config::IsolationMode;
use crate::mutator::Mutant;
use crate::outcome::{MutantOutcome, Timing};
use crate::util::process_group::kill_group;

/// The unittest default (`TestLoader.testMethodPrefix` aside, discovery's own
/// default glob). Deliberately broader than the old hardcoded `test_*.py`; a
/// project using the `*_test.py` convention sets `unittest_pattern` instead.
const DEFAULT_PATTERN: &str = "test*.py";

/// How `unittest discover` finds and runs the tests (the `unittest_*` config
/// keys). Paths are project paths; each run maps them into its mirror.
#[derive(Debug, Clone, Default)]
pub struct Discovery {
    /// Glob for `-p`. `None` → [`DEFAULT_PATTERN`].
    pub pattern: Option<String>,
    /// `-t`: the directory test modules are imported relative to. `None` →
    /// the start (tests) directory, unittest's default.
    pub top_level: Option<PathBuf>,
    /// Working directory of the run. `None` → the project root.
    pub cwd: Option<PathBuf>,
}

pub struct UnittestRunner {
    /// One: `discover -s` takes a single directory (`build_config` checks).
    pub(super) tests: PathBuf,
    pub(super) limits: RunLimits,
    pub(super) isolation: IsolationMode,
    /// A private `HOME` per mirror (see [`super::configure_mirror_cmd`]).
    pub(super) private_home: bool,
    /// Interpreter to run `-m unittest` with (resolved venv / `--python`, else
    /// a PATH-probed `python3`/`python`). Never a bare hardcoded `python`.
    pub(super) python: PathBuf,
    /// Glob for `unittest discover -p`.
    pub(super) pattern: String,
    /// `unittest discover -t`, a project path. `None` → the tests dir.
    pub(super) top_level: Option<PathBuf>,
    /// Working directory, a project path. `None` → the project root.
    pub(super) cwd: Option<PathBuf>,
}

impl UnittestRunner {
    pub fn new(
        tests: PathBuf,
        timeout: Duration,
        baseline_timeout: Duration,
        isolation: IsolationMode,
        private_home: bool,
        python: PathBuf,
        discovery: Discovery,
    ) -> Self {
        Self {
            tests,
            limits: RunLimits {
                timeout,
                mem_cap: None,
                baseline_timeout,
                baseline_ids: None,
            },
            isolation,
            private_home,
            python,
            pattern: discovery
                .pattern
                .unwrap_or_else(|| DEFAULT_PATTERN.to_string()),
            top_level: discovery.top_level,
            cwd: discovery.cwd,
        }
    }

    /// The mirror copies of `-t` and the working directory.
    pub(super) fn mirror_dirs(&self, mirror: &Mirror) -> Result<(Option<PathBuf>, PathBuf)> {
        let map = |key: &str, p: &Path| {
            mirror
                .target_for(p)
                .with_context(|| format!("`{key}` {} must be inside the project", p.display()))
        };
        let top = self
            .top_level
            .as_deref()
            .map(|p| map("unittest_top_level", p))
            .transpose()?;
        let cwd = match &self.cwd {
            Some(p) => map("unittest_cwd", p)?,
            None => mirror.root.clone(),
        };
        Ok((top, cwd))
    }

    /// The discover command line as the user would type it, for messages.
    fn describe(&self) -> String {
        let top = self
            .top_level
            .as_ref()
            .map(|t| format!(" -t {}", t.display()))
            .unwrap_or_default();
        format!(
            "unittest discover -s {} -p '{}'{top}",
            self.tests.display(),
            self.pattern
        )
    }

    /// `<python> -m unittest discover -s <tests> -p <pattern> [-t <top>]`
    /// against `mirror`, from the configured working directory, with the
    /// mirror PYTHONPATH and the no-`.pyc` guard applied. Shared by the
    /// per-mutant run and the baseline so both resolve imports identically.
    fn discover_command(&self, mirror: &Mirror) -> Result<Command> {
        let (top, cwd) = self.mirror_dirs(mirror)?;
        let mut cmd = Command::new(super::python::absolute_program(&self.python));
        cmd.arg("-m")
            .arg("unittest")
            .arg("discover")
            .arg("-s")
            .args(&mirror.tests)
            .arg("-p")
            .arg(&self.pattern);
        if let Some(top) = top {
            cmd.arg("-t").arg(top);
        }
        configure_mirror_cmd(&mut cmd, mirror, self.private_home)?;
        cmd.current_dir(cwd);
        // `None` until the baseline (which shares this command) has run.
        if let Some(bytes) = self.limits.mem_cap {
            super::memory::cap_memory(&mut cmd, bytes);
        }
        Ok(cmd)
    }

    /// Count the tests `unittest discover` collects for the configured pattern,
    /// WITHOUT running them, via `TestLoader().discover(...).countTestCases()`.
    /// `Some(n)` on a clean count; `None` when the probe itself couldn't run
    /// (import error, missing interpreter) — in which case the caller lets the
    /// real baseline surface the failure rather than misreporting zero.
    fn count_tests(&self, mirror: &Mirror) -> Option<usize> {
        let script = "import sys, unittest; \
             print(unittest.TestLoader().discover(sys.argv[1], pattern=sys.argv[2], \
             top_level_dir=sys.argv[3] or None).countTestCases())";
        let (top, cwd) = self.mirror_dirs(mirror).ok()?;
        let mut cmd = Command::new(super::python::absolute_program(&self.python));
        cmd.arg("-c")
            .arg(script)
            .args(&mirror.tests)
            .arg(&self.pattern)
            .arg(top.unwrap_or_default())
            .current_dir(cwd)
            .stderr(Stdio::null());
        cmd.env("PYTHONPATH", mirror_pythonpath(mirror).ok()?);
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        sanitize_python_env(&mut cmd);
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
}

impl Runner for UnittestRunner {
    fn limits_mut(&mut self) -> Option<&mut RunLimits> {
        Some(&mut self.limits)
    }

    fn run(&self, mutant: &Arc<Mutant>) -> Result<MutantOutcome> {
        run_patched(
            std::slice::from_ref(&self.tests),
            self.isolation,
            Some(&self.python),
            mutant,
            |mirror| {
                let mut cmd = self.discover_command(mirror)?;
                // Stop at the first failure: any failure is the kill, and a
                // schemata fork stops there too. The baseline still reports
                // every failure.
                cmd.arg("-f");
                // Discard per-mutant output — only the exit status decides
                // survived/killed. unittest writes its dots and tracebacks to
                // stderr; left inherited, every killed mutant spews a traceback to
                // the terminal. The baseline run still captures output for
                // diagnosis.
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
                super::log_command(&mutant.id, &cmd);
                let started = std::time::Instant::now();
                let mut child = cmd.spawn().context("spawning python -m unittest")?;
                let _watch = super::memory::watch(child.id(), self.limits.mem_cap);

                let outcome = match child
                    .wait_timeout(self.limits.timeout)
                    .context("waiting on unittest")?
                {
                    // Share the pytest runner's exit→verdict logic: a usage error
                    // (exit 2) or "no tests ran" (exit 5 on Python 3.12+) is an
                    // infrastructure fault, not a kill — scoring it as a kill would
                    // inflate the mutation score. Only a genuine failure/error
                    // (exit 1, including a mutant that broke import) counts.
                    Some(status) => Ok(verdict(mutant, status.code())),
                    None => {
                        kill_group(&mut child);
                        let _ = child.wait();
                        Ok(MutantOutcome::timed_out(mutant.clone()))
                    }
                };
                outcome.map(|o| {
                    o.with_timing(Timing {
                        duration_ms: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                        test_ms: None,
                    })
                })
            },
        )
    }

    fn baseline(&self) -> Result<BaselineStatus> {
        // Run the unmutated suite once via `unittest discover`, capped at
        // `--baseline-timeout` so a hanging suite can't stall the run forever.
        let mirror = build_baseline_mirror(
            std::slice::from_ref(&self.tests),
            self.isolation,
            Some(&self.python),
        )?;

        // Zero-collection guard: `unittest discover` with no matching tests
        // exits 0, so the baseline would vacuously "pass" and then EVERY mutant
        // would "survive" (nothing runs to kill it) — silently, with no error.
        // Count first and fail loudly, naming the pattern to fix.
        // Name the user's tests dir, not the throwaway mirror copy.
        if self.count_tests(&mirror) == Some(0) {
            return Ok(BaselineStatus::Failed {
                output: format!(
                    "no tests collected: `{}` found 0 tests, so \
                     the suite would vacuously pass and every mutant would be reported as \
                     surviving. {}",
                    self.describe(),
                    zero_collection_hint(&self.tests, &self.pattern),
                ),
            });
        }

        let before = Pristine::take(&mirror.root, &mirror.project_root);
        let cmd = self.discover_command(&mirror)?;
        let status = run_baseline_with_timeout(cmd, self.limits.baseline_timeout)?;
        if matches!(status, BaselineStatus::Passed { .. }) {
            record_clean_run(&mirror.project_root, &before);
        }
        Ok(match status {
            // Discovery imports each test module by its bare name unless `-t`
            // names the package root.
            BaselineStatus::Failed { output }
                if self.top_level.is_none()
                    && output
                        .contains("attempted relative import with no known parent package") =>
            {
                BaselineStatus::Failed {
                    output: format!(
                        "{output}\nThe tests use relative imports: set `unittest_top_level` \
                         to the directory above the tests package (often the project root, \
                         `\".\"`)."
                    ),
                }
            }
            status => status,
        })
    }
}

/// The outcome a finished `python -m unittest` run gives `mutant`; `code`
/// is `None` for a signal death.
pub(super) fn verdict(mutant: &Arc<Mutant>, code: Option<i32>) -> MutantOutcome {
    match classify_exit(TestTool::Unittest, code) {
        ExitVerdict::Survived => MutantOutcome::survived(mutant.clone()),
        ExitVerdict::Killed => MutantOutcome::killed(mutant.clone()),
        ExitVerdict::Anomaly(code) => {
            MutantOutcome::error(mutant.clone(), anomaly_message(TestTool::Unittest, code))
        }
    }
}

/// Explain why `unittest discover -s tests -p pattern` collected nothing, by
/// re-deriving discovery's reachability rules from the filesystem (no Python):
/// a file is loaded only if its name matches `pattern` (`fnmatch`), is an
/// importable module name, and every directory between `tests` and it is a
/// package (`__init__.py`). The last rule is the usual culprit — a pytest-style
/// `tests/unit/test_x.py` tree without `__init__.py` files collects 0 under
/// unittest while pytest runs it fine, and a "fix your pattern" hint would
/// misdirect. Returns the remediation sentence(s) for the guard's message.
fn zero_collection_hint(tests: &Path, pattern: &str) -> String {
    let matcher = match globset::GlobBuilder::new(pattern)
        // `fnmatch` normcases, so discovery is case-insensitive on Windows.
        .case_insensitive(cfg!(windows))
        .build()
    {
        Ok(g) => g.compile_matcher(),
        Err(_) => {
            return format!(
                "`{pattern}` is not a valid glob; set `unittest_pattern` in your fermut config."
            )
        }
    };

    let mut reachable = 0usize;
    let mut bad_names = BTreeSet::new();
    let mut non_packages = BTreeSet::new();
    let walk = walkdir::WalkDir::new(tests).into_iter().filter_entry(|e| {
        let name = e.file_name().to_string_lossy();
        e.depth() == 0 || !(name.starts_with('.') || name == "__pycache__")
    });
    for entry in walk.flatten() {
        if !entry.file_type().is_file() || !matcher.is_match(entry.file_name()) {
            continue;
        }
        let rel = entry.path().strip_prefix(tests).unwrap_or(entry.path());
        // First directory on the way down that isn't a package — discovery
        // stops there, so it's the one to fix.
        let blocked = rel
            .ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .find(|a| !tests.join(a).join("__init__.py").is_file());
        if let Some(dir) = blocked {
            non_packages.insert(dir.to_path_buf());
        } else if !is_module_name(&entry.file_name().to_string_lossy()) {
            bad_names.insert(rel.to_path_buf());
        } else {
            reachable += 1;
        }
    }

    let list = |set: &BTreeSet<PathBuf>| {
        set.iter()
            .take(5)
            .map(|p| format!("`{}`", p.display()))
            .collect::<Vec<_>>()
            .join(", ")
            + if set.len() > 5 { ", …" } else { "" }
    };
    let mut hints = Vec::new();
    if !non_packages.is_empty() {
        hints.push(format!(
            "Files matching `{pattern}` exist under {}, but `unittest discover` only descends \
             into packages and these directories have no `__init__.py` (pytest doesn't need \
             one, unittest does). Add an `__init__.py` to each, or use `runner = \"pytest\"`.",
            list(&non_packages),
        ));
    }
    if !bad_names.is_empty() {
        hints.push(format!(
            "{} match `{pattern}` but are not importable module names (letters, digits, `_`; \
             no leading digit), so discovery skips them. Rename them.",
            list(&bad_names),
        ));
    }
    if reachable > 0 {
        hints.push(format!(
            "{reachable} reachable file(s) match `{pattern}` but define no `unittest.TestCase` \
             tests — if they are pytest-style test functions, use `runner = \"pytest\"`."
        ));
    }
    if hints.is_empty() {
        hints.push(format!(
            "No file under the tests dir matches `{pattern}`. Set `unittest_pattern` in your \
             fermut config to match your test files (e.g. `\"*_test.py\"`)."
        ));
    }
    hints.join(" ")
}

/// unittest's `VALID_MODULE_NAME` (`[_a-z]\w*\.py$`, case-insensitive).
fn is_module_name(file: &str) -> bool {
    let Some(stem) = file.strip_suffix(".py") else {
        return false;
    };
    let mut chars = stem.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

/// The schemata runner's view of this runner.
#[cfg(unix)]
mod schemata {
    use super::*;
    use crate::runner::schema::{SchemaEnv, SchemaInner, Served};
    use crate::runner::Mirror;
    use std::ffi::OsString;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    /// unittest never narrows per mutant: each fork runs the whole suite,
    /// failfast, as `python -m unittest discover -f` does.
    impl SchemaInner for UnittestRunner {
        fn schema_env(&self) -> SchemaEnv {
            SchemaEnv {
                tests: vec![self.tests.clone()],
                isolation: self.isolation,
                python: self.python.clone(),
                private_home: self.private_home,
                mem_cap: self.limits.mem_cap,
                baseline_timeout: self.limits.baseline_timeout,
                rstest: false,
            }
        }

        fn timeout(&self) -> Duration {
            self.limits.timeout
        }

        fn serve_args(&self, mirror: &Mirror, schema_json: &Path) -> Vec<OsString> {
            // The baseline already ran `discover_command`, which fails on a
            // directory outside the project, so the mapping holds here.
            let (top, cwd) = self
                .mirror_dirs(mirror)
                .unwrap_or_else(|_| (None, mirror.root.clone()));
            vec![
                "serve-unittest".into(),
                mirror.root.clone().into(),
                schema_json.into(),
                mirror.tests[0].clone().into(),
                self.pattern.clone().into(),
                top.unwrap_or_default().into(),
                cwd.into(),
            ]
        }

        fn selection(&self, _mutant: &Arc<Mutant>, only: Option<&str>) -> Option<Vec<String>> {
            only.map(|k| vec![k.to_string()])
        }

        /// A failing test (1), or a KeyboardInterrupt the interpreter died of.
        fn killed(&self, status: ExitStatus) -> bool {
            status.code() == Some(1) || status.signal() == Some(libc::SIGINT)
        }

        fn served_outcome(&self, mutant: &Arc<Mutant>, served: &Served, _: bool) -> MutantOutcome {
            let outcome = match served.status {
                None => {
                    MutantOutcome::timed_out_in(mutant.clone(), served.result.unfinished.clone())
                }
                Some(status) => super::verdict(mutant, status.code()),
            };
            outcome.with_timing(Timing {
                duration_ms: u64::try_from(served.wall.as_millis()).unwrap_or(u64::MAX),
                test_ms: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::Operator;
    use ruff_text_size::{TextRange, TextSize};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    /// A real interpreter to run `-m unittest` with, or `None` to skip — CI
    /// without any Python shouldn't fail these. Proves the interpreter fix on
    /// this `python3`-only box: `interpreter(None)` must resolve `python3`.
    fn python_or_skip() -> Option<PathBuf> {
        let py = crate::runner::interpreter(None);
        Command::new(&py)
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| py)
    }

    /// Minimal project: a `pyproject.toml` marker (so the mirror's
    /// `find_project_root` anchors here) and a `tests/` dir holding one test
    /// file at `test_name`. The single test always passes.
    fn project_with_test(dir: &Path, test_name: &str) {
        fs::write(dir.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        let tests = dir.join("tests");
        let file = tests.join(test_name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            file,
            "import unittest\n\
             class T(unittest.TestCase):\n\
             \x20   def test_ok(self):\n\
             \x20       self.assertEqual(1, 1)\n",
        )
        .unwrap();
    }

    fn runner(tests: PathBuf, py: PathBuf, pattern: Option<String>) -> UnittestRunner {
        UnittestRunner::new(
            tests,
            Duration::from_secs(30),
            Duration::from_secs(60),
            IsolationMode::Auto,
            true,
            py,
            Discovery {
                pattern,
                ..Discovery::default()
            },
        )
    }

    // A unittest.TestCase suite exercising `f` only; `g` is deliberately
    // untested so a mutant there survives.
    const SRC: &str = "def f():\n    return 1\n\n\ndef g():\n    return 10\n";
    const TEST: &str = "import unittest\n\
                        from calc import f\n\n\
                        class T(unittest.TestCase):\n    \
                        def test_f(self):\n        self.assertEqual(f(), 1)\n";

    /// A throwaway project with a `pyproject.toml` (so `find_project_root`
    /// anchors here), a `calc.py` module, and a `tests/` dir discoverable by
    /// `unittest discover -p 'test_*.py'`.
    fn project() -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        fs::write(root.join("calc.py"), SRC).unwrap();
        fs::create_dir(root.join("tests")).unwrap();
        fs::write(root.join("tests/test_calc.py"), TEST).unwrap();
        let calc = root.join("calc.py");
        (dir, calc)
    }

    /// Build a mutant replacing the first occurrence of `needle` in `SRC`.
    fn mutant(file: PathBuf, needle: &str, replacement: &str) -> Mutant {
        let start = SRC.find(needle).expect("needle in SRC") as u32;
        let end = start + needle.len() as u32;
        Mutant {
            id: format!("ut-{needle}"),
            file,
            operator: Operator::ArithOpSwap,
            range: TextRange::new(TextSize::from(start), TextSize::from(end)),
            original: needle.into(),
            replacement: replacement.into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    /// Runner with a caller-chosen per-mutant timeout, resolved interpreter, and
    /// the default discovery pattern — for the `calc` end-to-end run tests.
    fn runner_timeout(tests: PathBuf, py: PathBuf, timeout: Duration) -> UnittestRunner {
        UnittestRunner::new(
            tests,
            timeout,
            Duration::from_secs(60),
            IsolationMode::Copy,
            true,
            py,
            Discovery::default(),
        )
    }

    #[test]
    fn limits_timeout_replaces_the_per_mutant_timeout() {
        let mut r = runner(PathBuf::from("tests"), PathBuf::from("python"), None);
        r.limits.timeout = Duration::from_secs(7);
        assert_eq!(r.limits.timeout, Duration::from_secs(7));
    }

    #[test]
    fn baseline_errors_on_zero_collection() {
        let Some(py) = python_or_skip() else { return };
        // Only a `*_test.py` file exists; the default `test*.py` pattern matches
        // nothing → the guard must fail loudly instead of vacuously passing.
        let tmp = tempfile::tempdir().unwrap();
        project_with_test(tmp.path(), "widget_test.py");
        let r = runner(tmp.path().join("tests"), py, None);
        match r.baseline().unwrap() {
            BaselineStatus::Failed { output } => {
                assert!(
                    output.contains("no tests collected"),
                    "expected zero-collection error, got: {output}"
                );
            }
            other => panic!("zero-collection must fail, got {other:?}"),
        }
    }

    /// Pytest-style tree: the test lives in a subdirectory with no
    /// `__init__.py`, which `unittest discover` never enters. The guard must
    /// blame the missing package marker, not the (correct) pattern.
    #[test]
    fn baseline_zero_collection_names_missing_init() {
        let Some(py) = python_or_skip() else { return };
        let tmp = tempfile::tempdir().unwrap();
        project_with_test(tmp.path(), "unit/test_widget.py");
        let tests = tmp.path().join("tests");
        let r = runner(tests.clone(), py, None);
        match r.baseline().unwrap() {
            BaselineStatus::Failed { output } => {
                assert!(output.contains("`unit`"), "got: {output}");
                assert!(output.contains("__init__.py"), "got: {output}");
                assert!(!output.contains("Set `unittest_pattern`"), "got: {output}");
                // The user's path, not the temp mirror copy.
                assert!(
                    output.contains(&tests.display().to_string()),
                    "got: {output}"
                );
            }
            other => panic!("zero-collection must fail, got {other:?}"),
        }
    }

    fn touch(root: &Path, rel: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "").unwrap();
    }

    #[test]
    fn hint_blames_pattern_when_nothing_matches() {
        let tmp = tempfile::tempdir().unwrap();
        touch(tmp.path(), "widget_test.py");
        let hint = zero_collection_hint(tmp.path(), DEFAULT_PATTERN);
        assert!(hint.contains("Set `unittest_pattern`"), "got: {hint}");
    }

    #[test]
    fn hint_names_shallowest_non_package_dir() {
        let tmp = tempfile::tempdir().unwrap();
        // `a/` lacks `__init__.py`; `a/b/` has one but is unreachable anyway.
        touch(tmp.path(), "a/b/__init__.py");
        touch(tmp.path(), "a/b/test_x.py");
        touch(tmp.path(), "c/__init__.py");
        touch(tmp.path(), "c/d/test_y.py");
        let hint = zero_collection_hint(tmp.path(), DEFAULT_PATTERN);
        assert!(hint.contains("`a`"), "got: {hint}");
        assert!(
            hint.contains(&format!("`{}`", Path::new("c").join("d").display())),
            "got: {hint}"
        );
        assert!(
            !hint.contains(&format!("`{}`", Path::new("a").join("b").display()))
                && !hint.contains("Set `unittest_pattern`"),
            "got: {hint}"
        );
    }

    #[test]
    fn hint_flags_unimportable_names_and_pytest_style_files() {
        let tmp = tempfile::tempdir().unwrap();
        touch(tmp.path(), "test-dash.py");
        touch(tmp.path(), "test_ok.py");
        let hint = zero_collection_hint(tmp.path(), DEFAULT_PATTERN);
        assert!(
            hint.contains("`test-dash.py`") && hint.contains("Rename"),
            "got: {hint}"
        );
        assert!(hint.contains("1 reachable file(s)"), "got: {hint}");
        assert!(hint.contains("runner = \"pytest\""), "got: {hint}");
    }

    #[test]
    fn hint_ignores_pycache_and_hidden_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        touch(tmp.path(), "__pycache__/test_x.py");
        touch(tmp.path(), ".venv/test_y.py");
        let hint = zero_collection_hint(tmp.path(), DEFAULT_PATTERN);
        assert!(hint.contains("Set `unittest_pattern`"), "got: {hint}");
    }

    #[test]
    fn module_name_matches_unittest_rule() {
        assert!(is_module_name("test_x.py"));
        assert!(is_module_name("_private.py"));
        assert!(!is_module_name("test-x.py"));
        assert!(!is_module_name("1test.py"));
        assert!(!is_module_name("test_x.pyc"));
    }

    #[test]
    fn baseline_passes_with_matching_pattern() {
        let Some(py) = python_or_skip() else { return };
        // Same `*_test.py` file, but the configured pattern now matches → the
        // suite collects its one test and the baseline is green.
        let tmp = tempfile::tempdir().unwrap();
        project_with_test(tmp.path(), "widget_test.py");
        let r = runner(tmp.path().join("tests"), py, Some("*_test.py".to_string()));
        assert!(
            matches!(r.baseline().unwrap(), BaselineStatus::Passed { .. }),
            "a matching pattern with a passing test must pass the baseline"
        );
    }

    #[test]
    fn baseline_passes_with_default_pattern() {
        let Some(py) = python_or_skip() else { return };
        // The conventional `test_*.py` name matches the default `test*.py`.
        let tmp = tempfile::tempdir().unwrap();
        project_with_test(tmp.path(), "test_widget.py");
        let r = runner(tmp.path().join("tests"), py, None);
        assert!(matches!(
            r.baseline().unwrap(),
            BaselineStatus::Passed { .. }
        ));
    }

    #[test]
    fn count_tests_reflects_pattern() {
        let Some(py) = python_or_skip() else { return };
        let tmp = tempfile::tempdir().unwrap();
        project_with_test(tmp.path(), "widget_test.py");
        let mirror =
            crate::runner::build_mirror(&[tmp.path().join("tests")], IsolationMode::Auto).unwrap();
        // Default pattern misses `*_test.py` → 0; the convention pattern finds 1.
        let r_default = runner(tmp.path().join("tests"), py.clone(), None);
        assert_eq!(r_default.count_tests(&mirror), Some(0));
        let r_match = runner(tmp.path().join("tests"), py, Some("*_test.py".into()));
        assert_eq!(r_match.count_tests(&mirror), Some(1));
    }

    #[test]
    #[ignore = "requires python on PATH"]
    fn baseline_passes_on_clean_suite() {
        let Some(py) = python_or_skip() else { return };
        let (dir, _calc) = project();
        let r = runner_timeout(dir.path().join("tests"), py, Duration::from_secs(30));
        assert!(matches!(
            r.baseline().unwrap(),
            BaselineStatus::Passed { .. }
        ));
    }

    #[test]
    #[ignore = "requires python on PATH"]
    fn mutant_breaking_tested_code_is_killed() {
        let Some(py) = python_or_skip() else { return };
        let (dir, calc) = project();
        let r = runner_timeout(dir.path().join("tests"), py, Duration::from_secs(30));
        // `f` returns 2 → `test_f` fails → non-zero exit → killed.
        let m = mutant(calc, "return 1", "return 2");
        assert!(matches!(
            r.run(&Arc::new(m)).unwrap(),
            MutantOutcome::Killed { .. }
        ));
    }

    #[test]
    #[ignore = "requires python on PATH"]
    fn mutant_in_untested_code_survives() {
        let Some(py) = python_or_skip() else { return };
        let (dir, calc) = project();
        let r = runner_timeout(dir.path().join("tests"), py, Duration::from_secs(30));
        // `g` is never called by the suite → mutation goes undetected → survived.
        let m = mutant(calc, "return 10", "return 20");
        assert!(matches!(
            r.run(&Arc::new(m)).unwrap(),
            MutantOutcome::Survived { .. }
        ));
    }

    /// `project()` with a tomli-style tests package (relative imports, needs
    /// `-t <root>`) and a Biopython-style data file read from the cwd.
    fn package_project() -> (TempDir, PathBuf) {
        let (dir, calc) = project();
        let tests = dir.path().join("tests");
        fs::write(tests.join("__init__.py"), "").unwrap();
        fs::write(tests.join("helper.py"), "EXPECTED = 1\n").unwrap();
        fs::write(tests.join("expected.txt"), "1").unwrap();
        fs::write(
            tests.join("test_calc.py"),
            "import unittest\n\
             from calc import f\n\
             from .helper import EXPECTED\n\n\
             class T(unittest.TestCase):\n    \
             def test_f(self):\n        \
             self.assertEqual(f(), EXPECTED)\n        \
             self.assertEqual(open('expected.txt').read(), str(f()))\n",
        )
        .unwrap();
        (dir, calc)
    }

    fn package_runner(dir: &Path, py: PathBuf, discovery: Discovery) -> UnittestRunner {
        UnittestRunner::new(
            dir.join("tests"),
            Duration::from_secs(30),
            Duration::from_secs(60),
            IsolationMode::Copy,
            true,
            py,
            discovery,
        )
    }

    #[test]
    #[ignore = "requires python on PATH"]
    fn top_level_and_cwd_reach_a_relative_import_tests_package() {
        let Some(py) = python_or_skip() else { return };
        let (dir, calc) = package_project();
        let root = dir.path();
        let plain = package_runner(root, py.clone(), Discovery::default());
        match plain.baseline().unwrap() {
            BaselineStatus::Failed { output } => {
                assert!(output.contains("set `unittest_top_level`"), "{output}");
            }
            other => panic!("relative imports need -t: {other}"),
        }
        let configured = Discovery {
            top_level: Some(root.to_path_buf()),
            cwd: Some(root.join("tests")),
            ..Discovery::default()
        };
        let r = package_runner(root, py, configured);
        assert!(
            matches!(r.baseline().unwrap(), BaselineStatus::Passed { .. }),
            "-t + cwd make the suite pass"
        );
        let killed = r.run(&Arc::new(mutant(calc.clone(), "return 1", "return 2")));
        assert!(matches!(killed.unwrap(), MutantOutcome::Killed { .. }));
        let survived = r.run(&Arc::new(mutant(calc, "return 10", "return 20")));
        assert!(matches!(survived.unwrap(), MutantOutcome::Survived { .. }));
    }

    #[test]
    fn a_top_level_outside_the_project_is_an_error() {
        let Some(py) = python_or_skip() else { return };
        let (dir, _) = project();
        let elsewhere = tempfile::tempdir().unwrap();
        let r = package_runner(
            dir.path(),
            py,
            Discovery {
                top_level: Some(elsewhere.path().to_path_buf()),
                ..Discovery::default()
            },
        );
        let err = r.baseline().unwrap_err().to_string();
        assert!(err.contains("unittest_top_level"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn limits_timeout_shortens_the_per_mutant_cap() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, calc) = project();
        // Stands in for `python -m unittest`: outlives the new cap only.
        let py = dir.path().join("python");
        fs::write(&py, "#!/bin/sh\nsleep 3\nexit 1\n").unwrap();
        fs::set_permissions(&py, fs::Permissions::from_mode(0o755)).unwrap();
        let mut r = runner_timeout(dir.path().join("tests"), py, Duration::from_secs(30));
        r.limits.timeout = Duration::from_millis(300);
        let m = mutant(calc, "return 1", "return 2");
        let o = r.run(&Arc::new(m)).unwrap();
        assert!(matches!(o, MutantOutcome::TimedOut { .. }), "{o:?}");
    }

    /// `--max-memory` reaches the mutant's process: a mutant allocating past
    /// the cap is killed (MemoryError on Linux, the watchdog's SIGKILL on
    /// macOS), and one under it runs as before.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn memory_cap_kills_a_runaway_mutant_only() {
        let Some(py) = python_or_skip() else { return };
        let (dir, calc) = project();
        let mut r = runner_timeout(dir.path().join("tests"), py, Duration::from_secs(30));
        r.limits.mem_cap = Some(256 << 20);
        // Still returns 1, so only the cap can fail `test_f`.
        let hog = mutant(
            calc.clone(),
            "return 1",
            "return (b'x' * (1 << 30), __import__('time').sleep(10))[1] or 1",
        );
        let o = r.run(&Arc::new(hog)).unwrap();
        assert!(matches!(o, MutantOutcome::Killed { .. }), "{o:?}");
        let small = mutant(calc, "return 10", "return 20");
        let o = r.run(&Arc::new(small)).unwrap();
        assert!(matches!(o, MutantOutcome::Survived { .. }), "{o:?}");
    }

    #[test]
    #[ignore = "requires python on PATH"]
    fn hanging_mutant_times_out_and_is_reaped() {
        let Some(py) = python_or_skip() else { return };
        let (dir, calc) = project();
        // Short per-mutant cap so the injected sleep trips the timeout fast.
        let r = runner_timeout(dir.path().join("tests"), py, Duration::from_millis(500));
        // `f` now sleeps 30s when called → exceeds the cap → timed out.
        let m = mutant(calc, "return 1", "return __import__('time').sleep(30)");
        assert!(matches!(
            r.run(&Arc::new(m)).unwrap(),
            MutantOutcome::TimedOut { .. }
        ));
    }

    #[test]
    fn hint_rejects_an_invalid_glob() {
        let tmp = tempfile::tempdir().unwrap();
        let hint = zero_collection_hint(tmp.path(), "test[.py");
        assert!(hint.contains("is not a valid glob"), "got: {hint}");
    }

    /// Stand-in interpreter that exits with `code` for every invocation.
    #[cfg(unix)]
    fn exiting_python(dir: &Path, code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let py = dir.join(format!("python-exit-{code}"));
        fs::write(&py, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        fs::set_permissions(&py, fs::Permissions::from_mode(0o755)).unwrap();
        py
    }

    #[cfg(unix)]
    #[test]
    fn no_tests_ran_exit_is_an_error_not_a_kill() {
        let (dir, calc) = project();
        let py = exiting_python(dir.path(), 5);
        let r = runner_timeout(dir.path().join("tests"), py, Duration::from_secs(30));
        let o = r
            .run(&Arc::new(mutant(calc, "return 1", "return 2")))
            .unwrap();
        match o {
            MutantOutcome::Error { ref message, .. } => {
                assert!(message.contains("no tests ran"), "{message}");
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn count_tests_is_none_when_the_probe_fails() {
        let (dir, _calc) = project();
        let py = exiting_python(dir.path(), 1);
        let tests = dir.path().join("tests");
        let mirror =
            crate::runner::build_mirror(std::slice::from_ref(&tests), IsolationMode::Copy).unwrap();
        assert_eq!(runner(tests, py, None).count_tests(&mirror), None);
    }
}
