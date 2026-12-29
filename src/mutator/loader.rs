//! Tree walk: read every `.py` file under a root and emit mutation candidates.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use walkdir::WalkDir;

use super::custom::CustomOps;
use super::encoding::{is_utf8_compatible_encoding, strip_bom};
use super::visitor;
use super::Mutant;

/// Walk Python source trees and return every mutation candidate.
///
/// `exclude` is a list of glob patterns matched against paths relative to
/// `base`, a directory holding every root. Matching files (and directories —
/// pruned before descent) are skipped, so excluded subtrees never reach the
/// parser.
///
/// `include` says whether a file may be mutated at all; `exclude` still
/// applies to the files it keeps.
///
/// `ignore_patterns` are regexes matched against each source line; mutants on
/// a matching line are dropped, like a `# fermut: ignore` on that line.
///
/// `custom` runs over every file too, in one interpreter process.
pub fn collect_from_roots(
    roots: &[PathBuf],
    base: &Path,
    include: impl Fn(&Path) -> bool,
    exclude: &[String],
    ignore_patterns: &[String],
    custom: Option<&CustomOps>,
) -> Result<Vec<Mutant>> {
    let excludes = build_globset(exclude)?;
    let patterns = if ignore_patterns.is_empty() {
        None
    } else {
        Some(regex::RegexSet::new(ignore_patterns).context("invalid ignore_patterns regex")?)
    };
    let entries = roots.iter().flat_map(|root| {
        WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| !is_excluded(e.path(), base, &excludes))
            .filter_map(|e| e.ok())
            .filter(move |e| is_python_source(e.path(), root))
            .filter(|e| include(e.path()))
    });
    let mut files = Vec::new();
    for entry in entries {
        let path = entry.path();
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let source = strip_bom(&raw);
        if !is_utf8_compatible_encoding(source) {
            tracing::debug!(
                file = %path.display(),
                "skipping non-utf8 encoding declaration"
            );
            continue;
        }
        files.push((path.to_path_buf(), source.to_owned()));
    }
    let mut candidates = match custom {
        Some(custom) => custom.generate(&files)?,
        None => Vec::new(),
    }
    .into_iter();
    let mut out = Vec::new();
    for (path, source) in &files {
        let custom = candidates.next().unwrap_or_default();
        let mut mutants = visitor::collect_with(path, source, &custom)?;
        if let Some(set) = &patterns {
            let lines: Vec<&str> = source.lines().collect();
            mutants.retain(|m| {
                !(m.line as usize)
                    .checked_sub(1)
                    .and_then(|i| lines.get(i))
                    .is_some_and(|l| set.is_match(l))
            });
        }
        out.append(&mut mutants);
    }
    Ok(out)
}

/// [`collect_from_roots`] over one tree.
#[cfg(test)]
pub(crate) fn collect_from_tree(
    root: &Path,
    exclude: &[String],
    ignore_patterns: &[String],
) -> Result<Vec<Mutant>> {
    collect_from_roots(
        &[root.to_path_buf()],
        root,
        |_| true,
        exclude,
        ignore_patterns,
        None,
    )
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(Glob::new(p).with_context(|| format!("invalid exclude glob: {p:?}"))?);
    }
    Ok(Some(b.build().context("compiling exclude globs")?))
}

