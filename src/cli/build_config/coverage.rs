//! Resolve the run's coverage: which `.coverage` file, whether it is fresh
//! enough to trust, and the `--select-tests` narrowing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use tracing::{info, warn};

use crate::config::{CoverageConfig, LoadedConfig};
use crate::coverage::{discover_coverage_db, newer_source_than_coverage, CoverageContexts};

/// CLI inputs to [`resolve_coverage`].
pub(super) struct CoverageFlags {
    pub(super) coverage: Option<PathBuf>,
    pub(super) no_coverage: bool,
    pub(super) select_tests: Option<PathBuf>,
    /// `--python`, for the incremental refresh.
    pub(super) python: Option<PathBuf>,
}

/// Resolve the coverage file (explicit vs auto-discovered), apply the
/// freshness guard, load it, and narrow it to `--select-tests`.
///
/// The `bool` is `stale_kept`: an explicit DB kept despite being stale. Its
/// line numbers may no longer match the source, so the `coverage` cache mode
/// can't trust them.
pub(super) fn resolve_coverage(
    cli: CoverageFlags,
    loaded: &LoadedConfig,
    source_root: &Path,
    tests: &[PathBuf],
) -> Result<(CoverageConfig, bool)> {
    let file = &loaded.file;
    let project_root =
        crate::util::project_root(source_root).unwrap_or_else(|| source_root.to_path_buf());
    // Resolve the coverage file and remember whether it was *explicitly* wired
    // (CLI/config) or *auto-discovered*. The provenance decides how we react to
    // a stale file below: an explicit path is the user's choice (warn, obey),
    // an auto-discovered one is opportunistic (decline rather than silently
    // narrow test sets with outdated data).
    let from_config = cli.coverage.is_none() && file.coverage.is_some();
    let explicit_coverage = cli
        .coverage
        .or_else(|| file.coverage.clone().map(|p| loaded.resolve_path(p)));
    let (path, auto) = if cli.no_coverage {
        (None, false)
    } else if let Some(p) = explicit_coverage {
        // `fermut init` writes `coverage = ".coverage"`: the DB auto-discovery
        // would find anyway. Manage it the same way (refresh when stale), or
        // every init'd project silently keeps coverage from before its newest
        // tests. A CLI `--coverage`, or any other path, stays the user's choice.
        let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
        let default_db = from_config
            && discover_coverage_db(&project_root).is_some_and(|d| canon(&d) == canon(&p));
        (Some(p), default_db)
    } else {
        // Nothing wired explicitly: fall back to coverage.py's canonical
        // `.coverage` SQLite DB at the project root if one is present. fermut
        // reads it directly, so a plain `pytest --cov-context=test` is enough —
        // no config edit and no `coverage json` export needed.
        match discover_coverage_db(&project_root) {
            Some(p) => {
                info!(
                    "auto-discovered coverage DB at {} (no `coverage` key set)",
                    p.display()
                );
                (Some(p), true)
            }
            None => (None, false),
        }
    };

    let mut cov = CoverageConfig {
        path,
        contexts: None,
        unselected: None,
        note: None,
    };
    let stale_kept = check_coverage_freshness(
        &mut cov,
        auto,
        source_root,
        tests,
        &project_root,
        cli.python,
        &crate::cli::subcmd::coverage::config_pytest_args(loaded),
    );

    cov.contexts = match &cov.path {
        Some(p) => Some(CoverageContexts::from_path(p, source_root, &project_root)?),
        None => None,
    };
    // `--select-tests` narrows `coverage` to the allowlist; the full contexts
    // stay behind for the coverage filter (see `coverage::select`).
    if let Some(list) = &cli.select_tests {
        match cov.contexts.take() {
            Some(full) => {
                cov.contexts = Some(narrow_to_selection(list, &full)?);
                cov.unselected = Some(full);
            }
            None => warn!(
                "--select-tests needs coverage data to map tests to lines; ignoring it, \
                 mutants run against the full suite"
            ),
        }
    }
    Ok((cov, stale_kept))
}

