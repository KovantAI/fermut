//! `fermut doctor` — diagnose project + environment.
//!
//! Walks the same project discovery as `run`/`init` and checks each
//! required prerequisite: Python interpreter, configured test runner,
//! `coverage` + `pytest-cov` (per-test contexts), `ty` (pre-filter),
//! plus the optional `gh` (for `pr-comment`). Emits one line per
//! check with a status (`ok` / `warn` / `fail`) and a short
//! remediation hint when it isn't `ok`.
//!
//! Exit code: `1` when any `fail` was reported, `0` otherwise. Pass
//! `--strict` to also fail on warnings (useful in CI to gate on a clean
//! environment).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

use crate::config::loader::{ConfigSource, LoadedConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
    /// A check that doesn't apply because it's configured off (e.g. `ty` when
    /// `ty_filter = false`). Shown rather than omitted so the printed list
    /// reconciles with the "required tools" docs; never affects exit code.
    Skip,
}

impl Status {
    fn glyph(self) -> &'static str {
        match self {
            Self::Ok => "ok  ",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }
}

struct Check {
    name: &'static str,
    status: Status,
    detail: String,
    hint: Option<String>,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Ok,
            detail: detail.into(),
            hint: None,
        }
    }
    fn warn(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Warn,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }
    fn fail(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Fail,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }
    fn skip(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Skip,
            detail: detail.into(),
            hint: None,
        }
    }
}

pub(crate) fn doctor(opts: DoctorArgs) -> Result<()> {
    if matches!(opts.format, crate::cli::Format::Json) {
        let report = diagnose(&opts.path);
        println!("{}", serde_json::to_string_pretty(&report)?);
        let n = |k: &str| report["summary"][k].as_u64().unwrap_or(0);
        if fails(n("fail"), n("warn"), opts.strict) {
            std::process::exit(1);
        }
        return Ok(());
    }
    let checks = collect_checks(&opts.path);
    print_checks(&checks);
    let counts = tally(&checks);
    let skip_suffix = if counts.skip > 0 {
        format!(", {} skip", counts.skip)
    } else {
        String::new()
    };
    println!(
        "\nsummary: {} ok, {} warn, {} fail{}",
        counts.ok, counts.warn, counts.fail, skip_suffix
    );

    if fails(counts.fail as u64, counts.warn as u64, opts.strict) {
        std::process::exit(1);
    }
    Ok(())
}

/// Exit-code verdict shared by both output formats.
fn fails(fail: u64, warn: u64, strict: bool) -> bool {
    fail > 0 || (strict && warn > 0)
}

/// Run the same checks as the `doctor` subcommand but return them as a JSON
/// value instead of printing. Shared with the MCP server's `fermut_doctor`
/// tool. `healthy` is `true` when no check failed (warnings don't flip it,
/// matching `doctor`'s default non-strict exit code).
pub(crate) fn diagnose(path: &Path) -> serde_json::Value {
    let checks = collect_checks(path);
    let counts = tally(&checks);
    let check_values: Vec<serde_json::Value> = checks
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name,
                "status": c.status.label(),
                "detail": c.detail,
                "hint": c.hint,
            })
        })
        .collect();
    serde_json::json!({
        "checks": check_values,
        "summary": {
            "ok": counts.ok,
            "warn": counts.warn,
            "fail": counts.fail,
            "skip": counts.skip,
        },
        "healthy": counts.fail == 0,
    })
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Tally {
    ok: usize,
    warn: usize,
    fail: usize,
    skip: usize,
}

fn tally(checks: &[Check]) -> Tally {
    let mut t = Tally::default();
    for c in checks {
        match c.status {
            Status::Ok => t.ok += 1,
            Status::Warn => t.warn += 1,
            Status::Fail => t.fail += 1,
            Status::Skip => t.skip += 1,
        }
    }
    t
}

fn print_checks(checks: &[Check]) {
    let name_width = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in checks {
        println!(
            "  [{}] {:<width$}  {}",
            c.status.glyph(),
            c.name,
            c.detail,
            width = name_width
        );
        if let Some(hint) = &c.hint {
            println!(
                "           {:<width$}  hint: {}",
                "",
                hint,
                width = name_width
            );
        }
    }
}

