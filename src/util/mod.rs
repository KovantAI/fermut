//! Small, dependency-free utilities shared across subcommands.

pub(crate) mod file;
pub(crate) mod process_group;
pub(crate) mod root;
pub(crate) mod search;
pub(crate) mod signing;
pub(crate) mod venv;

/// `path` relative to `base`, or `None` when it isn't a descendant.
pub(crate) fn rel_to(path: &std::path::Path, base: &std::path::Path) -> Option<std::path::PathBuf> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let base_abs = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    abs.strip_prefix(&base_abs).ok().map(|p| p.to_path_buf())
}

/// Files under `dir` that git tracks although a `.gitignore` matches them
/// (added with `git add -f`), relative to `dir`. The gitignore-aware walks skip
/// them, but they are part of every checkout, so the mirror copies them and the
/// fingerprints count them. Empty outside a git checkout or without git.
/// Leaves out what those walks never take: junk directories
/// ([`is_pruned_dir_name`]), bytecode and symlinks.
pub(crate) fn tracked_but_ignored(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let out = std::process::Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(dir)
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|rel| {
            let junk = rel
                .parent()
                .into_iter()
                .flat_map(|p| p.iter())
                .any(|c| c.to_str().is_some_and(is_pruned_dir_name));
            let bytecode = rel.extension().is_some_and(|e| e == "pyc" || e == "pyo");
            !junk && !bytecode && dir.join(rel).symlink_metadata().is_ok_and(|m| m.is_file())
        })
        .collect()
}

/// Hash every `.py` file under `dir`, keyed by base-dir-relative forward-slash
/// path. Uses the gitignore-aware walker (same as the engine's test-suite
/// fingerprint): a `source_root` of `.` must not drag in `.venv`/site-packages
/// or `__pycache__` — those are gitignored/pruned, never part of the run.
/// Gitignored files that git tracks count ([`tracked_but_ignored`]).
pub(crate) fn fingerprint_tree(
    dir: &std::path::Path,
    base_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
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
            !(is_dir && name.is_some_and(is_pruned_dir_name))
        })
        .build();
    let walked = walker
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(ignore::DirEntry::into_path);
    let tracked = tracked_but_ignored(dir)
        .into_iter()
        .map(|rel| dir.join(rel));
    for p in walked.chain(tracked) {
        let p = p.as_path();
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
        out.insert(key, sha256_hex(&bytes));
    }
    out
}

/// The last 15 lines of `text`, at most 1,500 characters (`--keep-output`;
/// the pytest plugins cut a failure the same way). `None` when blank.
pub(crate) fn output_tail(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.trim().lines().collect();
    let tail = lines[lines.len().saturating_sub(15)..].join("\n");
    let start = tail.len().saturating_sub(1500);
    let start = (start..=tail.len())
        .find(|&i| tail.is_char_boundary(i))
        .unwrap_or(tail.len());
    let tail = &tail[start..];
    (!tail.is_empty()).then(|| tail.to_string())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Directories never copied into the worker mirror or hashed for its
/// fingerprints: VCS metadata, virtualenvs, tool caches, agent state, and
/// `__pycache__` (stale bytecode masks mutations). `.gitignore` drops the rest
/// of the heavy stuff, so other dot-dirs (`.github`, `.config`) are kept —
/// tests may read files from them.
pub(crate) fn is_pruned_dir_name(name: &str) -> bool {
    matches!(
        name,
        "__pycache__"
            | ".git"
            | ".hg"
            | ".svn"
            | ".venv"
            | ".direnv"
            | ".tox"
            | ".nox"
            | ".mypy_cache"
            | ".pytest_cache"
            | ".ruff_cache"
            | ".hypothesis"
            | ".fermut"
            | ".claude"
    )
}

/// `p` for human output: relative to the current directory when it sits
/// under it (`src/pkg/mod.py`), else unchanged. Mutant paths are absolute and
/// canonical (mutant ids depend on that), which makes every report line carry
/// the full checkout path.
pub(crate) fn display_path(p: &std::path::Path) -> std::path::Display<'_> {
    static CWD: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let cwd = CWD.get_or_init(|| std::env::current_dir().ok()?.canonicalize().ok());
    relative_under(p, cwd.as_deref()).display()
}

