//! SARIF 2.1.0 report, for GitHub code scanning and IDE SARIF viewers.
//!
//! Lists the same mutants as the Code Quality report, with the same
//! repository-relative paths and fingerprints: survived (`warning`) and
//! errored (`note`). Each operator that has a result is a rule.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::codequality::{finding, repo_top};
use super::stryker::LineIndex;
use crate::mutator::Mutant;
use crate::report::Report;

impl Report {
    /// Write the SARIF report. `root` is the project root; paths are relative
    /// to the git repository it is in, or to `root` outside git.
    pub fn write_sarif(&self, path: &Path, root: &Path) -> Result<()> {
        let s =
            serde_json::to_string_pretty(&self.sarif(root)).context("serializing SARIF JSON")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(path, s).with_context(|| format!("writing {}", path.display()))
    }

    fn sarif(&self, root: &Path) -> Value {
        let base = repo_top(root);
        let mut sources: HashMap<&Path, Option<(String, LineIndex)>> = HashMap::new();
        let mut operators = BTreeSet::new();
        let mut results = Vec::new();
        for o in &self.outcomes {
            let Some(f) = finding(o, &base) else {
                continue;
            };
            let m = o.mutant();
            operators.insert(m.operator.name());
            let source = sources.entry(&m.file).or_insert_with(|| {
                let s = std::fs::read_to_string(&m.file).ok()?;
                let lines = LineIndex::new(&s);
                Some((s, lines))
            });
            results.push(json!({
                "ruleId": m.operator.name(),
                "level": if f.errored { "note" } else { "warning" },
                "message": { "text": f.message },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": { "uri": encode_uri_path(&f.path) },
                        "region": region(m, source.as_ref()),
                    },
                }],
                // The one fingerprint GitHub matches alerts by.
                "partialFingerprints": { "primaryLocationLineHash": f.fingerprint },
            }));
        }
        let rules: Vec<Value> = operators.into_iter().map(rule).collect();
        json!({
            "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
            "version": "2.1.0",
            "runs": [{
                "tool": { "driver": {
                    "name": "fermut",
                    "semanticVersion": env!("CARGO_PKG_VERSION"),
                    "informationUri": env!("CARGO_PKG_REPOSITORY"),
                    "rules": rules,
                } },
                "columnKind": "utf16CodeUnits",
                "results": results,
            }],
        })
    }
}

fn rule(operator: &str) -> Value {
    json!({
        "id": operator,
        "shortDescription": { "text": format!("Mutant not killed ({operator})") },
        "fullDescription": { "text": format!(
            "The tests did not detect a change made by fermut's {operator} operator."
        ) },
        "help": { "text":
            "Survived: the tests still pass with this change. Add or tighten a test so it fails, \
             or record the mutant with `fermut ledger add` if the change is harmless. \
             Errored: the tests could not be run to a verdict; see the message."
        },
        "defaultConfiguration": { "level": "warning" },
        "properties": { "tags": ["mutation-testing", "tests"] },
    })
}

/// The mutated span, or only its line when the source on disk is missing or
/// no longer has the mutated text there (a report merged elsewhere).
fn region(m: &Mutant, source: Option<&(String, LineIndex)>) -> Value {
    let (start, end) = (
        u32::from(m.range.start()) as usize,
        u32::from(m.range.end()) as usize,
    );
    match source {
        Some((s, lines)) if s.get(start..end) == Some(m.original.as_str()) => {
            let (from, to) = (lines.position(s, start), lines.position(s, end));
            json!({
                "startLine": from["line"],
                "startColumn": from["column"],
                "endLine": to["line"],
                "endColumn": to["column"],
            })
        }
        _ => json!({ "startLine": m.line }),
    }
}

/// Percent-encode a `/`-separated path for use as a URI reference.
fn encode_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests;
