//! `fermut coverage` — generate / refresh the `.coverage` SQLite database
//! that drives per-mutant test selection, without making the user remember
//! the pytest-cov incantation.
//!
//! The whole point is to be the one command a user runs after touching their
//! tests. Zero-arg `fermut coverage`:
//!
//! 1. Discovers source + tests from `fermut.toml` / `pyproject.toml` (same
//!    walk as `run`).
//! 2. If no `.coverage` exists yet, runs the full suite under coverage.
//! 3. If one exists, re-runs only the tests a change actually invalidated and
//!    appends them, so a refresh costs a handful of test files, not the suite.
//!
//! fermut reads the `.coverage` SQLite directly (see
//! [`crate::coverage`]), so there is no `coverage json` export step.
//!
//! ## What "changed" means (content, and source-aware)
//!
//! Change detection is by **content hash**, recorded in a `.coverage`-adjacent
//! `*.fermut-fingerprints.json` sidecar — deliberately NOT mtime, which every
//! CI checkout rewrites (an mtime check would re-measure everything each run
//! and collapse the incremental path into a full rebuild).
//!
//! Two kinds of change invalidate recorded coverage, and both are handled:
//!   1. a **test file** changed → re-run that test;
//!   2. a **source file** changed → every test whose contexts cover it now has
//!      a stale line→test mapping (added/shifted lines), so re-run those tests
//!      too. This second half is what makes the incremental DB safe for a
//!      diff-scoped `fermut run --since`, whose mutants sit on exactly those
//!      changed source lines — without it, `--since` would read stale coverage
//!      and mis-scope or mis-select tests for the changed lines.
//!
//! A third change leaves no hash behind: a parametrize id built from data
//! moves while its test file doesn't. Each incremental refresh collects once
//! and re-runs test files whose recorded ids pytest no longer collects
//! ([`files_with_dead_ids`]).
//!
//! Residual gap: a source change that introduces a *new* code path covered by
//! an *unchanged* test is not caught (the DB only knows pre-change coverage), so
//! that path re-measures on the next full/test-triggered refresh. A mutant there
//! is conservatively coverage-skipped meanwhile, never falsely killed.
//!
//! ## Incremental correctness
//!
//! `pytest --cov-append` *unions* coverage data per context. For a brand-new
//! test that is exactly right. For a *modified* test that now executes fewer
//! lines, the old line bits would linger and falsely mark a line as covered.
//! So before appending we DELETE the re-run and removed files' contexts from the
//! DB (`purge_contexts`), guaranteeing their line bits are rebuilt from scratch.
//!
//! A **deleted source file** is dropped from the DB (`prune_orphan_files`) and
//! the tests that covered it re-run, so a moved/renamed module is measured at
//! its new path without a `--full` rebuild. The prune checks the filesystem and
//! refuses to act when most recorded files look missing (a DB restored onto a
//! different checkout root), so it can't wipe a cached CI database.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::loader::LoadedConfig;
use crate::coverage::db::{
    prune_orphan_files, purge_contexts, purge_import_time, tests_covering_sources, Prune,
};
use crate::coverage::fingerprints::{
    changed_keys, changed_paths, current_fingerprints, deleted_keys, load_fingerprints,
    save_fingerprints, Fingerprints,
};
use crate::util::rel_to;

mod pytest;
use pytest::{coverage_exe, pre9_pytest, rstest_beside, Session};

/// What a [`coverage`] call left behind: the database path, and whether pytest
/// passed (a failed run leaves partial coverage and doesn't advance the
/// baseline). The CLI only warns on failure; `fermut_coverage` reports it.
pub(crate) struct Refreshed {
    pub(crate) path: PathBuf,
    pub(crate) passed: bool,
}

