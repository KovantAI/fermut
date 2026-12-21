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
    /// fermut's own command line, redacted: home directory as `~`,
    /// `--pytest-arg` values and `KEY=VALUE` arguments masked as `***`.
    pub command: Vec<String>,
    /// Test runner: `pytest`, `unittest` or `rstest`.
    pub runner: String,
    /// Interpreter the tests ran on, as fermut spelled it (home as `~`).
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

/// `s` with the user's home directory written as `~`: reports get uploaded
/// from CI and pasted into public issues, and the home path names the user.
pub fn redact_home(s: &str) -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    redact_prefix(s, &home)
}

fn redact_prefix(s: &str, home: &str) -> String {
    let home = home.trim_end_matches(['/', '\\']);
    if home.is_empty() {
        s.to_string()
    } else {
        s.replace(home, "~")
    }
}

const MASK: &str = "***";

/// `KEY=VALUE` with an identifier key (an env-style assignment): the value
/// part masked. `None` for anything else.
fn mask_assignment(arg: &str) -> Option<String> {
    let (key, _) = arg.split_once('=')?;
    let ident = key
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    ident.then(|| format!("{key}={MASK}"))
}

/// A `--pytest-arg` value: bare flags (`-x`, `--lf`) kept, an `=` value
/// masked after the `=`, anything else (a token, a URL, a path) masked.
fn mask_pytest_value(v: &str) -> String {
    match v.split_once('=') {
        Some((k, _)) => format!("{k}={MASK}"),
        None if v.starts_with('-') => v.to_string(),
        None => MASK.to_string(),
    }
}

/// fermut's command line with secrets masked and home written as `~`.
fn redact_command(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut pytest_value_next = false;
    for arg in args {
        let a = if std::mem::take(&mut pytest_value_next) {
            mask_pytest_value(&arg)
        } else if arg == "--pytest-arg" {
            pytest_value_next = true;
            arg
        } else if let Some(v) = arg.strip_prefix("--pytest-arg=") {
            format!("--pytest-arg={}", mask_pytest_value(v))
        } else {
            mask_assignment(&arg).unwrap_or(arg)
        };
        out.push(redact_home(&a));
    }
    out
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
            command: redact_command(std::env::args()),
            runner: cfg.exec.runner.to_string(),
            python: redact_home(&python.display().to_string()),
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

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn command_masks_pytest_arg_values_and_assignments() {
        let got = redact_command(strs(&[
            "fermut",
            "run",
            "--pytest-arg",
            "-x",
            "--pytest-arg",
            "s3cr3t",
            "--pytest-arg=--db-url=postgres://u:pw@h/db",
            "--pytest-arg=-q",
            "API_TOKEN=abc",
            "--since=main",
            "src/a=b.py",
        ]));
        assert_eq!(
            got,
            strs(&[
                "fermut",
                "run",
                "--pytest-arg",
                "-x",
                "--pytest-arg",
                "***",
                "--pytest-arg=--db-url=***",
                "--pytest-arg=-q",
                "API_TOKEN=***",
                "--since=main",
                "src/a=b.py",
            ])
        );
    }

    #[test]
    fn home_becomes_tilde() {
        let p = "/home/u/proj/.venv/bin/python";
        assert_eq!(redact_prefix(p, "/home/u/"), "~/proj/.venv/bin/python");
        assert_eq!(redact_prefix(p, "/"), p, "a root home redacts nothing");
        assert_eq!(redact_prefix(p, ""), p);
        // The live environment's home, through the public entry points.
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap();
        let p = format!("{}/proj", home.trim_end_matches(['/', '\\']));
        assert_eq!(redact_home(&p), "~/proj");
        assert_eq!(redact_command([p]), strs(&["~/proj"]));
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
