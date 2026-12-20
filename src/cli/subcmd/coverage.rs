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
//! [`crate::filter::coverage`]), so there is no `coverage json` export step.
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

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::loader::LoadedConfig;
use crate::filter::coverage::has_table;

/// Current fingerprint-sidecar schema version. `load_fingerprints` rejects any
/// sidecar not stamped with exactly this value, so bumping it here genuinely
/// forces a full rebuild after a format change (an older/newer sidecar is
/// discarded rather than deserialized into incompatible semantics).
///
/// v2: import-time lines are recorded under `<test module>|collect` instead of
/// `""`; the rebuild gives an existing DB those contexts.
/// v3: recorded with a core that keeps per-test contexts (see
/// [`set_coverage_core`]). A v2 DB built on Python 3.14 credits each line to
/// only the first test that ran it, so it must be rebuilt, not trusted.
const CURRENT_FP_V: u32 = 3;

/// Content fingerprints of the test AND source trees, stored beside the
/// `.coverage` DB so the incremental refresh can tell what actually changed by
/// **content** — not mtime (useless in CI, where every checkout rewrites it) —
/// and re-measure exactly the tests whose recorded coverage a change
/// invalidated.
///
/// Two kinds of change invalidate a test's recorded coverage:
///
/// 1. the **test** itself changed — re-run that test file;
/// 2. a **source** file it covers changed — the recorded line→test mapping is
///    now stale (added/shifted lines), so re-run every test whose contexts
///    touched that source file. Tracking source hashes is what makes the
///    incremental DB safe for a diff-scoped `fermut run` (`--since`), whose
///    mutants sit on exactly those changed source lines.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Fingerprints {
    /// Schema version. Always written as [`CURRENT_FP_V`]; a sidecar carrying
    /// any other value is discarded on load, triggering a full rebuild.
    v: u32,
    /// base-dir-relative test-file path (forward slashes) → hex sha256.
    #[serde(default)]
    tests: BTreeMap<String, String>,
    /// base-dir-relative source-file path (forward slashes) → hex sha256.
    #[serde(default)]
    sources: BTreeMap<String, String>,
    /// The source tree the DB measures (`--cov`), base-dir-relative with
    /// forward slashes (`.` for the base dir), or absolute outside it. A
    /// refresh must measure the same tree: a narrower one re-runs tests
    /// whose new contexts miss every other file. `None` from older fermut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// Built with `--subprocess`: lines a test's child processes run are
    /// credited to that test. Later refreshes keep measuring that way, so
    /// the re-run tests match the rest of the DB.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    subprocess: bool,
}

/// What a [`coverage`] call left behind: the database path, and whether pytest
/// passed (a failed run leaves partial coverage and doesn't advance the
/// baseline). The CLI only warns on failure; `fermut_coverage` reports it.
pub(crate) struct Refreshed {
    pub(crate) path: PathBuf,
    pub(crate) passed: bool,
}

