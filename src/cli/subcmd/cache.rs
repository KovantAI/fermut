//! `fermut cache stats|report|prune|why|merge`: inspect, trim and combine the result
//! cache (`.fermut/cache.json`) without running tests. `merge` only reads and
//! writes files; for the rest, every verdict comes from
//! [`crate::engine::probe`], which decides each lookup as a run would, so the
//! run-shaping flags (`--tests`, `--timeout`, `--coverage`, ...) must match
//! the run whose cache is inspected.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::cache::Cache;
use crate::cli::build_config::build_config;
use crate::cli::{Format, RunConfigArgs};
use crate::config::{Config, Selection};
use crate::engine::probe::{self, CacheProbe, Lookup};
use crate::kill_order::KillOrder;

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
    /// The whole-project report earlier runs add up to: every verdict that
    /// still holds, everything else skipped as `time-budget` (pending).
    /// Exits 0 whatever the result, unless a gate below is given.
    Report {
        /// Also write the JSON report here, for `show`, `badge --report` and
        /// `merge`, which turns it into the other formats.
        #[arg(long, value_name = "PATH")]
        json: Option<PathBuf>,
        /// Exit 1 when more than this percentage of mutants is pending. Pair
        /// it with `--fail-under`, whose score leaves pending ones out.
        #[arg(long, value_name = "PCT", value_parser = percent)]
        max_pending: Option<f64>,
        #[command(flatten)]
        target: Target,
    },
    /// Drop orphan entries: keys no current mutant has (deleted file, or
    /// code that no longer yields that mutant). Entries for files this run
    /// doesn't mutate (other packages, `exclude`d) are kept.
    Prune {
        /// Print what would go without writing.
        #[arg(long)]
        dry_run: bool,
        /// Also drop stale entries at least this many days old: ones the next
        /// run would ignore because the code, tests or run flags changed.
        /// Verdicts that still hold are kept, however old. `0`: every stale
        /// entry.
        #[arg(long, value_name = "DAYS")]
        stale_days: Option<u64>,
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
    /// Combine cache files (say, one per CI shard) into one. Each input's
    /// `cache.journal` is folded in, and with `FERMUT_CACHE_KEY` set,
    /// entries that fail verification are dropped. A key in several inputs
    /// keeps the newest entry, whatever the order of the inputs. Missing
    /// inputs are skipped.
    Merge {
        /// Cache file to write. May also be an input: merging a file into
        /// itself folds its journal.
        #[arg(short, long)]
        output: PathBuf,
        /// Cache files to combine.
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
    },
}

#[derive(clap::Args, Debug)]
struct Target {
    /// Python source roots, as given to `run`. Omitted: the config's
    /// `source_root`, else the current directory.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
    #[command(flatten)]
    cfg_args: RunConfigArgs,
    /// stdout output format.
    #[arg(long, value_enum, default_value_t = Format::Human)]
    format: Format,
}

impl Target {
    fn config(self) -> Result<(Config, Format)> {
        let format = self.format;
        Ok((build_config(self.paths, self.cfg_args)?, format))
    }
}

pub(crate) fn run(args: CacheArgs) -> Result<()> {
    run_to(args, &mut std::io::stdout().lock())
}

fn run_to(args: CacheArgs, out: &mut impl Write) -> Result<()> {
    match args.cmd {
        CacheCmd::Stats(t) => {
            let (cfg, format) = t.config()?;
            stats(
                &cfg.sidecars.cache_path,
                &probe::probe(&cfg, None)?,
                format,
                out,
            )
        }
        CacheCmd::Report {
            json,
            max_pending,
            target,
        } => {
            // The flag only: a config `fail_under` is the bar for a full run.
            let fail_under = target.cfg_args.fail_under;
            let (cfg, format) = target.config()?;
            let p = probe::probe(&cfg, None)?;
            let failures = gate(&p, fail_under, max_pending);
            let report = p.into_report(&cfg);
            report.print(format.into());
            if let Some(path) = json {
                report.write_json(&path)?;
            }
            if !failures.is_empty() {
                for f in failures {
                    eprintln!("{f}");
                }
                std::process::exit(1);
            }
            Ok(())
        }
        CacheCmd::Prune {
            dry_run,
            stale_days,
            target,
        } => {
            let cutoff = stale_days
                .map(|d| crate::util::unix_now().saturating_sub(d.saturating_mul(24 * 60 * 60)));
            let (cfg, _) = target.config()?;
            prune(
                &cfg.sidecars.cache_path,
                probe::probe(&cfg, None)?,
                cutoff,
                dry_run,
                out,
            )
        }
        CacheCmd::Why { selector, target } => {
            let (cfg, format) = target.config()?;
            let sel = Selection {
                selectors: vec![selector],
                ..Default::default()
            };
            why(&probe::probe(&cfg, Some(&sel))?, format, out)
        }
        CacheCmd::Merge { output, inputs } => {
            merge(
                &output,
                inputs.iter().map(|p| (p.as_path(), Cache::load_inspect(p))),
                out,
            )?;
            merge_sidecars(&output, &inputs)
        }
    }
}

