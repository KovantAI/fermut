//! Where a project's files live, from the path fermut was pointed at: the
//! directory that holds `.fermut/`, and the default tests dir.

use std::path::{Path, PathBuf};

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
