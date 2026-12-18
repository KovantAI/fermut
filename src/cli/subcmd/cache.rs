//! `fermut cache stats|prune|why`: inspect and trim the result cache
//! (`.fermut/cache.json`) without running tests. Every verdict comes from
//! [`crate::engine::probe`], which decides each lookup as a run would, so the
//! run-shaping flags (`--tests`, `--timeout`, `--coverage`, ...) must match
//! the run whose cache is inspected.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;

use crate::cli::build_config::build_config;
use crate::cli::{Format, RunConfigArgs};
use crate::config::{Config, Selection};
use crate::engine::probe::{self, CacheProbe, Lookup};

#[derive(clap::Args, Debug)]
pub(crate) struct CacheArgs {
    #[command(subcommand)]
    cmd: CacheCmd,
}

#[derive(clap::Subcommand, Debug)]
enum CacheCmd {
    /// Size, entries by status, orphans, and how the next run would serve
    /// each mutant (hit, killer hit, survivor delta, miss and why).
    Stats(Target),
    /// Drop orphan entries: keys no current mutant has (deleted file, or
    /// code that no longer yields that mutant). Entries for files this run
    /// doesn't mutate (other packages, `exclude`d) are kept.
    Prune {
        /// Print what would go without writing.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Why a mutant would or wouldn't be served from the cache.
    Why {
        /// Mutant key, id, glob or unique substring, as `run --mutant`.
        selector: String,
        #[command(flatten)]
        target: Target,
    },
}

#[derive(clap::Args, Debug)]
struct Target {
    /// Python source root, as given to `run`. Omitted: the config's
    /// `source_root`, else the current directory.
    path: Option<PathBuf>,
    #[command(flatten)]
    cfg_args: RunConfigArgs,
    /// stdout output format.
    #[arg(long, value_enum, default_value_t = Format::Human)]
    format: Format,
}

impl Target {
    fn config(self) -> Result<(Config, Format)> {
        let format = self.format;
        Ok((build_config(self.path, self.cfg_args)?, format))
    }
}

pub(crate) fn run(args: CacheArgs) -> Result<()> {
    match args.cmd {
        CacheCmd::Stats(t) => {
            let (cfg, format) = t.config()?;
            stats(&cfg, &probe::probe(&cfg, None)?, format)
        }
        CacheCmd::Prune { dry_run, target } => {
            let (cfg, _) = target.config()?;
            prune(&cfg, probe::probe(&cfg, None)?, dry_run)
        }
        CacheCmd::Why { selector, target } => {
            let (cfg, format) = target.config()?;
            let sel = Selection {
                selectors: vec![selector],
                ..Default::default()
            };
            let p = probe::probe(&cfg, Some(&sel))?;
            match format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&p.probes)?),
                Format::Human => {
                    for pr in &p.probes {
                        let cached = pr
                            .cached
                            .map(|c| format!(" (cached {c})"))
                            .unwrap_or_default();
                        println!("{}\n  {}{cached}: {}", pr.key, pr.lookup.label(), pr.detail);
                    }
                }
            }
            Ok(())
        }
    }
}

fn file_size(p: &std::path::Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

fn stats(cfg: &Config, p: &CacheProbe, format: Format) -> Result<()> {
    let mut by_status: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, e) in p.cache.iter() {
        *by_status.entry(e.outcome.status_label()).or_default() += 1;
    }
    let mut by_lookup: BTreeMap<Lookup, usize> = BTreeMap::new();
    let mut misses: BTreeMap<&str, usize> = BTreeMap::new();
    for pr in &p.probes {
        *by_lookup.entry(pr.lookup).or_default() += 1;
        if pr.lookup == Lookup::Miss {
            *misses.entry(pr.cause).or_default() += 1;
        }
    }
    let looked_up = p.probes.len() - by_lookup.get(&Lookup::Filtered).copied().unwrap_or(0);
    let served = looked_up - by_lookup.get(&Lookup::Miss).copied().unwrap_or(0);
    let size = file_size(&cfg.cache_path);
    let journal = file_size(&crate::cache::journal_path(&cfg.cache_path));
    if let Format::Json = format {
        let v = serde_json::json!({
            "path": cfg.cache_path,
            "bytes": size,
            "journal_bytes": journal,
            "entries": p.cache.len(),
            "dropped_on_load": p.cache.dropped_on_load(),
            "by_status": by_status,
            "orphans": p.orphans.len(),
            "mutants": p.probes.len(),
            "by_lookup": by_lookup,
            "miss_causes": misses,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    println!(
        "{}: {} bytes (journal {journal}), {} entries",
        cfg.cache_path.display(),
        size,
        p.cache.len()
    );
    if !by_status.is_empty() {
        println!("  by status: {}", counts(&by_status, |s| s.to_string()));
    }
    if p.cache.dropped_on_load() > 0 {
        println!(
            "  {} entries failed HMAC verification",
            p.cache.dropped_on_load()
        );
    }
    println!(
        "  orphans: {}{}",
        p.orphans.len(),
        if p.orphans.is_empty() {
            ""
        } else {
            " (`fermut cache prune` drops them)"
        }
    );
    println!(
        "next run: {looked_up} mutants looked up, {served} served from cache ({:.1}%)",
        if looked_up == 0 {
            0.0
        } else {
            100.0 * served as f64 / looked_up as f64
        }
    );
    println!("  {}", counts(&by_lookup, |l| l.label().to_string()));
    if !misses.is_empty() {
        println!(
            "  misses by cause: {} (`fermut cache why <key>` for one)",
            counts(&misses, |c| c.to_string())
        );
    }
    Ok(())
}

/// `a 3, b 1`.
fn counts<K>(m: &BTreeMap<K, usize>, label: impl Fn(&K) -> String) -> String {
    m.iter()
        .map(|(k, n)| format!("{} {n}", label(k)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn prune(cfg: &Config, mut p: CacheProbe, dry_run: bool) -> Result<()> {
    for k in &p.orphans {
        println!("{k}");
    }
    let n = p.orphans.len();
    if dry_run || n == 0 {
        println!(
            "{n} orphan entr{}{}",
            if n == 1 { "y" } else { "ies" },
            if dry_run { " (dry run)" } else { "" }
        );
        return Ok(());
    }
    let orphans: std::collections::HashSet<String> = p.orphans.drain(..).collect();
    p.cache.retain(|k| !orphans.contains(k));
    p.cache.save(&cfg.cache_path)?;
    println!(
        "pruned {n} orphan entr{}; {} left in {}",
        if n == 1 { "y" } else { "ies" },
        p.cache.len(),
        cfg.cache_path.display()
    );
    Ok(())
}