pub(crate) fn coverage(opts: CoverageArgs) -> Result<Refreshed> {
    let loaded = LoadedConfig::load(&opts.path)?;
    let mut s = session(&opts, &loaded)?;
    eprintln!("Measuring coverage with {}.", s.exe);

    let mut current = current_fingerprints(&s.tests, &s.source, &s.base_dir);
    let prior = load_fingerprints(&s.db_path);
    // `--subprocess` sticks: a refresh of a DB built with it measures children
    // too, until a `--full` rebuild without it. Turning it on needs a rebuild,
    // or the tests not re-run would keep no child lines.
    let recorded_subprocess = prior.as_ref().is_some_and(|p| p.subprocess);
    current.subprocess = opts.subprocess || (recorded_subprocess && !opts.full);
    s.subprocess = current.subprocess;
    // Other `pytest_args` can select other tests, and one a dropped
    // `--deselect` brings back is in no changed file. Unknown in a sidecar
    // from an older fermut: left alone, dead ids still go.
    current.config_args = Some(config_pytest_args(&loaded));
    let new_args = prior
        .as_ref()
        .is_some_and(|p| p.config_args.is_some() && p.config_args != current.config_args);
    let turned_on = current.subprocess && !recorded_subprocess;

    // Full rebuild — forced, no DB yet, or a DB with no fermut sidecar (an old
    // fermut, or a `.coverage` from a bare pytest-cov run). Without the sidecar
    // we can't tell what changed, so rebuilding is the only sound option and it
    // seeds the baseline every later run is incremental against.
    // A DB measured over another source tree can't be refreshed in place: the
    // re-run tests would record only the new tree's lines and lose the rest.
    let other_source = prior
        .as_ref()
        .and_then(|p| p.source.as_deref())
        .filter(|recorded| Some(*recorded) != current.source.as_deref());
    let full = opts.full
        || !s.db_path.exists()
        || prior.is_none()
        || other_source.is_some()
        || turned_on
        || new_args;
    let (passed, done) = if full {
        let sources = other_source.zip(current.source.as_deref().or(Some("?")));
        if new_args && !opts.full {
            eprintln!("`pytest_args` changed in the config.");
        }
        eprintln!(
            "{}",
            rebuild_notice(
                &s.db_path,
                opts.full,
                prior.is_some() && turned_on,
                sources,
                prior.is_none()
            )
        );
        (rebuild(&s, &current)?, Done::Full)
    } else {
        match refresh(&s, &current, &prior.unwrap_or_default())? {
            Some(done) => done,
            None => {
                return Ok(Refreshed {
                    path: s.db_path,
                    passed: true,
                })
            }
        }
    };
    report_done(&loaded, &s, done);
    Ok(Refreshed {
        path: s.db_path,
        passed,
    })
}

/// The config's `pytest_args` for measuring: the suite is the one mutants run.
/// Without `--no-cov`, which mutation runs may want but would record nothing
/// here. None for the unittest runner, which ignores the key.
pub(crate) fn config_pytest_args(loaded: &LoadedConfig) -> Vec<String> {
    if loaded.file.runner == Some(crate::config::RunnerKind::Unittest) {
        return Vec::new();
    }
    let args = loaded.file.pytest_args.iter().flatten();
    args.filter(|a| *a != "--no-cov").cloned().collect()
}