fn collect_checks(start: &Path) -> Vec<Check> {
    let mut out = Vec::new();

    // ---- config discovery ----
    let loaded = LoadedConfig::load(start).ok();
    out.push(match &loaded {
        Some(c) if c.source == ConfigSource::FermutToml => {
            let name = crate::config::explicit_config()
                .and_then(Path::file_name)
                .map_or("fermut.toml".into(), |n| n.to_string_lossy());
            Check::ok("config", format!("{name} at {}", c.base_dir.display()))
        }
        Some(c) if c.source == ConfigSource::Pyproject => Check::ok(
            "config",
            format!("[tool.fermut] in {}/pyproject.toml", c.base_dir.display()),
        ),
        _ => Check::warn(
            "config",
            "no fermut.toml or [tool.fermut] found",
            "run `fermut init` to generate one",
        ),
    });

    // ---- virtualenv discovery ----
    // Resolve the project's venv (the same walk `run`/`coverage` use) so every
    // tool probe below can look inside it, not just on PATH. This is what lets
    // `fermut doctor` see uv-managed tools without the caller activating the
    // venv or prepending `.venv/bin` to PATH.
    let scope = loaded
        .as_ref()
        .map(|c| c.base_dir.clone())
        .unwrap_or_else(|| start.to_path_buf());
    let venv_python = crate::util::venv::resolve_python(&scope, None);
    let venv_bin: Option<PathBuf> = venv_python
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    out.push(match &venv_bin {
        Some(bin) => Check::ok("venv", format!("probing tools in {}", bin.display())),
        None => Check::skip("venv", "none found — probing tools on PATH only"),
    });
    let vbin = venv_bin.as_deref();

    // ---- python ----
    out.push(check_python(vbin));
    if let Some(py) = &venv_python {
        out.push(check_bytecode(py));
    }

    // ---- test runner ----
    let runner = loaded
        .as_ref()
        .and_then(|c| c.file.runner)
        .unwrap_or(crate::config::RunnerKind::Pytest);
    out.push(check_runner(runner, vbin));

    // ---- coverage + pytest-cov (required; per-test coverage filter) ----
    out.push(check_coverage_binary(vbin));
    out.push(check_pytest_cov(vbin));

    // ---- coverage data ----
    // Prefer the explicitly wired path; otherwise validate the same `.coverage`
    // SQLite DB that `run` auto-discovers at the project root. Without this,
    // doctor would stay silent while a real run silently picks up (or stale-
    // rejects) an auto-discovered DB — the exact divergence doctor exists to
    // surface.
    let coverage_wired = loaded.as_ref().and_then(|c| c.file.coverage.clone());
    if let Some(rel_path) = coverage_wired {
        let base = loaded
            .as_ref()
            .map(|c| c.base_dir.as_path())
            .unwrap_or(start);
        out.push(check_coverage_file(base, &rel_path));
    } else {
        // Mirror `run`'s auto-discovery, which only picks up a real SQLite DB.
        // A stray non-SQLite `.coverage` that run would ignore shouldn't make
        // doctor cry wolf, so gate on the same sniff.
        let root = crate::util::project_root(&scope).unwrap_or_else(|| scope.clone());
        let candidate = root.join(".coverage");
        if candidate.is_file() && matches!(crate::coverage::db::is_sqlite(&candidate), Ok(true)) {
            out.push(check_coverage_file(&root, Path::new(".coverage")));
        }
    }

    // ---- ty (on by default; only skipped if explicitly disabled) ----
    let ty_on = loaded
        .as_ref()
        .and_then(|c| c.file.ty_filter)
        .unwrap_or(true);
    if ty_on {
        out.push(ty_check(
            tool_version(&["ty", "--version"], vbin),
            crate::filter::ty::env_disables_embedded(),
        ));
    } else {
        // Surface it as skipped instead of dropping the row — otherwise the
        // output (where `ty` is listed as required) silently lacks a `ty`
        // line and the user can't tell if it passed or wasn't checked.
        out.push(Check::skip("ty", "disabled (ty_filter = false)"));
    }

    // ---- ruff (only when explicitly enabled) ----
    if loaded.as_ref().and_then(|c| c.file.ruff_filter) == Some(true) {
        out.push(check_tool(
            "ruff",
            &["ruff", "--version"],
            "lint pre-filter",
            "uv tool install ruff",
            /* required */ true,
            vbin,
        ));
    }

    // ---- gh (always optional, used by `fermut pr-comment`) ----
    out.push(check_tool(
        "gh",
        &["gh", "--version"],
        "needed for `fermut pr-comment`",
        "install GitHub CLI: https://cli.github.com",
        /* required */ false,
        vbin,
    ));

    // ---- common gotchas ----
    out.extend(check_gotchas(loaded.as_ref()));

    out
}

/// Share of the venv's `site-packages` modules with a cached `.pyc`. Every
/// suite spawn runs under `PYTHONDONTWRITEBYTECODE` (stale-bytecode guard), so
/// a dependency that was never compiled is recompiled on every mutant's
/// import; uv doesn't compile at install time unless asked.
const BYTECODE_PROBE: &str = "\
import os, sysconfig, importlib.util as u
p = sysconfig.get_paths()['purelib']; c = t = 0
for d, ds, fs in os.walk(p):
    ds[:] = [x for x in ds if x != '__pycache__']
    for f in fs:
        if f.endswith('.py'):
            t += 1; c += os.path.exists(u.cache_from_source(os.path.join(d, f)))
print(c, t, p)";

fn check_bytecode(python: &Path) -> Check {
    let probed =
        crate::util::retry_etxtbsy(|| Command::new(python).args(["-c", BYTECODE_PROBE]).output())
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let text = String::from_utf8_lossy(&o.stdout).into_owned();
                let mut it = text.trim_end().splitn(3, ' ');
                let compiled = it.next()?.parse().ok()?;
                let total = it.next()?.parse().ok()?;
                Some((compiled, total, it.next()?.to_string()))
            });
    match probed {
        Some((compiled, total, site)) => {
            let fix = format!("{} -m compileall -q -j 0 {site}", python.display());
            bytecode_verdict(compiled, total, &fix)
        }
        None => Check::skip("bytecode", "couldn't probe the venv's site-packages"),
    }
}

