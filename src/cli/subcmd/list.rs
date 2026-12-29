//! `fermut list` — enumerate mutants without running tests. Applies the same
//! pre-test filter chain as `run` (minus the ones that need a live suite), so
//! the printed catalogue reflects what `run` would actually test.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use crate::cache::Cache;
use crate::cli::build_config::build_config;
use crate::cli::{FilterArgs, RunConfigArgs};
use crate::filter;

/// `fermut list` argument struct (flattened into `Cmd::List`).
#[derive(clap::Args, Debug)]
pub(crate) struct ListArgs {
    /// Python source roots. Omitted: the config's `source_root`, else the
    /// current directory.
    #[arg(value_name = "PATH")]
    pub(crate) paths: Vec<PathBuf>,

    /// Skip the ty pre-filter — list every generated mutant, including ones
    /// ty would reject as type-invalid. Matches `run --no-ty-filter`.
    #[arg(long)]
    pub(crate) no_ty_filter: bool,

    /// Enable the ruff lint pre-filter. Requires `ruff` on PATH. Matches
    /// `run --ruff-filter`.
    #[arg(long)]
    pub(crate) ruff_filter: bool,

    /// Enable the TCE (bytecode-equivalence) pre-filter — drop mutants that
    /// `compile()` to a byte-identical code object. Matches `run --tce`.
    #[arg(long)]
    pub(crate) tce: bool,

    /// Also estimate the test time the listed mutants would need, from the
    /// timings earlier runs left in the cache. A whole run takes longer.
    #[arg(long)]
    pub(crate) estimate: bool,

    /// Worker count to estimate for. Matches `run --jobs`.
    #[arg(long, requires = "estimate")]
    pub(crate) jobs: Option<usize>,

    #[command(flatten)]
    pub(crate) filter: FilterArgs,
}

