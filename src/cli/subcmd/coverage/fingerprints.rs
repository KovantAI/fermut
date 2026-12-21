//! The `.coverage`-adjacent `*.fermut-fingerprints.json` sidecar: content
//! hashes of the test and source trees, so a refresh (and `fermut run`'s
//! freshness check) can tell what changed by content, not mtime.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::util::rel_to;

/// Current fingerprint-sidecar schema version. `load_fingerprints` rejects any
/// sidecar not stamped with exactly this value, so bumping it here genuinely
/// forces a full rebuild after a format change (an older/newer sidecar is
/// discarded rather than deserialized into incompatible semantics).
///
/// v2: import-time lines are recorded under `<test module>|collect` instead of
/// `""`; the rebuild gives an existing DB those contexts.
/// v3: recorded with a core that keeps per-test contexts (see
/// [`set_coverage_core`](super::set_coverage_core)). A v2 DB built on Python 3.14 credits each line to
/// only the first test that ran it, so it must be rebuilt, not trusted.
pub(super) const CURRENT_FP_V: u32 = 3;

/// Content fingerprints of the test AND source trees, stored beside the
/// `.coverage` DB so the incremental refresh can tell what actually changed by
/// **content** — not mtime (useless in CI, where every checkout rewrites it) —
/// and re-measure exactly the tests whose recorded coverage a change
/// invalidated.
///
/// Two kinds of change invalidate a test's recorded coverage:
///
/// 1. the **test** itself changed — re-run that test file;
/// 2. a **source** file it covers changed — the recorded line→test mapping is
///    now stale (added/shifted lines), so re-run every test whose contexts
///    touched that source file. Tracking source hashes is what makes the
///    incremental DB safe for a diff-scoped `fermut run` (`--since`), whose
///    mutants sit on exactly those changed source lines.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Fingerprints {
    /// Schema version. Always written as [`CURRENT_FP_V`]; a sidecar carrying
    /// any other value is discarded on load, triggering a full rebuild.
    pub(super) v: u32,
    /// base-dir-relative test-file path (forward slashes) → hex sha256.
    #[serde(default)]
    pub(super) tests: BTreeMap<String, String>,
    /// base-dir-relative source-file path (forward slashes) → hex sha256.
    #[serde(default)]
    pub(super) sources: BTreeMap<String, String>,
    /// The source tree the DB measures (`--cov`), base-dir-relative with
    /// forward slashes (`.` for the base dir), or absolute outside it. A
    /// refresh must measure the same tree: a narrower one re-runs tests
    /// whose new contexts miss every other file. `None` from older fermut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<String>,
    /// Built with `--subprocess`: lines a test's child processes run are
    /// credited to that test. Later refreshes keep measuring that way, so
    /// the re-run tests match the rest of the DB.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) subprocess: bool,
}

pub(super) fn fingerprints_path(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push(".fermut-fingerprints.json");
    PathBuf::from(s)
}

pub(super) fn load_fingerprints(db_path: &Path) -> Option<Fingerprints> {
    let raw = std::fs::read_to_string(fingerprints_path(db_path)).ok()?;
    let fp: Fingerprints = serde_json::from_str(&raw).ok()?;
    // A different schema version means the stored maps may not mean what this
    // binary expects — discard it (→ full rebuild) rather than act on it.
    if fp.v != CURRENT_FP_V {
        return None;
    }
    Some(fp)
}