/// Resolve what to measure, where and with what, from the flags and config.
fn session(opts: &CoverageArgs, loaded: &LoadedConfig) -> Result<Session> {
    // CLI paths are relative to the user's cwd; pytest runs elsewhere.
    let absolute = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
    let configured = loaded.source_roots();
    let source = match opts.source.clone() {
        Some(p) => absolute(p),
        None if configured.is_empty() => loaded.base_dir.clone(),
        // ponytail: several roots measure their whole common directory, the
        // tree `run` refreshes. One `--cov` per root would need a sidecar that
        // records several sources; add it if measuring the rest costs too much.
        None => crate::util::root::resolve_source_roots(configured)?.0,
    };
    // pytest-cov takes a `--cov` that isn't a directory as a module name: the
    // suite would pass, measuring nothing or a tree whose changes we can't see.
    // For a single file, measure its directory, as `run`'s refresh does.
    let source = match source.parent() {
        Some(dir) if source.is_file() => dir.to_path_buf(),
        _ => source,
    };
    anyhow::ensure!(
        source.is_dir(),
        "coverage source {} doesn't exist; pass the directory that holds the \
         code (`--source`, or `source_root` in the config)",
        source.display()
    );
    // Run pytest where `fermut run` does, the project root above the source,
    // so recorded node ids, the default DB location and the sidecar keys are
    // the ones `run` looks for. The config's directory can be an ancestor (a
    // monorepo root config) or, with no config, the PATH argument itself.
    let base_dir = crate::util::project_root(&source).unwrap_or_else(|| loaded.base_dir.clone());

    let tests = if opts.tests.is_empty() {
        loaded.tests()
    } else {
        opts.tests.iter().cloned().map(absolute).collect()
    };
    let tests = crate::util::root::resolve_tests(&tests, &source)?;
    let tests = crate::util::root::tests_or_default(&tests, &source);

    // Absolute: pytest runs from `base_dir`, not our cwd, and gets this path
    // via `COVERAGE_FILE`, so a relative `--output` would resolve differently
    // for the two of us.
    let db_path = opts
        .output
        .clone()
        .map(absolute)
        .unwrap_or_else(|| base_dir.join(".coverage"));

    // Resolve the interpreter the same way `fermut run` does: explicit
    // `--python`, else the config's `python` (relative anchored at the config
    // base), else auto-discover a venv near the source root. `None` keeps the
    // bare-`pytest`-on-PATH path.
    let python = {
        let explicit = opts
            .python
            .clone()
            .or_else(|| loaded.file.python.clone())
            .map(|p| loaded.resolve_path(p));
        crate::util::venv::resolve_python(&source, explicit.as_deref())
    };
    // rstest keeps per-test contexts through its parallel merge, so the full
    // rebuild runs on its worker pool instead of one pytest process
    // (2.7× on a 569-file project, same contexts). Used whenever the
    // project's venv has it, whatever runs the mutants: pytest is usually the
    // better mutant runner, rstest the better coverage one.
    let chosen = opts.runner.or(loaded.file.coverage_runner);
    let auto = matches!(chosen, None | Some(crate::config::CoverageRunner::Auto));
    let rstest_found = loaded.file.runner == Some(crate::config::RunnerKind::Rstest)
        || (auto && rstest_beside(python.as_deref()) && !pre9_pytest(python.as_deref()));
    let exe = coverage_exe(chosen, rstest_found);
    Ok(Session {
        base_dir,
        source,
        tests,
        db_path,
        python,
        exe,
        // Replaced, not merged, as `fermut run --pytest-arg` does.
        extra: if opts.pytest_args.is_empty() {
            config_pytest_args(loaded)
        } else {
            opts.pytest_args.clone()
        },
        subprocess: opts.subprocess,
    })
}

/// Measure the whole suite into a new database. Returns whether it passed.
fn rebuild(s: &Session, current: &Fingerprints) -> Result<bool> {
    let ran_ok = s.run(&s.tests, false)?;
    // Only record the baseline if the suite actually passed. A failed full
    // run wrote partial coverage; saving the sidecar would mark it complete
    // and make the next `fermut coverage` skip as "up to date". Leaving no
    // sidecar keeps the run on the full-rebuild path until it goes green.
    if ran_ok {
        save_fingerprints(&s.db_path, current)?;
    } else {
        eprintln!(
            "warning: not writing the coverage fingerprint baseline because pytest \
             failed — the next `fermut coverage` will rebuild from scratch."
        );
    }
    Ok(ran_ok)
}