/// Match `path` against the exclude set using its position relative to
/// `root`. Returns false when no globs are configured. The walk root itself
/// is never excluded — otherwise the walker would terminate immediately.
fn is_excluded(path: &Path, root: &Path, excludes: &Option<GlobSet>) -> bool {
    let Some(set) = excludes else {
        return false;
    };
    let rel = match path.strip_prefix(root) {
        Ok(r) => r,
        Err(_) => return false,
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    set.is_match(rel)
}

fn is_python_source(p: &Path, root: &Path) -> bool {
    if p.extension().and_then(|s| s.to_str()) != Some("py") {
        return false;
    }
    // Skip tests, venvs, and caches by default. Match on path components
    // relative to `root` so this is platform-independent (no hardcoded `/`)
    // and a repo rooted under e.g. `.../tests/...` is not wholly excluded.
    let rel = p.strip_prefix(root).unwrap_or(p);
    !rel.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        name == "tests" || name.starts_with("test_") || name == ".venv" || name == "__pycache__"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn is_python_source_skips_tests_and_caches() {
        let root = Path::new("/proj");
        assert!(is_python_source(Path::new("/proj/src/calc.py"), root));
        assert!(!is_python_source(
            Path::new("/proj/tests/test_calc.py"),
            root
        ));
        assert!(!is_python_source(
            Path::new("/proj/src/test_helper.py"),
            root
        ));
        assert!(!is_python_source(Path::new("/proj/.venv/lib/pkg.py"), root));
        assert!(!is_python_source(
            Path::new("/proj/src/__pycache__/x.py"),
            root
        ));
        assert!(!is_python_source(Path::new("/proj/src/README.md"), root));
    }

    #[test]
    fn is_python_source_ignores_dirs_above_root() {
        // Repo rooted under a path containing "tests" must not exclude
        // everything — only components below root count.
        let root = Path::new("/home/ci/tests/myrepo");
        assert!(is_python_source(
            Path::new("/home/ci/tests/myrepo/src/calc.py"),
            root
        ));
        assert!(!is_python_source(
            Path::new("/home/ci/tests/myrepo/tests/test_x.py"),
            root
        ));
    }

    #[test]
    fn several_roots_share_the_excludes_and_nothing_else_is_walked() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        for f in ["src/a.py", "src/gen/g.py", "lib/b.py", "tools/c.py"] {
            fs::create_dir_all(base.join(f).parent().unwrap()).unwrap();
            fs::write(base.join(f), "def f(x):\n    return x + 1\n").unwrap();
        }
        let roots = [base.join("lib"), base.join("src")];
        let mutants =
            collect_from_roots(&roots, base, |_| true, &["src/gen/**".into()], &[], None).unwrap();
        let files: std::collections::BTreeSet<_> = mutants
            .iter()
            .map(|m| m.file.strip_prefix(base).unwrap().to_path_buf())
            .collect();
        assert_eq!(files, ["lib/b.py".into(), "src/a.py".into()].into());
    }

    #[test]
    fn exclude_prunes_subdirs() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("keep.py"), "x = 1 + 2\n").unwrap();
        fs::create_dir_all(root.join("alembic/versions")).unwrap();
        fs::write(root.join("alembic/env.py"), "x = 1 + 2\n").unwrap();
        fs::write(root.join("alembic/versions/001.py"), "x = 1 + 2\n").unwrap();

        let mutants = collect_from_tree(root, &["alembic/**".to_string()], &[]).unwrap();
        for m in &mutants {
            let s = m.file.to_string_lossy();
            assert!(!s.contains("alembic"), "alembic leaked: {s}");
        }
        assert!(!mutants.is_empty(), "keep.py should still produce mutants");
    }

    #[test]
    fn exclude_matches_file_pattern() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("pkg/migrations")).unwrap();
        fs::write(root.join("pkg/core.py"), "x = 1 + 2\n").unwrap();
        fs::write(root.join("pkg/migrations/0001.py"), "x = 1 + 2\n").unwrap();

        let mutants = collect_from_tree(root, &["**/migrations/*.py".to_string()], &[]).unwrap();
        for m in &mutants {
            let s = m.file.to_string_lossy();
            assert!(!s.contains("migrations"), "migrations leaked: {s}");
        }
    }

    #[test]
    fn non_utf8_encoding_declaration_skips_the_file() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "x = 1 + 2\n").unwrap();
        fs::write(root.join("b.py"), "# -*- coding: latin-1 -*-\nx = 1 + 2\n").unwrap();
        let mutants = collect_from_tree(root, &[], &[]).unwrap();
        assert!(!mutants.is_empty());
        assert!(mutants.iter().all(|m| m.file.ends_with("a.py")));
    }

    #[test]
    fn is_excluded_ignores_paths_outside_root() {
        let set = build_globset(&["**".to_string()]).unwrap();
        assert!(!is_excluded(
            Path::new("/elsewhere/x.py"),
            Path::new("/proj"),
            &set
        ));
        assert!(is_excluded(
            Path::new("/proj/x.py"),
            Path::new("/proj"),
            &set
        ));
    }

    #[test]
    fn empty_excludes_is_noop() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "x = 1 + 2\n").unwrap();
        let mutants = collect_from_tree(root, &[], &[]).unwrap();
        assert!(!mutants.is_empty());
    }

    #[test]
    fn invalid_glob_errors() {
        let tmp = tempdir().unwrap();
        let err = collect_from_tree(tmp.path(), &["[unterminated".to_string()], &[]).unwrap_err();
        assert!(err.to_string().contains("invalid exclude glob"));
    }

    #[test]
    fn ignore_patterns_drop_matching_lines() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "x = 1 + 2\nlog.debug(1 + 2)\n").unwrap();
        let mutants = collect_from_tree(root, &[], &[r"log\.debug\(".to_string()]).unwrap();
        assert!(!mutants.is_empty());
        assert!(mutants.iter().all(|m| m.line == 1), "line 2 leaked");
    }
}