pub(crate) fn coverage(opts: CoverageArgs) -> Result<Refreshed> {
    let loaded = LoadedConfig::load(&opts.path)?;
    let base_dir = loaded.base_dir.clone();

    // CLI paths are relative to the user's cwd; pytest runs elsewhere.
    let absolute = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
    let source = opts
        .source
        .map(absolute)
        .or_else(|| {
            loaded
                .file
                .source_root
                .clone()
                .map(|p| loaded.resolve_path(p))
        })
        .unwrap_or_else(|| base_dir.clone());
    // Run pytest where `fermut run` does, the project root above the source,
    // so recorded node ids, the default DB location and the sidecar keys are
    // the ones `run` looks for. The config's directory can be an ancestor (a
    // monorepo root config) or, with no config, the PATH argument itself.
    let base_dir = crate::runner::find_project_root(&source).unwrap_or(base_dir);

    let tests = opts
        .tests
        .map(absolute)
        .or_else(|| loaded.file.tests.clone().map(|p| loaded.resolve_path(p)))
        .unwrap_or_else(|| crate::config::default_tests_dir(&source));

    // Absolute: pytest runs from `base_dir`, not our cwd, and gets this path
    // via `COVERAGE_FILE`, so a relative `--output` would resolve differently
    // for the two of us.
    let db_path = opts
        .output
        .clone()
        .map(|p| std::path::absolute(&p).unwrap_or(p))
        .unwrap_or_else(|| base_dir.join(".coverage"));

    // Resolve the interpreter the same way `fermut run` does: explicit
    // `--python`, else the config's `python` (relative anchored at the config
    // base), else auto-discover a
    // venv near the source root. `None` keeps the bare-`pytest`-on-PATH path.
    let python = {
        let explicit = opts
            .python
            .clone()
            .or_else(|| loaded.file.python.clone())
            .map(|p| loaded.resolve_path(p));
        crate::runner::resolve_python(&source, explicit.as_deref())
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
    eprintln!("Measuring coverage with {exe}.");

    // pytest-cov takes `--cov=<path-or-module>`; a path relative to the run
    // dir keeps recorded file keys short and stable. Fall back to the
    // absolute path when source lives outside the project root. An empty
    // relative path (source IS the project root) must become `.` — pytest-cov
    // treats `--cov=` with an empty value as "measure nothing".
    let cov_target = match rel_to(&source, &base_dir) {
        Some(p) if p.as_os_str().is_empty() => PathBuf::from("."),
        Some(p) => p,
        None => source.clone(),
    };

    let mut current = current_fingerprints(&tests, &source, &base_dir);
    let prior = load_fingerprints(&db_path);
    // `--subprocess` sticks: a refresh of a DB built with it measures children
    // too, until a `--full` rebuild without it. Turning it on needs a rebuild,
    // or the tests not re-run would keep no child lines.
    let recorded_subprocess = prior.as_ref().is_some_and(|p| p.subprocess);
    current.subprocess = opts.subprocess || (recorded_subprocess && !opts.full);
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
    let full =
        opts.full || !db_path.exists() || prior.is_none() || other_source.is_some() || turned_on;
    if full {
        if turned_on && prior.is_some() && !opts.full {
            eprintln!(
                "{} was measured without --subprocess; rebuilding fully.",
                shown(&db_path)
            );
        } else if let (Some(recorded), false) = (other_source, opts.full) {
            eprintln!(
                "{} was measured over {recorded}, not {}; rebuilding fully.",
                shown(&db_path),
                current.source.as_deref().unwrap_or("?")
            );
        } else if db_path.exists() && prior.is_none() && !opts.full {
            eprintln!(
                "{} has no current fermut fingerprint sidecar (missing, or written by \
                 another fermut version); rebuilding fully to establish an incremental \
                 baseline.",
                shown(&db_path)
            );
        } else {
            eprintln!("Running full test suite under coverage…");
        }
        let ran_ok = run_pytest(
            &base_dir,
            &cov_target,
            &db_path,
            std::slice::from_ref(&tests),
            false,
            &opts.pytest_args,
            python.as_deref(),
            exe,
            current.subprocess,
        )?;
        // Only record the baseline if the suite actually passed. A failed full
        // run wrote partial coverage; saving the sidecar would mark it complete
        // and make the next `fermut coverage` skip as "up to date". Leaving no
        // sidecar keeps the run on the full-rebuild path until it goes green.
        if ran_ok {
            save_fingerprints(&db_path, &current)?;
        } else {
            eprintln!(
                "warning: not writing the coverage fingerprint baseline because pytest \
                 failed — the next `fermut coverage` will rebuild from scratch."
            );
        }
        report_done(&loaded, &db_path, Done::Full);
        return Ok(Refreshed {
            path: db_path,
            passed: ran_ok,
        });
    }
    let prior = prior.unwrap_or_default();

    // Recorded ids pytest no longer collects, whose test file didn't change.
    // Checked on every refresh: what changed them (a data file, an env var)
    // leaves no trace in the fingerprints.
    let dead = match collect_ids(&base_dir, &tests, &opts.pytest_args, python.as_deref(), exe)? {
        Some(live) => {
            let (files, example) = files_with_dead_ids(&db_path, &live, &base_dir, &tests)
                .with_context(|| format!("reading test ids from {}", db_path.display()))?;
            if let Some(example) = example {
                eprintln!(
                    "{} test file(s) recorded ids pytest no longer collects (e.g. {example}); \
                     re-measuring them.",
                    files.len()
                );
            }
            files
        }
        None => {
            eprintln!(
                "warning: `pytest --collect-only` failed, so recorded test ids that no longer \
                 exist can't be found; a mutant they cover may score `error`. Run \
                 `fermut coverage --full` if that happens."
            );
            Vec::new()
        }
    };

    let Some(plan) = plan_incremental(&current, &prior, &db_path, &base_dir, &tests, &dead)? else {
        eprintln!(
            "{} is up to date (no test or source content changed since it was written). \
             Nothing to do.",
            shown(&db_path)
        );
        return Ok(Refreshed {
            path: db_path,
            passed: true,
        });
    };
    let IncrementalPlan {
        changed_sources,
        deleted_tests,
        deleted_sources,
        tests_for_sources,
        reimported,
        rerun,
        purge,
    } = plan;

    let touched_sources = changed_sources.len() + deleted_sources.len();
    if touched_sources > 0 {
        // A changed source that nothing in the DB covers re-runnably (covered
        // only by an untracked test — a root conftest, a test outside the tests
        // dir — or its coverers were deleted). We can't refresh that coverage
        // incrementally; the baseline still advances so the change isn't
        // re-detected forever. A pure deletion with no coverer is fine — its
        // rows are pruned below, nothing goes stale.
        let uncovered = changed_sources
            .iter()
            .filter(|s| !reimported.contains(*s))
            .count();
        if uncovered > 0 {
            eprintln!(
                "warning: {uncovered} source file(s) changed but no re-runnable test covers \
                 them in {} — their coverage may be stale. Run `fermut coverage --full` \
                 to rebuild.",
                shown(&db_path)
            );
        }
        if !tests_for_sources.is_empty() {
            eprintln!(
                "{touched_sources} changed or removed source file(s); re-measuring the {} \
                 test file(s) that cover them.",
                tests_for_sources.len()
            );
        }
    }
    if !rerun.is_empty() {
        eprintln!("appending coverage for {} test path(s):", rerun.len());
        for f in &rerun {
            eprintln!("  {}", shown(f));
        }
    }
    if !deleted_tests.is_empty() {
        eprintln!(
            "purging contexts for {} removed test file(s).",
            deleted_tests.len()
        );
    }

    // Purge stale contexts for every file we're about to re-run (a modified test
    // covering fewer lines must not keep old bits) plus removed tests.
    let mut prefixes = purge;
    prefixes.extend(deleted_tests.iter().cloned());
    let purged = purge_contexts(&db_path, &prefixes)
        .with_context(|| format!("purging stale contexts from {}", db_path.display()))?;
    if purged > 0 {
        eprintln!("Purged {purged} stale context(s).");
    }

    // Import-time lines (module bodies, `def`/`class` headers) are recorded
    // under the shared empty `""` context, which no test-file purge reaches,
    // and `--cov-append` unions them. For a changed file that leaves its
    // pre-change line numbers marked executed forever. Drop that file's `""`
    // bits so the re-run rebuilds them — only for files the re-run will
    // re-import (changed tests, and changed sources with a re-run coverer);
    // purging anything else would lose its import-time coverage until `--full`.
    if !rerun.is_empty() {
        purge_import_time(&db_path, &reimported).with_context(|| {
            format!(
                "purging stale import-time coverage from {}",
                db_path.display()
            )
        })?;
    }

    // Drop `file` rows for sources that no longer exist. Runs after the coverer
    // query above (which reads those rows) and checks the filesystem rather
    // than the fingerprint diff, so deletions from before this existed heal too.
    let pruned_files = match prune_orphan_files(&db_path, &base_dir, &source)
        .with_context(|| format!("pruning removed source files from {}", db_path.display()))?
    {
        Prune::Pruned(paths) => {
            if !paths.is_empty() {
                eprintln!("dropping {} removed source file(s):", paths.len());
                if paths.len() <= 10 || std::io::stdout().is_terminal() {
                    for p in &paths {
                        eprintln!("  {p}");
                    }
                }
            }
            paths.len()
        }
        Prune::Skipped { missing, total } => {
            eprintln!(
                "warning: {missing} of {total} source file(s) recorded in {} are missing on \
                 disk — likely a coverage DB restored onto a different checkout root, not \
                 real deletions. Not pruning; run `fermut coverage --full` to rebuild.",
                shown(&db_path)
            );
            0
        }
    };

    let ran_ok = if rerun.is_empty() {
        true // deletions-only refresh: nothing to run, purge already applied
    } else {
        run_pytest(
            &base_dir,
            &cov_target,
            &db_path,
            &rerun,
            true,
            &opts.pytest_args,
            python.as_deref(),
            exe,
            current.subprocess,
        )?
    };

    // Advance the baseline only on success. A failed pytest already purged the
    // re-run files' contexts but did not re-add them; leaving the old sidecar in
    // place means the next `fermut coverage` re-detects the same changes and
    // retries, rather than treating the missing coverage as fresh.
    if ran_ok {
        save_fingerprints(&db_path, &current)?;
    } else {
        eprintln!(
            "warning: not advancing the coverage fingerprint baseline because pytest \
             failed — the next `fermut coverage` will retry these files."
        );
    }
    report_done(
        &loaded,
        &db_path,
        Done::Incremental {
            reran: rerun.len(),
            removed: deleted_tests.len(),
            pruned_files,
        },
    );
    Ok(Refreshed {
        path: db_path,
        passed: ran_ok,
    })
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
/// `dead_id_files` (from [`files_with_dead_ids`]) re-run like changed tests.
///
/// Must run before [`prune_orphan_files`]: the coverer query reads the very
/// `file` rows the prune deletes.
fn plan_incremental(
    current: &Fingerprints,
    prior: &Fingerprints,
    db_path: &Path,
    base_dir: &Path,
    tests: &Path,
    dead_id_files: &[String],
) -> Result<Option<IncrementalPlan>> {
    let mut changed_tests = changed_paths(&current.tests, &prior.tests, base_dir);
    for f in dead_id_files {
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
            .filter(|f| f.exists())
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
    // any other module (a helper some unknown tests import) the whole tree.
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
            dirs.insert(tests.to_path_buf());
        }
    }
    let dirs: Vec<PathBuf> = dirs
        .iter()
        .filter(|d| d.is_dir() && !dirs.iter().any(|o| o != *d && d.starts_with(o)))
        .cloned()
        .collect();

    // Union the re-run sets by base-dir-relative key, skipping any path that no
    // longer exists on disk (see above) or that a re-run directory already holds.
    let mut rerun: Vec<PathBuf> = dirs.clone();
    let mut seen = std::collections::BTreeSet::new();
    for f in test_files.iter().chain(tests_for_sources.iter()) {
        if !f.exists() || dirs.iter().any(|d| f.starts_with(d)) {
            continue;
        }
        if let Some(key) =
            rel_to(f, base_dir).and_then(|p| p.to_str().map(|s| s.replace('\\', "/")))
        {
            if seen.insert(key) {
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

/// Sidecar path: the DB path with `.fermut-fingerprints.json` appended, so a
/// cache that captures the `.coverage` DB captures its baseline too.
/// Pick a coverage.py core that records per-test contexts.
///
/// On CPython >= 3.14 coverage.py defaults to `core=sysmon`, which doesn't
/// support dynamic contexts. It only falls back when its config asks for them;
/// pytest-cov's `--cov-context=test` switches contexts through the API instead,
/// so coverage.py keeps sysmon and credits each line to the first test that
/// ran it (warning `no-sysmon-context`). Fewer covering tests per line means
/// the real killer may never be selected: false survivors.
///
/// `current` is the caller's `COVERAGE_CORE`. Unset → `ctrace` (the default
/// before 3.14; coverage.py falls back to `pytrace` itself where the C tracer
/// is missing). Set → respected, with a warning for `sysmon`.
fn set_coverage_core(cmd: &mut Command, current: Option<&std::ffi::OsStr>) {
    match current {
        None => {
            cmd.env("COVERAGE_CORE", "ctrace");
        }
        Some(core) if core == "sysmon" => eprintln!(
            "warning: COVERAGE_CORE=sysmon records only the first test that runs each \
             line, so per-test coverage will be incomplete and mutants may survive \
             tests that would kill them. Unset it (fermut then uses ctrace) or set \
             COVERAGE_CORE=ctrace."
        ),
        Some(_) => {}
    }
}

fn fingerprints_path(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push(".fermut-fingerprints.json");
    PathBuf::from(s)
}

fn load_fingerprints(db_path: &Path) -> Option<Fingerprints> {
    let raw = std::fs::read_to_string(fingerprints_path(db_path)).ok()?;
    let fp: Fingerprints = serde_json::from_str(&raw).ok()?;
    // A different schema version means the stored maps may not mean what this
    // binary expects — discard it (→ full rebuild) rather than act on it.
    if fp.v != CURRENT_FP_V {
        return None;
    }
    Some(fp)
}

/// Content-based freshness of `db_path`, read from its fingerprint sidecar —
/// the check `fermut run` uses instead of mtime, so a checkout that restores
/// identical bytes isn't stale. `None`: no sidecar, or one sharing no test
/// path with the current tree (tests outside `tests`, or recorded against
/// another base dir), so content can't vouch for it; the caller falls back to
/// mtime. `Some(None)`: every tracked file matches.
/// `Some(Some(path))`: one changed, added or removed file, for the message —
/// or the sidecar itself when it is from another schema version.
pub(crate) fn content_staleness(
    db_path: &Path,
    source: &Path,
    tests: &Path,
    base_dir: &Path,
) -> Option<Option<PathBuf>> {
    let Some(prior) = load_fingerprints(db_path) else {
        // A sidecar fermut wrote under another schema (say v2, which on Python
        // 3.14 lost per-test contexts) means the DB is ours but can't be
        // trusted: stale, so auto mode rebuilds it. With no sidecar at all
        // (a bare pytest-cov DB) the caller falls back to mtime as before.
        return fingerprints_path(db_path)
            .exists()
            .then(|| Some(fingerprints_path(db_path)));
    };
    let current = current_fingerprints(tests, source, base_dir);
    if !prior.tests.keys().any(|k| current.tests.contains_key(k)) {
        return None;
    }
    let changed = changed_keys(&current.tests, &prior.tests)
        .into_iter()
        .chain(changed_keys(&current.sources, &prior.sources))
        .chain(deleted_keys(&current.tests, &prior.tests))
        .chain(deleted_keys(&current.sources, &prior.sources))
        .next();
    Some(changed.map(|k| base_dir.join(k)))
}

fn save_fingerprints(db_path: &Path, fp: &Fingerprints) -> Result<()> {
    let path = fingerprints_path(db_path);
    let raw = serde_json::to_string_pretty(fp).context("serializing coverage fingerprints")?;
    std::fs::write(&path, raw).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Record the current trees as `db_path`'s baseline, as a passing `fermut
/// coverage` would.
#[cfg(test)]
pub(crate) fn seed_fingerprints(db_path: &Path, tests: &Path, source: &Path, base_dir: &Path) {
    save_fingerprints(db_path, &current_fingerprints(tests, source, base_dir)).unwrap();
}

/// Content fingerprints of both trees, keyed by base-dir-relative path with
/// forward slashes (matching purge prefixes and recorded pytest node ids).
fn current_fingerprints(tests: &Path, source: &Path, base_dir: &Path) -> Fingerprints {
    let tests_fp = fingerprint_tree(tests, base_dir);
    let mut sources = fingerprint_tree(source, base_dir);
    // When the tests tree lives under the source tree (e.g. source_root ".",
    // tests "tests"), a test file is walked by both. It is a test — keep it only
    // in `tests`, so it isn't double-counted as a "changed source" and doesn't
    // fire a spurious source-coverage query.
    sources.retain(|k, _| !tests_fp.contains_key(k));
    Fingerprints {
        v: CURRENT_FP_V,
        tests: tests_fp,
        sources,
        source: Some(source_key(source, base_dir)),
        subprocess: false,
    }
}

/// `source` as [`Fingerprints::source`] records it.
fn source_key(source: &Path, base_dir: &Path) -> String {
    match rel_to(source, base_dir) {
        Some(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Some(rel) => rel.to_string_lossy().replace('\\', "/"),
        None => source.to_string_lossy().into_owned(),
    }
}

/// The source tree `db_path` was measured with, from its sidecar. `None`
/// without a current sidecar or one from a fermut that didn't record it.
pub(crate) fn recorded_source(db_path: &Path, base_dir: &Path) -> Option<PathBuf> {
    let key = load_fingerprints(db_path)?.source?;
    Some(if key == "." {
        base_dir.to_path_buf()
    } else {
        base_dir.join(key)
    })
}

/// Hash every `.py` file under `dir`, keyed by base-dir-relative forward-slash
/// path. Uses the gitignore-aware walker (same as the engine's test-suite
/// fingerprint): a `source_root` of `.` must not drag in `.venv`/site-packages
/// or `__pycache__` — those are gitignored/pruned, never part of the run.
fn fingerprint_tree(dir: &Path, base_dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return out;
    }
    let walker = ignore::WalkBuilder::new(dir)
        .hidden(false) // .gitignore handles `.venv`; keep non-ignored dotfiles
        .git_ignore(true)
        .git_global(false)
        .require_git(false)
        .parents(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            let name = entry.file_name().to_str();
            !(is_dir && name.is_some_and(crate::util::is_pruned_dir_name))
        })
        .build();
    for entry in walker.flatten() {
        let p = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if p.extension().and_then(|e| e.to_str()) != Some("py") {
            continue;
        }
        let Ok(bytes) = std::fs::read(p) else {
            continue;
        };
        let Some(rel) = rel_to(p, base_dir) else {
            continue;
        };
        let key = rel.to_string_lossy().replace('\\', "/");
        let mut h = Sha256::new();
        h.update(&bytes);
        out.insert(key, hex::encode(h.finalize()));
    }
    out
}

/// Keys whose value differs between `current` and `prior` (new or modified).
fn changed_keys(
    current: &BTreeMap<String, String>,
    prior: &BTreeMap<String, String>,
) -> Vec<String> {
    current
        .iter()
        .filter(|(k, v)| prior.get(*k) != Some(*v))
        .map(|(k, _)| k.clone())
        .collect()
}

/// Keys present in `prior` but gone from `current` (deleted files).
fn deleted_keys(
    current: &BTreeMap<String, String>,
    prior: &BTreeMap<String, String>,
) -> Vec<String> {
    prior
        .keys()
        .filter(|k| !current.contains_key(*k))
        .cloned()
        .collect()
}

/// Like [`changed_keys`] but resolves each changed key back to an absolute path
/// under `base_dir` (for handing to pytest).
fn changed_paths(
    current: &BTreeMap<String, String>,
    prior: &BTreeMap<String, String>,
    base_dir: &Path,
) -> Vec<PathBuf> {
    changed_keys(current, prior)
        .into_iter()
        .map(|k| base_dir.join(k))
        .collect()
}

/// Distinct test files whose recorded contexts cover any of `source_rels`
/// (base-dir-relative, forward-slash source paths), returned as base-dir-relative
/// paths. This is the DB half of source-aware invalidation: a changed source
/// file's mutants need fresh line→test mapping, which only re-running its
/// covering tests produces.
///
/// coverage.py stores source paths absolute or relative depending on
/// `relative_files`, so each is matched by exact or path-suffix equality. A
/// context node id is `<file>::<test>|<phase>`; the file part is the test file
/// to re-run.
fn tests_covering_sources(db_path: &Path, source_rels: &[String]) -> Result<Vec<PathBuf>> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("opening coverage database")?;
    // Branch coverage records `arc` rows instead of `line_bits`; a context
    // covers the file if it has either.
    let data = if has_table(&conn, "arc")? {
        "(SELECT file_id, context_id FROM line_bits \
          UNION SELECT file_id, context_id FROM arc)"
    } else {
        "line_bits"
    };
    let mut test_files = std::collections::BTreeSet::<String>::new();
    for src in source_rels {
        let suffix = like_suffix(src);
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT c.context \
             FROM {data} lb \
             JOIN context c ON c.id = lb.context_id \
             WHERE lb.file_id IN ({FILE_IDS_MATCHING})"
        ))?;
        let rows = stmt.query_map((src, &suffix), |r| r.get::<_, String>(0))?;
        for ctx in rows.filter_map(|r| r.ok()) {
            // `<file>::<test>|<phase>` → `<file>`; also handles a context with
            // no `::` (module-level) by stripping the trailing `|<phase>`.
            let file = ctx
                .split("::")
                .next()
                .unwrap_or(&ctx)
                .split('|')
                .next()
                .unwrap_or("")
                .trim_start_matches("./");
            if !file.is_empty() {
                test_files.insert(file.to_string());
            }
        }
    }
    Ok(test_files.into_iter().map(PathBuf::from).collect())
}

/// `file` ids whose stored path is `?1` exactly or ends in `/?1` (`?2` is
/// [`like_suffix`] of it). coverage.py stores paths absolute or relative
/// depending on `relative_files`, hence the suffix arm.
const FILE_IDS_MATCHING: &str = "SELECT id FROM file WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'";

/// LIKE pattern matching any stored path ending in `/<rel>`. Escapes LIKE
/// metacharacters so a filename's `_` (ubiquitous in Python) or `%` matches
/// literally, not as a wildcard — otherwise `my_module.py` would also match
/// `myXmodule.py`. `\` is the ESCAPE char in [`FILE_IDS_MATCHING`].
fn like_suffix(rel: &str) -> String {
    let escaped = rel
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%/{escaped}")
}

/// Delete the import-time coverage (`line_bits` / `arc` rows under the empty
/// `""` context) of each file in `file_rels`, leaving every other file's
/// import-time bits and all per-test contexts alone. Returns the number of
/// `line_bits` rows removed.
fn purge_import_time(db_path: &Path, file_rels: &[String]) -> Result<usize> {
    use rusqlite::Connection;
    if file_rels.is_empty() {
        return Ok(0);
    }
    let mut conn = Connection::open(db_path).context("opening coverage database")?;
    let tx = conn.transaction()?;
    let mut removed = 0usize;
    for rel in file_rels {
        let suffix = like_suffix(rel);
        let filter = format!(
            "context_id IN (SELECT id FROM context WHERE context = '') \
             AND file_id IN ({FILE_IDS_MATCHING})"
        );
        removed += tx.execute(
            &format!("DELETE FROM line_bits WHERE {filter}"),
            (rel, &suffix),
        )?;
        // `arc` only exists when branch coverage was recorded.
        let _ = tx.execute(&format!("DELETE FROM arc WHERE {filter}"), (rel, &suffix));
    }
    tx.commit()?;
    Ok(removed)
}

/// `exe` (`pytest` or `rstest`) run from `base_dir` with its coverage data
/// going to `db_path`. With an interpreter, `<python> -m pytest` (or the
/// venv's `rstest --python <python>`), so coverage runs on that interpreter's
/// pytest-cov with no reliance on PATH; otherwise a bare console script. See
/// [`crate::runner::pytest::framework_command`].
fn pytest_command(base_dir: &Path, db_path: &Path, python: Option<&Path>, exe: &str) -> Command {
    let mut cmd = crate::runner::pytest::framework_command(python, exe);
    crate::runner::sanitize_python_env(&mut cmd);
    cmd.current_dir(base_dir);
    cmd.env("COVERAGE_FILE", db_path);
    cmd
}

/// The node ids `pytest --collect-only` finds under `tests` now, run the way
/// [`run_pytest`] runs the suite. `None` when collection didn't finish cleanly
/// (an error, or nothing collected): then nothing tells a dead id from a live
/// one. The reporter writes the ids, so `-q`/`-v` in `addopts` can't change
/// the format.
fn collect_ids(
    base_dir: &Path,
    tests: &Path,
    extra: &[String],
    python: Option<&Path>,
    exe: &str,
) -> Result<Option<std::collections::BTreeSet<String>>> {
    let scratch = tempfile::tempdir().context("creating collection scratch dir")?;
    let ids = scratch.path().join("collected.txt");
    // A `--cov` in `addopts` must not erase the real DB: `--no-cov` turns it
    // off, and the scratch `COVERAGE_FILE` catches anything left.
    let mut cmd = pytest_command(base_dir, &scratch.path().join(".coverage"), python, exe);
    inject_collect_context(&mut cmd, scratch.path(), base_dir)?;
    cmd.env("FERMUT_COLLECTED", &ids);
    cmd.args(extra);
    cmd.args(["--collect-only", "--no-cov", "-p", "no:cacheprovider"]);
    serial(&mut cmd, python, exe);
    cmd.arg(rel_to(tests, base_dir).unwrap_or_else(|| tests.to_path_buf()));
    // Can't spawn is no worse than a failed collection: a refresh with nothing
    // to re-run needs no pytest at all.
    let ok = cmd
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&ids).unwrap_or_default();
    let live: std::collections::BTreeSet<String> = raw.lines().map(str::to_owned).collect();
    Ok((!live.is_empty()).then_some(live))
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
    tests: &Path,
) -> Result<(Vec<String>, Option<String>)> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("opening coverage database")?;
    let mut stmt = conn.prepare("SELECT context FROM context")?;
    let contexts: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .collect();
    let mut files = std::collections::BTreeSet::new();
    let mut example = None;
    for ctx in &contexts {
        // `<nodeid>|<phase>`; a parametrize id may itself hold `|`.
        let id = ctx.rsplit_once('|').map_or(ctx.as_str(), |(id, _)| id);
        let Some((file, _)) = id.split_once("::") else {
            continue; // `<module>|collect` or the shared `""`
        };
        let path = base_dir.join(file);
        if live.contains(id) || !path.starts_with(tests) || !path.is_file() {
            continue;
        }
        example.get_or_insert_with(|| id.to_owned());
        files.insert(file.to_owned());
    }
    Ok((files.into_iter().collect(), example))
}