/// Merge the smart-ordering history (`kill-order.json`) and flake record
/// (`flaky.json`) found beside each input into the same files beside `output`.
fn merge_sidecars(output: &Path, inputs: &[PathBuf]) -> Result<()> {
    let kill_order = |p: &Path| p.with_file_name("kill-order.json");
    let found: Vec<PathBuf> = inputs
        .iter()
        .map(|p| kill_order(p))
        .filter(|p| p.exists())
        .collect();
    if !found.is_empty() {
        let mut merged = KillOrder::default();
        for p in &found {
            merged.absorb(KillOrder::load(p));
        }
        merged.save(&kill_order(output))?;
    }
    let flaky: Vec<PathBuf> = inputs
        .iter()
        .map(|p| crate::flaky::path_beside(&kill_order(p)))
        .collect();
    crate::flaky::merge_files(
        &crate::flaky::path_beside(&kill_order(output)),
        flaky.iter().map(PathBuf::as_path),
    )
}

/// Fold `inputs` (path, loaded cache) into one and write it to `output`.
fn merge<'a>(
    output: &Path,
    inputs: impl Iterator<Item = (&'a Path, Cache)>,
    out: &mut impl Write,
) -> Result<()> {
    let mut merged = Cache::default();
    let mut read = 0;
    for (path, cache) in inputs {
        if !path.exists() && !crate::cache::journal_path(path).exists() {
            tracing::warn!(path = %path.display(), "cache merge: input not found; skipped");
            continue;
        }
        read += 1;
        merged.absorb(cache);
    }
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    merged.save(output)?;
    let dropped = merged.dropped_on_load();
    writeln!(
        out,
        "merged {read} cache file{} into {}: {} entries{}",
        if read == 1 { "" } else { "s" },
        output.display(),
        merged.len(),
        if dropped > 0 {
            format!(", {dropped} dropped (failed HMAC verification)")
        } else {
            String::new()
        }
    )?;
    Ok(())
}

fn percent(s: &str) -> Result<f64, String> {
    s.parse()
        .ok()
        .filter(|v| (0.0..=100.0).contains(v))
        .ok_or_else(|| "expected a number from 0 to 100".into())
}

/// Mutants a run looks up in the cache: the ones no filter skips.
fn looked_up(p: &CacheProbe) -> usize {
    p.probes
        .iter()
        .filter(|pr| pr.lookup != Lookup::Filtered)
        .count()
}

/// Why `cache report`'s gates fail; empty when they pass.
fn gate(p: &CacheProbe, fail_under: Option<f64>, max_pending: Option<f64>) -> Vec<String> {
    let mut failures = Vec::new();
    let looked_up = looked_up(p);
    let pending = looked_up - p.verdicts.total();
    if let Some(max) = max_pending {
        if pending as f64 * 100.0 > max * looked_up as f64 {
            failures.push(format!(
                "{pending} of {looked_up} mutants are pending, over --max-pending {max}%"
            ));
        }
    }
    if let Some(min) = fail_under {
        match p.verdicts.mutation_score_opt().map(crate::report::round1) {
            Some(score) if score < min => {
                failures.push(format!("score {score}% is below --fail-under {min}%"));
            }
            // Nothing to mutate passes, as in `run`; nothing tested doesn't.
            None if pending > 0 => failures.push(format!(
                "no mutant is scored yet ({pending} pending), so --fail-under can't pass"
            )),
            _ => {}
        }
    }
    failures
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
    let looked_up = looked_up(p);
    let served = looked_up - by_lookup.get(&Lookup::Miss).copied().unwrap_or(0);
    // What earlier runs, each perhaps on part of the project, add up to.
    let valid = p.verdicts.total();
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
            "verdicts": {
                "valid": valid,
                "pending": looked_up - valid,
                "killed": p.verdicts.killed,
                "survived": p.verdicts.survived,
                "timed_out": p.verdicts.timed_out,
                "equivalent": p.verdicts.equivalent,
                "scored": p.verdicts.scored(),
                "mutation_score": p.verdicts.mutation_score_opt().map(crate::report::round1),
            },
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
    writeln!(
        out,
        "so far: score {} over {valid} of {looked_up} mutants (killed {}, survived {}, \
         timed_out {}, equivalent {}); {} pending",
        p.verdicts.score_label(),
        p.verdicts.killed,
        p.verdicts.survived,
        p.verdicts.timed_out,
        p.verdicts.equivalent,
        looked_up - valid
    )?;
    Ok(())
}