fn bytecode_verdict(compiled: usize, total: usize, fix: &str) -> Check {
    let pct = (compiled * 100).checked_div(total).unwrap_or(100);
    let detail = format!("{pct}% of site-packages modules precompiled ({compiled}/{total})");
    if pct >= 80 {
        Check::ok("bytecode", detail)
    } else {
        Check::warn(
            "bytecode",
            format!("{detail}; uncompiled deps recompile on every mutant spawn"),
            format!("run `{fix}`; set `UV_COMPILE_BYTECODE=1` so future uv installs compile"),
        )
    }
}

fn check_python(venv_bin: Option<&Path>) -> Check {
    let candidates = ["python3", "python"];
    let probed: Vec<(&str, Option<String>)> = candidates
        .into_iter()
        .map(|bin| (bin, tool_version(&[bin, "--version"], venv_bin)))
        .collect();
    pick_python(&probed)
}

fn pick_python(probed: &[(&str, Option<String>)]) -> Check {
    let mut first_problem: Option<Check> = None;
    let mut any_found = false;
    for (bin, version) in probed {
        let Some(version) = version else {
            continue;
        };
        any_found = true;
        match parse_python_version(version) {
            Some(parsed) if parsed >= (3, 10) => {
                return Check::ok("python", format!("{bin} {version}"));
            }
            Some(_) => {
                if first_problem.is_none() {
                    first_problem = Some(Check::fail(
                        "python",
                        format!("{bin} {version} (3.10 is the supported minimum)"),
                        "upgrade Python or pass a newer interpreter via PATH — \
                         older versions may still run but are unsupported",
                    ));
                }
            }
            None => {
                if first_problem.is_none() {
                    first_problem = Some(Check::warn(
                        "python",
                        format!("{bin} {version} (could not parse version)"),
                        "ensure `python --version` prints `Python X.Y.Z`",
                    ));
                }
            }
        }
    }
    if any_found {
        return first_problem.expect("any_found implies a problem was recorded");
    }
    Check::fail(
        "python",
        "no `python` or `python3` on PATH",
        "install Python ≥ 3.10",
    )
}

fn parse_python_version(s: &str) -> Option<(u32, u32)> {
    // Output is `Python 3.12.3` (or similar). Be permissive.
    let trimmed = s.trim().trim_start_matches("Python").trim();
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

fn check_runner(runner: crate::config::RunnerKind, venv_bin: Option<&Path>) -> Check {
    match runner {
        crate::config::RunnerKind::Pytest => check_tool(
            "pytest",
            &["pytest", "--version"],
            "configured runner",
            "pipx install pytest  (or `uv add --dev pytest`)",
            /* required */ true,
            venv_bin,
        ),
        crate::config::RunnerKind::Rstest => check_tool(
            "rstest",
            &["rstest", "--version"],
            "configured runner",
            "pipx install rstest  (or `uv add --dev rstest`)",
            /* required */ true,
            venv_bin,
        ),
        crate::config::RunnerKind::Unittest => {
            // Stdlib; presence implies Python is present.
            Check::ok("runner", "unittest (stdlib)")
        }
    }
}

fn check_coverage_binary(venv_bin: Option<&Path>) -> Check {
    check_tool(
        "coverage",
        &["coverage", "--version"],
        "needed to build per-test coverage (`fermut coverage`)",
        "uv add --dev coverage  (or pip install coverage)",
        /* required */ true,
        venv_bin,
    )
}

fn check_pytest_cov(venv_bin: Option<&Path>) -> Check {
    // pytest-cov isn't a binary; probe the Python interpreter that fermut
    // would actually launch tests against — the venv's `python` when one is
    // discovered (venv_bin prepends it to PATH), else `python3` on PATH.
    let probe = [
        "python3",
        "-c",
        "import pytest_cov; print(pytest_cov.__version__)",
    ];
    match tool_version(&probe, venv_bin) {
        Some(v) => Check::ok(
            "pytest-cov",
            format!("pytest-cov {v} — per-test coverage contexts"),
        ),
        None => Check::fail(
            "pytest-cov",
            "not importable from python3 (per-test coverage contexts)",
            "uv add --dev pytest-cov  (or pip install pytest-cov)",
        ),
    }
}

/// `fermut coverage` writes only the SQLite DB; an export takes a second step.
const JSON_RECIPE: &str = "`fermut coverage`, then `coverage json --show-contexts` \
     (or drop the `coverage` key: fermut reads `.coverage` directly)";

/// The command that writes the coverage file at `path`.
fn coverage_recipe(base: &Path, path: &Path) -> String {
    if path.extension().is_some_and(|e| e == "json") {
        JSON_RECIPE.to_owned()
    } else if path == base.join(".coverage") {
        "`fermut coverage`".to_owned()
    } else {
        format!("`fermut coverage --output {}`", path.display())
    }
}

fn check_coverage_file(base: &Path, rel: &Path) -> Check {
    let path = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        base.join(rel)
    };
    if !path.is_file() {
        return Check::warn(
            "coverage-data",
            format!("{} not found", path.display()),
            format!("create it with {}", coverage_recipe(base, &path)),
        );
    }
    // fermut ingests either format: coverage.py's native `.coverage` SQLite DB
    // or a `coverage json` export. Sniff the format and validate per-test
    // contexts accordingly — the old JSON-only text scan false-failed on a
    // SQLite DB, which fermut now reads directly.
    match crate::coverage::db::is_sqlite(&path) {
        Ok(true) => check_coverage_sqlite(&path, &coverage_recipe(base, &path)),
        Ok(false) => check_coverage_json(&path),
        Err(e) => Check::fail(
            "coverage-data",
            format!("{}: {e}", path.display()),
            "regenerate the coverage report",
        ),
    }
}

