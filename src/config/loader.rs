//! Config-file discovery and parse.
//!
//! Walks the source path's ancestors looking for `fermut.toml` (preferred)
//! or `pyproject.toml` containing `[tool.fermut]`. `--config` names the file
//! instead.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use tracing::info;

use super::file::{FileConfig, PyprojectRoot};

/// Env var: when set to a truthy value, skip the walk-up config search and
/// behave as if no `fermut.toml` / `pyproject.toml` were present.
///
/// Threat model: running `fermut` inside a freshly cloned, untrusted repo
/// loads whatever `fermut.toml` the author committed at the project root
/// (or any ancestor). The config can name Python to import (`custom_ops`) and
/// redirect `tests_path`, `pytest_args`, `cache_path`, etc. Users who
/// audit before running can flip `FERMUT_NO_CONFIG=1` to opt out of the
/// implicit discovery and rely on explicit CLI flags only.
const NO_CONFIG_ENV: &str = "FERMUT_NO_CONFIG";

/// The `--config` file, absolute. Process-wide, like [`NO_CONFIG_ENV`]: every
/// command that reads a config goes through [`LoadedConfig::load`].
static EXPLICIT: OnceLock<PathBuf> = OnceLock::new();

/// Use `path` (`--config`) wherever a config is loaded, instead of searching.
///
/// # Errors
/// When the file is missing or isn't a valid fermut config, so a typo stops
/// every command, also those that treat an unreadable config as none.
pub(crate) fn use_config_file(path: &Path) -> Result<()> {
    let loaded = LoadedConfig::from_file(path)?;
    if let Some(name) = path.file_name() {
        let _ = EXPLICIT.set(loaded.base_dir.join(name));
    }
    Ok(())
}

/// The `--config` file, when one was given.
pub(crate) fn explicit_config() -> Option<&'static Path> {
    EXPLICIT.get().map(PathBuf::as_path)
}

fn no_config_requested() -> bool {
    matches!(
        std::env::var(NO_CONFIG_ENV)
            .ok()
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase()),
        Some(ref v) if matches!(v.as_str(), "1" | "true" | "yes" | "on")
    )
}

/// A loaded `FileConfig` together with the directory it was rooted in.
/// Relative paths inside the config file resolve against `base_dir`.
pub struct LoadedConfig {
    pub file: FileConfig,
    pub base_dir: PathBuf,
    pub source: ConfigSource,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigSource {
    None,
    FermutToml,
    Pyproject,
}

impl LoadedConfig {
    /// The configured `source_root` paths, resolved. Empty when unset.
    pub fn source_roots(&self) -> Vec<PathBuf> {
        self.resolve_paths(&self.file.source_root)
    }

    /// The configured `tests` paths, resolved. Empty when unset.
    pub fn tests(&self) -> Vec<PathBuf> {
        self.resolve_paths(&self.file.tests)
    }

    fn resolve_paths(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        paths.iter().map(|p| self.resolve_path(p.clone())).collect()
    }

    /// The config in `path`: `[tool.fermut]` in a `pyproject.toml`, else a file
    /// with `fermut.toml`'s keys, whatever its name.
    fn from_file(path: &Path) -> Result<Self> {
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        // A bare or relative name: base_dir must be absolute, like `load`'s.
        let base_dir = dir
            .canonicalize()
            .with_context(|| format!("reading {}", path.display()))?;
        Self::read(path, &base_dir)?
            .with_context(|| format!("{} has no [tool.fermut] table", path.display()))
    }

    /// Parse `path`, rooted at `base_dir`. `None` for a `pyproject.toml`
    /// without `[tool.fermut]`.
    fn read(path: &Path, base_dir: &Path) -> Result<Option<Self>> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let parsing = || format!("parsing {}", path.display());
        let (file, source) = if path.file_name().is_some_and(|n| n == "pyproject.toml") {
            let root: PyprojectRoot = toml::from_str(&raw).with_context(parsing)?;
            (root.tool.fermut, ConfigSource::Pyproject)
        } else {
            let file: FileConfig = toml::from_str(&raw).with_context(parsing)?;
            (Some(file), ConfigSource::FermutToml)
        };
        Ok(file.map(|file| Self {
            file,
            base_dir: base_dir.to_path_buf(),
            source,
        }))
    }