/// `a 3, b 1`.
fn counts<K>(m: &BTreeMap<K, usize>, label: impl Fn(&K) -> String) -> String {
    m.iter()
        .map(|(k, n)| format!("{} {n}", label(k)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keys whose entry the next run would ignore (a miss) and that was written at
/// or before `cutoff` (Unix seconds). A verdict that still holds never counts,
/// however old, nor does one a filter kept from being looked up.
fn stale(p: &CacheProbe, cutoff: u64) -> Vec<String> {
    let mut keys: Vec<String> = p
        .probes
        .iter()
        // `no_hash`: the file couldn't be read, which says nothing about it.
        .filter(|pr| pr.lookup == Lookup::Miss && pr.cause != "no_hash")
        .filter(|pr| p.cache.get(&pr.key).is_some_and(|e| e.at <= cutoff))
        .map(|pr| pr.key.clone())
        .collect();
    keys.sort();
    keys
}

fn prune(
    cache_path: &Path,
    mut p: CacheProbe,
    stale_cutoff: Option<u64>,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<()> {
    let entries = |n: usize| if n == 1 { "entry" } else { "entries" };
    let orphans = std::mem::take(&mut p.orphans);
    let mut what = format!("{} orphan {}", orphans.len(), entries(orphans.len()));
    let mut drop = orphans;
    if let Some(cutoff) = stale_cutoff {
        let stale = stale(&p, cutoff);
        what += &format!(", {} stale {}", stale.len(), entries(stale.len()));
        drop.extend(stale);
    }
    for k in &drop {
        writeln!(out, "{k}")?;
    }
    if dry_run || drop.is_empty() {
        writeln!(out, "{what}{}", if dry_run { " (dry run)" } else { "" })?;
        return Ok(());
    }
    let drop: std::collections::HashSet<String> = drop.into_iter().collect();
    p.cache.retain(|k| !drop.contains(k));
    p.cache.save(cache_path)?;
    writeln!(
        out,
        "pruned {what}; {} left in {}",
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
    use crate::outcome::Counts;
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
            verdicts: Counts {
                killed: 2,
                survived: 1,
                ..Counts::default()
            },
            outcomes: vec![],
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
        assert_eq!(v["verdicts"]["valid"], 3);
        assert_eq!(v["verdicts"]["pending"], 2);
        assert_eq!(v["verdicts"]["mutation_score"], 66.7);

        let human = text(|o| stats(&path, &p, Format::Human, o));
        assert_eq!(
            human,
            format!(
                "{}: {bytes} bytes (journal 3), 3 entries\n  \
                 by status: killed 2, survived 1\n  \
                 orphans: 1 (`fermut cache prune` drops them)\n\
                 next run: 5 mutants looked up, 3 served from cache (60.0%)\n  \
                 hit 3, miss 2, filtered 1\n  \
                 misses by cause: no_entry 2 (`fermut cache why <key>` for one)\n\
                 so far: score 66.7% over 3 of 5 mutants (killed 2, survived 1, \
                 timed_out 0, equivalent 0); 2 pending\n",
                path.display()
            )
        );
    }

    #[test]
    fn report_gates_on_score_and_on_what_is_pending() {
        // 2 killed, 1 survived, 2 pending, 1 filtered.
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let p = sample(entries(&m));
        assert!(gate(&p, None, None).is_empty());
        assert!(gate(&p, Some(66.7), Some(40.0)).is_empty());
        assert_eq!(
            gate(&p, Some(66.8), Some(39.9)),
            [
                "2 of 5 mutants are pending, over --max-pending 39.9%",
                "score 66.7% is below --fail-under 66.8%"
            ]
        );

        let untested = CacheProbe {
            verdicts: Counts::default(),
            ..p
        };
        assert_eq!(gate(&untested, Some(0.0), None).len(), 1, "no score yet");
        let nothing = CacheProbe {
            probes: vec![],
            ..untested
        };
        assert!(gate(&nothing, Some(100.0), Some(0.0)).is_empty());
        assert!(percent("101").is_err() && percent("x").is_err());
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
            verdicts: Counts::default(),
            outcomes: vec![],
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
        let out = text(|o| prune(&path, sample(entries(&m)), None, true, o));
        assert_eq!(out, "gone.py::f\n1 orphan entry (dry run)\n");
        assert!(!path.exists());
    }

    #[test]
    fn prune_drops_only_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let out = text(|o| prune(&path, sample(entries(&m)), None, false, o));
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
        let out = text(|o| prune(&path, none, None, false, o));
        assert_eq!(out, "0 orphan entries\n");
        assert_eq!(
            Cache::load_with_key(&path, None).len(),
            2,
            "nothing written"
        );
    }

    #[test]
    fn prune_stale_drops_only_old_entries_that_would_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let probe = || {
            let mut cache = Cache::default();
            let mut probes = Vec::new();
            for (key, lookup, cause, at) in [
                ("hit-old", Lookup::Hit, "unchanged", 1),
                ("delta-old", Lookup::SurvivorDelta, "tests_changed", 1),
                ("filtered-old", Lookup::Filtered, "filtered", 1),
                ("unread-old", Lookup::Miss, "no_hash", 1),
                ("undated", Lookup::Miss, "source_changed", 0),
                ("miss-old", Lookup::Miss, "source_changed", 100),
                ("miss-new", Lookup::Miss, "source_changed", 101),
            ] {
                let killed = MutantOutcome::killed(m.clone());
                cache.insert(key.into(), "h".into(), "s".into(), killed);
                cache.set_date(key, at);
                probes.push(probe::Probe {
                    key: key.into(),
                    ..pr(lookup, cause)
                });
            }
            probes.push(pr(Lookup::Miss, "no_entry"));
            CacheProbe {
                cache,
                probes,
                orphans: vec![],
                verdicts: Counts::default(),
                outcomes: vec![],
            }
        };
        let dry = text(|o| prune(&path, probe(), Some(100), true, o));
        assert_eq!(
            dry,
            "miss-old\nundated\n0 orphan entries, 2 stale entries (dry run)\n"
        );
        assert!(!path.exists());
        text(|o| prune(&path, probe(), Some(100), false, o));
        let left = Cache::load_with_key(&path, None);
        assert_eq!(left.len(), 5);
        assert!(left.get("miss-old").is_none() && left.get("undated").is_none());

        assert_eq!(
            text(|o| prune(&path, probe(), None, true, o)),
            "0 orphan entries (dry run)\n"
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
            propagates_write_errors(|o| prune(&path, sample(entries(&m)), Some(0), dry_run, o));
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

    fn status(c: &Cache, id: &str) -> &'static str {
        c.get(id).unwrap().outcome.status_label()
    }

    /// Shard caches combine; a key in both keeps the newer entry (the later
    /// input's on a tie);
    /// verdicts left only in an interrupted run's journal come along; a
    /// missing input is skipped.
    #[test]
    fn merge_unions_inputs_later_wins_and_folds_journals() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let (a, b) = (
            tmp.path().join("a/cache.json"),
            tmp.path().join("b/cache.json"),
        );
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();

        let mut ca = Cache::default();
        ca.insert(
            "x".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::survived(m.clone()),
        );
        ca.insert(
            "y".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        ca.save(&a).unwrap();
        // Shard b never saved (timed out): its verdicts are journal-only.
        let mut cb = Cache::load_with_key(&b, None);
        cb.open_journal(&b);
        cb.insert(
            "x".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(m.clone()),
        );
        cb.insert(
            "z".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::survived(m.clone()),
        );
        drop(cb);
        assert!(!b.exists());

        let out_path = tmp.path().join("out/cache.json");
        let missing = tmp.path().join("missing/cache.json");
        let argv = [
            "merge",
            "-o",
            out_path.to_str().unwrap(),
            a.to_str().unwrap(),
            missing.to_str().unwrap(),
            b.to_str().unwrap(),
        ];
        let out = text(|o| run_to(args(&argv), o));
        assert!(out.starts_with("merged 2 cache files into "), "{out}");
        assert!(out.ends_with(": 3 entries\n"), "{out}");

        let merged = Cache::load_with_key(&out_path, None);
        assert_eq!(merged.len(), 3);
        assert_eq!(status(&merged, "x"), "killed");
        assert_eq!(status(&merged, "y"), "killed");
        assert_eq!(status(&merged, "z"), "survived");
        assert!(!crate::cache::journal_path(&out_path).exists());
    }

    /// Kill-order counts keep the larger per test (shards share a base);
    /// flake records union with the latest sighting; nothing is written
    /// beside the output when no input has a sidecar.
    #[test]
    fn merge_combines_kill_order_and_flaky_beside_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        // Recent dates: old ones are dropped on load.
        let new = crate::util::unix_now();
        let old = new - 1000;
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(
            a.join("kill-order.json"),
            format!(r#"{{"f.py":{{"op":{{"t1":[3,{old}],"t2":[1,{old}]}}}}}}"#),
        )
        .unwrap();
        std::fs::write(
            b.join("kill-order.json"),
            format!(
                r#"{{"f.py":{{"op":{{"t1":[2,{new}],"t3":[5,{new}]}}}},"g.py":{{"op":{{"t4":[1,{new}]}}}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            a.join("flaky.json"),
            format!(r#"{{"t1":{old},"t2":{new}}}"#),
        )
        .unwrap();
        std::fs::write(b.join("flaky.json"), format!(r#"{{"t1":{new}}}"#)).unwrap();

        let out = tmp.path().join("out");
        let inputs = [a.join("cache.json"), b.join("cache.json")];
        merge_sidecars(&out.join("cache.json"), &inputs).unwrap();
        let ko: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("kill-order.json")).unwrap())
                .unwrap();
        assert_eq!(
            ko,
            serde_json::json!({
                "f.py": {"op": {"t1": [3, new], "t2": [1, old], "t3": [5, new]}},
                "g.py": {"op": {"t4": [1, new]}},
            })
        );
        let flaky: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("flaky.json")).unwrap())
                .unwrap();
        assert_eq!(flaky, serde_json::json!({"t1":new,"t2":new}));

        let bare = tmp.path().join("bare");
        merge_sidecars(
            &bare.join("cache.json"),
            &[tmp.path().join("none/cache.json")],
        )
        .unwrap();
        assert!(!bare.exists());
    }

    /// Merging a file into itself folds its journal and empties it.
    #[test]
    fn merge_into_itself_folds_the_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("cache.json");
        let mut c = Cache::load_with_key(&path, None);
        c.open_journal(&path);
        c.insert("x".into(), "h".into(), "s".into(), MutantOutcome::killed(m));
        drop(c);

        let loaded = Cache::load_with_key(&path, None);
        text(|o| merge(&path, std::iter::once((path.as_path(), loaded)), o));
        assert!(!crate::cache::journal_path(&path).exists());
        assert_eq!(Cache::load_with_key(&path, None).len(), 1);
    }

    /// With a key, a tampered entry is dropped and counted; signed ones keep
    /// their MAC and verify in the output.
    #[test]
    fn merge_drops_tampered_entries_and_keeps_macs() {
        let key = b"merge-key".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let m = mutant(tmp.path());
        let path = tmp.path().join("in.json");
        let mut c = Cache::load_with_key(&path, Some(key.clone()));
        c.insert(
            "x".into(),
            "h".into(),
            "s".into(),
            MutantOutcome::survived(m.clone()),
        );
        c.insert("y".into(), "h".into(), "s".into(), MutantOutcome::killed(m));
        c.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("\"status\": \"survived\"", "\"status\": \"killed\"");
        assert_ne!(raw, tampered);
        std::fs::write(&path, tampered).unwrap();

        let out_path = tmp.path().join("out.json");
        let loaded = Cache::load_with_key(&path, Some(key.clone()));
        let out = text(|o| merge(&out_path, std::iter::once((path.as_path(), loaded)), o));
        assert!(
            out.ends_with(": 1 entries, 1 dropped (failed HMAC verification)\n"),
            "{out}"
        );
        let merged = Cache::load_with_key(&out_path, Some(key));
        assert_eq!(merged.dropped_on_load(), 0);
        assert_eq!(status(&merged, "y"), "killed");
    }
}