/// Re-measure what changed since `prior`, in place. Returns whether pytest
/// passed and what was done, or `None` when the database is up to date.
fn refresh(
    s: &Session,
    current: &Fingerprints,
    prior: &Fingerprints,
) -> Result<Option<(bool, Done)>> {
    let Some(plan) = plan_incremental(
        current,
        prior,
        &s.db_path,
        &s.base_dir,
        &s.tests,
        &collect(s)?,
    )?
    else {
        eprintln!(
            "{} is up to date (no test or source content changed since it was written). \
             Nothing to do.",
            shown(&s.db_path)
        );
        return Ok(None);
    };
    for notice in refresh_notices(&plan, &s.db_path) {
        eprintln!("{notice}");
    }
    let IncrementalPlan {
        deleted_tests,
        reimported,
        rerun,
        purge,
        ..
    } = plan;

    // Purge stale contexts for every file we're about to re-run (a modified test
    // covering fewer lines must not keep old bits) plus removed tests.
    let mut prefixes = purge;
    prefixes.extend(deleted_tests.iter().cloned());
    let purged = purge_contexts(&s.db_path, &prefixes)
        .with_context(|| format!("purging stale contexts from {}", s.db_path.display()))?;
    if let Some(notice) = purged_notice(purged) {
        eprintln!("{notice}");
    }

    // Import-time lines (module bodies, `def`/`class` headers) are recorded
    // under the shared empty `""` context, which no test-file purge reaches,
    // and `--cov-append` unions them. For a changed file that leaves its
    // pre-change line numbers marked executed forever. Drop that file's `""`
    // bits so the re-run rebuilds them — only for files the re-run will
    // re-import (changed tests, and changed sources with a re-run coverer);
    // purging anything else would lose its import-time coverage until `--full`.
    if !rerun.is_empty() {
        purge_import_time(&s.db_path, &reimported).with_context(|| {
            format!(
                "purging stale import-time coverage from {}",
                s.db_path.display()
            )
        })?;
    }

    // Drop `file` rows for sources that no longer exist. Runs after the coverer
    // query above (which reads those rows) and checks the filesystem rather
    // than the fingerprint diff, so deletions from before this existed heal too.
    let pruned_files = match prune_orphan_files(&s.db_path, &s.base_dir, &s.source)
        .with_context(|| format!("pruning removed source files from {}", s.db_path.display()))?
    {
        Prune::Pruned(paths) => {
            if let Some(notice) = pruned_notice(&paths, std::io::stdout().is_terminal()) {
                eprintln!("{notice}");
            }
            paths.len()
        }
        Prune::Skipped { missing, total } => {
            eprintln!(
                "warning: {missing} of {total} source file(s) recorded in {} are missing on \
                 disk — likely a coverage DB restored onto a different checkout root, not \
                 real deletions. Not pruning; run `fermut coverage --full` to rebuild.",
                shown(&s.db_path)
            );
            0
        }
    };

    // A deletions-only refresh has nothing to run: the purge already applied.
    let ran_ok = rerun.is_empty() || s.run(&rerun, true)?;

    // Advance the baseline only on success. A failed pytest already purged the
    // re-run files' contexts but did not re-add them; leaving the old sidecar in
    // place means the next `fermut coverage` re-detects the same changes and
    // retries, rather than treating the missing coverage as fresh.
    if ran_ok {
        save_fingerprints(&s.db_path, current)?;
    } else {
        eprintln!(
            "warning: not advancing the coverage fingerprint baseline because pytest \
             failed — the next `fermut coverage` will retry these files."
        );
    }
    let done = Done::Incremental {
        reran: rerun.len(),
        removed: deleted_tests.len(),
        pruned_files,
    };
    Ok(Some((ran_ok, done)))
}

/// What `pytest --collect-only` says about the suite now.
#[derive(Debug, Default)]
struct Collected {
    /// Test files that recorded ids pytest no longer collects, though the file
    /// itself didn't change.
    dead: Vec<String>,
    /// Base-dir-relative files pytest collects tests from; `None` when unknown.
    live: Option<std::collections::BTreeSet<String>>,
}

impl Collected {
    /// Whether pytest collects nothing at or below `path` (`--ignore`,
    /// `--deselect`, no tests left). Such a path must not be re-run: named on
    /// the command line it beats `--ignore`, so its tests would be recorded.
    fn leaves_out(&self, path: &Path, base_dir: &Path) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| !live.iter().any(|f| base_dir.join(f).starts_with(path)))
    }
}

/// Collect the suite and compare it with the recorded ids. Done on every
/// refresh: what changed them (a data file, an env var) leaves no trace in the
/// fingerprints.
fn collect(s: &Session) -> Result<Collected> {
    Ok(match s.collect_ids()? {
        Some(live) => {
            let (files, example) = files_with_dead_ids(&s.db_path, &live, &s.base_dir, &s.tests)
                .with_context(|| format!("reading test ids from {}", s.db_path.display()))?;
            if let Some(example) = example {
                eprintln!(
                    "{} test file(s) recorded ids pytest no longer collects (e.g. {example}); \
                     re-measuring them.",
                    files.len()
                );
            }
            let live: std::collections::BTreeSet<String> = live
                .iter()
                .map(|id| {
                    id.split_once("::")
                        .map_or(id.as_str(), |(f, _)| f)
                        .to_owned()
                })
                .filter(|f| s.base_dir.join(f).is_file())
                .collect();
            Collected {
                dead: files,
                // Ids relative to some other directory say nothing here.
                live: (!live.is_empty()).then_some(live),
            }
        }
        None => {
            eprintln!(
                "warning: `pytest --collect-only` failed, so recorded test ids that no longer \
                 exist can't be found; a mutant they cover may score `error`. Run \
                 `fermut coverage --full` if that happens."
            );
            Collected::default()
        }
    })
}