/// Validate a `coverage json` export has per-test contexts.
fn check_coverage_json(path: &Path) -> Check {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if text.contains("\"contexts\"") {
                Check::ok(
                    "coverage-data",
                    format!("{} (JSON export, has per-test contexts)", path.display()),
                )
            } else {
                Check::fail(
                    "coverage-data",
                    format!("{} (JSON export) has no per-test contexts", path.display()),
                    format!("regenerate it with {JSON_RECIPE}"),
                )
            }
        }
        Err(e) => Check::fail(
            "coverage-data",
            format!("{}: {e}", path.display()),
            "regenerate the coverage report",
        ),
    }
}

/// Validate a coverage.py `.coverage` SQLite DB has recorded per-test contexts
/// (a `context` table with pytest-nodeid rows, not just the empty default or a
/// single static label).
fn check_coverage_sqlite(path: &Path, recipe: &str) -> Check {
    let conn = match crate::coverage::db::open_read_only(path) {
        Ok(c) => c,
        Err(e) => {
            return Check::fail(
                "coverage-data",
                format!("{}: {e:#}", path.display()),
                "regenerate the coverage report",
            );
        }
    };
    // coverage.py always stores one empty-string context (the default, no
    // `--cov-context`). A single *static* label (`coverage run --context=LABEL`)
    // is also non-empty but is NOT per-test — counting `context != ''` would
    // green-light it. Per-test contexts are pytest nodeids, which always contain
    // `::` (e.g. `tests/test_x.py::test_foo`); require that marker so a static
    // label can't masquerade as per-test data.
    let named = crate::coverage::db::per_test_contexts(&conn);
    match named {
        Ok(n) if n > 0 => Check::ok(
            "coverage-data",
            format!("{} (SQLite DB, {n} per-test contexts)", path.display()),
        ),
        Ok(_) => Check::fail(
            "coverage-data",
            format!("{} (SQLite DB) has no per-test contexts", path.display()),
            format!("regenerate it with {recipe} (a bare `coverage run --context=LABEL` is not per-test)"),
        ),
        Err(e) => Check::fail(
            "coverage-data",
            format!("{}: reading `context` table: {e}", path.display()),
            "regenerate the coverage report (needs a coverage.py `.coverage` DB)",
        ),
    }
}

/// `run` type-checks in-process by default, so a missing `ty` binary only
/// matters when `FERMUT_TY_EMBEDDED=0` forces the subprocess path (or as the
/// fallback if the embedded build fails, hence the warning).
fn ty_check(version: Option<String>, embedded_disabled: bool) -> Check {
    const PURPOSE: &str = "type-aware mutant pre-filter";
    const HINT: &str = "uv tool install ty";
    match version {
        Some(v) => Check::ok("ty", format!("{v} — {PURPOSE}")),
        None if embedded_disabled => Check::fail(
            "ty",
            format!("not on PATH and FERMUT_TY_EMBEDDED=0 ({PURPOSE})"),
            HINT,
        ),
        None => Check::warn(
            "ty",
            "binary not on PATH; run uses the embedded checker (binary is only the fallback)",
            HINT,
        ),
    }
}

fn check_tool(
    name: &'static str,
    cmd: &[&str],
    purpose: &str,
    install_hint: &str,
    required: bool,
    venv_bin: Option<&Path>,
) -> Check {
    match tool_version(cmd, venv_bin) {
        Some(v) => Check::ok(name, format!("{v} — {purpose}")),
        None if required => Check::fail(name, format!("not on PATH ({purpose})"), install_hint),
        None => Check::warn(name, format!("not on PATH ({purpose})"), install_hint),
    }
}

/// Probe a tool's `--version` (or similar). When `venv_bin` is set — the
/// project's virtualenv `bin/` — it is prepended to the child's PATH, so a bare
/// `pytest`/`coverage`/`python` resolves to the venv's copy first and falls
/// back to PATH only when the venv lacks it. This is why `fermut doctor` no
/// longer needs the caller to activate the venv (or prepend `.venv/bin` to PATH
/// by hand) to see uv-managed tools.
fn tool_version(cmd: &[&str], venv_bin: Option<&Path>) -> Option<String> {
    let (head, tail) = cmd.split_first()?;
    let mut command = Command::new(head);
    command.args(tail);
    if let Some(bin) = venv_bin {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin.to_path_buf()];
        paths.extend(std::env::split_paths(&existing));
        if let Ok(joined) = std::env::join_paths(paths) {
            command.env("PATH", joined);
        }
    }
    let out = crate::util::retry_etxtbsy(|| command.output()).ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    // Some tools (e.g. older `python`) print version to stderr.
    let text = if stdout.is_empty() { stderr } else { stdout };
    if text.is_empty() {
        None
    } else {
        Some(text.lines().next().unwrap_or(&text).to_string())
    }
}

