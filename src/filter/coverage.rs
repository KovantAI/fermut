//! Skips mutants no test runs, by per-test coverage (see [`crate::coverage`]).

use std::sync::Arc;

use anyhow::Result;
use tracing::debug;

use super::Filter;
use crate::coverage::CoverageContexts;
use crate::mutator::Mutant;

/// Filter name recorded on mutants covered only by tests outside the
/// `--select-tests` allowlist. Callers that treat a `coverage` skip as
/// "deliberately not run" (e.g. `fermut next`) treat this one the same.
pub const SELECTION_FILTER: &str = "selection";

pub struct CoverageFilter {
    ctx: Arc<CoverageContexts>,
}

impl CoverageFilter {
    pub fn new(ctx: Arc<CoverageContexts>) -> Self {
        Self { ctx }
    }
}

impl Filter for CoverageFilter {
    fn name(&self) -> &'static str {
        "coverage"
    }

    fn admits(&self, m: &Mutant) -> Result<bool> {
        match self.ctx.tests_for_mutant(m) {
            Some(tests) if !tests.is_empty() => Ok(true),
            _ => {
                // One uncovered mutant per untested line on large targets would
                // flood logs at `warn`. Drop to `debug`; aggregate counts are
                // already reported by the higher-level filter summary.
                debug!(
                    file = %m.file.display(),
                    line = m.line,
                    stmt_line = m.stmt_line,
                    "no test context for line or its statement head; skipping mutant"
                );
                Ok(false)
            }
        }
    }
}

/// Skips mutants no selected test covers. Chained right after
/// [`CoverageFilter`] (which runs on the full contexts), so it only
/// sees covered mutants and its skips mean "outside the selection".
///
/// It checks the line the *full* contexts matched — the mutant's own line,
/// else its statement's first line — not `narrowed.tests_for_mutant`:
/// narrowing drops lines, and the statement-line fallback would then admit a
/// mutant on a line only unselected tests run, via selected tests that never
/// reach it (a false survivor).
pub struct SelectionFilter {
    full: Arc<CoverageContexts>,
    narrowed: Arc<CoverageContexts>,
}

impl SelectionFilter {
    pub fn new(full: Arc<CoverageContexts>, narrowed: Arc<CoverageContexts>) -> Self {
        Self { full, narrowed }
    }
}

impl Filter for SelectionFilter {
    fn name(&self) -> &'static str {
        SELECTION_FILTER
    }

    fn admits(&self, m: &Mutant) -> Result<bool> {
        let covered =
            |c: &CoverageContexts, line| c.tests_for(&m.file, line).is_some_and(|t| !t.is_empty());
        let line = if covered(&self.full, m.line) {
            m.line
        } else {
            m.stmt_line
        };
        let admitted = line != 0 && covered(&self.narrowed, line);
        if !admitted {
            debug!(
                file = %m.file.display(),
                line = m.line,
                "no selected test covers mutant; skipping"
            );
        }
        Ok(admitted)
    }
}

#[cfg(test)]
mod tests;
