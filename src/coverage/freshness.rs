//! Finding coverage.py's `.coverage` DB and judging whether it is stale
//! relative to the source and tests it describes.

use std::path::{Path, PathBuf};

use tracing::info;

/// Auto-discover coverage.py's canonical `.coverage` SQLite DB at the project
/// root when no coverage path was wired. Returns it only when the file exists
/// *and* sniffs as a real SQLite DB — guarding against a stray/empty `.coverage`
/// that isn't a coverage database. Verifying it actually carries per-test
/// contexts is left to `from_path`, which errors with the regeneration recipe.
pub(crate) fn discover_coverage_db(project_root: &Path) -> Option<PathBuf> {
    let candidate = project_root.join(".coverage");
    if !candidate.is_file() {
        return None;
    }
    match super::db::is_sqlite(&candidate) {
        Ok(true) => {
            info!(
                "auto-discovered coverage DB at {} (no `coverage` key set)",
                candidate.display()
            );
            Some(candidate)
        }
        _ => None,
    }
}

/// One file that makes coverage `coverage` stale, or `None` when it is fresh.
/// By content when `fermut coverage` left a fingerprint sidecar (a checkout
/// restoring identical bytes isn't a change), else by mtime.
pub(crate) fn stale_coverage_witness(
    coverage: &Path,
    source_root: &Path,
    tests: Option<&Path>,
    project_root: &Path,
    base_dir: &Path,
) -> Option<PathBuf> {
    let tests_dir = tests.map_or_else(
        || crate::util::root::default_tests_dir(source_root),
        Path::to_path_buf,
    );
    super::fingerprints::content_staleness(coverage, source_root, &tests_dir, base_dir)
        .unwrap_or_else(|| newer_source_than_coverage(coverage, source_root, tests, project_root))
}

/// Freshness check for a coverage file: return the first `.py` whose mtime is
/// newer than the coverage file's, i.e. code that changed after the coverage
/// was recorded and would therefore be described by stale test-context data.
/// `None` means the coverage is at least as new as every source/test file
/// (fresh), or that mtimes couldn't be read (be permissive — never block a run
/// on a stat failure).
///
/// Which trees are scanned depends on whether a `tests` dir is known:
///  - `tests` given → `source_root` plus `tests` (a nested tests dir is folded
///    into the `source_root` walk to avoid double-stating).
///  - `tests` unknown → the whole `project_root`, so a newly-added test
///    *anywhere* (the primary staleness case) is still caught rather than
///    silently missed. Vendored/cache dirs are pruned so this stays a cheap
///    stat walk instead of a venv/site-packages crawl.
///
/// The returned path is just *an* offending file for the warning message, not
/// necessarily the newest — the walk short-circuits on the first one found.
pub(crate) fn newer_source_than_coverage(
    coverage: &Path,
    source_root: &Path,
    tests: Option<&Path>,
    project_root: &Path,
) -> Option<PathBuf> {
    let cov_mtime = std::fs::metadata(coverage).ok()?.modified().ok()?;
    let mut roots: Vec<&Path> = Vec::new();
    match tests {
        Some(t) => {
            roots.push(source_root);
            // Skip a tests dir nested under source_root — walking source_root
            // already covers it, and double-walking is wasted stats.
            if !t.starts_with(source_root) {
                roots.push(t);
            }
        }
        // No configured tests dir: scan the whole project so a new test file
        // located outside source_root still trips the guard.
        None => roots.push(project_root),
    }
    for root in roots {
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| !is_pruned_dir(e))
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "py") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(mtime) = meta.modified() else { continue };
            if mtime > cov_mtime {
                return Some(path.to_path_buf());
            }
        }
    }
    None
}

/// Directories never worth scanning for freshness: version control, virtual
/// envs, vendored deps, and tool caches. Pruning them keeps the project-root
/// walk cheap and stops a stale dependency `.py` from spuriously tripping the
/// guard. Only prunes directories — files always pass through.
fn is_pruned_dir(entry: &walkdir::DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    entry.file_name().to_str().is_some_and(|n| {
        crate::util::is_pruned_dir_name(n) || matches!(n, "venv" | "node_modules" | "site-packages")
    })
}

#[cfg(test)]
mod tests;