fn check_gotchas(loaded: Option<&LoadedConfig>) -> Vec<Check> {
    let Some(loaded) = loaded else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // Hypothesis seed: if the project depends on hypothesis but no seed is
    // pinned, survivor lists can flicker between runs.
    if project_uses_hypothesis(&loaded.base_dir) && loaded.file.hypothesis_seed.is_none() {
        out.push(Check::warn(
            "hypothesis",
            "project uses Hypothesis but no `hypothesis_seed` is pinned",
            "set `hypothesis_seed = <N>` in fermut.toml (or pass --hypothesis-seed)",
        ));
    }

    // Tests paths sanity.
    for t in loaded.tests() {
        if !t.exists() {
            out.push(Check::fail(
                "tests",
                format!("{} does not exist", t.display()),
                "create it or fix `tests = ...` in the config",
            ));
        }
    }

    // Stale legacy mutation-tool artifacts. These directories contain
    // copies of the source + tests with duplicate basenames, which
    // breaks pytest collection (`ModuleNotFoundError: No module named
    // 'foo.bar_test'`) before fermut even gets a chance to run.
    if let Some(check) = check_legacy_mutation_artifacts(&loaded.base_dir) {
        out.push(check);
    }

    out
}

fn check_legacy_mutation_artifacts(base: &Path) -> Option<Check> {
    // Known artifact directories from prior mutation tools.
    //
    //  - `mutants/`         — mutmut 2.x / 3.x output (contains a `tests/`
    //                         subtree that pytest will collect by default).
    //  - `.mutmut-cache/`   — mutmut session DB; harmless on its own but
    //                         signals leftover state.
    //  - `cosmic-ray-data/` — cosmic-ray work dir.
    //  - `.cache/mutpy/`    — mutpy session dir.
    const ARTIFACTS: &[&str] = &[
        "mutants",
        ".mutmut-cache",
        "cosmic-ray-data",
        ".cache/mutpy",
    ];

    let found: Vec<&str> = ARTIFACTS
        .iter()
        .copied()
        .filter(|name| base.join(name).exists())
        .collect();
    if found.is_empty() {
        return None;
    }

    // Severity hinges on whether the artifact actually breaks pytest
    // collection. `mutants/tests` is the common offender — collect-time
    // ModuleNotFoundError. Other artifacts are noisy but not fatal.
    let breaks_pytest = found
        .iter()
        .any(|name| base.join(name).join("tests").is_dir());

    let detail = format!(
        "found legacy mutation-tool artifact(s): {}",
        found.join(", ")
    );
    let hint = if breaks_pytest {
        "delete the directory or pass `--ignore=<dir>` to pytest \
         (e.g. `pytest --ignore=mutants`) — duplicate test modules will \
         break collection otherwise"
    } else {
        "delete to avoid accidental inclusion in coverage or mutation runs"
    };

    Some(Check::warn("legacy-artifacts", detail, hint))
}

fn project_uses_hypothesis(base: &Path) -> bool {
    let pyproject = base.join("pyproject.toml");
    if let Ok(text) = std::fs::read_to_string(&pyproject) {
        if text.contains("hypothesis") {
            return true;
        }
    }
    for lock in ["uv.lock", "poetry.lock", "pdm.lock", "Pipfile.lock"] {
        if let Ok(text) = std::fs::read_to_string(base.join(lock)) {
            if text.contains("hypothesis") {
                return true;
            }
        }
    }
    false
}

#[derive(clap::Args, Debug)]
pub(crate) struct DoctorArgs {
    /// Where to start the project-root walk. Defaults to cwd.
    #[arg(default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Treat warnings as failures (exit non-zero on any warn).
    #[arg(long)]
    pub(crate) strict: bool,

    /// `json`: the checks as one JSON object (as the MCP `fermut_doctor`
    /// tool returns them). Exit code as for `human`.
    #[arg(long, value_enum, default_value = "human")]
    pub(crate) format: crate::cli::Format,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn tool_version_finds_a_tool_only_in_the_venv_bin() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A fake tool that exists ONLY in the venv bin, not on PATH.
        let tool = bin.join("fermut-faketool");
        std::fs::write(&tool, "#!/bin/sh\necho 'faketool 9.9.9'\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Without the venv bin, the bare name is not on PATH → not found.
        assert!(tool_version(&["fermut-faketool"], None).is_none());
        // With the venv bin prepended, it resolves.
        let v = tool_version(&["fermut-faketool"], Some(&bin));
        assert_eq!(v.as_deref(), Some("faketool 9.9.9"));
    }