/// Why the whole suite is about to run. `turned_on`: `--subprocess` is new to
/// a DB measured without it. `other_source`: the source the DB was measured
/// over and the one asked for, when they differ. `unknown`: no usable sidecar.
fn rebuild_notice(
    db_path: &Path,
    forced: bool,
    turned_on: bool,
    other_source: Option<(&str, &str)>,
    unknown: bool,
) -> String {
    let db = shown(db_path);
    if forced {
        "Running full test suite under coverage…".into()
    } else if turned_on {
        format!("{db} was measured without --subprocess; rebuilding fully.")
    } else if let Some((recorded, now)) = other_source {
        format!("{db} was measured over {recorded}, not {now}; rebuilding fully.")
    } else if unknown && db_path.exists() {
        format!(
            "{db} has no current fermut fingerprint sidecar (missing, or written by \
             another fermut version); rebuilding fully to establish an incremental \
             baseline."
        )
    } else {
        "Running full test suite under coverage…".into()
    }
}

/// What an incremental refresh is about to do, one message per part.
fn refresh_notices(plan: &IncrementalPlan, db_path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    // A changed source that nothing in the DB covers re-runnably (covered
    // only by an untracked test — a root conftest, a test outside the tests
    // dir — or its coverers were deleted). We can't refresh that coverage
    // incrementally; the baseline still advances so the change isn't
    // re-detected forever. A pure deletion with no coverer is fine — its
    // rows are pruned later, nothing goes stale.
    let uncovered = plan
        .changed_sources
        .iter()
        .filter(|s| !plan.reimported.contains(*s))
        .count();
    if uncovered > 0 {
        out.push(format!(
            "warning: {uncovered} source file(s) changed but no re-runnable test covers \
             them in {} — their coverage may be stale. Run `fermut coverage --full` \
             to rebuild.",
            shown(db_path)
        ));
    }
    if !plan.tests_for_sources.is_empty() {
        out.push(format!(
            "{} changed or removed source file(s); re-measuring the {} \
             test file(s) that cover them.",
            plan.changed_sources.len() + plan.deleted_sources.len(),
            plan.tests_for_sources.len()
        ));
    }
    if !plan.rerun.is_empty() {
        let paths: String = plan
            .rerun
            .iter()
            .map(|f| format!("\n  {}", shown(f)))
            .collect();
        out.push(format!(
            "appending coverage for {} test path(s):{paths}",
            plan.rerun.len()
        ));
    }
    if !plan.deleted_tests.is_empty() {
        out.push(format!(
            "purging contexts for {} removed test file(s).",
            plan.deleted_tests.len()
        ));
    }
    out
}

fn purged_notice(purged: usize) -> Option<String> {
    (purged > 0).then(|| format!("Purged {purged} stale context(s)."))
}

/// The removed source files, listed unless a long list would fill a log.
fn pruned_notice(paths: &[String], terminal: bool) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let list: String = if paths.len() <= 10 || terminal {
        paths.iter().map(|p| format!("\n  {p}")).collect()
    } else {
        String::new()
    };
    Some(format!(
        "dropping {} removed source file(s):{list}",
        paths.len()
    ))
}

/// What an incremental refresh has to do, derived from the fingerprint diff and
/// the DB's recorded coverers. `None` from [`plan_incremental`] means nothing
/// changed.
#[derive(Debug)]
struct IncrementalPlan {
    /// Sources whose content is new or modified.
    changed_sources: Vec<String>,
    /// Test files in the baseline that no longer exist — their contexts are purged.
    deleted_tests: Vec<String>,
    /// Source files in the baseline that no longer exist — their `file` rows are
    /// pruned and their coverers re-run.
    deleted_sources: Vec<String>,
    /// Existing test files whose recorded contexts cover a changed or deleted
    /// source.
    tests_for_sources: Vec<PathBuf>,
    /// Changed files (base-dir-relative keys) the re-run is sure to import
    /// again: every changed test, plus each changed source with at least one
    /// existing coverer in `rerun`. Their stale import-time bits get purged.
    reimported: Vec<String>,
    /// Deduplicated, existing test files and directories to re-run under
    /// `--cov-append`.
    rerun: Vec<PathBuf>,
    /// Base-dir-relative test files whose contexts the re-run replaces.
    purge: Vec<String>,
}

