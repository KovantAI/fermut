//! The `env` block of a report: which fermut, on which machine, with which
//! Python and test packages, from which command line. Answers the first
//! questions of every "why did my run do X" thread without asking them.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::Config;

/// Version of the report's JSON shape. Bumped only on a breaking change;
/// additive fields keep it (see VERSIONING.md).
pub const SCHEMA_VERSION: u32 = 1;

#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnv {
    /// fermut release that ran.
    pub fermut_version: String,
    /// Git commit fermut was built from (`-dirty`, or `unknown` outside git).
    pub build: String,
    /// ruff release the parser and embedded ty are pinned to.
    pub ruff: String,
    /// Operating system, as Rust names it (`linux`, `macos`, `windows`).
    pub os: String,
    /// CPU architecture, as Rust names it (`x86_64`, `aarch64`).
    pub arch: String,
    /// fermut's own command line.
    pub command: Vec<String>,
    /// Test runner: `pytest`, `unittest` or `rstest`.
    pub runner: String,
    /// Interpreter the tests ran on, as fermut spelled it.
    pub python: String,
    /// Version of that interpreter; absent when it couldn't be run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version: Option<String>,
    /// Test-stack distributions and every installed pytest plugin, by
    /// distribution name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, String>,
}

/// Reads versions from package metadata only: importing pytest would cost
/// more than the probe itself.
const PROBE: &str = r#"
import json, sys
import importlib.metadata as md
pk = {}
for n in ("pytest", "coverage", "pytest-cov", "pytest-xdist", "hypothesis", "rstest"):
    try:
        pk[n] = md.version(n)
    except Exception:
        pass
try:
    for ep in md.entry_points(group="pytest11"):
        d = getattr(ep, "dist", None)
        if d is not None:
            pk[d.metadata["Name"]] = d.version
except Exception:
    pass
print(json.dumps({"python": sys.version.split()[0], "packages": pk}))
"#;

#[derive(Deserialize)]
struct Probed {
    python: String,
    packages: BTreeMap<String, String>,
}

fn probe(python: &Path) -> Option<Probed> {
    // `-I`: don't import anything from the project directory.
    let out = Command::new(python)
        .args(["-I", "-c", PROBE])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

impl RunEnv {
    /// This process's environment for a run under `cfg`. Spawns the
    /// interpreter once (~tens of ms).
    pub fn capture(cfg: &Config) -> Self {
        let python = crate::runner::python::run_interpreter(cfg);
        let probed = probe(&python);
        Self {
            fermut_version: env!("CARGO_PKG_VERSION").into(),
            build: env!("FERMUT_GIT_SHA").into(),
            ruff: env!("FERMUT_RUFF_TAG").into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            command: std::env::args().collect(),
            runner: cfg.runner.to_string(),
            python: python.display().to_string(),
            python_version: probed.as_ref().map(|p| p.python.clone()),
            packages: probed.map(|p| p.packages).unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_of_a_missing_interpreter_is_none() {
        assert!(probe(Path::new("/nonexistent/python-for-fermut-test")).is_none());
    }

    #[test]
    fn probe_reads_python_version_when_python_is_present() {
        let py = crate::runner::python::interpreter(None);
        // No working interpreter on this machine: nothing to check.
        let runs = Command::new(&py)
            .arg("-V")
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !runs {
            return;
        }
        let p = probe(&py).expect("probe of a working interpreter");
        assert!(p.python.starts_with('3'), "{}", p.python);
    }

    #[test]
    fn capture_fills_build_facts() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cli::build_config::build_config(
            Some(tmp.path().to_path_buf()),
            crate::cli::RunConfigArgs::default(),
        )
        .unwrap();
        let env = RunEnv::capture(&cfg);
        assert_eq!(env.fermut_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(env.os, std::env::consts::OS);
        assert!(!env.python.is_empty());
    }
}
