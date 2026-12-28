//! Coverage-driven test selection (plus the "filter" side effect of skipping
//! mutants on lines no test ever executed).
//!
//! Reads a `coverage.json` produced by coverage.py and indexes the per-line
//! **test contexts** — the list of pytest node ids that executed each line.
//! Generated with:
//!
//! ```sh
//! pytest --cov=src --cov-context=test    # requires pytest-cov; emits pytest nodeIDs
//! coverage json -o coverage.json --show-contexts
//! fermut run path --coverage coverage.json
//! ```
//!
//! `coverage run --context=LABEL` sets a single static label, not per-test
//! contexts, and won't work here. Coverage.py's `dynamic_context = test_function`
//! does produce per-test contexts but as dotted Python module paths, which
//! are not valid pytest selectors when fed back via `-k`. pytest-cov is the
//! only path that yields selectors fermut can hand back to pytest.
//!
//! What fermut does with the result:
//!
//! 1. **Filter:** mutants on lines with no test context are skipped (running
//!    them would always survive, since no test exercises the line).
//! 2. **Select:** for the lines that do have contexts, only those tests are
//!    passed to pytest per mutant. Cuts wall time dramatically when each
//!    mutant only needs a handful of tests instead of the full suite.
//!
//! Both consult a mutant through [`CoverageContexts::tests_for_mutant`], which
//! falls back to the head line of the mutant's enclosing statement. Some
//! continuation lines never appear in the contexts map even though the
//! statement around them ran: CPython folds a collection literal of three or
//! more constant elements into a single constant load attributed to the
//! literal's first line, so the element lines emit no line event and can carry
//! no test context. Without the fallback every mutant on such a line is
//! dropped as "uncovered" and no test can rescue it.
//!
//! This is narrower than "coverage.py is statement-granular". That holds for
//! the report's `executed_lines`, which collapses continuation lines onto the
//! statement head — but not for the per-line `contexts` map fermut reads, where
//! a wrapped call's argument lines, a boolean operand on its own line and a
//! literal below the folding threshold do each get their own entry. See
//! `docs/guides/coverage.md`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use tracing::debug;

use super::Filter;
use crate::mutator::Mutant;

mod order;
mod parse;
mod select;

pub(crate) mod db;
pub(crate) mod fingerprints;
mod freshness;
pub(crate) use freshness::{
    discover_coverage_db, newer_source_than_coverage, stale_coverage_witness,
};
pub use select::{read_selection, SelectionFilter, SELECTION_FILTER};

/// Per-file, per-line index of test node ids that touched the line.
#[derive(Debug, Default)]
pub struct CoverageContexts {
    map: HashMap<PathBuf, HashMap<u32, Vec<String>>>,
    /// Cache mapping caller-supplied paths to the canonical form used in `map`.
    /// Populated lazily on first miss so per-mutant lookups skip a `canonicalize`
    /// syscall after the first hit per unique source file.
    canonical_cache: RwLock<HashMap<PathBuf, PathBuf>>,
    /// Global per-test coverage breadth: how many `(file, line)` cells each test
    /// node id executes across the whole coverage map. Computed once from `map`.
    /// Used as the smart-order *tie-breaker* (and cold-start fallback) behind the
    /// mutated-file-scoped [`file_test_breadth`](Self::file_test_breadth): among
    /// tests tied on the mutated file, the one narrower across the whole repo
    /// sinks below the one narrower there too. Global breadth alone can misrank a
    /// broad-but-relevant killer, which only weakens the `-x` short-circuit —
    /// never the verdict.
    test_breadth: HashMap<String, u32>,
    /// Per-`(file, test)` breadth: for each source file, how many of *its* lines
    /// each test node id executes. This is the specificity signal smart ordering
    /// actually wants — a test touching the fewest lines *of the mutated file* is
    /// the most focused on it, so the likeliest `-x` killer, even if it ranges
    /// widely across other files. Scoping to the mutated file is what keeps a
    /// broad integration test that heavily exercises the mutated function from
    /// sinking below a narrow test that merely grazes one of its lines.
    file_test_breadth: HashMap<PathBuf, HashMap<String, u32>>,
    /// Canonical directory every node id's path component is relative to (the
    /// `project_root` they were rebased onto at load). Lets callers resolve a
    /// node id back to its test file — the verdict cache uses it to fingerprint
    /// only the test files that cover a mutant.
    node_root: PathBuf,
}

