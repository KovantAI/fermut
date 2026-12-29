//! TOML schema for `fermut.toml` and `[tool.fermut]` in `pyproject.toml`.
//!
//! All fields are optional; the runtime [`Config`](super::Config) layers CLI
//! args on top of these defaults. Unknown keys are rejected so typos surface
//! immediately.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

use super::{CacheScope, IsolationMode, RunnerKind};

/// `operators = "..."`, accepting the pre-0.7 name `"default"` as `classic`
/// with a warning (serde's `alias` would accept it silently).
fn operators_with_deprecated_default<'de, D>(
    d: D,
) -> Result<Option<crate::config::OperatorProfile>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::IntoDeserializer;
    let name = String::deserialize(d)?;
    if name == "default" {
        tracing::warn!("{}", super::DEPRECATED_DEFAULT_PROFILE);
        return Ok(Some(crate::config::OperatorProfile::Classic));
    }
    crate::config::OperatorProfile::deserialize(name.into_deserializer()).map(Some)
}

/// `source_root`, `tests`: one path or a list of them.
fn one_or_more_paths<'de, D>(d: D) -> Result<Vec<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected a path or a list of paths")]
    enum Paths {
        One(PathBuf),
        Many(Vec<PathBuf>),
    }
    match Paths::deserialize(d)? {
        Paths::One(p) => Ok(vec![p]),
        Paths::Many(v) if v.is_empty() => Err(serde::de::Error::custom(
            "the list is empty; name a path or drop the key",
        )),
        Paths::Many(v) => Ok(v),
    }
}