fn relative_under<'a>(
    p: &'a std::path::Path,
    base: Option<&std::path::Path>,
) -> &'a std::path::Path {
    // Under the filesystem root everything is "inside"; `private/tmp/..`
    // would only read as a broken relative path.
    let base = base.filter(|b| b.parent().is_some());
    match base.and_then(|b| p.strip_prefix(b).ok()) {
        Some(rel) if !rel.as_os_str().is_empty() => rel,
        _ => p,
    }
}

/// Everything `f` logs, as text.
#[cfg(test)]
pub(crate) fn logged(f: impl FnOnce()) -> String {
    #[derive(Clone, Default)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // With a single live dispatcher, tracing caches a callsite's interest from
    // whichever thread hits it first: a parallel test without a subscriber
    // turns the event off for this one too. A second dispatcher that stays
    // alive makes it ask every registered one instead.
    static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    let buf = Buf::default();
    let w = buf.clone();
    let sub = tracing_subscriber::fmt()
        .with_writer(move || w.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    tracing::subscriber::with_default(sub, f);
    let bytes = buf.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// Retry `spawn` on ETXTBSY: a freshly written tool script can still be held
/// open for write by a sibling thread's fork-before-exec child; it clears in
/// milliseconds. Gives up after 10 retries.
pub(crate) fn retry_etxtbsy<T>(
    mut spawn: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut tries = 0u32;
    loop {
        match spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            r => return r,
        }
    }
}

/// `p` as an absolute path: canonical when it exists, else joined onto the
/// cwd. Absolute input is returned as is (not canonicalized).
pub(crate) fn absolutize(p: &std::path::Path) -> std::path::PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    std::env::current_dir()
        .map(|d| d.join(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// Files that mark a Python project root: pytest's own rootdir set plus
/// `setup.py`. Apps without a `pyproject.toml` (Django, older packages) still
/// carry one of these, so the walk doesn't climb into an unrelated ancestor.
const ROOT_MARKERS: &[&str] = &[
    "pyproject.toml",
    "setup.cfg",
    "pytest.ini",
    ".pytest.ini",
    "tox.ini",
    "setup.py",
];

/// Whether `p` is a project root: it holds a [`ROOT_MARKERS`] file or `.git`
/// (a file in worktrees/submodules, hence `exists`). `.git` caps the walk at
/// the repo boundary when no marker sits inside it.
pub(crate) fn is_project_root(p: &std::path::Path) -> bool {
    ROOT_MARKERS.iter().any(|m| p.join(m).exists()) || p.join(".git").exists()
}

/// The project root above `start`: the nearest ancestor (inclusive) that
/// [`is_project_root`]. `start` is made absolute first, and a file resolves
/// against its directory. `None` when no ancestor carries a marker.
///
/// The one root resolver. Where tests run, the mirror, coverage, `init`,
/// `explain` and `doctor` use it as is (no marker → their own fallback).
/// The `.fermut/` sidecars add one more step, an ancestor that already has a
/// `.fermut/` (see [`root::resolve_root`]), so `trend` finds a prior run's
/// history in a project without markers.
pub(crate) fn project_root(start: &std::path::Path) -> Option<std::path::PathBuf> {
    let abs = absolutize(start);
    let base = if abs.is_file() {
        abs.parent().map(std::path::Path::to_path_buf)?
    } else {
        abs
    };
    base.ancestors()
        .find(|p| is_project_root(p))
        .map(std::path::Path::to_path_buf)
}

#[cfg(test)]
/// Stamp `path`'s mtime to `epoch_secs` so freshness tests are deterministic
/// regardless of filesystem timestamp resolution.
pub(crate) fn set_mtime(path: &std::path::Path, epoch_secs: u64) {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(epoch_secs);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// Seconds since the Unix epoch; `0` if the clock is set before it.
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How long `flaky.json` and `kill-order.json` remember a test that hasn't
/// flaked, or killed, again.
pub(crate) const TEST_MEMORY_SECS: u64 = 90 * 24 * 60 * 60;

#[cfg(test)]
mod tests {
    use super::{absolutize, logged, relative_under, retry_etxtbsy};
    use std::path::Path;

    #[test]
    fn relative_under_strips_base_only_when_inside_it() {
        let base = Some(Path::new("/repo"));
        assert_eq!(
            relative_under(Path::new("/repo/src/a.py"), base),
            Path::new("src/a.py")
        );
        assert_eq!(
            relative_under(Path::new("/other/a.py"), base),
            Path::new("/other/a.py")
        );
        // Sibling dir sharing a name prefix is not "inside".
        assert_eq!(
            relative_under(Path::new("/repo2/a.py"), base),
            Path::new("/repo2/a.py")
        );
        assert_eq!(relative_under(Path::new("/repo"), base), Path::new("/repo"));
        assert_eq!(
            relative_under(Path::new("/repo/a.py"), None),
            Path::new("/repo/a.py")
        );
        assert_eq!(
            relative_under(Path::new("/repo/a.py"), Some(Path::new("/"))),
            Path::new("/repo/a.py")
        );
    }

    fn busy() -> std::io::Error {
        std::io::ErrorKind::ExecutableFileBusy.into()
    }

    #[test]
    fn etxtbsy_retries_until_success() {
        let mut calls = 0;
        let r = retry_etxtbsy(|| {
            calls += 1;
            if calls < 4 {
                Err(busy())
            } else {
                Ok(calls)
            }
        });
        assert_eq!(r.unwrap(), 4);
    }

    #[test]
    fn etxtbsy_gives_up_after_ten_retries() {
        let mut calls = 0;
        let r: std::io::Result<()> = retry_etxtbsy(|| {
            calls += 1;
            Err(busy())
        });
        assert_eq!(
            r.unwrap_err().kind(),
            std::io::ErrorKind::ExecutableFileBusy
        );
        assert_eq!(calls, 11, "one attempt plus ten retries");
    }

    #[test]
    fn other_spawn_errors_are_not_retried() {
        let mut calls = 0;
        let r: std::io::Result<()> = retry_etxtbsy(|| {
            calls += 1;
            Err(std::io::ErrorKind::NotFound.into())
        });
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }

    #[test]
    fn logged_sees_an_event_another_thread_hit_first() {
        let event = || tracing::warn!("shared callsite");
        let log = logged(|| {
            std::thread::scope(|s| {
                s.spawn(event);
            });
            event();
        });
        assert!(log.contains("shared callsite"), "{log}");
    }

    #[test]
    fn absolutize_joins_cwd_for_missing_relative_path() {
        let p = Path::new("no-such-dir-fermut/x");
        assert_eq!(absolutize(p), std::env::current_dir().unwrap().join(p));
        // `/abs/x` is drive-relative on Windows, not absolute.
        let abs = std::env::current_dir().unwrap().join("abs").join("x");
        assert_eq!(absolutize(&abs), abs);
    }

    #[test]
    fn project_root_resolves_a_file_against_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/m.py"), "x = 1\n").unwrap();
        assert_eq!(
            super::project_root(&root.join("pkg/m.py")),
            Some(root.clone())
        );
        assert_eq!(super::project_root(&root.join("pkg")), Some(root));
    }

    #[test]
    fn output_tail_keeps_the_last_lines_and_characters() {
        assert_eq!(super::output_tail("  \n "), None);
        let many: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let t = super::output_tail(&many).unwrap();
        assert!(t.starts_with("line 6\n") && t.ends_with("line 20"), "{t}");
        // Cut by characters on a char boundary, keeping the end.
        let long = "é".repeat(1000) + "END";
        let t = super::output_tail(&long).unwrap();
        assert!(t.len() <= 1500 && t.ends_with("END"), "{}", t.len());
    }
}