    #[test]
    fn bytecode_verdict_warns_below_80_percent() {
        assert_eq!(bytecode_verdict(7720, 17996, "x").status, Status::Warn);
        assert_eq!(bytecode_verdict(17900, 17996, "x").status, Status::Ok);
        assert_eq!(bytecode_verdict(0, 0, "x").status, Status::Ok);
    }

    #[test]
    fn parse_python_version_handles_common_formats() {
        assert_eq!(parse_python_version("Python 3.12.3"), Some((3, 12)));
        assert_eq!(parse_python_version("Python 3.10.14+"), Some((3, 10)));
        assert_eq!(parse_python_version("3.11.0"), Some((3, 11)));
        assert_eq!(parse_python_version("garbage"), None);
    }

    #[test]
    fn fails_on_any_fail_and_on_warn_only_when_strict() {
        assert!(!fails(0, 0, false));
        assert!(!fails(0, 0, true));
        assert!(fails(1, 0, false));
        assert!(fails(1, 0, true));
        assert!(!fails(0, 1, false));
        assert!(fails(0, 1, true));
    }

    #[test]
    fn tally_counts_by_status() {
        let checks = vec![
            Check::ok("a", "x"),
            Check::ok("b", "x"),
            Check::warn("c", "x", "y"),
            Check::fail("d", "x", "y"),
            Check::skip("e", "off"),
        ];
        let t = tally(&checks);
        assert_eq!(
            t,
            Tally {
                ok: 2,
                warn: 1,
                fail: 1,
                skip: 1,
            }
        );
    }

    #[test]
    fn missing_ty_fails_only_when_embedded_disabled() {
        assert_eq!(ty_check(None, false).status, Status::Warn);
        assert_eq!(ty_check(None, true).status, Status::Fail);
        assert_eq!(ty_check(Some("ty 0.1".into()), true).status, Status::Ok);
    }

    #[test]
    fn skip_status_never_counts_as_failure() {
        // A skipped check must not push fail/warn — doctor stays green.
        let t = tally(&[Check::skip("ty", "disabled (ty_filter = false)")]);
        assert_eq!(t.fail, 0);
        assert_eq!(t.warn, 0);
        assert_eq!(t.skip, 1);
    }

    #[test]
    fn a_missing_coverage_file_hints_the_command_that_writes_it() {
        let base = Path::new("/no/such/project");
        let hint = |rel: &str| check_coverage_file(base, Path::new(rel)).hint.unwrap();
        assert_eq!(hint(".coverage"), "create it with `fermut coverage`");
        assert_eq!(
            hint("build/cov.db"),
            format!(
                "create it with `fermut coverage --output {}`",
                base.join("build/cov.db").display()
            )
        );
        assert!(hint("coverage.json").contains("coverage json --show-contexts"));
    }

