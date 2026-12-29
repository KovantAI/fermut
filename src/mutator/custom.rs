//! A project's own operators (`custom_ops`): Python functions that yield
//! replacements for AST nodes.
//!
//! One interpreter process per run gets every file's source and answers with
//! byte ranges and replacement text (`custom.py`). The visitor turns those into
//! [`Mutant`](super::Mutant)s beside its own, so everything after generation
//! treats them alike.
//!
//! A broken operator is an error, never a skip: fewer mutants would read as a
//! better score.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{bail, ensure, Context, Result};
use ruff_text_size::TextRange;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::operators::CustomOp;

const SCRIPT: &str = include_str!("custom.py");

/// The configured operators and what runs them.
#[derive(Debug, Clone)]
pub struct CustomOps {
    /// Name without `custom:` → `module:function`.
    pub targets: BTreeMap<String, String>,
    /// The interpreter the tests run on, so an installed operator package is
    /// importable.
    pub python: PathBuf,
    /// The project root: working directory, and first on `sys.path`.
    pub cwd: PathBuf,
}

/// One replacement an operator proposed; it compiles.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Candidate {
    pub op: CustomOp,
    pub range: TextRange,
    pub replacement: String,
}

#[derive(Serialize)]
struct Request<'a> {
    cwd: String,
    ops: &'a BTreeMap<String, String>,
    files: Vec<FileIn<'a>>,
}

#[derive(Serialize)]
struct FileIn<'a> {
    path: String,
    source: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Reply {
    error: Option<String>,
    files: Vec<Vec<(String, u32, u32, String)>>,
    yielded: BTreeMap<String, usize>,
    rejected: BTreeMap<String, String>,
    unparsed: Vec<String>,
}

impl CustomOps {
    /// Check names and targets, before any interpreter starts.
    pub fn validate(targets: &BTreeMap<String, String>) -> Result<()> {
        for (name, target) in targets {
            ensure!(
                CustomOp::new(&format!("{}{name}", CustomOp::PREFIX)).is_some(),
                "custom_ops: invalid name {name:?}; use lowercase letters, digits and `-`"
            );
            let ok = target
                .split_once(':')
                .is_some_and(|(m, f)| !m.is_empty() && !f.is_empty() && !f.contains(':'));
            ensure!(
                ok,
                "custom_ops: `{name} = {target:?}` should be \"module:function\""
            );
        }
        Ok(())
    }