/// `--runner` / `coverage_runner` (CLI first) override the guess; `auto`
/// takes rstest when `rstest_found`.
fn coverage_exe(chosen: Option<crate::config::CoverageRunner>, rstest_found: bool) -> &'static str {
    use crate::config::CoverageRunner::{Pytest, Rstest};
    match chosen {
        Some(Rstest) => "rstest",
        Some(Pytest) => "pytest",
        _ if rstest_found => "rstest",
        _ => "pytest",
    }
}

/// The venv's pytest predates 9. rstest runs its bundled pytest 9, where a
/// suite pinned below it can fail collection (removed internals, deprecations
/// turned errors) and leave a near-empty DB: click and flask both did. So
/// `auto` keeps pytest there; `coverage_runner = "rstest"` still forces it.
fn pre9_pytest(python: Option<&Path>) -> bool {
    let out = Command::new(crate::runner::python::interpreter(python))
        .args([
            "-c",
            "import importlib.metadata as m; print(m.version('pytest'))",
        ])
        .output();
    let version = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let old = version.as_deref().is_ok_and(major_below_9);
    if old {
        eprintln!(
            "rstest is installed, but pytest {} predates rstest's bundled pytest 9; \
             measuring with pytest (coverage_runner = \"rstest\" forces rstest).",
            version.as_deref().unwrap_or("?").trim()
        );
    }
    old
}