impl CoverageContexts {
    /// Resolve a caller-supplied path to the canonical key `map` and
    /// `file_test_breadth` are indexed by, reusing (and populating) the canonical
    /// cache. The single path-resolution ladder shared by
    /// [`tests_for`](Self::tests_for) and the breadth ordering, so the two can
    /// never disagree about a file's key. Direct hit (path already keys `map`)
    /// avoids the `canonicalize` syscall; misses canonicalize once and cache the
    /// mapping — unique-file count is small relative to mutant count, so hit rate
    /// is high after warm-up. Returns the path unchanged when it already keys
    /// `map`.
    fn resolve_key(&self, file: &Path) -> PathBuf {
        if self.map.contains_key(file) {
            return file.to_path_buf();
        }
        if let Some(canonical) = self
            .canonical_cache
            .read()
            .ok()
            .and_then(|g| g.get(file).cloned())
        {
            return canonical;
        }
        let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
        if let Ok(mut guard) = self.canonical_cache.write() {
            guard.insert(file.to_path_buf(), canonical.clone());
        }
        canonical
    }

    /// Canonical directory node ids are relative to. `path/to/test_x.py::test`
    /// resolves to `node_root().join("path/to/test_x.py")`.
    pub fn node_root(&self) -> &Path {
        &self.node_root
    }

    /// Every covered file (canonical path) with the test ids per line.
    pub fn files(&self) -> impl Iterator<Item = (&Path, &HashMap<u32, Vec<String>>)> {
        self.map.iter().map(|(p, lines)| (p.as_path(), lines))
    }

    /// Every test node id that executed some covered line.
    pub fn test_ids(&self) -> impl Iterator<Item = &String> {
        self.test_breadth.keys()
    }

    /// Test node ids that executed `file:line`, or `None` if none recorded.
    /// Caller distinguishes "no contexts → skip mutant" from "selection empty".
    ///
    /// Caller paths often already match the canonical form stored in `map`
    /// (mutants and coverage typically share an absolute prefix), so we try a
    /// direct lookup first. On miss we canonicalize and cache the mapping —
    /// unique-file count is small relative to mutant count, so cache hit rate
    /// is high after warm-up.
    pub fn tests_for(&self, file: &Path, line: u32) -> Option<&[String]> {
        self.map
            .get(&self.resolve_key(file))
            .and_then(|per_line| per_line.get(&line))
            .map(|v| v.as_slice())
    }

    /// Test node ids that executed a mutant, or `None` if none recorded.
    ///
    /// A function-header mutant ([`Mutant::body_line`]) tries the body's first
    /// line first. Then the mutated line, then the head line of the enclosing
    /// statement — the line coverage.py attributes the whole statement's
    /// execution to. Both the filter and per-mutant test selection go through
    /// here so they cannot disagree about whether a mutant is covered.
    pub fn tests_for_mutant(&self, m: &Mutant) -> Option<&[String]> {
        // A function-header mutant shows in calls, not in the import that ran
        // its line: take the tests that covered the body when there are any.
        if m.body_line != 0 {
            if let Some(tests) = self.tests_for(&m.file, m.body_line) {
                if !tests.is_empty() {
                    return Some(tests);
                }
            }
        }
        if let Some(tests) = self.tests_for(&m.file, m.line) {
            if !tests.is_empty() {
                return Some(tests);
            }
        }
        if m.stmt_line == 0 || m.stmt_line == m.line {
            return None;
        }
        self.tests_for(&m.file, m.stmt_line)
    }
}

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

#[cfg(test)]
mod tests;
