//! Where a project's files live, from the path fermut was pointed at: the
//! directory that holds `.fermut/`, and the default tests dir.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Resolve the directory whose `.fermut/` holds this project's history log.
///
/// `fermut run <path>` and `fermut trend` are usually handed different
/// `<path>` args (or none at all), yet must agree on one project-level
/// timeline. Anchoring on the raw path arg broke that: `fermut run src/`
/// wrote `src/.fermut/history.jsonl` while a bare `fermut trend` read
/// `./.fermut/history.jsonl` and saw an empty history. Both now walk up to a
/// shared anchor:
///   1. the nearest ancestor (including the target) that is a project root
///      ([`crate::util::project_root`]: `pyproject.toml`, `setup.cfg`,
///      a pytest/tox config, `setup.py`, or `.git`);
///   2. failing that, the nearest ancestor that already has a `.fermut/`
///      directory — so `trend` finds wherever a prior `run` wrote;
///   3. failing both, the target directory itself.
///
/// A file target resolves against its parent directory (you can't put a
/// `.fermut/` under a `.py` file).
pub fn resolve_root(path: &Path) -> PathBuf {
    if let Some(root) = super::project_root(path) {
        return root;
    }
    let abs = super::absolutize(path);
    let base = if abs.is_file() {
        abs.parent().map(Path::to_path_buf).unwrap_or(abs)
    } else {
        abs
    };
    if let Some(root) = find_ancestor(&base, |p| p.join(".fermut").is_dir()) {
        return root;
    }
    base
}

/// Nearest ancestor of `start` (inclusive) satisfying `pred`, or `None`.
fn find_ancestor(start: &Path, pred: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut p = start;
    loop {
        if pred(p) {
            return Some(p.to_path_buf());
        }
        p = p.parent()?;
    }
}

/// The nearest directory (or the path itself, for one) holding all `paths`;
/// `None` for no paths, or none in common (two Windows drives).
pub(crate) fn common_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
    let (first, rest) = paths.split_first()?;
    let holds_all = |a: &&Path| rest.iter().all(|p| p.starts_with(a));
    first.ancestors().find(holds_all).map(Path::to_path_buf)
}