    #[test]
    fn check_coverage_file_flags_missing_contexts() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("coverage.json");
        std::fs::write(&p, "{\"meta\": {}}").unwrap();
        let c = check_coverage_file(tmp.path(), Path::new("coverage.json"));
        assert_eq!(c.status, Status::Fail);
    }

    #[test]
    fn check_coverage_file_accepts_contexts() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("coverage.json");
        std::fs::write(&p, "{\"files\": {\"x.py\": {\"contexts\": {}}}}").unwrap();
        let c = check_coverage_file(tmp.path(), Path::new("coverage.json"));
        assert_eq!(c.status, Status::Ok);
    }

    #[test]
    fn check_coverage_file_accepts_sqlite_with_contexts() {
        // A coverage.py `.coverage` DB with per-test contexts must pass — the
        // old JSON text scan false-failed on the SQLite magic header.
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute("CREATE TABLE context (id integer, context text)", [])
            .unwrap();
        // The empty default context plus one real per-test context.
        conn.execute("INSERT INTO context VALUES (0, '')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO context VALUES (1, 'tests/test_x.py::test_foo|run')",
            [],
        )
        .unwrap();
        drop(conn);
        let c = check_coverage_file(tmp.path(), Path::new(".coverage"));
        assert_eq!(c.status, Status::Ok, "detail: {}", c.detail);
    }

    #[test]
    fn check_coverage_file_flags_sqlite_without_contexts() {
        // A DB with only the empty default context has no per-test data.
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute("CREATE TABLE context (id integer, context text)", [])
            .unwrap();
        conn.execute("INSERT INTO context VALUES (0, '')", [])
            .unwrap();
        drop(conn);
        let c = check_coverage_file(tmp.path(), Path::new(".coverage"));
        assert_eq!(c.status, Status::Fail, "detail: {}", c.detail);
    }

    #[test]
    fn check_coverage_file_flags_sqlite_static_label_only() {
        // A single non-empty *static* label (`coverage run --context=LABEL`) is
        // not per-test data — it lacks a pytest `::` nodeid marker and must fail.
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".coverage");
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute("CREATE TABLE context (id integer, context text)", [])
            .unwrap();
        conn.execute("INSERT INTO context VALUES (0, '')", [])
            .unwrap();
        conn.execute("INSERT INTO context VALUES (1, 'mylabel')", [])
            .unwrap();
        drop(conn);
        let c = check_coverage_file(tmp.path(), Path::new(".coverage"));
        assert_eq!(c.status, Status::Fail, "detail: {}", c.detail);
    }

    #[test]
    fn check_coverage_file_warns_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let c = check_coverage_file(tmp.path(), Path::new("coverage.json"));
        assert_eq!(c.status, Status::Warn);
    }

    #[test]
    fn pick_python_falls_through_when_first_candidate_too_old() {
        let probed = vec![
            ("python3", Some("Python 3.9.18".to_string())),
            ("python", Some("Python 3.11.7".to_string())),
        ];
        let c = pick_python(&probed);
        assert_eq!(c.status, Status::Ok);
        assert!(c.detail.contains("python "), "got: {}", c.detail);
        assert!(c.detail.contains("3.11.7"), "got: {}", c.detail);
    }

    #[test]
    fn pick_python_falls_through_when_first_candidate_unparseable() {
        let probed = vec![
            ("python3", Some("weird custom build".to_string())),
            ("python", Some("Python 3.12.1".to_string())),
        ];
        let c = pick_python(&probed);
        assert_eq!(c.status, Status::Ok);
        assert!(c.detail.contains("3.12.1"), "got: {}", c.detail);
    }

    #[test]
    fn pick_python_reports_fail_when_all_candidates_too_old() {
        let probed = vec![
            ("python3", Some("Python 3.9.18".to_string())),
            ("python", Some("Python 3.8.10".to_string())),
        ];
        let c = pick_python(&probed);
        assert_eq!(c.status, Status::Fail);
        // First problem wins: python3.
        assert!(c.detail.contains("python3"), "got: {}", c.detail);
    }

    #[test]
    fn pick_python_reports_fail_when_no_candidates_on_path() {
        let probed: Vec<(&str, Option<String>)> = vec![("python3", None), ("python", None)];
        let c = pick_python(&probed);
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("no `python`"), "got: {}", c.detail);
    }

    #[test]
    fn pick_python_skips_missing_candidate_and_uses_next() {
        let probed = vec![
            ("python3", None),
            ("python", Some("Python 3.11.0".to_string())),
        ];
        let c = pick_python(&probed);
        assert_eq!(c.status, Status::Ok);
        assert!(c.detail.contains("3.11.0"), "got: {}", c.detail);
    }

    #[test]
    fn project_uses_hypothesis_detects_pyproject_mention() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[project]\ndependencies = [\"hypothesis\"]\n",
        )
        .unwrap();
        assert!(project_uses_hypothesis(tmp.path()));
    }

    #[test]
    fn legacy_artifacts_silent_when_clean() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(check_legacy_mutation_artifacts(tmp.path()).is_none());
    }

    #[test]
    fn legacy_artifacts_warns_on_mutmut_output() {
        let tmp = tempfile::tempdir().unwrap();
        // mutmut's `mutants/tests/` is the collection-breaker.
        std::fs::create_dir_all(tmp.path().join("mutants/tests")).unwrap();
        let c = check_legacy_mutation_artifacts(tmp.path()).expect("should detect");
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.contains("mutants"));
        assert!(c.hint.as_deref().unwrap().contains("--ignore="));
    }

    #[test]
    fn legacy_artifacts_warns_on_cache_only() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".mutmut-cache")).unwrap();
        let c = check_legacy_mutation_artifacts(tmp.path()).expect("should detect");
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.contains(".mutmut-cache"));
    }

    fn find<'a>(checks: &'a [Check], name: &str) -> &'a Check {
        checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no `{name}` row"))
    }

    /// Temp project root. The `.git` marker stops the `.venv` ancestor walk.
    fn project() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        tmp
    }

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn status_fail_glyph_and_label() {
        assert_eq!(Status::Fail.glyph(), "fail");
        assert_eq!(Status::Fail.label(), "fail");
    }

    #[test]
    fn collect_checks_follows_fermut_toml() {
        let tmp = project();
        std::fs::write(
            tmp.path().join("fermut.toml"),
            "runner = \"unittest\"\ncoverage = \"cov.json\"\nty_filter = false\n\
             ruff_filter = true\ntests = \"missing_tests\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "deps = [\"hypothesis\"]\n",
        )
        .unwrap();
        std::fs::create_dir(tmp.path().join("mutants")).unwrap();

        let checks = collect_checks(tmp.path());
        assert_eq!(find(&checks, "config").status, Status::Ok);
        assert_eq!(find(&checks, "runner").detail, "unittest (stdlib)");
        let cov = find(&checks, "coverage-data");
        assert_eq!(cov.status, Status::Warn);
        assert!(cov.detail.contains("cov.json"), "got: {}", cov.detail);
        assert_eq!(find(&checks, "ty").status, Status::Skip);
        find(&checks, "ruff");
        assert_eq!(find(&checks, "tests").status, Status::Fail);
        assert_eq!(find(&checks, "hypothesis").status, Status::Warn);
        assert_eq!(find(&checks, "legacy-artifacts").status, Status::Warn);
    }

    #[test]
    fn collect_checks_reads_pyproject_and_autodiscovers_sqlite() {
        let tmp = project();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[tool.fermut]\nrunner = \"rstest\"\n",
        )
        .unwrap();
        // Hypothesis only in the lockfile, not pyproject.
        std::fs::write(tmp.path().join("uv.lock"), "name = \"hypothesis\"\n").unwrap();
        let conn = rusqlite::Connection::open(tmp.path().join(".coverage")).unwrap();
        conn.execute("CREATE TABLE context (id integer, context text)", [])
            .unwrap();
        conn.execute("INSERT INTO context VALUES (1, 't.py::test_a')", [])
            .unwrap();
        drop(conn);

        let checks = collect_checks(tmp.path());
        let config = find(&checks, "config");
        assert!(
            config.detail.contains("pyproject.toml"),
            "got: {}",
            config.detail
        );
        find(&checks, "rstest");
        assert_eq!(find(&checks, "coverage-data").status, Status::Ok);
        assert_eq!(find(&checks, "hypothesis").status, Status::Warn);
        // ruff is off by default → no row.
        assert!(checks.iter().all(|c| c.name != "ruff"));
    }

    #[cfg(unix)]
    #[test]
    fn collect_checks_probes_a_dot_venv() {
        if std::env::var_os("VIRTUAL_ENV").is_some() {
            return; // VIRTUAL_ENV wins over `.venv` discovery.
        }
        let tmp = project();
        script(&tmp.path().join(".venv/bin"), "python", "echo '9 10 /site'");
        let checks = collect_checks(tmp.path());
        assert_eq!(find(&checks, "venv").status, Status::Ok);
        assert_eq!(find(&checks, "bytecode").status, Status::Ok);
    }

    #[test]
    fn gotchas_empty_without_config() {
        assert!(check_gotchas(None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn check_bytecode_parses_probe_or_skips() {
        let tmp = tempfile::tempdir().unwrap();
        let low = script(tmp.path(), "low", "echo '1 10 /site'");
        let c = check_bytecode(&low);
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.contains("(1/10)"), "got: {}", c.detail);
        assert!(c.hint.unwrap().contains("compileall -q -j 0 /site"));

        let broken = script(tmp.path(), "broken", "exit 1");
        assert_eq!(check_bytecode(&broken).status, Status::Skip);
        let garbage = script(tmp.path(), "garbage", "echo nonsense");
        assert_eq!(check_bytecode(&garbage).status, Status::Skip);
    }

    #[cfg(unix)]
    #[test]
    fn tool_version_rejects_failure_and_empty_output_uses_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();
        script(bin, "fermut-fails", "echo 'x 1.0'; exit 3");
        script(bin, "fermut-silent", "true");
        script(bin, "fermut-stderr", "echo 'err 2.0' >&2");
        assert_eq!(tool_version(&["fermut-fails"], Some(bin)), None);
        assert_eq!(tool_version(&["fermut-silent"], Some(bin)), None);
        assert_eq!(
            tool_version(&["fermut-stderr"], Some(bin)).as_deref(),
            Some("err 2.0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_pytest_cov_fails_when_not_importable() {
        let tmp = tempfile::tempdir().unwrap();
        script(tmp.path(), "python3", "exit 1");
        assert_eq!(check_pytest_cov(Some(tmp.path())).status, Status::Fail);
    }

    #[test]
    fn check_tool_missing_is_fail_when_required_else_warn() {
        let cmd = ["fermut-definitely-not-a-tool"];
        assert_eq!(
            check_tool("x", &cmd, "p", "h", true, None).status,
            Status::Fail
        );
        assert_eq!(
            check_tool("x", &cmd, "p", "h", false, None).status,
            Status::Warn
        );
    }

    #[test]
    fn check_coverage_file_honours_absolute_path() {
        let tmp = tempfile::tempdir().unwrap();
        let abs = tmp.path().join("elsewhere.json");
        let c = check_coverage_file(Path::new("/unused"), &abs);
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.contains("elsewhere.json"), "got: {}", c.detail);
    }

    #[test]
    fn check_coverage_file_fails_on_non_utf8_json() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("coverage.json"), [0xff, 0xfe, 0xfd]).unwrap();
        let c = check_coverage_file(tmp.path(), Path::new("coverage.json"));
        assert_eq!(c.status, Status::Fail);
    }

    #[test]
    fn check_coverage_file_fails_on_sqlite_without_context_table() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open(tmp.path().join(".coverage")).unwrap();
        conn.execute("CREATE TABLE other (x integer)", []).unwrap();
        drop(conn);
        let c = check_coverage_file(tmp.path(), Path::new(".coverage"));
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("context` table"), "got: {}", c.detail);
    }

    #[cfg(unix)]
    #[test]
    fn check_coverage_file_fails_when_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".coverage");
        std::fs::write(&p, "x").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&p).is_ok() {
            return; // running as root: permissions don't bite.
        }
        let c = check_coverage_file(tmp.path(), Path::new(".coverage"));
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains(".coverage"), "got: {}", c.detail);
    }

    #[test]
    fn project_uses_hypothesis_detects_lockfile_mention() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!project_uses_hypothesis(tmp.path()));
        std::fs::write(tmp.path().join("uv.lock"), "name = \"hypothesis\"\n").unwrap();
        assert!(project_uses_hypothesis(tmp.path()));
    }
}
