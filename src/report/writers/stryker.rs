//! Stryker `mutation-testing-elements` JSON report (schema version 2).
//!
//! Any viewer for that schema renders it: the `mutation-test-report-app` web
//! component, Stryker's dashboard, IDE plugins. The format embeds each mutated
//! file's full source, so it is opt-in (`--stryker`), never written by default.
//!
//! Only verdicts from this run are listed. Mutants skipped by a scoping filter
//! (`shard`, `sample`, `operator`, `diff-only`, …) were never part of the run,
//! so a sharded report doesn't list the other shards' universe.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::config::StrykerThresholds;
use crate::report::{MutantOutcome, Report};

impl Report {
    /// Write the report as `mutation-testing-elements` JSON. File keys are
    /// relative to `root` where the file is under it.
    pub fn write_stryker(&self, path: &Path, root: &Path, t: StrykerThresholds) -> Result<()> {
        let s =
            serde_json::to_string(&self.stryker(root, t)).context("serializing Stryker JSON")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(path, s).with_context(|| format!("writing {}", path.display()))
    }

    fn stryker(&self, root: &Path, t: StrykerThresholds) -> Value {
        let mut by_file: BTreeMap<&Path, Vec<&MutantOutcome>> = BTreeMap::new();
        for o in &self.outcomes {
            by_file
                .entry(o.mutant().file.as_path())
                .or_default()
                .push(o);
        }
        let mut files = serde_json::Map::new();
        for (file, outcomes) in by_file {
            let mut outcomes = outcomes
                .into_iter()
                .filter(|o| status(o).is_some())
                .peekable();
            if outcomes.peek().is_none() {
                continue;
            }
            // Positions come from the source on disk: a file that's gone (a
            // report read on another machine) can't be placed.
            let source = match std::fs::read_to_string(file) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(file = %file.display(), error = %e, "Stryker report: skipping unreadable source");
                    continue;
                }
            };
            let lines = LineIndex::new(&source);
            let mutants: Vec<Value> = outcomes
                .map(|o| stryker_mutant(o, &source, &lines))
                .collect();
            let key = file
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| crate::report::env::redact_home(&file.to_string_lossy()));
            files.insert(
                key,
                json!({ "language": "python", "source": source, "mutants": mutants }),
            );
        }
        json!({
            "schemaVersion": "2",
            "thresholds": { "high": t.high, "low": t.low },
            "framework": { "name": "fermut", "version": env!("CARGO_PKG_VERSION") },
            "files": files,
        })
    }
}

/// Stryker status for an outcome; `None` for mutants this run never
/// considered (skipped by a scoping filter).
fn status(o: &MutantOutcome) -> Option<&'static str> {
    Some(match o {
        MutantOutcome::Killed { .. } => "Killed",
        MutantOutcome::Survived { .. } => "Survived",
        MutantOutcome::TimedOut { .. } => "Timeout",
        MutantOutcome::Error { .. } => "RuntimeError",
        MutantOutcome::Equivalent { .. } => "Ignored",
        MutantOutcome::Skipped { filter, .. } => match filter.as_str() {
            "coverage" => "NoCoverage",
            // Rejected as invalid code before any test ran.
            "ruff" | "ty" | "tce" => "CompileError",
            crate::filter::select::TIME_BUDGET_FILTER => "Pending",
            _ => return None,
        },
    })
}

/// One outcome as a Stryker mutant. Call only when [`status`] is `Some`.
fn stryker_mutant(o: &MutantOutcome, source: &str, lines: &LineIndex) -> Value {
    let m = o.mutant();
    let (reason, killed_by, timing) = match o {
        MutantOutcome::Killed {
            killer,
            inferred_from,
            timing,
            ..
        } => (
            inferred_from
                .as_ref()
                .map(|d| format!("inferred from dominator {d}, not run")),
            killer.clone(),
            *timing,
        ),
        MutantOutcome::Survived { timing, .. } => (None, None, *timing),
        MutantOutcome::TimedOut {
            hung_in, timing, ..
        } => (
            hung_in.as_ref().map(|t| format!("hung in {t}")),
            None,
            *timing,
        ),
        MutantOutcome::Error {
            message, timing, ..
        } => (Some(message.clone()), None, *timing),
        MutantOutcome::Equivalent { reason, .. } => (Some(reason.clone()), None, None),
        MutantOutcome::Skipped { filter, .. } => (Some(format!("skipped by {filter}")), None, None),
    };
    let mut v = json!({
        "id": m.key_or_id(),
        "mutatorName": m.operator.name(),
        "replacement": m.replacement,
        "status": status(o),
        "location": {
            "start": lines.position(source, u32::from(m.range.start()) as usize),
            "end": lines.position(source, u32::from(m.range.end()) as usize),
        },
    });
    let obj = v.as_object_mut().expect("object literal");
    if let Some(r) = reason {
        obj.insert("statusReason".into(), r.into());
    }
    if let Some(k) = killed_by {
        obj.insert("killedBy".into(), json!([k]));
    }
    if let Some(t) = timing {
        // Stryker's `duration` is net test time; fall back to wall time.
        obj.insert("duration".into(), t.test_ms.unwrap_or(t.duration_ms).into());
    }
    v
}

/// Byte offset → 1-based line and column. Columns count UTF-16 code units,
/// as the viewer (JavaScript) indexes a line.
pub(super) struct LineIndex(Vec<usize>);

impl LineIndex {
    pub(super) fn new(source: &str) -> Self {
        let starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self(starts)
    }

    pub(super) fn position(&self, source: &str, offset: usize) -> Value {
        let offset = offset.min(source.len());
        let line = self.0.partition_point(|&s| s <= offset) - 1;
        let start = self.0[line];
        let column = source
            .get(start..offset)
            .map_or(offset - start, |s| s.encode_utf16().count());
        json!({ "line": line + 1, "column": column + 1 })
    }
}

#[cfg(test)]
mod tests;