/// Content-based freshness of `db_path`, read from its fingerprint sidecar —
/// the check `fermut run` uses instead of mtime, so a checkout that restores
/// identical bytes isn't stale. `None`: no sidecar, or one sharing no test
/// path with the current tree (tests outside `tests`, or recorded against
/// another base dir), so content can't vouch for it; the caller falls back to
/// mtime. `Some(None)`: every tracked file matches.
/// `Some(Some(path))`: one changed, added or removed file, for the message —
/// or the sidecar itself when it is from another schema version.
pub(crate) fn content_staleness(
    db_path: &Path,
    source: &Path,
    tests: &Path,
    base_dir: &Path,
) -> Option<Option<PathBuf>> {
    let Some(prior) = load_fingerprints(db_path) else {
        // A sidecar fermut wrote under another schema (say v2, which on Python
        // 3.14 lost per-test contexts) means the DB is ours but can't be
        // trusted: stale, so auto mode rebuilds it. With no sidecar at all
        // (a bare pytest-cov DB) the caller falls back to mtime as before.
        return fingerprints_path(db_path)
            .exists()
            .then(|| Some(fingerprints_path(db_path)));
    };
    let current = current_fingerprints(tests, source, base_dir);
    if !prior.tests.keys().any(|k| current.tests.contains_key(k)) {
        return None;
    }
    let changed = changed_keys(&current.tests, &prior.tests)
        .into_iter()
        .chain(changed_keys(&current.sources, &prior.sources))
        .chain(deleted_keys(&current.tests, &prior.tests))
        .chain(deleted_keys(&current.sources, &prior.sources))
        .next();
    Some(changed.map(|k| base_dir.join(k)))
}

pub(super) fn save_fingerprints(db_path: &Path, fp: &Fingerprints) -> Result<()> {
    let path = fingerprints_path(db_path);
    let raw = serde_json::to_string_pretty(fp).context("serializing coverage fingerprints")?;
    std::fs::write(&path, raw).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Record the current trees as `db_path`'s baseline, as a passing `fermut
/// coverage` would.
#[cfg(test)]
pub(crate) fn seed_fingerprints(db_path: &Path, tests: &Path, source: &Path, base_dir: &Path) {
    save_fingerprints(db_path, &current_fingerprints(tests, source, base_dir)).unwrap();
}

/// Content fingerprints of both trees, keyed by base-dir-relative path with
/// forward slashes (matching purge prefixes and recorded pytest node ids).
pub(super) fn current_fingerprints(tests: &Path, source: &Path, base_dir: &Path) -> Fingerprints {
    let tests_fp = fingerprint_tree(tests, base_dir);
    let mut sources = fingerprint_tree(source, base_dir);
    // When the tests tree lives under the source tree (e.g. source_root ".",
    // tests "tests"), a test file is walked by both. It is a test — keep it only
    // in `tests`, so it isn't double-counted as a "changed source" and doesn't
    // fire a spurious source-coverage query.
    sources.retain(|k, _| !tests_fp.contains_key(k));
    Fingerprints {
        v: CURRENT_FP_V,
        tests: tests_fp,
        sources,
        source: Some(source_key(source, base_dir)),
        subprocess: false,
    }
}

/// `source` as [`Fingerprints::source`] records it.
fn source_key(source: &Path, base_dir: &Path) -> String {
    match rel_to(source, base_dir) {
        Some(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Some(rel) => rel.to_string_lossy().replace('\\', "/"),
        None => source.to_string_lossy().into_owned(),
    }
}

/// The source tree `db_path` was measured with, from its sidecar. `None`
/// without a current sidecar or one from a fermut that didn't record it.
pub(crate) fn recorded_source(db_path: &Path, base_dir: &Path) -> Option<PathBuf> {
    let key = load_fingerprints(db_path)?.source?;
    Some(if key == "." {
        base_dir.to_path_buf()
    } else {
        base_dir.join(key)
    })
}

/// Hash every `.py` file under `dir`, keyed by base-dir-relative forward-slash
/// path. Uses the gitignore-aware walker (same as the engine's test-suite
/// fingerprint): a `source_root` of `.` must not drag in `.venv`/site-packages
/// or `__pycache__` — those are gitignored/pruned, never part of the run.
fn fingerprint_tree(dir: &Path, base_dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return out;
    }
    let walker = ignore::WalkBuilder::new(dir)
        .hidden(false) // .gitignore handles `.venv`; keep non-ignored dotfiles
        .git_ignore(true)
        .git_global(false)
        .require_git(false)
        .parents(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            let name = entry.file_name().to_str();
            !(is_dir && name.is_some_and(crate::util::is_pruned_dir_name))
        })
        .build();
    for entry in walker.flatten() {
        let p = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if p.extension().and_then(|e| e.to_str()) != Some("py") {
            continue;
        }
        let Ok(bytes) = std::fs::read(p) else {
            continue;
        };
        let Some(rel) = rel_to(p, base_dir) else {
            continue;
        };
        let key = rel.to_string_lossy().replace('\\', "/");
        let mut h = Sha256::new();
        h.update(&bytes);
        out.insert(key, hex::encode(h.finalize()));
    }
    out
}