/// Diff `current` against `prior` and work out which tests to re-measure.
///
/// Content diffs: changed tests re-run because the test changed; changed
/// sources matter because any test covering them now has a stale line mapping;
/// deleted tests must have their contexts purged so a removed test stops
/// marking lines covered; deleted sources must leave the DB, and the tests that
/// covered them re-run — after a move they most likely exercise the module's
/// new path, which otherwise would have no coverage until `--full`.
///
/// `collected.dead` files re-run like changed tests. A path pytest collects
/// nothing from only has its contexts purged.
///
/// Must run before [`prune_orphan_files`]: the coverer query reads the very
/// `file` rows the prune deletes.
fn plan_incremental(
    current: &Fingerprints,
    prior: &Fingerprints,
    db_path: &Path,
    base_dir: &Path,
    tests: &[PathBuf],
    collected: &Collected,
) -> Result<Option<IncrementalPlan>> {
    let mut changed_tests = changed_paths(&current.tests, &prior.tests, base_dir);
    for f in &collected.dead {
        let path = base_dir.join(f);
        if !changed_tests.contains(&path) {
            changed_tests.push(path);
        }
    }
    let changed_sources = changed_keys(&current.sources, &prior.sources);
    let deleted_tests = deleted_keys(&current.tests, &prior.tests);
    let deleted_sources = deleted_keys(&current.sources, &prior.sources);

    // Genuinely nothing changed → done. Gate on the raw diffs, not on `rerun`:
    // a changed source with no re-runnable coverer leaves `rerun` empty but is
    // NOT "up to date" — the caller still advances the baseline so we don't
    // re-detect it every run. Same for a deletion-only change, which still has
    // rows to prune.
    if changed_tests.is_empty()
        && changed_sources.is_empty()
        && deleted_tests.is_empty()
        && deleted_sources.is_empty()
    {
        return Ok(None);
    }

    // Tests whose recorded contexts cover a changed or deleted source file —
    // re-run so their line mapping is rebuilt against the new source tree. This
    // is the source-awareness that makes the incremental DB safe for `--since`.
    //
    // Filtered to paths that still exist: the DB may list a test deleted in this
    // same change, and handing a missing path to pytest aborts collection (its
    // stale contexts are purged via `deleted_tests`). Filtering here keeps the
    // re-measure count accurate for the message too.
    //
    // Changed sources are queried one at a time so we know which of them the
    // re-run is guaranteed to import (see `IncrementalPlan::reimported`).
    let coverers = |srcs: &[String]| -> Result<Vec<PathBuf>> {
        if srcs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(tests_covering_sources(db_path, srcs)
            .with_context(|| format!("querying {} for source coverage", db_path.display()))?
            .into_iter()
            .map(|rel| base_dir.join(rel))
            .filter(|f| f.exists() && !collected.leaves_out(f, base_dir))
            .collect())
    };
    let mut tests_for_sources = std::collections::BTreeSet::<PathBuf>::new();
    let mut reimported: Vec<String> = changed_keys(&current.tests, &prior.tests);
    for src in &changed_sources {
        let found = coverers(std::slice::from_ref(src))?;
        if !found.is_empty() {
            reimported.push(src.clone());
            tests_for_sources.extend(found);
        }
    }
    tests_for_sources.extend(coverers(&deleted_sources)?);
    let tests_for_sources: Vec<PathBuf> = tests_for_sources.into_iter().collect();

    // A changed or removed support file under the tests tree holds no tests of
    // its own: pytest collects nothing from it and exits 5. Re-run what it
    // affects instead, scoped like `test_tree`: a `conftest.py` its directory,
    // any other module (a helper some unknown tests import) every tests path.
    let mut dirs = std::collections::BTreeSet::<PathBuf>::new();
    let mut test_files: Vec<PathBuf> = Vec::new();
    for f in changed_tests.into_iter().chain(
        deleted_keys(&current.tests, &prior.tests)
            .into_iter()
            .map(|k| base_dir.join(k)),
    ) {
        if crate::test_tree::is_test_module(&f) {
            test_files.push(f);
        } else if crate::test_tree::is_conftest(&f) {
            dirs.extend(f.parent().map(Path::to_path_buf));
        } else {
            for t in tests {
                if t.is_file() {
                    test_files.push(t.clone());
                } else {
                    dirs.insert(t.clone());
                }
            }
        }
    }
    let dirs: Vec<PathBuf> = dirs
        .iter()
        .filter(|d| d.is_dir() && !dirs.iter().any(|o| o != *d && d.starts_with(o)))
        .cloned()
        .collect();

    // Union the re-run sets by base-dir-relative key, skipping any path that no
    // longer exists on disk (see above) or that a re-run directory already holds.
    let mut rerun: Vec<PathBuf> = dirs
        .iter()
        .filter(|d| !collected.leaves_out(d, base_dir))
        .cloned()
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for f in test_files.iter().chain(tests_for_sources.iter()) {
        if !f.exists() || dirs.iter().any(|d| f.starts_with(d)) {
            continue;
        }
        if let Some(key) =
            rel_to(f, base_dir).and_then(|p| p.to_str().map(|s| s.replace('\\', "/")))
        {
            if seen.insert(key) && !collected.leaves_out(f, base_dir) {
                rerun.push(f.clone());
            }
        }
    }
    // Contexts are keyed by test file, so a re-run directory purges every
    // tracked file under it.
    let mut purge: Vec<String> = seen.into_iter().collect();
    purge.extend(
        current
            .tests
            .keys()
            .filter(|k| dirs.iter().any(|d| base_dir.join(k).starts_with(d)))
            .cloned(),
    );

    Ok(Some(IncrementalPlan {
        changed_sources,
        deleted_tests,
        deleted_sources,
        tests_for_sources,
        reimported,
        rerun,
        purge,
    }))
}

