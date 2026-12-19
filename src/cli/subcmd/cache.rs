//! `fermut cache stats|prune|why`: inspect and trim the result cache
//! (`.fermut/cache.json`) without running tests. Every verdict comes from
//! [`crate::engine::probe`], which decides each lookup as a run would, so the
//! run-shaping flags (`--tests`, `--timeout`, `--coverage`, ...) must match
//! the run whose cache is inspected.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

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
    run_to(args, &mut std::io::stdout().lock())
}

fn run_to(args: CacheArgs, out: &mut impl Write) -> Result<()> {
    match args.cmd {
        CacheCmd::Stats(t) => {
            let (cfg, format) = t.config()?;
            stats(&cfg.cache_path, &probe::probe(&cfg, None)?, format, out)
        }
        CacheCmd::Prune { dry_run, target } => {
            let (cfg, _) = target.config()?;
            prune(&cfg.cache_path, probe::probe(&cfg, None)?, dry_run, out)
        }
        CacheCmd::Why { selector, target } => {
            let (cfg, format) = target.config()?;
            let sel = Selection {
                selectors: vec![selector],
                ..Default::default()
            };
            why(&probe::probe(&cfg, Some(&sel))?, format, out)
        }
    }
}

fn why(p: &CacheProbe, format: Format, out: &mut impl Write) -> Result<()> {
    match format {
        Format::Json => writeln!(out, "{}", serde_json::to_string_pretty(&p.probes)?)?,
        Format::Human => {
            for pr in &p.probes {
                let cached = pr
                    .cached
                    .map(|c| format!(" (cached {c})"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "{}\n  {}{cached}: {}",
                    pr.key,
                    pr.lookup.label(),
                    pr.detail
                )?;
            }
        }
    }
    Ok(())
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

fn stats(cache_path: &Path, p: &CacheProbe, format: Format, out: &mut impl Write) -> Result<()> {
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
    let size = file_size(cache_path);
    let journal = file_size(&crate::cache::journal_path(cache_path));
    if let Format::Json = format {
        let v = serde_json::json!({
            "path": cache_path,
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
        writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
        return Ok(());
    }
    writeln!(
        out,
        "{}: {} bytes (journal {journal}), {} entries",
        cache_path.display(),
        size,
        p.cache.len()
    )?;
    if !by_status.is_empty() {
        writeln!(
            out,
            "  by status: {}",
            counts(&by_status, |s| s.to_string())
        )?;
    }
    if p.cache.dropped_on_load() > 0 {
        writeln!(
            out,
            "  {} entries failed HMAC verification",
            p.cache.dropped_on_load()
        )?;
    }
    writeln!(
        out,
        "  orphans: {}{}",
        p.orphans.len(),
        if p.orphans.is_empty() {
            ""
        } else {
            " (`fermut cache prune` drops them)"
        }
    )?;
    writeln!(
        out,
        "next run: {looked_up} mutants looked up, {served} served from cache ({:.1}%)",
        if looked_up == 0 {
            0.0
        } else {
            100.0 * served as f64 / looked_up as f64
        }
    )?;
    writeln!(out, "  {}", counts(&by_lookup, |l| l.label().to_string()))?;
    if !misses.is_empty() {
        writeln!(
            out,
            "  misses by cause: {} (`fermut cache why <key>` for one)",
            counts(&misses, |c| c.to_string())
        )?;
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

fn prune(cache_path: &Path, mut p: CacheProbe, dry_run: bool, out: &mut impl Write) -> Result<()> {
    for k in &p.orphans {
        writeln!(out, "{k}")?;
    }
    let n = p.orphans.len();
    if dry_run || n == 0 {
        writeln!(
            out,
            "{n} orphan entr{}{}",
            if n == 1 { "y" } else { "ies" },
            if dry_run { " (dry run)" } else { "" }
        )?;
        return Ok(());
    }
    let orphans: std::collections::HashSet<String> = p.orphans.drain(..).collect();
    p.cache.retain(|k| !orphans.contains(k));
    p.cache.save(cache_path)?;
    writeln!(
        out,
        "pruned {n} orphan entr{}; {} left in {}",
        if n == 1 { "y" } else { "ies" },
        p.cache.len(),
        cache_path.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::Parser;

    use super::*;
    use crate::cache::Cache;
    use crate::cli::{Cli, Cmd};
    use crate::mutator::{self, Mutant};
    use crate::report::MutantOutcome;

    fn args(argv: &[&str]) -> CacheArgs {
        let argv = ["fermut", "cache"].iter().chain(argv);
        match Cli::try_parse_from(argv).unwrap().cmd {
            Cmd::Cache(a) => a,
            _ => unreachable!(),
        }
    }

    fn mutant(dir: &Path) -> Arc<Mutant> {
        std::fs::write(dir.join("m.py"), "x = 1 + 2\n").unwrap();
        Arc::new(mutator::collect_from_tree(dir, &[], &[]).unwrap().remove(0))
    }

    fn pr(lookup: Lookup, cause: &'static str) -> probe::Probe {
        probe::Probe {
            key: format!("k-{cause}"),
            lookup,
            cause,
            detail: format!("because {cause}"),
            cached: Some("killed"),
        }
    }

    /// 3 hits, 2 no-entry misses, 1 filtered; entries killed 2, survived 1.
    fn sample(cache: Cache) -> CacheProbe {
        CacheProbe {
            cache,
            probes: vec![
                pr(Lookup::Hit, "unchanged"),
                pr(Lookup::Hit, "unchanged"),
                pr(Lookup::Hit, "unchanged"),
                pr(Lookup::Miss, "no_entry"),
                pr(Lookup::Miss, "no_entry"),
                pr(Lookup::Filtered, "filtered"),
            ],
            orphans: vec!["gone.py::f".into()],
        }
    }

    fn entries(m: &Arc<Mutant>) -> Cache {
        let mut c = Cache::default();
        c.insert(
            "a".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        c.insert(
            "b".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        c.insert(
            "gone.py::f".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::survived(m.clone()),
        );
        c
    }

    fn text(f: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> String {
        let mut out = Vec::new();
        f(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn stats_counts_entries_lookups_and_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        entries(&m).save(&path).unwrap();
        std::fs::write(crate::cache::journal_path(&path), "{}\n").unwrap();
        let p = sample(entries(&m));
        let bytes = std::fs::metadata(&path).unwrap().len();
        assert!(bytes > 1);

        let json = text(|o| stats(&path, &p, Format::Json, o));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["bytes"], bytes);
        assert_eq!(v["journal_bytes"], 3);
        assert_eq!(v["entries"], 3);
        assert_eq!(
            v["by_status"],
            serde_json::json!({"killed": 2, "survived": 1})
        );
        assert_eq!(v["orphans"], 1);
        assert_eq!(v["mutants"], 6);
        assert_eq!(
            v["by_lookup"],
            serde_json::json!({"hit": 3, "miss": 2, "filtered": 1})
        );
        assert_eq!(v["miss_causes"], serde_json::json!({"no_entry": 2}));

        let human = text(|o| stats(&path, &p, Format::Human, o));
        assert_eq!(
            human,
            format!(
                "{}: {bytes} bytes (journal 3), 3 entries\n  \
                 by status: killed 2, survived 1\n  \
                 orphans: 1 (`fermut cache prune` drops them)\n\
                 next run: 5 mutants looked up, 3 served from cache (60.0%)\n  \
                 hit 3, miss 2, filtered 1\n  \
                 misses by cause: no_entry 2 (`fermut cache why <key>` for one)\n",
                path.display()
            )
        );
    }

    #[test]
    fn stats_reports_entries_that_failed_hmac() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let mut signed = Cache::load_with_key(&path, Some(b"a".to_vec()));
        signed.insert("a".into(), "h".into(), "s".into(), MutantOutcome::killed(m));
        signed.save(&path).unwrap();
        let p = CacheProbe {
            cache: Cache::load_with_key(&path, Some(b"b".to_vec())),
            probes: vec![],
            orphans: vec![],
        };
        let human = text(|o| stats(&path, &p, Format::Human, o));
        assert!(!human.contains("by status"), "{human}");
        assert!(
            human.contains("\n  1 entries failed HMAC verification\n"),
            "{human}"
        );
        assert!(human.contains("\n  orphans: 0\n"), "{human}");
        assert!(human.contains("0 served from cache (0.0%)"), "{human}");
    }

    #[test]
    fn prune_dry_run_lists_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let out = text(|o| prune(&path, sample(entries(&m)), true, o));
        assert_eq!(out, "gone.py::f\n1 orphan entry (dry run)\n");
        assert!(!path.exists());
    }

    #[test]
    fn prune_drops_only_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let out = text(|o| prune(&path, sample(entries(&m)), false, o));
        assert!(
            out.starts_with("gone.py::f\npruned 1 orphan entry; 2 left in "),
            "{out}"
        );
        let left = Cache::load_with_key(&path, None);
        assert_eq!(left.len(), 2);
        assert!(left.get("a").is_some() && left.get("gone.py::f").is_none());

        let none = CacheProbe {
            orphans: vec![],
            ..sample(Cache::default())
        };
        let out = text(|o| prune(&path, none, false, o));
        assert_eq!(out, "0 orphan entries\n");
        assert_eq!(
            Cache::load_with_key(&path, None).len(),
            2,
            "nothing written"
        );
    }

    #[test]
    fn why_prints_each_probe() {
        let p = sample(Cache::default());
        let human = text(|o| why(&p, Format::Human, o));
        assert!(human.starts_with("k-unchanged\n  hit (cached killed): because unchanged\n"));
        let json: serde_json::Value =
            serde_json::from_str(&text(|o| why(&p, Format::Json, o))).unwrap();
        assert_eq!(json[3]["lookup"], "miss");
        assert_eq!(json[3]["cause"], "no_entry");
    }

    /// `f` fails while a fixed-size buffer runs out, at each byte in turn,
    /// until the output fits.
    fn propagates_write_errors(mut f: impl FnMut(&mut &mut [u8]) -> Result<()>) {
        let mut buf = vec![0u8; 4096];
        let mut n = 0;
        while f(&mut &mut buf[..n]).is_err() {
            n += 1;
        }
        assert!(n > 0, "wrote nothing");
    }

    #[test]
    fn write_errors_propagate() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let mut signed = Cache::load_with_key(&path, Some(b"a".to_vec()));
        signed.insert(
            "x".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        signed.save(&path).unwrap();
        let mut p = sample(entries(&m));
        p.cache = Cache::load_with_key(&path, Some(b"b".to_vec()));
        p.cache.insert(
            "a".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        for format in [Format::Human, Format::Json] {
            propagates_write_errors(|o| stats(&path, &p, format, o));
            propagates_write_errors(|o| why(&p, format, o));
        }
        for dry_run in [true, false] {
            propagates_write_errors(|o| prune(&path, sample(entries(&m)), dry_run, o));
        }
    }

    /// End to end through the CLI arguments: `why` probes only the selected
    /// mutant, `prune` rewrites the cache file.
    #[test]
    fn run_why_selects_and_prune_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        let m = mutant(&root.join("pkg"));
        let cache_path = root.join("cache.json");
        let mut c = Cache::default();
        c.insert(
            "pkg/deleted.py::f@0:x".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        c.save(&cache_path).unwrap();
        let src = root.join("pkg").display().to_string();
        let cp = cache_path.display().to_string();
        let common = [src.as_str(), "--no-ty-filter", "--cache-path", cp.as_str()];

        let key = m.relative_key(&root);
        let mut argv = vec!["why", key.as_str()];
        argv.extend(common);
        let out = text(|o| run_to(args(&argv), o));
        assert_eq!(
            out.lines()
                .filter(|l| !l.starts_with(' '))
                .collect::<Vec<_>>(),
            [key.as_str()]
        );

        let mut argv = vec!["stats", "--format", "json"];
        argv.extend(common);
        let stats: serde_json::Value =
            serde_json::from_str(&text(|o| run_to(args(&argv), o))).unwrap();
        assert_eq!(stats["orphans"], 1);

        let argv = ["fermut", "cache", "prune"].into_iter().chain(common);
        Cli::try_parse_from(argv).unwrap().run().unwrap();
        assert_eq!(Cache::load_with_key(&cache_path, None).len(), 0);
    }

    /// Accepts `left` writes, then fails every one.
    struct Full(usize);

    impl Write for Full {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("full"));
            }
            self.0 -= 1;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A write error on any line is returned, not swallowed: fail at each
    /// write in turn until the output fits.
    #[test]
    fn write_errors_propagate() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let fails = |f: &dyn Fn(&mut Full) -> Result<()>| {
            (0..).take_while(|&n| f(&mut Full(n)).is_err()).count()
        };
        let p = sample(entries(&m));
        assert!(fails(&|o| stats(&path, &p, Format::Human, o)) > 5);
        assert!(fails(&|o| why(&p, Format::Human, o)) > 1);
        for dry_run in [true, false] {
            assert!(fails(&|o| prune(&path, sample(entries(&m)), dry_run, o)) > 1);
        }
    }
}
