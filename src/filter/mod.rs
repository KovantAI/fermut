//! Mutation filters. A `Filter` rejects a mutant before it reaches the test
//! runner. Filters are composable — `build_chain` returns a `Vec<Box<dyn Filter>>`
//! ordered cheap-to-expensive so rejections short-circuit before the slow ones run.

pub mod coverage;
pub mod diff;
pub mod experimental;
pub mod migrations;
pub mod operator;
pub mod parity;
pub mod profile;
pub mod ruff;
pub mod sample;
pub mod select;
pub mod shard;
pub mod tce;
pub mod ty;
#[cfg(feature = "embedded-ty")]
pub mod ty_embedded;
/// Stand-in when built without `embedded-ty`: construction always fails, so
/// [`ty::TyFilter`] takes its subprocess fallback.
#[cfg(not(feature = "embedded-ty"))]
pub mod ty_embedded {
    use std::path::Path;

    use anyhow::{bail, Result};

    pub enum EmbeddedTyChecker {}

    impl EmbeddedTyChecker {
        pub fn new(_project_path: &Path) -> Result<Self> {
            bail!("fermut built without the `embedded-ty` feature")
        }
        pub fn error_count(&self, _path: &Path) -> Result<usize> {
            match *self {}
        }
        pub fn check_patched(&mut self, _path: &Path, _patched: &str) -> Result<usize> {
            match *self {}
        }
    }
}

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Once;
use std::time::Duration;

use crate::util::retry_etxtbsy;

use anyhow::{Context, Result};
use tempfile::NamedTempFile;
use tracing::warn;
use wait_timeout::ChildExt;

use crate::util::process_group::{kill_group, with_new_process_group};

use crate::config::Config;
use crate::mutator::{Mutant, Operator};

pub trait Filter: Send + Sync {
    fn name(&self) -> &'static str;
    /// Returns Ok(true) if the mutant should be tested, Ok(false) to drop it.
    fn admits(&self, mutant: &Mutant) -> Result<bool>;
    /// Spawns a subprocess per mutant (ruff/ty/tce). Cheap filters are pure
    /// and also run up front to size what the runner prepares.
    fn costly(&self) -> bool {
        false
    }
    /// A costly filter's remembered verdict for `mutant`, without running it.
    /// `None` when it would have to run.
    fn cached_verdict(&self, _mutant: &Mutant) -> Option<bool> {
        None
    }
}

/// Write `patched` to a temp `.py` file for a subprocess linter/type-checker.
///
/// Two properties matter for baseline-vs-mutant symmetry:
///
/// 1. **Location.** The temp file sits *next to* `original` so the nearest
///    `pyproject`/tool config, sibling modules, and package `__init__` resolve
///    the same way they did for the baseline. A `/tmp` file would resolve a
///    different (or no) config and leave every intra-project import unresolved,
///    inflating the mutant's diagnostic count asymmetrically.
/// 2. **Name.** The filename stem is derived from `original`'s stem plus an
///    underscore separator, so it stays a *valid Python module name*. A hyphen
///    (the old `fermut-` prefix) makes the module name invalid and trips
///    module-name lints (ruff `N999`, ty) on the mutant but not the baseline —
///    the exact asymmetry this whole approach exists to avoid.
///
/// If the source directory is not writable (installed package, read-only mount,
/// CI cache), fall back to the system temp dir: degrading config fidelity beats
/// aborting the entire filter phase.
pub(crate) fn patched_tempfile(original: &Path, patched: &str) -> Result<NamedTempFile> {
    let stem = original
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mutant");
    let prefix = format!("{stem}_fermut_");
    // `Path::new("foo.py").parent()` is `Some("")`, not `None`, so guard the
    // empty case explicitly rather than relying on the `None` branch.
    let parent = match original.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let tmp = match tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".py")
        .tempfile_in(parent)
    {
        Ok(f) => f,
        Err(e) => {
            // Fallback to /tmp restores the config-asymmetry the in-dir temp
            // exists to avoid, so warn once — otherwise a read-only source tree
            // silently drops valid mutants with no signal.
            static WARNED: Once = Once::new();
            WARNED.call_once(|| {
                warn!(
                    dir = %parent.display(),
                    error = %e,
                    "source dir not writable; writing mutant temp files to the system \
                     temp dir instead — tool config may resolve differently and skew \
                     diagnostic counts"
                );
            });
            tempfile::Builder::new()
                .prefix(&prefix)
                .suffix(".py")
                .tempfile()
                .context("creating temp file")?
        }
    };
    std::fs::write(tmp.path(), patched).context("writing patched source")?;
    Ok(tmp)
}