/// Base-dir-relative test files under `tests` that still exist but recorded a
/// node id `live` no longer holds. A parametrize id built from data (a glob of
/// YAML files, an enumerated list) changes while the test file doesn't, so the
/// fingerprints never flag it, and selecting the dead id makes pytest exit 4
/// (`not found`), which scores the mutant `error`. Re-running the file
/// replaces its contexts with the ids pytest collects now.
fn files_with_dead_ids(
    db_path: &Path,
    live: &std::collections::BTreeSet<String>,
    base_dir: &Path,
    tests: &[PathBuf],
) -> Result<(Vec<String>, Option<String>)> {
    let contexts = crate::coverage::db::contexts(db_path)?;
    let mut files = std::collections::BTreeSet::new();
    let mut example = None;
    for ctx in &contexts {
        // `<nodeid>|<phase>`; a parametrize id may itself hold `|`.
        let id = ctx.rsplit_once('|').map_or(ctx.as_str(), |(id, _)| id);
        let Some((file, _)) = id.split_once("::") else {
            continue; // `<module>|collect` or the shared `""`
        };
        let path = base_dir.join(file);
        if live.contains(id) || !tests.iter().any(|t| path.starts_with(t)) || !path.is_file() {
            continue;
        }
        example.get_or_insert_with(|| id.to_owned());
        files.insert(file.to_owned());
    }
    Ok((files.into_iter().collect(), example))
}

/// What a `fermut coverage` invocation did, for the summary line.
enum Done {
    /// A full-suite (re)build wrote the whole database.
    Full,
    /// An incremental refresh re-ran `reran` test files, dropped `removed`
    /// deleted test files' contexts and `pruned_files` deleted source files
    /// from the database.
    Incremental {
        reran: usize,
        removed: usize,
        pruned_files: usize,
    },
}

/// Print a short "what now" footer: what was done, and how `fermut run` gets
/// the database.
fn report_done(loaded: &LoadedConfig, s: &Session, done: Done) {
    let wired = loaded.file.coverage.clone().map(|p| loaded.resolve_path(p));
    eprintln!("\n{}", done_notice(&s.db_path, &done));
    eprintln!(
        "{}",
        use_notice(&s.db_path, wired.as_deref(), &s.base_dir, &loaded.base_dir)
    );
}