/// Mirror of the TOML schema. Every field optional so partial files work.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct FileConfig {
    /// Empty: unset.
    #[serde(deserialize_with = "one_or_more_paths")]
    pub source_root: Vec<PathBuf>,
    /// Empty: unset.
    #[serde(deserialize_with = "one_or_more_paths")]
    pub tests: Vec<PathBuf>,
    pub jobs: Option<usize>,
    pub timeout: Option<u64>,
    pub ty_filter: Option<bool>,
    pub ruff_filter: Option<bool>,
    /// Trivial Compiler Equivalence pre-filter: drop mutants that `compile()`
    /// to a byte-identical code object. Default false; CLI `--tce` overrides.
    pub tce: Option<bool>,
    pub experimental: Option<bool>,
    pub mutate_migrations: Option<bool>,
    pub parity: Option<bool>,
    #[serde(deserialize_with = "operators_with_deprecated_default")]
    pub operators: Option<crate::config::OperatorProfile>,
    pub ops: Option<Vec<String>>,
    pub skip_ops: Option<Vec<String>>,
    pub diff_only: Option<String>,
    pub since: Option<String>,
    pub coverage: Option<PathBuf>,
    pub hypothesis_seed: Option<u64>,
    pub pytest_args: Option<Vec<String>>,
    pub cache: Option<bool>,
    pub cache_path: Option<PathBuf>,
    /// Fraction (0.0–1.0) of killer-keyed cache hits audited per run. Default
    /// 0.05; 0 disables. CLI `--cache-audit-rate` / `--no-cache-audit` win.
    pub cache_audit_rate: Option<f64>,
    /// Smart test ordering: cold-start coverage-breadth prior, then
    /// historical-killer lifted first. Default true; CLI `--no-smart-order`
    /// overrides.
    pub smart_order: Option<bool>,
    /// Load fermut's reporter plugin into per-mutant pytest runs for exact
    /// outcomes (import breaks, the killing test). Default true; CLI
    /// `--no-pytest-plugin` overrides.
    pub pytest_plugin: Option<bool>,
    /// Run function-body mutants from a schema by forking a warm pytest
    /// process. Default on wherever it can run (pytest runner, Unix); `false`
    /// turns it off, `true` makes an unsupported setup an error. CLI
    /// `--no-schemata` / `--schemata` override.
    pub schemata: Option<bool>,
    /// Path to the advisory kill-order sidecar. Default
    /// `<artifact_root>/.fermut/kill-order.json`; relative paths resolve
    /// against the config file's directory.
    pub kill_order_path: Option<PathBuf>,
    pub history: Option<bool>,
    pub history_path: Option<PathBuf>,
    pub sample: Option<f64>,
    pub sample_seed: Option<u64>,
    pub shard: Option<String>,
    pub runner: Option<RunnerKind>,
    /// What `fermut coverage` measures with; `--runner` overrides.
    pub coverage_runner: Option<crate::config::CoverageRunner>,
    /// Interpreter (path) or virtualenv (dir) to run pytest with. When set,
    /// fermut invokes `<python> -m pytest` instead of a bare `pytest` from
    /// PATH. A relative value resolves against the config's base dir.
    pub python: Option<PathBuf>,
    /// Glob for `unittest discover -p` (the `unittest` runner only). The
    /// unittest default `test*.py` misses `*_test.py`; set e.g. `"*_test.py"`
    /// to match that convention. Ignored by pytest/rstest.
    pub unittest_pattern: Option<String>,
    /// `unittest discover -t` (the `unittest` runner only): the directory test
    /// modules are imported relative to, e.g. the project root for a tests
    /// package using relative imports. Relative to the config's base dir.
    pub unittest_top_level: Option<PathBuf>,
    /// Working directory of the `unittest` runner, for tests that open files
    /// relative to it. Relative to the config's base dir. Default: the project
    /// root.
    pub unittest_cwd: Option<PathBuf>,
    pub isolation: Option<IsolationMode>,
    pub equiv_detect: Option<bool>,
    pub cache_scope: Option<CacheScope>,
    pub fail_under: Option<f64>,
    pub stryker_thresholds: Option<super::StrykerThresholds>,
    /// Run the unmutated suite once before mutating and abort if it isn't
    /// green. Default true; set false to skip (e.g. CI already ran the suite).
    pub verify_baseline: Option<bool>,
    /// Private, empty `HOME` per worker. Default true; false keeps the real
    /// home (suites reading `~/.gitconfig`, credentials, home caches).
    pub private_home: Option<bool>,
    /// Keep failure output in the JSON report (`--keep-output`). Default false.
    pub keep_output: Option<bool>,
    /// Wall-clock cap (seconds) for the baseline run. Default 300.
    pub baseline_timeout: Option<u64>,
    /// Wall-clock ceiling (seconds) on the per-mutant testing phase. Mutants
    /// are evaluated highest-value first and the remainder is skipped
    /// (`time-budget`) once the deadline passes. Unset = run the whole
    /// catalogue. Set via `--max-time`.
    pub max_time: Option<u64>,
    pub timeout_factor: Option<f64>,
    /// Per-mutant memory cap, e.g. `"4G"`; `"0"` = off. Unset = auto.
    pub max_memory: Option<String>,
    /// Mutate only files matching one of these globs, relative to the config's
    /// directory or `source_root`. `exclude` still applies. Empty = all files.
    /// mutmut 3's `only_mutate`.
    pub include: Option<Vec<String>>,
    /// Glob patterns matched against paths relative to `source_root`. Files
    /// (and directories) matching any pattern are pruned during mutation
    /// collection. Examples: `"alembic/**"`, `"tests/integration/**"`,
    /// `"**/migrations/*.py"`.
    pub exclude: Option<Vec<String>>,
    /// Regexes matched against each source line; mutants on a matching line
    /// are dropped, as if the line carried `# fermut: ignore`. mutmut 3's
    /// `do_not_mutate_patterns`.
    pub ignore_patterns: Option<Vec<String>>,
    /// `[custom_ops]`: the project's own operators, name → `module:function`.
    pub custom_ops: Option<BTreeMap<String, String>>,
    /// `[[overrides]]`: operator settings for a subtree. The first entry whose
    /// `paths` match a file decides its operators; others get the global ones.
    pub overrides: Option<Vec<FileOverride>>,
}

/// One `[[overrides]]` entry. `paths` are globs written like `exclude`
/// (relative to the project root or `source_root`); a key left out inherits
/// the global value.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct FileOverride {
    pub paths: Vec<String>,
    #[serde(deserialize_with = "operators_with_deprecated_default")]
    pub operators: Option<crate::config::OperatorProfile>,
    pub ops: Option<Vec<String>>,
    pub skip_ops: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
pub(super) struct PyprojectRoot {
    #[serde(default)]
    pub(super) tool: PyprojectTool,
}