    /// Run every operator over `files`; one list per file, in order.
    pub(super) fn generate(&self, files: &[(PathBuf, String)]) -> Result<Vec<Vec<Candidate>>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let reply = self.ask(files)?;
        if let Some(e) = reply.error {
            bail!("{}", e.trim_end());
        }
        ensure!(
            reply.files.len() == files.len(),
            "custom operators: got results for {} of {} files",
            reply.files.len(),
            files.len()
        );
        for file in &reply.unparsed {
            warn!("no custom mutants in a file the project's Python can't parse: {file}");
        }
        for name in self.targets.keys() {
            let kept = reply.files.iter().flatten().any(|(op, ..)| op == name);
            match (reply.yielded.get(name), reply.rejected.get(name)) {
                (None | Some(0), _) => warn!(
                    "custom operator `{name}` found nothing to mutate in {} file(s)",
                    files.len()
                ),
                (Some(n), Some(why)) if !kept => {
                    warn!("custom operator `{name}`: none of its {n} mutant(s) is usable. {why}")
                }
                _ => {}
            }
        }
        reply
            .files
            .into_iter()
            .zip(files)
            .map(|(found, (path, source))| {
                found
                    .into_iter()
                    .map(|(name, start, end, replacement)| {
                        let op = CustomOp::new(&format!("{}{name}", CustomOp::PREFIX))
                            .with_context(|| format!("custom operator name {name:?}"))?;
                        ensure!(
                            source.get(start as usize..end as usize).is_some(),
                            "custom operator `{name}`: bad range {start}..{end} in {}",
                            path.display()
                        );
                        Ok(Candidate {
                            op,
                            range: TextRange::new(start.into(), end.into()),
                            replacement,
                        })
                    })
                    .collect()
            })
            .collect()
    }

    fn ask(&self, files: &[(PathBuf, String)]) -> Result<Reply> {
        let request = serde_json::to_vec(&Request {
            cwd: self.cwd.to_string_lossy().into_owned(),
            ops: &self.targets,
            files: files
                .iter()
                .map(|(path, source)| FileIn {
                    path: path.to_string_lossy().into_owned(),
                    source,
                })
                .collect(),
        })?;
        let mut child = crate::util::retry_etxtbsy(|| {
            Command::new(&self.python)
                .args(["-c", SCRIPT])
                .current_dir(&self.cwd)
                // Shards generate on their own and must agree.
                .env("PYTHONHASHSEED", "0")
                // Importing the operators mustn't write into the source tree.
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
        })
        .with_context(|| format!("running custom operators with {}", self.python.display()))?;
        // A child that died before reading everything breaks the pipe; its
        // exit status below says more than that error.
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&request);
        }
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success(),
            "running custom operators: {} exited with {}",
            self.python.display(),
            out.status
        );
        serde_json::from_slice(&out.stdout).context("reading the custom operators' results")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::{visitor, Mutant, Operator};

    fn targets(name: &str, target: &str) -> BTreeMap<String, String> {
        [(name.to_string(), target.to_string())].into()
    }

    /// The custom mutants when an operator proposes `replacement` for the
    /// first `original` in `source`.
    fn proposed(source: &str, original: &str, replacement: &str) -> Vec<Mutant> {
        let start = source.find(original).unwrap() as u32;
        let candidate = Candidate {
            op: CustomOp::new("custom:t").unwrap(),
            range: TextRange::at(start.into(), (original.len() as u32).into()),
            replacement: replacement.into(),
        };
        let mut all =
            visitor::collect_with("t.py".as_ref(), source, std::slice::from_ref(&candidate))
                .unwrap();
        all.retain(|m| matches!(m.operator, Operator::Custom(_)));
        all
    }

    #[test]
    fn a_candidate_becomes_a_mutant_like_any_other() {
        let src = "def f(a):\n    x = 1\n    return g(\n        a,\n        t=5,\n    )\n";
        let m = &proposed(src, "5", "None")[0];
        assert_eq!(m.id, "t.py@55:custom:t:5->None");
        assert_eq!(m.key, "t.py::f@55:custom:t:5->None");
        assert_eq!((m.line, m.stmt_line, m.body_line), (5, 3, 0));
    }

    #[test]
    fn header_mutants_take_their_tests_from_the_body() {
        let src = "@deco(1)\ndef f(a=2):\n    \"\"\"doc\"\"\"\n    return a\n";
        for original in ["1", "2"] {
            assert_eq!(proposed(src, original, "7")[0].body_line, 4, "{original}");
        }
        assert_eq!(proposed(src, "return a", "pass")[0].body_line, 0);
    }

    #[test]
    fn ignore_markers_and_docstrings_drop_custom_mutants() {
        let ignored = |marker: &str| {
            let src = format!("x = 1  # fermut: ignore{marker}\n");
            proposed(&src, "1", "7").is_empty()
        };
        assert!(ignored(""));
        assert!(ignored("[custom:t]"));
        assert!(!ignored("[custom:other]"));
        assert!(!ignored("[number-shift]"));
        assert!(proposed("def f():\n    'doc'\n    g()\n", "'doc'", "'x'").is_empty());
    }

    #[test]
    fn a_union_none_arm_can_be_replaced() {
        assert_eq!(
            proposed("def f(a: int | None): pass\n", "None", "str").len(),
            1
        );
    }

    #[test]
    fn names_and_targets_are_checked() {
        assert!(CustomOps::validate(&targets("drop-timeout", "pkg.ops:Ops.drop")).is_ok());
        for (name, target) in [
            ("Drop", "m:f"),
            ("a_b", "m:f"),
            ("", "m:f"),
            ("a", "m"),
            ("a", ":f"),
            ("a", "m:"),
            ("a", "m:f:g"),
        ] {
            let checked = CustomOps::validate(&targets(name, target));
            assert!(checked.is_err(), "{name} = {target}");
        }
    }

    #[test]
    fn a_missing_interpreter_is_an_error() {
        let ops = CustomOps {
            targets: targets("a", "m:f"),
            python: "/no/such/python".into(),
            cwd: ".".into(),
        };
        let files = [(PathBuf::from("a.py"), "x = 1\n".to_string())];
        let err = format!("{:#}", ops.generate(&files).unwrap_err());
        assert!(err.contains("/no/such/python"), "{err}");
        assert!(ops.generate(&[]).unwrap().is_empty());
    }
}
