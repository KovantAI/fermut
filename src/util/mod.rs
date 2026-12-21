//! Small, dependency-free utilities shared across subcommands.

pub(crate) mod search;

/// `path` relative to `base`, or `None` when it isn't a descendant.
pub(crate) fn rel_to(path: &std::path::Path, base: &std::path::Path) -> Option<std::path::PathBuf> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let base_abs = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    abs.strip_prefix(&base_abs).ok().map(|p| p.to_path_buf())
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
    let buf = Buf::default();
    let w = buf.clone();
    let sub = tracing_subscriber::fmt()
        .with_writer(move || w.clone())
        .with_ansi(false)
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

#[cfg(test)]
mod tests {
    use super::{relative_under, retry_etxtbsy};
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
}