#[derive(Default, Deserialize)]
pub(super) struct PyprojectTool {
    #[serde(default)]
    pub(super) fermut: Option<FileConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fermut_toml() {
        let toml_src = r#"
            source_root = "src"
            tests = "tests"
            jobs = 4
            timeout = 60
            ty_filter = false
            experimental = true
            ops = ["arith-op-swap", "boundary-shift"]
            skip_ops = ["number-shift"]
            diff_only = "origin/main"
            coverage = "coverage.json"
            isolation = "hardlink"
        "#;
        let cfg: FileConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(cfg.source_root, [PathBuf::from("src")]);
        assert_eq!(cfg.tests, [PathBuf::from("tests")]);
        let roots = |v: &str| toml::from_str::<FileConfig>(&format!("source_root = {v}"));
        assert_eq!(
            roots("[\"src\", \"lib\"]").unwrap().source_root,
            [PathBuf::from("src"), PathBuf::from("lib")]
        );
        for (bad, says) in [("[]", "list is empty"), ("3", "a path or a list of paths")] {
            let err = roots(bad).unwrap_err().to_string();
            assert!(err.contains(says), "{err}");
        }
        assert_eq!(cfg.jobs, Some(4));
        assert_eq!(cfg.timeout, Some(60));
        assert_eq!(cfg.ty_filter, Some(false));
        assert_eq!(cfg.experimental, Some(true));
        assert_eq!(
            cfg.ops.as_deref(),
            Some(["arith-op-swap".to_string(), "boundary-shift".to_string()].as_slice())
        );
        assert_eq!(cfg.diff_only.as_deref(), Some("origin/main"));
        assert_eq!(cfg.isolation, Some(IsolationMode::Hardlink));
    }

    /// `name()` is what `trend` and the config hash show, so it must be the
    /// spelling the config file accepts.
    #[test]
    fn operator_profile_names_parse_back() {
        use crate::config::OperatorProfile as P;
        for p in [P::Classic, P::Minimal, P::Full, P::RorAll] {
            let cfg: FileConfig = toml::from_str(&format!("operators = \"{}\"", p.name())).unwrap();
            assert_eq!(cfg.operators, Some(p));
        }
    }

    #[test]
    fn parses_pyproject_tool_fermut() {
        let toml_src = r#"
            [tool.fermut]
            jobs = 8
            experimental = true
        "#;
        let root: PyprojectRoot = toml::from_str(toml_src).unwrap();
        let f = root.tool.fermut.unwrap();
        assert_eq!(f.jobs, Some(8));
        assert_eq!(f.experimental, Some(true));
    }

    #[test]
    fn rejects_unknown_keys() {
        let toml_src = r#"bogus = 1"#;
        assert!(toml::from_str::<FileConfig>(toml_src).is_err());
    }

    #[test]
    fn parses_overrides_and_rejects_unlisted_keys() {
        let toml_src = r#"
            [[tool.fermut.overrides]]
            paths = ["legacy/**"]
            operators = "minimal"
            skip_ops = ["number-shift"]
        "#;
        let root: PyprojectRoot = toml::from_str(toml_src).unwrap();
        let o = &root.tool.fermut.unwrap().overrides.unwrap()[0];
        assert_eq!(o.paths, vec!["legacy/**".to_string()]);
        assert_eq!(o.operators, Some(crate::config::OperatorProfile::Minimal));
        assert!(o.ops.is_none());
        assert_eq!(
            o.skip_ops.as_deref(),
            Some(["number-shift".to_string()].as_slice())
        );
        let bad = "[[overrides]]\npaths = [\"a/**\"]\ntimeout = 5\n";
        assert!(toml::from_str::<FileConfig>(bad).is_err());
    }

    #[test]
    fn parses_exclude_list() {
        let toml_src = r#"
            exclude = ["alembic/**", "tests/integration/**", "**/migrations/*.py"]
        "#;
        let cfg: FileConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(
            cfg.exclude.as_deref(),
            Some(
                [
                    "alembic/**".to_string(),
                    "tests/integration/**".to_string(),
                    "**/migrations/*.py".to_string(),
                ]
                .as_slice()
            )
        );
    }
}
