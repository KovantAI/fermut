//! Reading and writing fermut's own state files (`.fermut/*.json` and the like).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use tracing::warn;

/// Atomically write `bytes` to `path`: create the parent dir, write to a
/// sibling tmp file, then rename onto `path`.
///
/// A crash between write and rename leaves the previous file intact — a bare
/// `std::fs::write` truncates first, so an interrupted save can leave a
/// half-written / empty file that the next `load` parses as "no entries",
/// silently discarding a warm cache and re-doing all the work it held. The
/// rename is atomic on the same filesystem; the tmp lives next to the target
/// (not `$TMPDIR`, where a cross-mount rename fails with `EXDEV`). The tmp
/// name includes the PID so concurrent `fermut` processes racing on the same
/// file don't clobber each other's in-flight writes.
pub(crate) fn atomic_write(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = tmp_sibling(path);
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        // Best-effort cleanup so a failed rename doesn't leave debris.
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

/// Tmp path next to `path`, PID-suffixed. Kept a sibling so the follow-up
/// rename stays on one filesystem.
fn tmp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("cache"));
    name.push(format!(".tmp.{}", std::process::id()));
    path.parent().unwrap_or(Path::new("")).join(name)
}

/// Load a JSON cache file, returning `T::default()` on any failure.
///
/// Unlike a bare `unwrap_or_default()`, this:
///
/// - emits a `warn!` so corruption is visible in logs instead of silently
///   wiping the cache (which the user then attributes to "cache invalidation"
///   when really their file is broken);
/// - quarantines the corrupt file as `<path>.corrupt-<pid>` so the user can
///   inspect what was actually on disk rather than have it overwritten by the
///   next `save`.
///
/// Missing file is the normal cold-start path — silent. Anything else
/// (permissions, partial reads, malformed JSON, schema drift) warns.
pub(crate) fn load_or_quarantine<T: Default + DeserializeOwned>(path: &Path) -> T {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "cache: read failed; starting from empty");
            return T::default();
        }
    };
    match serde_json::from_str::<T>(&raw) {
        Ok(v) => v,
        Err(e) => {
            let quarantine = path.with_extension(format!("corrupt-{}", std::process::id()));
            let moved = std::fs::rename(path, &quarantine).is_ok();
            warn!(
                path = %path.display(),
                error = %e,
                quarantined = moved,
                quarantine_path = %quarantine.display(),
                "cache: parse failed; starting from empty"
            );
            T::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmp_sibling_handles_bare_and_rootless_paths() {
        let pid = std::process::id();
        assert_eq!(
            tmp_sibling(Path::new("x.json")),
            PathBuf::from(format!("x.json.tmp.{pid}"))
        );
        assert_eq!(
            tmp_sibling(Path::new("/")),
            PathBuf::from(format!("cache.tmp.{pid}"))
        );
        assert_eq!(
            tmp_sibling(Path::new("/a/b.json")),
            PathBuf::from(format!("/a/b.json.tmp.{pid}"))
        );
    }

    #[test]
    fn atomic_write_rename_failure_cleans_up_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        // A non-empty directory at the target makes the rename fail.
        let target = tmp.path().join("cache.json");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        let err = atomic_write(&target, "{}").unwrap_err();
        assert!(format!("{err:#}").contains("renaming"), "{err:#}");
        assert!(!tmp_sibling(&target).exists(), "tmp debris left behind");
        assert!(target.join("keep").exists());
    }

    #[test]
    fn load_or_quarantine_unreadable_path_is_default_and_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        // Reading a directory fails with something other than NotFound.
        let mut v = vec![1u8];
        let log = crate::util::logged(|| v = load_or_quarantine(tmp.path()));
        assert!(v.is_empty());
        assert!(log.contains("read failed"), "{log}");
        assert!(tmp.path().is_dir());
    }

    #[test]
    fn load_or_quarantine_moves_a_corrupt_file_aside_and_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        std::fs::write(&path, "{not json").unwrap();
        let mut v = vec![1u8];
        let log = crate::util::logged(|| v = load_or_quarantine(&path));
        assert!(v.is_empty());
        assert!(!path.exists());
        let quarantine = path.with_extension(format!("corrupt-{}", std::process::id()));
        assert_eq!(std::fs::read_to_string(&quarantine).unwrap(), "{not json");
        assert!(log.contains("parse failed"), "{log}");
        assert!(log.contains("quarantined=true"), "{log}");
    }

    #[test]
    fn load_or_quarantine_says_nothing_about_a_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let log = crate::util::logged(|| {
            load_or_quarantine::<Vec<u8>>(&tmp.path().join("cache.json"));
        });
        assert_eq!(log, "");
    }

    #[test]
    fn tmp_sibling_lives_next_to_target() {
        let p = Path::new("/tmp/proj/.fermut/cache.json");
        let tmp = tmp_sibling(p);
        assert_eq!(tmp.parent(), p.parent());
        let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("cache.json.tmp."),
            "unexpected tmp name `{name}`"
        );
    }

    #[test]
    fn atomic_write_creates_parent_and_no_tmp_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".fermut").join("out.json");
        atomic_write(&path, b"hello").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "stray tmp file: {leftovers:?}");
    }

    #[test]
    fn atomic_write_preserves_prior_file_when_tmp_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        atomic_write(&path, b"first").unwrap();
        // Stray tmp from a hypothetical interrupted save must not corrupt reads.
        std::fs::write(path.with_file_name("out.json.tmp.99999"), "half").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
    }
}
