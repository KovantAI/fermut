//! `fermut clean` — wipe the result cache.
//!
//! We deliberately keep the history log intact —
//! historical mutation scores are observational data, not throwaway state —
//! and the mutant ledger (`ledger.toml`), which people write by hand.
//! If a user really wants to nuke everything they can `rm -rf .fermut/`
//! themselves.
//!
//! The history filename is configurable (via `--history-path` on
//! `fermut run` or `history_path` in the config file), so the caller
//! resolves the actual path and passes it in — we can't assume the
//! default `history.jsonl`.

use std::path::Path;

use anyhow::{Context, Result};

pub fn clean_cache(path: &Path, history_path: &Path) -> Result<()> {
    let cache_dir = path.join(".fermut");
    if !cache_dir.exists() {
        println!("nothing to clean at {}", cache_dir.display());
        return Ok(());
    }

    // Canonicalize once so comparisons survive symlinks / `..` segments.
    // `history_path` may not exist yet (first-run clean); fall back to the
    // lexical path so we still skip a name match when the file is absent.
    let keep_canon = history_path.canonicalize().ok();
    let keep_lexical = history_path;

    let mut removed = Vec::new();
    let mut kept = false;
    for entry in
        std::fs::read_dir(&cache_dir).with_context(|| format!("reading {}", cache_dir.display()))?
    {
        let entry = entry?;
        let p = entry.path();
        let same = match (&keep_canon, p.canonicalize().ok()) {
            (Some(a), Some(b)) => a == &b,
            _ => p == keep_lexical,
        };
        if same || p.file_name().is_some_and(|n| n == "ledger.toml") {
            kept = true;
            continue;
        }
        if p.is_dir() {
            std::fs::remove_dir_all(&p).with_context(|| format!("removing {}", p.display()))?;
        } else {
            std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
        }
        removed.push(p);
    }

    if removed.is_empty() {
        println!("nothing to clean at {}", cache_dir.display());
    } else {
        for p in &removed {
            println!("removed {}", p.display());
        }
    }
    if !kept {
        // Tidy up an empty `.fermut/` so the user doesn't see a stray dir.
        let _ = std::fs::remove_dir(&cache_dir);
    }
    Ok(())
}

#[derive(clap::Args, Debug)]
pub(crate) struct CleanArgs {
    /// Where to look for `.fermut/`. Defaults to cwd.
    #[arg(default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Path of the history log to preserve. Overrides any value
    /// resolved from the config file. Defaults to `.fermut/history.jsonl`
    /// under the project root (nearest ancestor of `<path>` with
    /// a project marker such as `pyproject.toml`, `setup.py` or `.git`).
    #[arg(long)]
    pub(crate) history_path: Option<std::path::PathBuf>,
}

/// Dispatch handler: resolves the configured history-log path (so a custom
/// `history_path` is preserved, not clobbered) and wipes the cache.
pub(crate) fn run(args: CleanArgs) -> Result<()> {
    let CleanArgs { path, history_path } = args;
    let resolved = resolve_history_path(&path, history_path)?;
    clean_cache(&path, &resolved)
}

/// Resolve the run-history log path the same way `build_config` does, but
/// without requiring the full runtime `Config`. Preserves the user's
/// configured history file (which may live under `.fermut/` with a custom
/// name) instead of only the default `history.jsonl`.
fn resolve_history_path(
    path: &Path,
    cli_history_path: Option<std::path::PathBuf>,
) -> Result<std::path::PathBuf> {
    if let Some(p) = cli_history_path {
        return Ok(p);
    }
    let loaded = crate::config::LoadedConfig::load(path)?;
    Ok(loaded
        .file
        .history_path
        .clone()
        .map(|p| loaded.resolve_path(p))
        .unwrap_or_else(|| {
            crate::history::default_history_path(&crate::util::root::resolve_root(path))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preserves_mutant_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("ledger.toml"), "").unwrap();
        fs::write(cache_dir.join("cache.json"), "x").unwrap();
        clean_cache(tmp.path(), &cache_dir.join("history.jsonl")).unwrap();
        assert!(cache_dir.join("ledger.toml").exists());
        assert!(!cache_dir.join("cache.json").exists());
    }

    #[test]
    fn preserves_default_history_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(&cache_dir).unwrap();
        let history = cache_dir.join("history.jsonl");
        fs::write(&history, "{}\n").unwrap();
        fs::write(cache_dir.join("cache.bin"), "x").unwrap();

        clean_cache(tmp.path(), &history).unwrap();

        assert!(history.exists());
        assert!(!cache_dir.join("cache.bin").exists());
    }

    /// Regression: custom history filename inside `.fermut/` used to be
    /// silently deleted because `clean_cache` hardcoded `history.jsonl`.
    #[test]
    fn preserves_custom_history_filename_inside_cache_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(&cache_dir).unwrap();
        let custom = cache_dir.join("myproject-history.jsonl");
        fs::write(&custom, "{}\n").unwrap();
        fs::write(cache_dir.join("cache.bin"), "x").unwrap();

        clean_cache(tmp.path(), &custom).unwrap();

        assert!(custom.exists());
        assert!(!cache_dir.join("cache.bin").exists());
    }

    #[test]
    fn missing_cache_dir_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let history = tmp.path().join(".fermut").join("history.jsonl");
        clean_cache(tmp.path(), &history).unwrap();
        assert!(!tmp.path().join(".fermut").exists());
    }

    #[test]
    fn removes_empty_cache_dir_when_no_history_present() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("cache.bin"), "x").unwrap();
        let history = cache_dir.join("history.jsonl");

        clean_cache(tmp.path(), &history).unwrap();

        assert!(!cache_dir.exists());
    }

    #[test]
    fn history_outside_cache_dir_is_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("cache.bin"), "x").unwrap();
        let outside = tmp.path().join("elsewhere-history.jsonl");
        fs::write(&outside, "{}\n").unwrap();

        clean_cache(tmp.path(), &outside).unwrap();

        assert!(outside.exists());
        assert!(!cache_dir.exists());
    }
    #[test]
    fn removes_subdirs_and_reports_nothing_when_only_history_left() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(cache_dir.join("mirrors/w0")).unwrap();
        let history = cache_dir.join("history.jsonl");
        fs::write(&history, "{}\n").unwrap();

        clean_cache(tmp.path(), &history).unwrap();
        assert!(!cache_dir.join("mirrors").exists());
        assert!(history.exists());

        // Second pass: only history remains → nothing removed, dir kept.
        clean_cache(tmp.path(), &history).unwrap();
        assert!(history.exists());
    }

    #[test]
    fn run_honors_cli_history_path() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".fermut");
        fs::create_dir_all(&cache_dir).unwrap();
        let keep = cache_dir.join("custom.jsonl");
        fs::write(&keep, "{}\n").unwrap();
        fs::write(cache_dir.join("cache.bin"), "x").unwrap();
        run(CleanArgs {
            path: tmp.path().to_path_buf(),
            history_path: Some(keep.clone()),
        })
        .unwrap();
        assert!(keep.exists());
        assert!(!cache_dir.join("cache.bin").exists());
    }

    #[test]
    fn resolve_history_path_reads_config_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("fermut.toml"),
            "history_path = \".fermut/mine.jsonl\"\n",
        )
        .unwrap();
        let got = resolve_history_path(tmp.path(), None).unwrap();
        assert!(got.ends_with(".fermut/mine.jsonl"), "{}", got.display());
    }
}