/// Wall-clock cap for a single filter subprocess (one `ty`/`ruff check` on one
/// file). Type-checking or linting a single file is sub-second in practice; this
/// bound only fires when the tool wedges (a bad plugin, a stuck filesystem, a
/// runaway inference loop). Without it a hung filter stalls the *entire* run
/// forever — the test runners already cap themselves with `wait_timeout`, but
/// the filters used a plain blocking `.output()` with no escape hatch.
pub(crate) const FILTER_SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Run `cmd`, capturing stdout/stderr, but kill it (and its whole process
/// group) if it outruns [`FILTER_SUBPROCESS_TIMEOUT`]. Returns `Ok(None)` on
/// timeout so the caller can *bypass* the filter (admit the mutant) instead of
/// hanging the run.
///
/// Output is buffered to temp files rather than OS pipes so a chatty tool can't
/// deadlock on a full pipe buffer while we sit in `wait_timeout` — same guard
/// the baseline runner uses.
pub(crate) fn run_filter_with_timeout(mut cmd: Command) -> Result<Option<Output>> {
    let out_file = NamedTempFile::new().context("creating filter stdout buffer")?;
    let err_file = NamedTempFile::new().context("creating filter stderr buffer")?;
    cmd.stdout(
        out_file
            .reopen()
            .context("reopening filter stdout buffer")?,
    );
    cmd.stderr(
        err_file
            .reopen()
            .context("reopening filter stderr buffer")?,
    );
    // Own process group so the kill reaches any children the tool spawned.
    with_new_process_group(&mut cmd);

    let mut child = retry_etxtbsy(|| cmd.spawn()).context("spawning filter subprocess")?;
    match child
        .wait_timeout(FILTER_SUBPROCESS_TIMEOUT)
        .context("waiting on filter subprocess")?
    {
        Some(status) => {
            let stdout = std::fs::read(out_file.path()).unwrap_or_default();
            let stderr = std::fs::read(err_file.path()).unwrap_or_default();
            Ok(Some(Output {
                status,
                stdout,
                stderr,
            }))
        }
        None => {
            kill_group(&mut child);
            let _ = child.wait();
            Ok(None)
        }
    }
}

/// Build the filter chain implied by the config, cheap-to-expensive.
pub fn build_chain(cfg: &Config) -> Result<Vec<Box<dyn Filter>>> {
    let root = crate::util::root::resolve_root(&cfg.source_root);
    let mut chain: Vec<Box<dyn Filter>> = vec![
        Box::new(experimental::ExperimentalFilter::new(cfg.experimental)),
        Box::new(migrations::MigrationsFilter::new(cfg.mutate_migrations)),
        Box::new(parity::ParityFilter::new(cfg.parity)),
        Box::new(profile::ProfileFilter::from_config(cfg)),
    ];

    if cfg.ops_allow.is_some() || !cfg.ops_deny.is_empty() || !cfg.overrides.entries.is_empty() {
        chain.push(Box::new(
            operator::OperatorFilter::new(cfg.ops_allow.clone(), cfg.ops_deny.clone())
                .with_overrides(cfg.overrides.clone()),
        ));
    }

    if let Some((index, total)) = cfg.shard {
        chain.push(Box::new(shard::ShardFilter::new(
            index,
            total,
            root.clone(),
        )));
    }

    if let Some(report) = &cfg.mutants_from {
        chain.push(Box::new(shard::MutantsFromFilter::load(report)?));
    }

    if let Some(ratio) = cfg.sample_ratio {
        chain.push(Box::new(sample::SampleFilter::new(
            ratio,
            cfg.sample_seed.unwrap_or(0),
            root.clone(),
        )));
    }

    if let Some(base) = &cfg.diff_base {
        chain.push(Box::new(diff::DiffFilter::from_git(
            base,
            &cfg.source_root,
        )?));
    }

    if let Some(spec) = &cfg.since {
        chain.push(Box::new(diff::DiffFilter::from_git_since(
            spec,
            &cfg.source_root,
        )?));
    }

    if let Some(ctx) = cfg
        .coverage
        .unselected
        .as_ref()
        .or(cfg.coverage.contexts.as_ref())
    {
        chain.push(Box::new(coverage::CoverageFilter::new(ctx.clone())));
    }
    if let (Some(full), Some(narrowed)) = (&cfg.coverage.unselected, &cfg.coverage.contexts) {
        chain.push(Box::new(coverage::SelectionFilter::new(
            full.clone(),
            narrowed.clone(),
        )));
    }

    if cfg.ruff_filter {
        chain.push(Box::new(ruff::RuffFilter::new(&cfg.source_root)?));
    }

    if cfg.ty_filter {
        // Anchor the ty cache at the project root, same as the result cache and
        // history — otherwise `source_root = src/` scatters a third
        // `src/.fermut/ty-cache.json` apart from the project-root `.fermut/`.
        let ty_cache_path =
            ty::TyFilter::default_cache_path(&crate::util::root::resolve_root(&cfg.source_root));
        let pool_size = cfg.jobs.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        });
        chain.push(Box::new(ty::TyFilter::with_cache_and_project(
            Some(ty_cache_path),
            &cfg.source_root,
            pool_size,
        )?));
    }

    // TCE (bytecode-equivalence) last: it spawns a `compile()` subprocess per
    // mutant, so run it after ty's type-error cull has already dropped the
    // cheap-to-reject mutants — fewer survivors reach the per-mutant subprocess.
    if cfg.tce {
        chain.push(Box::new(tce::TceFilter::new()));
    }

    Ok(chain)
}