/// Split the source roots a user gave into `Config`'s `source_root` and
/// `source_roots`. Roots inside another one are dropped, so no file is mutated
/// twice. One root is passed through as given.
///
/// # Errors
/// With several roots, when one doesn't exist: it would silently add no
/// mutants to a run that otherwise looks complete.
pub(crate) fn resolve_source_roots(paths: Vec<PathBuf>) -> Result<(PathBuf, Vec<PathBuf>)> {
    if let [one] = paths.as_slice() {
        return Ok((super::absolutize(one), Vec::new()));
    }
    // Canonical: `common_ancestor` compares spellings.
    let mut canonical = paths
        .iter()
        .map(|p| {
            p.canonicalize()
                .with_context(|| format!("source root {}", p.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    canonical.sort(); // a parent sorts before what it holds
    let mut roots: Vec<PathBuf> = Vec::new();
    for p in canonical {
        if !roots.iter().any(|r| p.starts_with(r)) {
            roots.push(p);
        }
    }
    let common = common_ancestor(&roots).context("the source roots share no directory")?;
    if roots.len() == 1 {
        roots.clear();
    }
    Ok((common, roots))
}

/// Check the test paths a user gave and make them absolute. One is passed
/// through as given. Several come back spelled below the project root of
/// `source_root`, in the given order (pytest's), without those inside another
/// one, so no test runs twice.
///
/// # Errors
/// With several paths, when one doesn't exist (the run would silently test
/// less), or when they don't share the source's project: workers copy the
/// project around the tests, and node ids are relative to it.
pub(crate) fn resolve_tests(paths: &[PathBuf], source_root: &Path) -> Result<Vec<PathBuf>> {
    if paths.len() < 2 {
        return Ok(paths.iter().map(|p| super::absolutize(p)).collect());
    }
    let project = super::project_root(source_root).context(
        "several `tests` paths need a project root to run from; \
         add a pyproject.toml (or pytest.ini) at the top of the project",
    )?;
    let real_project = project.canonicalize().unwrap_or_else(|_| project.clone());
    let inside = paths
        .iter()
        .map(|p| {
            let real = p
                .canonicalize()
                .with_context(|| format!("tests path {}", p.display()))?;
            let rel = real.strip_prefix(&real_project).with_context(|| {
                format!(
                    "tests path {} is outside the project {}",
                    p.display(),
                    project.display()
                )
            })?;
            // Joining "" would add a trailing slash.
            Ok(if rel.as_os_str().is_empty() {
                project.clone()
            } else {
                project.join(rel)
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut tests: Vec<PathBuf> = Vec::new();
    for p in &inside {
        let held = inside.iter().any(|q| q != p && p.starts_with(q));
        if !held && !tests.contains(p) {
            tests.push(p.clone());
        }
    }
    let nearest = common_ancestor(&tests).and_then(|c| super::project_root(&c));
    anyhow::ensure!(
        nearest.as_ref() == Some(&project),
        "the `tests` paths are in another project ({}) than the source ({})",
        nearest.unwrap_or_default().display(),
        project.display()
    );
    Ok(tests)
}

/// `tests`, or the default tests dir of `source_root` when there are none.
pub(crate) fn tests_or_default(tests: &[PathBuf], source_root: &Path) -> Vec<PathBuf> {
    if tests.is_empty() {
        vec![default_tests_dir(source_root)]
    } else {
        tests.to_vec()
    }
}

/// Tests dir when none is configured: `tests/` next to the mutation target
/// (beside a file target, inside a dir target), else the project root's
/// `tests/`. Falls back to the first candidate so error messages name it.
pub fn default_tests_dir(source_root: &Path) -> PathBuf {
    let base = if source_root.is_file() {
        source_root.parent().unwrap_or(source_root)
    } else {
        source_root
    };
    let near = base.join("tests");
    if near.is_dir() {
        return near;
    }
    super::project_root(base)
        .map(|root| root.join("tests"))
        .filter(|t| t.is_dir())
        .unwrap_or(near)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolve_root_agrees_for_run_subpath_and_bare_trend() {
        // The regression: `fermut run src/` and a bare `fermut trend` (path
        // `.`) must resolve to the same project root so trend reads what run
        // wrote. Anchor is the pyproject.toml marker at the project root.
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();

        let from_run = resolve_root(&src);
        let from_trend = resolve_root(&root);
        assert_eq!(
            from_run, from_trend,
            "run-on-src and trend-on-root must land on the same project root"
        );
        assert_eq!(from_run, root);
    }

    #[test]
    fn resolve_root_stops_at_a_pytest_ini_inside_a_pyproject_dir() {
        // #76: sidecars anchor on the same markers as the mirror.
        let tmp = tempdir().unwrap();
        let outer = tmp.path().canonicalize().unwrap();
        std::fs::write(outer.join("pyproject.toml"), "").unwrap();
        let app = outer.join("app");
        std::fs::create_dir_all(app.join("hc")).unwrap();
        std::fs::write(app.join("pytest.ini"), "[pytest]\n").unwrap();

        assert_eq!(resolve_root(&app.join("hc")), app);
    }

    #[test]
    fn resolve_root_falls_back_to_existing_dot_fermut() {
        // No project marker, but a prior run left a `.fermut/` at the root.
        // A subpath lookup must climb to it instead of anchoring on the
        // subdir, so trend finds the existing history.
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".fermut")).unwrap();
        let src = root.join("pkg");
        std::fs::create_dir_all(&src).unwrap();

        assert_eq!(resolve_root(&src), root);
    }

    #[test]
    fn resolve_root_file_target_uses_parent() {
        // No marker, no prior `.fermut/`: a single-file target resolves to its
        // parent directory, never to `file.py/.fermut`.
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let file = root.join("mod.py");
        std::fs::write(&file, "x = 1\n").unwrap();
        assert_eq!(resolve_root(&file), root);
    }

    #[test]
    fn source_roots_split_into_their_common_dir_and_the_distinct_trees() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for d in ["src/pkg", "src2", "lib"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let split =
            |dirs: &[&str]| resolve_source_roots(dirs.iter().map(|d| root.join(d)).collect());
        let ok = |dirs: &[&str]| split(dirs).unwrap();
        // `src2` is not inside `src`; `src/pkg` is.
        assert_eq!(
            ok(&["src/pkg", "src2", "src", "lib"]),
            (
                root.clone(),
                vec![root.join("lib"), root.join("src"), root.join("src2")]
            )
        );
        assert_eq!(ok(&["src", "src/pkg"]), (root.join("src"), vec![]));
        assert_eq!(ok(&["src", "src"]), (root.join("src"), vec![]));
        // One root may be missing, as before; one of several may not.
        assert_eq!(ok(&["nope"]), (root.join("nope"), vec![]));
        let err = format!("{:#}", split(&["src", "nope"]).unwrap_err());
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn several_tests_paths_stay_in_order_without_nested_ones() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for d in ["src", "tests/unit", "integration", "sub/tests"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let split = |dirs: &[&str]| {
            let paths: Vec<_> = dirs.iter().map(|d| root.join(d)).collect();
            resolve_tests(&paths, &root.join("src")).map_err(|e| format!("{e:#}"))
        };
        // The mirror would have to guess what to copy.
        assert!(split(&["tests", "integration"])
            .unwrap_err()
            .contains("need a project root"));
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        assert_eq!(
            split(&["tests/unit", "src/../integration", "tests", "integration"]).unwrap(),
            [root.join("integration"), root.join("tests")]
        );
        // One path is passed through, missing or not.
        assert_eq!(split(&["nope"]).unwrap(), [root.join("nope")]);
        assert_eq!(split(&[]).unwrap(), Vec::<PathBuf>::new());
        assert!(split(&["tests", "nope"]).unwrap_err().contains("nope"));
        assert!(split(&["tests", ".."]).unwrap_err().contains("outside"));
        std::fs::write(root.join("sub/pytest.ini"), "").unwrap();
        std::fs::create_dir(root.join("sub/more")).unwrap();
        assert!(split(&["sub/tests", "sub/more"])
            .unwrap_err()
            .contains("another project"));
    }

    #[test]
    fn default_tests_dir_prefers_near_then_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        std::fs::write(root.join("m.py"), "").unwrap();
        std::fs::create_dir_all(root.join("pkg/tests")).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::create_dir(root.join("tests")).unwrap();
        // File target: tests/ beside it, not `m.py/tests`.
        assert_eq!(default_tests_dir(&root.join("m.py")), root.join("tests"));
        // Dir target with its own tests/ keeps it.
        assert_eq!(default_tests_dir(&root.join("pkg")), root.join("pkg/tests"));
        // Dir target without one falls back to the project root's.
        assert_eq!(default_tests_dir(&root.join("lib")), root.join("tests"));
    }
}