/// `8.4.2` → true, `9.1.1` → false; unparsable (no pytest) → false.
fn major_below_9(version: &str) -> bool {
    version
        .trim()
        .split('.')
        .next()
        .and_then(|m| m.parse::<u32>().ok())
        .is_some_and(|m| m < 9)
}

/// Whether the interpreter's venv ships the `rstest` binary (beside it in
/// `bin/`/`Scripts/`). Not PATH: a global rstest may have no worker in this
/// interpreter.
fn rstest_beside(python: Option<&Path>) -> bool {
    python.and_then(Path::parent).is_some_and(|d| {
        d.join("rstest")
            .with_extension(std::env::consts::EXE_EXTENSION)
            .is_file()
    })
}

/// One test process. pytest-xdist (`-n auto` in addopts) crashes
/// pytest-cov's per-test contexts (workers race on the data file: `no such
/// table: context`, INTERNALERROR) and leaves an empty `.coverage`. Last `-n`
/// wins over addopts and user args; for pytest only passed when xdist is
/// installed, or `-n` is unrecognized. rstest always owns `-n`.
fn serial(cmd: &mut Command, python: Option<&Path>, exe: &str) {
    if exe == "rstest" {
        cmd.args(["-n", "0"]);
    } else if crate::runner::pytest::importable(python, "xdist") {
        cmd.arg("-n0");
    }
}