/// Convenience: parse a comma-separated operator name list into a HashSet.
pub fn parse_op_names(names: &[String]) -> Result<HashSet<Operator>> {
    names
        .iter()
        .map(|s| Operator::from_name(s).ok_or_else(|| anyhow::anyhow!("unknown operator: {}", s)))
        .collect()
}

/// Run `admits` for every filter in order. First reject wins. Returns
/// `Ok(None)` if all admit, `Ok(Some(filter_name))` if rejected.
pub fn first_rejector<'a>(
    filters: &'a [Box<dyn Filter>],
    mutant: &Mutant,
) -> Result<Option<&'a str>> {
    for f in filters {
        if !f.admits(mutant)? {
            return Ok(Some(f.name()));
        }
    }
    Ok(None)
}

/// Canonical filter order, cheap-to-expensive. `build_chain` may include any
/// subset of these depending on config flags, but their relative order must
/// match this list — otherwise an expensive filter can run before a cheap one
/// that would have rejected the mutant for free. Refactors of `build_chain`
/// should keep filters in this order; tests below enforce it.
#[allow(dead_code)] // used only by chain_order_tests; kept as docs/refactor guide.
pub(crate) const CANONICAL_ORDER: &[&str] = &[
    "experimental",
    "migrations",
    "parity",
    "profile",
    "operator",
    "shard",
    "sample",
    "diff-only",
    "since",
    "coverage",
    "ruff",
    "ty",
    "tce",
];

#[cfg(test)]
mod tests;