/// Freshness guard: a `.coverage` older than the source/tests it claims to
/// describe narrows each mutant's test set from stale data — mutants on
/// newly-added or edited lines get wrongly skipped (false survivors / vacuous
/// 100%). Detect it by content (fingerprint sidecar) or mtime, and act on
/// provenance: refresh or drop an `auto` DB, warn and keep an explicit one.
/// Returns whether a stale explicit DB was kept outside the tests dir.
fn check_coverage_freshness(
    cov: &mut CoverageConfig,
    auto: bool,
    source_root: &Path,
    tests: &[PathBuf],
    project_root: &Path,
    python: Option<PathBuf>,
    config_args: &[String],
) -> bool {
    let Some(p) = cov.path.clone() else {
        return false;
    };
    // `fermut coverage` keys its sidecar on the same project root `run`
    // uses, so the content check and the refresh below agree.
    let cov_path = p.parent().unwrap_or(project_root).to_path_buf();
    let cov_base = project_root.to_path_buf();
    let known_tests = crate::util::root::tests_or_default(tests, source_root);
    // Check and refresh the tree the DB measures, not this run's PATH: a
    // run on one file would otherwise see every other file as deleted and
    // refresh with `--cov=<file>`, purging the other files' coverage.
    // Older sidecars don't record it; a file PATH falls back to its dir.
    // A recorded tree that doesn't contain this run's PATH says nothing
    // about it: widen to the nearest directory containing both, which reads
    // as stale, and the refresh then rebuilds fully over it. Rebuilding over
    // the PATH alone would drop the other tree, so runs alternating between
    // two folders would rebuild every time and share no verdicts.
    let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
    let cov_source = crate::coverage::fingerprints::recorded_source(&p, &cov_base)
        .and_then(|r| widen_to(&r, source_root, project_root))
        .unwrap_or_else(|| match source_root.parent() {
            Some(dir) if source_root.is_file() => dir.to_path_buf(),
            _ => source_root.to_path_buf(),
        });
    let by_content = || {
        crate::coverage::fingerprints::content_staleness(&p, &cov_source, &known_tests, &cov_base)
    };
    let mut content = by_content();
    // An auto-discovered DB that `fermut coverage` manages refreshes
    // incrementally in seconds; dropping it instead runs every mutant
    // against the whole suite and scores uncovered lines as survivors.
    let changed = match &content {
        Some(Some(file)) => Some(file.display().to_string()),
        Some(None) => crate::coverage::fingerprints::load_fingerprints(&p)
            .and_then(|f| f.config_args)
            .filter(|recorded| recorded != config_args)
            .map(|_| "`pytest_args`".to_string()),
        None => None,
    };
    if let (true, Some(changed)) = (auto, changed) {
        info!(
            "coverage {} is stale ({changed} changed); refreshing it",
            p.display()
        );
        let refreshed =
            crate::cli::subcmd::coverage::coverage(crate::cli::subcmd::coverage::CoverageArgs {
                path: cov_path,
                source: Some(cov_source.clone()),
                tests: known_tests.clone(),
                full: false,
                output: Some(p.clone()),
                python,
                // The config's apply. This run's own `--pytest-arg` (`-k one`)
                // must not narrow the DB later runs read.
                pytest_args: Vec::new(),
                runner: None,
                subprocess: false,
            });
        match refreshed {
            Ok(_) => content = by_content(),
            Err(e) => warn!("refreshing coverage {} failed: {e:#}", p.display()),
        }
    }
    let newer =
        content.unwrap_or_else(|| newer_source_than_coverage(&p, source_root, tests, project_root));
    let Some(newer) = newer else {
        return false;
    };
    if auto {
        warn!(
            "ignoring auto-discovered coverage {} — it is older than e.g. {} \
             (and possibly other sources/tests). Using stale coverage would \
             wrongly skip mutants on changed lines, so this run proceeds \
             without coverage selection. Refresh it with \
             `COVERAGE_CORE=ctrace pytest --cov={src} --cov-context=test` (or `fermut coverage`).",
            p.display(),
            newer.display(),
            src = source_root.display(),
        );
        cov.note = Some(format!(
            "this run ignored stale coverage {} ({} changed), so every mutant ran \
             the whole suite and uncovered lines scored as survivors; run \
             `fermut coverage` and re-run",
            p.display(),
            newer.display(),
        ));
        cov.path = None;
        false
    } else {
        // Test edits leave source line numbers alone, and the
        // `coverage` cache mode leaves tests to the test fingerprint.
        let stale_kept = !known_tests
            .iter()
            .any(|t| canon(&newer).starts_with(canon(t)));
        // Also on stderr after the summary, which `-q` doesn't hide.
        cov.note = Some(format!(
            "coverage {} is older than {}, so survivors on changed lines may be \
             false; run `fermut coverage` and re-run",
            p.display(),
            newer.display(),
        ));
        warn!(
            "coverage {} looks stale — it is older than e.g. {} (and possibly \
             other sources/tests). Survivors on changed lines may be false, and \
             the cache keys on whole files this run; regenerate before trusting results: \
             `COVERAGE_CORE=ctrace pytest --cov={src} --cov-context=test` (or `fermut coverage`).",
            p.display(),
            newer.display(),
            src = source_root.display(),
        );
        stale_kept
    }
}