/// Invoke `pytest <targets> --cov=<target> --cov-context=test [--cov-append]`
/// from `base_dir`, inheriting stdio so the user sees the live test run.
/// Coverage data goes to `db_path` (via `COVERAGE_FILE`), the same file every
/// purge, prune and sidecar step here operates on. Returns whether pytest
/// exited 0, so the caller can decide whether to advance the fingerprint
/// baseline.
#[allow(clippy::too_many_arguments)]
fn run_pytest(
    base_dir: &Path,
    cov_target: &Path,
    db_path: &Path,
    targets: &[PathBuf],
    append: bool,
    extra: &[String],
    python: Option<&Path>,
    exe: &str,
    subprocess: bool,
) -> Result<bool> {
    // Without `COVERAGE_FILE` pytest-cov writes `<base_dir>/.coverage` (or the
    // project's `[run] data_file`) whatever `--output` says, so the data and
    // the file we purge, append to and fingerprint drift apart. coverage.py
    // lets the env var override the config file's `data_file`.
    let mut cmd = pytest_command(base_dir, db_path, python, exe);
    set_coverage_core(&mut cmd, std::env::var_os("COVERAGE_CORE").as_deref());
    cmd.arg(format!("--cov={}", cov_target.display()));
    cmd.arg("--cov-context=test");
    // fermut's reporter plugin records import-time coverage under
    // `<test module>|collect` instead of the anonymous `""` context, so
    // mutants in module-level code get a test module to run. Must outlive
    // the pytest run.
    let plugin_dir = tempfile::tempdir().context("creating reporter plugin dir")?;
    inject_collect_context(&mut cmd, plugin_dir.path(), base_dir)?;
    if subprocess {
        cmd.env("FERMUT_SUBPROCESS_COVERAGE", "1");
    }
    // Test outcomes, for when pytest's exit code can't say (see `combine`).
    let result_file = plugin_dir.path().join("result.jsonl");
    cmd.env(crate::runner::pytest_result::RESULT_ENV, &result_file);
    if append {
        cmd.arg("--cov-append");
    }
    for arg in extra {
        cmd.arg(arg);
    }
    // rstest's pool keeps per-test contexts, but its parallel combine doesn't
    // merge into an existing `.coverage`: an `--cov-append` refresh (a few
    // test files) runs in one session, where pytest-cov appends itself.
    if exe != "rstest" || append {
        serial(&mut cmd, python, exe);
    }
    for t in targets {
        // Pass targets relative to base_dir so recorded pytest node ids stay
        // relative — matches the purge prefixes and the reader's rebasing.
        cmd.arg(rel_to(t, base_dir).unwrap_or_else(|| t.clone()));
    }
    // Everything this command prints is progress, so pytest's output goes to
    // stderr too: stdout carries `baseline --format json` and the MCP
    // server's JSON-RPC stream, both of which run this in-process.
    cmd.stdout(std::process::Stdio::from(std::io::stderr()));
    let fragments_before = fragments(db_path);
    let status = crate::filter::retry_etxtbsy(|| cmd.status())
        .with_context(|| format!("spawning {exe} (is {exe} + pytest-cov installed?)"))?;
    // pytest exits non-zero when tests fail. Coverage data is still written for
    // the tests that ran, so warn rather than abort — the user wants the
    // `.coverage` either way. Returns whether it succeeded so the caller can
    // decide whether to advance the fingerprint baseline (a failed run must not
    // mark files as freshly measured).
    // An incremental re-run that collects nothing (a re-run directory or an
    // edited test file left with no tests) has nothing to re-measure: its stale
    // contexts are already purged, so the DB is current.
    if append && status.code() == Some(5) {
        eprintln!("no tests collected from the re-run paths; nothing to re-measure.");
        return Ok(true);
    }
    // 4: a target path doesn't exist; 5: nothing collected. Either way no
    // test ran, so there is no coverage to keep, only a wrong path to fix.
    if let Some(code @ (4 | 5)) = status.code() {
        bail!(
            "pytest exited {code} ({}) running from {} with {}; no coverage was \
             recorded. Check `--tests` / `tests`",
            if code == 4 {
                "a test path wasn't found"
            } else {
                "no tests were collected"
            },
            base_dir.display(),
            targets
                .iter()
                .map(|t| t.display().to_string())
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    // pytest-cov writes parallel fragments and combines them into `db_path`
    // at session end. A combine that raised (INTERNALERROR, exit 3) leaves
    // only fragments: `db_path` is missing or stale, and a run reading it
    // would silently lose per-test selection.
    let left: Vec<PathBuf> = fragments(db_path)
        .difference(&fragments_before)
        .cloned()
        .collect();
    if !left.is_empty() {
        combine(&left, db_path, base_dir, python, plugin_dir.path())?;
        // Exit 3 is the combine's; the tests' own outcome is in the result.
        let passed = std::fs::read_to_string(&result_file)
            .ok()
            .and_then(|t| crate::runner::pytest_result::RunResult::parse(&t))
            .is_some_and(|r| {
                !r.began.is_empty()
                    && r.unfinished.is_none()
                    && r.failures.is_empty()
                    && r.collect_errors.is_empty()
                    && !r.conftest_error
                    && r.config_error.is_none()
            });
        if !passed {
            eprintln!("warning: tests failed; coverage was still recorded for the tests that ran.");
        }
        return Ok(passed);
    }
    if !status.success() {
        eprintln!(
            "warning: pytest exited with a failure status; coverage was still \
             recorded for the tests that ran."
        );
    }
    Ok(status.success())
}

/// Combine the parallel data files pytest-cov failed to combine into `db_path`
/// (appending to it), under an empty config: the project's is what broke the
/// combine (a `[paths]` result path with a wildcard), and the files hold this
/// checkout's own paths, so nothing needs remapping.
fn combine(
    left: &[PathBuf],
    db_path: &Path,
    base_dir: &Path,
    python: Option<&Path>,
    scratch: &Path,
) -> Result<()> {
    let rc = scratch.join("combine.rc");
    std::fs::write(&rc, "").with_context(|| format!("writing {}", rc.display()))?;
    let mut cmd = Command::new(crate::runner::python::interpreter(python));
    crate::runner::sanitize_python_env(&mut cmd);
    cmd.current_dir(base_dir)
        .env("COVERAGE_FILE", db_path)
        .args(["-m", "coverage", "combine", "--append"])
        .arg(format!("--rcfile={}", rc.display()))
        .args(left);
    let out = cmd
        .output()
        .context("running `python -m coverage combine`")?;
    if !out.status.success() {
        bail!(
            "pytest-cov didn't combine its data into {}: {} parallel data file(s) \
             left behind, e.g. {}, and `coverage combine` without the project's \
             config failed too:\n{}\nSee the INTERNALERROR above. A known cause is a \
             `[paths]` (`[tool.coverage.paths]`) entry whose first path has a \
             wildcard; fix it, or point pytest-cov at a config without it with \
             `--pytest-arg=--cov-config=<file>`",
            shown(db_path),
            left.len(),
            left[0].display(),
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    eprintln!(
        "warning: pytest-cov failed to combine its data (the INTERNALERROR above; \
         often a `[paths]` entry with a wildcard in its first path). fermut combined \
         the {} data file(s) into {} itself, without the project's coverage config.",
        left.len(),
        shown(db_path),
    );
    Ok(())
}

/// coverage.py's parallel data files beside `db_path` (`.coverage.<host>.<pid>.<rand>`),
/// which a successful combine removes.
fn fragments(db_path: &Path) -> std::collections::BTreeSet<PathBuf> {
    let (Some(dir), Some(name)) = (db_path.parent(), db_path.file_name()) else {
        return Default::default();
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let sidecar = fingerprints_path(db_path);
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
                && p.file_name() != sidecar.file_name()
        })
        .collect()
}

/// Load fermut's reporter plugin (written into `plugin_dir`) with
/// `FERMUT_COLLECT_CONTEXT` set, so collecting a test module records the
/// lines its imports run as `<module>|collect`. The plugin dir goes last on
/// `PYTHONPATH` so it never shadows project modules.
fn inject_collect_context(cmd: &mut Command, plugin_dir: &Path, root: &Path) -> Result<()> {
    use crate::runner::pytest_result::{REPORTER_MODULE, REPORTER_SOURCE};
    let file = plugin_dir.join(format!("{REPORTER_MODULE}.py"));
    std::fs::write(&file, REPORTER_SOURCE)
        .with_context(|| format!("writing {}", file.display()))?;
    // The project first, as `fermut run` puts its mirror (`mirror_pythonpath`),
    // so a package that isn't installed still imports.
    let mut paths: Vec<PathBuf> = [root.join("src"), root.to_path_buf()]
        .into_iter()
        .filter(|p| p.is_dir())
        .collect();
    paths.extend(
        std::env::var_os("PYTHONPATH")
            .map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    paths.push(plugin_dir.to_path_buf());
    cmd.env(
        "PYTHONPATH",
        std::env::join_paths(paths).context("joining PYTHONPATH")?,
    );
    cmd.env("FERMUT_COLLECT_CONTEXT", "1");
    cmd.arg("-p").arg(REPORTER_MODULE);
    Ok(())
}

/// Delete every context whose pytest node id belongs to one of `prefixes`
/// (a test-file path like `tests/test_a.py`), plus its `line_bits`/`arc`
/// rows. Returns how many context rows were removed. Matches the bare path,
/// any `path::...` node id, and the module's `path|collect` context.
fn purge_contexts(db_path: &Path, prefixes: &[String]) -> Result<usize> {
    use rusqlite::Connection;
    if prefixes.is_empty() {
        return Ok(0);
    }
    let mut conn = Connection::open(db_path).context("opening coverage database")?;
    // One transaction: a crash mid-loop must not leave a half-purged DB whose
    // sidecar still claims the old baseline.
    let tx = conn.transaction()?;
    let conn = &tx;
    let mut removed = 0usize;
    for prefix in prefixes {
        let like = format!("{prefix}::%");
        // The module's import-time context, `<file>|collect`.
        let collect = format!("{prefix}|collect");
        // Collect matching context ids first.
        let ids: Vec<i64> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM context WHERE context = ?1 OR context LIKE ?2 OR context = ?3",
            )?;
            let rows = stmt.query_map((prefix, &like, &collect), |r| r.get::<_, i64>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        for id in ids {
            conn.execute("DELETE FROM line_bits WHERE context_id = ?1", [id])?;
            // `arc` only exists when branch coverage was recorded; ignore the
            // "no such table" error so line-only databases still purge.
            let _ = conn.execute("DELETE FROM arc WHERE context_id = ?1", [id]);
            removed += conn.execute("DELETE FROM context WHERE id = ?1", [id])?;
        }
    }
    tx.commit()?;
    Ok(removed)
}

/// Outcome of [`prune_orphan_files`].
#[derive(Debug, PartialEq, Eq)]
enum Prune {
    /// These base-dir-relative paths (absolute when outside `base_dir`) were
    /// dropped from the DB. Empty when nothing was orphaned.
    Pruned(Vec<String>),
    /// Too many recorded files are missing for it to be real deletions — most
    /// likely the DB was restored onto a different checkout root. Nothing was
    /// touched.
    Skipped { missing: usize, total: usize },
}

/// Delete `file` rows (and their `line_bits` / `arc` / `tracer` children)
/// whose path resolves under `source_root` but no longer exists on disk.
///
/// Trusts the filesystem rather than the fingerprint diff, so a DB that
/// already carries stale rows (e.g. a cached CI generation from before this
/// prune existed) heals on its next incremental run.
///
/// Conservative by construction, since a wrong resolution would wipe the DB:
/// - relative paths resolve against `base_dir` (pytest's cwd); absolute paths
///   count only when under `source_root` in raw or canonical form (macOS
///   `/var` vs `/private/var`). Anything else — a foreign CI root, a `..`
///   path, a file outside the measured tree — is kept;
/// - if every file under the root, or more than half of them, is missing, it
///   prunes nothing and returns [`Prune::Skipped`]. Pure deletions that large
///   are rare; a checkout-root mismatch is the likely explanation.
fn prune_orphan_files(db_path: &Path, base_dir: &Path, source_root: &Path) -> Result<Prune> {
    use rusqlite::Connection;
    let mut conn = Connection::open(db_path).context("opening coverage database")?;

    let forms = |p: &Path| -> Vec<PathBuf> {
        let mut v = vec![p.to_path_buf()];
        if let Ok(c) = p.canonicalize() {
            if c != p {
                v.push(c);
            }
        }
        v
    };
    let base_forms = forms(base_dir);
    let mut source_forms = forms(source_root);
    // `source_root` as seen from each base form, so a canonical base pairs with
    // a canonical source even when only the base is a symlink.
    if let Some(rel) = rel_to(source_root, base_dir) {
        for b in &base_forms {
            let s = b.join(&rel);
            if !source_forms.contains(&s) {
                source_forms.push(s);
            }
        }
    }

    // (file id, display path) for every row under the source root, and the
    // subset missing on disk.
    let mut total = 0usize;
    let mut missing: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT id, path FROM file")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, stored) = row?;
            let stored_path = Path::new(&stored);
            let abs = if stored_path.is_absolute() {
                stored_path.to_path_buf()
            } else if stored_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                continue; // can't place it confidently → keep
            } else {
                base_dir.join(stored_path)
            };
            if !source_forms.iter().any(|s| abs.starts_with(s)) {
                continue; // outside the measured tree (or a foreign root) → keep
            }
            total += 1;
            if !abs.exists() {
                let shown = base_forms
                    .iter()
                    .find_map(|b| abs.strip_prefix(b).ok())
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|| abs.display().to_string());
                missing.push((id, shown));
            }
        }
    }

    if missing.is_empty() {
        return Ok(Prune::Pruned(Vec::new()));
    }
    if missing.len() == total || missing.len() * 2 > total {
        return Ok(Prune::Skipped {
            missing: missing.len(),
            total,
        });
    }

    let tx = conn.transaction()?;
    for (id, _) in &missing {
        tx.execute("DELETE FROM line_bits WHERE file_id = ?1", [id])?;
        // `arc` exists only with branch coverage and `tracer` only when a
        // plugin/tracer was recorded; ignore "no such table" on line-only DBs.
        let _ = tx.execute("DELETE FROM arc WHERE file_id = ?1", [id]);
        let _ = tx.execute("DELETE FROM tracer WHERE file_id = ?1", [id]);
        tx.execute("DELETE FROM file WHERE id = ?1", [id])?;
    }
    // Drop contexts the prune left with no data. Harmless to keep, but they'd
    // otherwise accumulate as the tree churns.
    let orphan_ctx = if has_table(&tx, "arc")? {
        "DELETE FROM context WHERE id NOT IN (SELECT context_id FROM line_bits) \
         AND id NOT IN (SELECT context_id FROM arc)"
    } else {
        "DELETE FROM context WHERE id NOT IN (SELECT context_id FROM line_bits)"
    };
    tx.execute(orphan_ctx, [])?;
    tx.commit()?;

    Ok(Prune::Pruned(missing.into_iter().map(|(_, p)| p).collect()))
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

/// Print a short "what now" footer. If the loaded config doesn't already wire
/// coverage, tell the user the one thing they need to do.
fn report_done(loaded: &LoadedConfig, db_path: &Path, done: Done) {
    match done {
        Done::Full => eprintln!("\nWrote {}.", shown(db_path)),
        Done::Incremental {
            reran,
            removed,
            pruned_files,
        } => {
            let mut parts: Vec<String> = Vec::new();
            if reran > 0 {
                parts.push(format!("re-ran {reran} test file(s)"));
            }
            if removed > 0 {
                parts.push(format!("dropped {removed} removed test file(s)"));
            }
            if pruned_files > 0 {
                parts.push(format!("dropped {pruned_files} removed source file(s)"));
            }
            if parts.is_empty() {
                // Source changed but no coverer was re-runnable (see the warning
                // above); the baseline advanced but the DB is otherwise unchanged.
                eprintln!("\nCoverage baseline updated (nothing to re-run).");
            } else {
                eprintln!("\nRefreshed coverage — {}.", parts.join(", "));
            }
        }
    }
    let configured = loaded.file.coverage.is_some();
    if configured {
        eprintln!("`fermut run` will use it.");
    } else {
        // The config resolves paths from its own directory.
        eprintln!(
            "To use it, run `fermut run --coverage {}` \
             (or add `coverage = \"{}\"` to your fermut config so it's automatic).",
            shown(db_path),
            display_rel(db_path, &loaded.base_dir)
        );
    }
}

/// `path` relative to `base`, or `None` when it isn't a descendant.
fn rel_to(path: &Path, base: &Path) -> Option<PathBuf> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let base_abs = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    abs.strip_prefix(&base_abs).ok().map(|p| p.to_path_buf())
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
    #[arg(long)]
    pub(crate) tests: Option<std::path::PathBuf>,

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

    /// Extra arguments forwarded to pytest. Repeatable.
    #[arg(long = "pytest-arg", value_name = "ARG")]
    pub(crate) pytest_args: Vec<String>,

    /// Credit lines run by a test's child Python processes to that test, so
    /// tests that drive the code through a subprocess are selected. Off by
    /// default: on suites with many such tests each mutant runs far more
    /// tests. Kept by later refreshes until a `--full` rebuild without it.
    #[arg(long)]
    pub(crate) subprocess: bool,
}