/// Keys whose value differs between `current` and `prior` (new or modified).
pub(super) fn changed_keys(
    current: &BTreeMap<String, String>,
    prior: &BTreeMap<String, String>,
) -> Vec<String> {
    current
        .iter()
        .filter(|(k, v)| prior.get(*k) != Some(*v))
        .map(|(k, _)| k.clone())
        .collect()
}

/// Keys present in `prior` but gone from `current` (deleted files).
pub(super) fn deleted_keys(
    current: &BTreeMap<String, String>,
    prior: &BTreeMap<String, String>,
) -> Vec<String> {
    prior
        .keys()
        .filter(|k| !current.contains_key(*k))
        .cloned()
        .collect()
}

/// Like [`changed_keys`] but resolves each changed key back to an absolute path
/// under `base_dir` (for handing to pytest).
pub(super) fn changed_paths(
    current: &BTreeMap<String, String>,
    prior: &BTreeMap<String, String>,
    base_dir: &Path,
) -> Vec<PathBuf> {
    changed_keys(current, prior)
        .into_iter()
        .map(|k| base_dir.join(k))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_tree_tracks_content_not_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let tests = base.join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();

        let a = fingerprint_tree(&tests, base);
        assert!(a.contains_key("tests/test_a.py"));

        // Rewrite identical bytes, newer mtime → hash must not move (the CI case
        // where checkout rewrites every mtime).
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();
        assert_eq!(
            a,
            fingerprint_tree(&tests, base),
            "content-stable across mtime"
        );

        // Real content change moves it.
        std::fs::write(tests.join("test_a.py"), "def test_a(): assert True\n").unwrap();
        let c = fingerprint_tree(&tests, base);
        assert_ne!(a["tests/test_a.py"], c["tests/test_a.py"]);
    }

    #[test]
    fn fingerprint_tree_prunes_gitignored_and_pycache() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let src = base.join("src");
        std::fs::create_dir_all(src.join("__pycache__")).unwrap();
        std::fs::create_dir_all(src.join("vendored")).unwrap();
        std::fs::write(src.join("foo.py"), "x = 1\n").unwrap();
        // gitignored subtree (stands in for `.venv`/site-packages).
        std::fs::write(src.join(".gitignore"), "vendored/\n").unwrap();
        std::fs::write(src.join("vendored").join("huge.py"), "y = 2\n").unwrap();
        // stray bytecode + a .py under __pycache__ — never part of the run.
        std::fs::write(src.join("__pycache__").join("foo.cpython.py"), "z = 3\n").unwrap();

        let fp = fingerprint_tree(&src, base);
        assert_eq!(
            fp.keys().cloned().collect::<Vec<_>>(),
            vec!["src/foo.py".to_string()],
            "only the tracked source file, not gitignored/__pycache__ trees"
        );
    }

    #[test]
    fn source_fingerprint_excludes_tests_living_under_source() {
        // source_root ".", tests nested under it — a test file must count once,
        // as a test, not also as a "changed source".
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let src = base.join("src");
        let tests = src.join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("foo.py"), "x = 1\n").unwrap();
        std::fs::write(tests.join("test_x.py"), "def test_x(): pass\n").unwrap();

        let fp = current_fingerprints(&tests, &src, base);
        assert!(fp.tests.contains_key("src/tests/test_x.py"));
        assert!(fp.sources.contains_key("src/foo.py"));
        assert!(
            !fp.sources.contains_key("src/tests/test_x.py"),
            "a test under the source tree must not double-count as source"
        );
    }

    #[test]
    fn changed_keys_detects_new_and_modified() {
        let prior = BTreeMap::from([
            ("a.py".to_string(), "h1".to_string()),
            ("b.py".to_string(), "h2".to_string()),
        ]);
        let current = BTreeMap::from([
            ("a.py".to_string(), "h1".to_string()),  // unchanged
            ("b.py".to_string(), "h2b".to_string()), // modified
            ("c.py".to_string(), "h3".to_string()),  // new
        ]);
        let mut changed = changed_keys(&current, &prior);
        changed.sort();
        assert_eq!(changed, vec!["b.py".to_string(), "c.py".to_string()]);
    }

    #[test]
    fn load_rejects_sidecar_with_mismatched_version() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        // A sidecar from a future schema version must be discarded (→ full
        // rebuild), not deserialized into today's semantics.
        std::fs::write(
            fingerprints_path(&db),
            format!(
                r#"{{"v":{},"tests":{{}},"sources":{{}}}}"#,
                CURRENT_FP_V + 1
            ),
        )
        .unwrap();
        assert!(load_fingerprints(&db).is_none());

        // The current version loads fine.
        std::fs::write(
            fingerprints_path(&db),
            format!(r#"{{"v":{CURRENT_FP_V},"tests":{{}},"sources":{{}}}}"#),
        )
        .unwrap();
        assert!(load_fingerprints(&db).is_some());
    }

    #[test]
    fn sidecar_from_another_version_is_stale() {
        // A v2 sidecar may describe a DB that lost per-test contexts on Python
        // 3.14: stale (auto mode rebuilds it), not "no sidecar" (mtime check).
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (src, tests) = (base.join("src"), base.join("tests"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();
        let db = base.join(".coverage");
        std::fs::write(&db, "").unwrap();
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            None,
            "no sidecar"
        );

        seed_fingerprints(&db, &tests, &src, base);
        assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

        let sidecar = fingerprints_path(&db);
        let raw = std::fs::read_to_string(&sidecar).unwrap();
        let old = raw.replace(&format!("\"v\": {CURRENT_FP_V}"), "\"v\": 2");
        assert_ne!(raw, old, "sidecar layout changed: {raw}");
        std::fs::write(&sidecar, old).unwrap();
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            Some(Some(sidecar))
        );
    }

    #[test]
    fn fingerprints_roundtrip_through_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        assert!(load_fingerprints(&db).is_none());
        let fp = Fingerprints {
            v: CURRENT_FP_V,
            tests: BTreeMap::from([("tests/t.py".to_string(), "h".to_string())]),
            sources: BTreeMap::from([("src/s.py".to_string(), "h2".to_string())]),
            source: Some("src".to_string()),
            subprocess: true,
        };
        save_fingerprints(&db, &fp).unwrap();
        assert!(fingerprints_path(&db).exists());
        let loaded = load_fingerprints(&db).unwrap();
        assert_eq!(loaded.tests, fp.tests);
        assert_eq!(loaded.sources, fp.sources);
        assert!(loaded.subprocess);
    }

    #[test]
    fn content_staleness_ignores_mtime_and_names_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (src, tests) = (base.join("src"), base.join("tests"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
        std::fs::write(tests.join("test_m.py"), "def test(): pass\n").unwrap();
        let db = base.join(".coverage");
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            None,
            "no sidecar"
        );

        save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

        // A checkout restoring identical bytes (newer mtime) is not a change.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

        std::fs::write(src.join("m.py"), "x = 2\n").unwrap();
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            Some(Some(src.join("m.py")))
        );

        // A sidecar tracking no tests can't vouch for them: defer to mtime.
        save_fingerprints(&db, &current_fingerprints(&base.join("nope"), &src, base)).unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, base), None);

        // Nor can one keyed against another base dir (every key would look
        // deleted, and a refresh would purge the whole DB).
        save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, &src), None);
    }

    #[test]
    fn sidecar_records_the_measured_source_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (src, tests) = (base.join("src/pkg"), base.join("tests"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
        let db = base.join(".coverage");
        assert_eq!(recorded_source(&db, base), None, "no sidecar");
        save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
        assert_eq!(recorded_source(&db, base), Some(base.join("src/pkg")));
        // The project root itself is recorded as `.`.
        save_fingerprints(&db, &current_fingerprints(&tests, base, base)).unwrap();
        assert_eq!(recorded_source(&db, base), Some(base.to_path_buf()));
    }
}