/// `tree`, or its nearest ancestor that contains `path`; `None` when that
/// would leave `project_root`.
fn widen_to(tree: &Path, path: &Path, project_root: &Path) -> Option<PathBuf> {
    let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
    let (path, root) = (canon(path), canon(project_root));
    tree.ancestors()
        .take_while(|dir| canon(dir).starts_with(&root))
        .find(|dir| path.starts_with(canon(dir)))
        .map(Path::to_path_buf)
}

/// Narrow `full` to the `--select-tests` allowlist in `list`. An empty
/// narrowing is an error, not a vacuous green run.
fn narrow_to_selection(list: &Path, full: &CoverageContexts) -> Result<Arc<CoverageContexts>> {
    let selected = crate::coverage::read_selection(list, full.node_root())?;
    info!(
        tests = selected.len(),
        "narrowing test selection to --select-tests"
    );
    let narrowed = full.select(&selected);
    // An empty narrowing skips every mutant as `selection` and the
    // run scores N/A — a green gate that tested nothing. Refuse it.
    if narrowed.test_ids().next().is_none() {
        anyhow::bail!(
            "--select-tests {}: per the coverage data (node root {}), none of \
             its {} test(s) execute the code under mutation, so no mutant \
             would be tested. Select tests that exercise it, or refresh \
             coverage (`fermut coverage`). If they do exercise it and \
             coverage is fresh, fermut mis-mapped the node ids: please \
             report it at {}",
            list.display(),
            full.node_root().display(),
            selected.len(),
            crate::ISSUES_URL,
        );
    }
    Ok(narrowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widen_to_keeps_both_trees_inside_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        // `../other` must exist: a missing path keeps its `..` and reads as
        // inside the project.
        for dir in ["src/app/billing", "src/app/auth", "tools", "../other"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("src/app/auth/m.py"), "").unwrap();
        let widen = |path: &str| {
            widen_to(&root.join("src/app/billing"), &root.join(path), &root)
                .map(|p| p.strip_prefix(&root).unwrap().to_path_buf())
        };
        assert_eq!(widen("src/app/billing"), Some("src/app/billing".into()));
        assert_eq!(widen("src/app/auth"), Some("src/app".into()));
        assert_eq!(widen("src/app/auth/m.py"), Some("src/app".into()));
        assert_eq!(widen("tools"), Some("".into()));
        assert_eq!(widen("../other"), None);
    }
}