    /// The `--config` file when given. Otherwise walk `start` and its
    /// ancestors looking for `fermut.toml`, then any `pyproject.toml`
    /// containing `[tool.fermut]`. Returns an empty config anchored at `start`
    /// if neither is found.
    pub fn load(start: &Path) -> Result<Self> {
        // Named outright, so it also beats `FERMUT_NO_CONFIG`, which only turns
        // the search off.
        if let Some(path) = explicit_config() {
            info!(path = %path.display(), "config: loaded --config file");
            return Self::from_file(path);
        }
        let abs = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
        if no_config_requested() {
            info!(
                "{NO_CONFIG_ENV} is set; skipping fermut.toml / pyproject.toml \
                 discovery and using defaults + CLI flags only"
            );
            return Ok(Self {
                file: FileConfig::default(),
                base_dir: abs,
                source: ConfigSource::None,
            });
        }
        for dir in abs.ancestors() {
            for name in ["fermut.toml", "pyproject.toml"] {
                let path = dir.join(name);
                if !path.is_file() {
                    continue;
                }
                if let Some(loaded) = Self::read(&path, dir)? {
                    // Log discovered path so users see which config governs
                    // this run. Critical when running in an unfamiliar repo
                    // — the walk-up can pick up a config from an ancestor
                    // directory the user didn't realize controlled fermut.
                    info!(path = %path.display(), "config: loaded {name}");
                    return Ok(loaded);
                }
            }
        }
        Ok(Self {
            file: FileConfig::default(),
            base_dir: abs,
            source: ConfigSource::None,
        })
    }

    /// Resolve `p` against the config base dir. Absolute paths are returned
    /// unchanged. Leading `..`s are folded into the (canonical) base dir:
    /// `ci/../src` would never match the canonical `src` globs compare with.
    pub fn resolve_path(&self, p: PathBuf) -> PathBuf {
        let (mut base, mut rest) = (self.base_dir.as_path(), p.as_path());
        while let Ok(below) = rest.strip_prefix("..") {
            base = base.parent().unwrap_or(base);
            rest = below;
        }
        if rest.as_os_str().is_empty() {
            return base.to_path_buf(); // `join("")` would add a slash
        }
        base.join(rest) // an absolute `rest` replaces `base`
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_returns_empty_when_no_config_found() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = LoadedConfig::load(tmp.path()).unwrap();
        assert!(matches!(loaded.source, ConfigSource::None));
        assert!(loaded.file.source_root.is_empty());
    }

    #[test]
    fn load_picks_fermut_toml() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "jobs = 7\n").unwrap();
        let loaded = LoadedConfig::load(tmp.path()).unwrap();
        assert!(matches!(loaded.source, ConfigSource::FermutToml));
        assert_eq!(loaded.file.jobs, Some(7));
    }

    #[test]
    fn load_falls_back_to_pyproject() {
        let tmp = tempfile::tempdir().unwrap();
        let pyproject = "[tool.fermut]\njobs = 9\n";
        std::fs::write(tmp.path().join("pyproject.toml"), pyproject).unwrap();
        let loaded = LoadedConfig::load(tmp.path()).unwrap();
        assert!(matches!(loaded.source, ConfigSource::Pyproject));
        assert_eq!(loaded.file.jobs, Some(9));
    }

    #[test]
    fn fermut_toml_wins_over_pyproject() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "jobs = 1\n").unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[tool.fermut]\njobs = 2\n",
        )
        .unwrap();
        let loaded = LoadedConfig::load(tmp.path()).unwrap();
        assert_eq!(loaded.file.jobs, Some(1));
    }

    #[test]
    fn load_walks_up_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "jobs = 3\n").unwrap();
        let nested = tmp.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let loaded = LoadedConfig::load(&nested).unwrap();
        assert_eq!(loaded.file.jobs, Some(3));
        assert_eq!(
            loaded.base_dir.canonicalize().unwrap(),
            tmp.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn from_file_reads_any_name_and_needs_a_fermut_table_in_pyproject() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let p = tmp.path().join(name);
            std::fs::write(&p, body).unwrap();
            p
        };
        let loaded = LoadedConfig::from_file(&write("nightly.toml", "jobs = 5\n")).unwrap();
        assert_eq!(loaded.file.jobs, Some(5));
        assert_eq!(loaded.base_dir, tmp.path().canonicalize().unwrap());

        let err = |p: PathBuf| match LoadedConfig::from_file(&p) {
            Ok(_) => panic!("{} should fail", p.display()),
            Err(e) => format!("{e:#}"),
        };
        let bare = write("pyproject.toml", "[project]\nname = \"x\"\n");
        assert!(err(bare).contains("no [tool.fermut] table"));
        assert!(err(tmp.path().join("missing.toml")).contains("missing.toml"));
        assert!(err(write("typo.toml", "jbos = 5\n")).contains("jbos"));
    }

    #[test]
    fn resolve_path_handles_absolute_and_relative() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = LoadedConfig {
            file: FileConfig::default(),
            base_dir: tmp.path().to_path_buf(),
            source: ConfigSource::None,
        };
        let resolved = loaded.resolve_path(PathBuf::from("src/calculator.py"));
        assert_eq!(resolved, tmp.path().join("src/calculator.py"));
        let up = tmp.path().parent().unwrap();
        let resolve = |p: &str| loaded.resolve_path(PathBuf::from(p)).into_os_string();
        assert_eq!(resolve("../src"), up.join("src"));
        assert_eq!(resolve(".."), up);
        #[cfg(windows)]
        let abs = PathBuf::from("C:\\tmp\\absolute.py");
        #[cfg(not(windows))]
        let abs = PathBuf::from("/tmp/absolute.py");
        assert!(abs.is_absolute());
        assert_eq!(loaded.resolve_path(abs.clone()), abs);
    }
}