/// `fermut run` finds the database on its own when the config names it, or when
/// the config names none and it is the project root's `.coverage`. Don't suggest
/// `--coverage` there: a file passed by flag is never refreshed.
fn use_notice(
    db_path: &Path,
    wired: Option<&Path>,
    project_root: &Path,
    config_dir: &Path,
) -> String {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let default_db = project_root.join(".coverage");
    if canon(wired.unwrap_or(&default_db)) == canon(db_path) {
        return "`fermut run` will use it.".to_owned();
    }
    // The config resolves paths from its own directory. Forward slashes, since
    // a Windows `\` starts an escape in a TOML string.
    let config_value = display_rel(db_path, config_dir).replace(std::path::MAIN_SEPARATOR, "/");
    format!(
        "To use it, run `fermut run --coverage {}` \
         (or set `coverage = \"{}\"` in your fermut config so it's automatic).",
        shown(db_path),
        config_value
    )
}

fn done_notice(db_path: &Path, done: &Done) -> String {
    let Done::Incremental {
        reran,
        removed,
        pruned_files,
    } = done
    else {
        return format!("Wrote {}.", shown(db_path));
    };
    let parts: Vec<String> = [
        (reran, "re-ran", "test"),
        (removed, "dropped", "removed test"),
        (pruned_files, "dropped", "removed source"),
    ]
    .into_iter()
    .filter(|(n, ..)| **n > 0)
    .map(|(n, did, what)| format!("{did} {n} {what} file(s)"))
    .collect();
    if parts.is_empty() {
        // Source changed but no coverer was re-runnable (see
        // [`refresh_notices`]); the baseline advanced but the DB is otherwise
        // unchanged.
        "Coverage baseline updated (nothing to re-run).".into()
    } else {
        format!("Refreshed coverage — {}.", parts.join(", "))
    }
}

/// Display `path` relative to `base` when possible, else as given.
/// `path` as the user should type it: relative to their cwd when under it.
fn shown(path: &Path) -> String {
    std::env::current_dir().map_or_else(
        |_| path.display().to_string(),
        |cwd| display_rel(path, &cwd),
    )
}

fn display_rel(path: &Path, base: &Path) -> String {
    rel_to(path, base)
        .unwrap_or_else(|| path.to_path_buf())
        .display()
        .to_string()
}

#[cfg(test)]
mod tests;

#[derive(clap::Args, Debug)]
pub(crate) struct CoverageArgs {
    /// Where to start project-root discovery. Defaults to cwd.
    #[arg(default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Measured source root (`--cov=<this>`). Defaults to the configured
    /// `source_root`, else the project root.
    #[arg(long)]
    pub(crate) source: Option<std::path::PathBuf>,

    /// Tests location. Defaults to the configured `tests`, else `<source>/tests`.
    /// Repeat for several.
    #[arg(long, value_name = "PATH")]
    pub(crate) tests: Vec<std::path::PathBuf>,

    /// Re-run the full suite even when an up-to-date `.coverage` exists.
    #[arg(long)]
    pub(crate) full: bool,

    /// Database output path. Defaults to `<project>/.coverage`.
    #[arg(long)]
    pub(crate) output: Option<std::path::PathBuf>,

    /// What to measure with: `auto` (default) uses rstest when the project's
    /// venv has it, else pytest. Overrides `coverage_runner`.
    #[arg(long, value_enum)]
    pub(crate) runner: Option<crate::config::CoverageRunner>,

    /// Python interpreter (path) or virtualenv (dir) to run pytest with,
    /// same as `fermut run --python`. Lets coverage generation work
    /// without `pytest` on PATH. Auto-discovers a venv when omitted.
    #[arg(long, value_name = "PATH")]
    pub(crate) python: Option<std::path::PathBuf>,

    /// Extra arguments forwarded to pytest, in place of the configured
    /// `pytest_args`. Repeatable.
    #[arg(long = "pytest-arg", value_name = "ARG")]
    pub(crate) pytest_args: Vec<String>,

    /// Credit lines run by a test's child Python processes to that test, so
    /// tests that drive the code through a subprocess are selected. Off by
    /// default: on suites with many such tests each mutant runs far more
    /// tests. Kept by later refreshes until a `--full` rebuild without it.
    #[arg(long)]
    pub(crate) subprocess: bool,
}