pub(crate) fn run(opts: ListArgs) -> Result<()> {
    let ListArgs {
        paths,
        no_ty_filter,
        ruff_filter,
        tce,
        estimate: with_estimate,
        jobs,
        filter: f,
    } = opts;
    let cfg = build_config(
        paths,
        RunConfigArgs {
            no_ty_filter,
            ruff_filter,
            tce,
            jobs,
            // `list` never runs tests, so disable the run-only machinery
            // (cache, history, equiv detect, baseline).
            no_cache: true,
            no_history: true,
            no_equiv_detect: true,
            no_verify_baseline: true,
            filter: f,
            ..Default::default()
        },
    )?;
    let mutants = cfg.collect_mutants()?;
    let chain = filter::build_chain(&cfg)?;
    let mut kept = Vec::new();
    for m in &mutants {
        if filter::first_rejector(&chain, m)?.is_none() {
            println!("{}", m.describe());
            kept.push(m);
        }
    }
    println!("\n{} mutant(s) total", kept.len());
    if with_estimate && !kept.is_empty() {
        let root = crate::util::root::resolve_root(&cfg.source_root);
        let keys: Vec<String> = kept.iter().map(|m| m.relative_key(&root)).collect();
        let cache = Cache::load_inspect(&cfg.sidecars.cache_path);
        // As the run's own pool: unset or 0 is one per CPU.
        let jobs = cfg
            .jobs
            .filter(|&j| j > 0)
            .unwrap_or_else(rayon::current_num_threads);
        match estimate(&keys, &cache, jobs) {
            Some(e) => println!(
                "about {} of test time with {jobs} worker(s), if no verdict comes from the \
                 cache. The whole run takes longer: baseline, startup, equivalence checks.\n\
                 {} of {} mutant(s) timed by earlier runs, the rest assumed average",
                human(e.wall),
                e.timed,
                keys.len()
            ),
            None => println!(
                "no time estimate: no timed verdicts in {}. Test a sample first, e.g. \
                 `fermut run --sample 0.05`",
                cfg.sidecars.cache_path.display()
            ),
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Estimate {
    wall: Duration,
    /// Mutants with a timing of their own.
    timed: usize,
}

/// Time to test `keys` on `jobs` workers. A mutant takes what it took last
/// time, stale verdict or not, else its file's average, else the overall one.
/// `None` without any timing. Test runs only: on pyjwt (short tests) they were
/// about half of the whole run.
///
/// ponytail: a survivor last re-checked against only its new tests has that
/// shorter time stored, which reads low. Store the full run's beside it if
/// estimates come out short after test edits.
fn estimate(keys: &[String], cache: &Cache, jobs: usize) -> Option<Estimate> {
    let file = |key: &str| key.split_once("::").map_or(key, |(f, _)| f).to_owned();
    let mut by_file: HashMap<String, (u64, u64)> = HashMap::new();
    let mut all = (0, 0);
    for (key, entry) in cache.iter() {
        if let Some(t) = entry.outcome.timing() {
            for (sum, n) in [by_file.entry(file(key)).or_default(), &mut all] {
                *sum += t.duration_ms;
                *n += 1;
            }
        }
    }
    let avg = |(sum, n): (u64, u64)| sum.checked_div(n);
    let overall = avg(all)?;
    let (mut total, mut longest, mut timed) = (0, 0, 0);
    for key in keys {
        let own = cache.get(key).and_then(|e| e.outcome.timing());
        timed += usize::from(own.is_some());
        let ms = own.map(|t| t.duration_ms).unwrap_or_else(|| {
            let of_file = by_file.get(&file(key)).copied();
            of_file.and_then(avg).unwrap_or(overall)
        });
        total += ms;
        longest = longest.max(ms);
    }
    let wall = (total / jobs as u64).max(longest);
    Some(Estimate {
        wall: Duration::from_millis(wall),
        timed,
    })
}

/// `45s`, `12m`, `3h 05m`: no finer than the estimate deserves.
fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=89 => format!("{}s", s.max(1)),
        90..=3569 => format!("{}m", (s + 30) / 60),
        _ => {
            let m = (s + 30) / 60;
            format!("{}h {:02}m", m / 60, m % 60)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::{MutantOutcome, Timing};

    #[test]
    fn estimate_prefers_own_then_file_then_overall_timings() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("m.py"), "x = 1 + 2\n").unwrap();
        let found = crate::mutator::collect_from_tree(tmp.path(), &[], &[]);
        let m = std::sync::Arc::new(found.unwrap().remove(0));
        let mut cache = Cache::default();
        for (key, ms) in [("a.py::f", 1000), ("a.py::g", 3000), ("b.py::f", 8000)] {
            let o = MutantOutcome::survived(m.clone()).with_timing(Timing {
                duration_ms: ms,
                test_ms: None,
            });
            cache.insert(key.into(), "h".into(), "s".into(), o);
        }
        let est = |keys: &[&str], jobs| {
            let keys: Vec<String> = keys.iter().map(ToString::to_string).collect();
            let e = estimate(&keys, &cache, jobs).unwrap();
            (e.wall.as_millis(), e.timed)
        };
        // Own 1000 + a.py's average 2000 + the overall 4000.
        assert_eq!(est(&["a.py::f", "a.py::new", "c.py::f"], 1), (7000, 1));
        assert_eq!(est(&["a.py::f", "a.py::g"], 2), (3000, 2), "longest wins");
        assert_eq!(est(&["a.py::g"; 4], 2), (6000, 4));
        assert_eq!(estimate(&["a.py::f".into()], &Cache::default(), 1), None);
    }

    #[test]
    fn human_rounds_by_size() {
        let h = |s| human(Duration::from_secs(s));
        assert_eq!(
            [h(0), h(89), h(90), h(3569), h(3570), h(11_100)],
            ["1s", "89s", "2m", "59m", "1h 00m", "3h 05m"]
        );
    }

    #[test]
    fn run_propagates_config_errors() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "jobs = \"many\"\n").unwrap();
        let err = run(ListArgs {
            paths: vec![tmp.path().to_path_buf()],
            no_ty_filter: true,
            ruff_filter: false,
            tce: false,
            estimate: false,
            jobs: None,
            filter: FilterArgs::default(),
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("fermut.toml"), "{err:#}");
    }
}
