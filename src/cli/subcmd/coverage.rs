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
mod tests {
    use super::*;

    #[test]
    fn coverage_runner_setting_overrides_detection() {
        use crate::config::CoverageRunner::*;
        assert_eq!(coverage_exe(Some(Pytest), true), "pytest");
        assert_eq!(coverage_exe(Some(Rstest), false), "rstest");
        assert_eq!(coverage_exe(Some(Auto), true), "rstest");
        assert_eq!(coverage_exe(None, false), "pytest");
        let file: crate::config::file::FileConfig =
            toml::from_str("coverage_runner = \"pytest\"").unwrap();
        assert_eq!(file.coverage_runner, Some(Pytest));
    }

    #[test]
    fn pre9_pytest_detects_major_below_9() {
        assert!(major_below_9("8.4.2\n"));
        assert!(!major_below_9("9.1.1"));
        assert!(!major_below_9("10.0"));
        assert!(!major_below_9(""));
    }

    #[test]
    fn rstest_beside_finds_only_the_venv_binary() {
        let venv = tempfile::tempdir().unwrap();
        let py = venv.path().join("python");
        assert!(!rstest_beside(Some(&py)));
        assert!(!rstest_beside(None));
        let rs = venv
            .path()
            .join("rstest")
            .with_extension(std::env::consts::EXE_EXTENSION);
        std::fs::write(&rs, "").unwrap();
        assert!(rstest_beside(Some(&py)));
    }

    #[test]
    fn rstest_coverage_launches_rstest_and_serial_pins_one_worker() {
        let mut cmd = pytest_command(Path::new("."), Path::new(".coverage"), None, "rstest");
        serial(&mut cmd, None, "rstest");
        assert!(cmd.get_program().to_string_lossy().ends_with("rstest"));
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["-n", "0"]);
    }
    use rusqlite::Connection;

    fn make_db(dir: &Path) -> PathBuf {
        let db = dir.join(".coverage");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO context (id, context) VALUES
                (1, 'tests/test_a.py::test_x|run'),
                (2, 'tests/test_a.py::test_y|run'),
                (3, 'tests/test_b.py::test_z|run'),
                (4, 'tests/test_a.py|collect'),
                (5, 'tests/test_a.pyx|collect')",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO line_bits (file_id, context_id, numbits) VALUES \
             (1,1,x'02'),(1,2,x'04'),(1,3,x'08'),(1,4,x'01'),(1,5,x'01')",
            (),
        )
        .unwrap();
        db
    }

    #[test]
    fn dead_ids_name_their_existing_test_files() {
        // test_a.py's `test_y` is no longer collected (a data-driven id moved);
        // test_b.py was deleted, which the fingerprint diff already handles.
        let tmp = tempfile::tempdir().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_a.py"), "").unwrap();
        let db = make_db(tmp.path());
        let live = ["tests/test_a.py::test_x".to_owned()].into();
        let (files, example) = files_with_dead_ids(&db, &live, tmp.path(), &tests).unwrap();
        assert_eq!(files, ["tests/test_a.py"]);
        assert_eq!(example.as_deref(), Some("tests/test_a.py::test_y"));

        let live = ["tests/test_a.py::test_x", "tests/test_a.py::test_y"]
            .map(str::to_owned)
            .into();
        let (files, example) = files_with_dead_ids(&db, &live, tmp.path(), &tests).unwrap();
        assert!(files.is_empty() && example.is_none());
    }

    #[test]
    fn dead_id_with_a_pipe_in_its_param_is_matched_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_a.py"), "").unwrap();
        let db = tmp.path().join(".coverage");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text);
             INSERT INTO context (context) VALUES ('tests/test_a.py::t[a|b]|run');",
        )
        .unwrap();
        let live = ["tests/test_a.py::t[a|b]".to_owned()].into();
        let (files, _) = files_with_dead_ids(&db, &live, tmp.path(), &tests).unwrap();
        assert!(files.is_empty(), "{files:?}");
    }

    #[test]
    fn dead_id_file_reruns_with_unchanged_fingerprints() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("tests")).unwrap();
        std::fs::write(base.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();
        let db = make_db(base);
        let same = current_fingerprints(&base.join("tests"), &base.join("src"), base);
        let plan = plan_incremental(
            &same,
            &same,
            &db,
            base,
            &base.join("tests"),
            &["tests/test_a.py".to_owned()],
        )
        .unwrap()
        .expect("a dead id is a change");
        assert_eq!(plan.rerun, [base.join("tests/test_a.py")]);
        assert_eq!(plan.purge, ["tests/test_a.py"]);
    }

    #[test]
    fn purge_removes_only_matching_file_contexts() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db(tmp.path());

        let removed = purge_contexts(&db, &["tests/test_a.py".to_string()]).unwrap();
        assert_eq!(removed, 3); // test_x, test_y and the module's collect context

        let conn = Connection::open(&db).unwrap();
        let remaining: Vec<String> = conn
            .prepare("SELECT context FROM context ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(
            remaining,
            vec!["tests/test_b.py::test_z|run", "tests/test_a.pyx|collect"]
        );

        // line_bits for purged contexts gone; the others' bits remain.
        let bits: i64 = conn
            .query_row("SELECT count(*) FROM line_bits", [], |r| r.get(0))
            .unwrap();
        assert_eq!(bits, 2);
    }

    #[test]
    fn purge_is_noop_for_unknown_file() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db(tmp.path());
        let removed = purge_contexts(&db, &["tests/nope.py".to_string()]).unwrap();
        assert_eq!(removed, 0);
    }

    #[test]
    fn fingerprint_tree_tracks_content_not_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let tests = base.join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();

        let a = fingerprint_tree(&tests, base);
        assert!(a.contains_key("tests/test_a.py"));

        // Rewrite identical bytes, newer mtime → hash must not move (the CI case
        // where checkout rewrites every mtime).
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();
        assert_eq!(
            a,
            fingerprint_tree(&tests, base),
            "content-stable across mtime"
        );

        // Real content change moves it.
        std::fs::write(tests.join("test_a.py"), "def test_a(): assert True\n").unwrap();
        let c = fingerprint_tree(&tests, base);
        assert_ne!(a["tests/test_a.py"], c["tests/test_a.py"]);
    }

    #[test]
    fn fingerprint_tree_prunes_gitignored_and_pycache() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let src = base.join("src");
        std::fs::create_dir_all(src.join("__pycache__")).unwrap();
        std::fs::create_dir_all(src.join("vendored")).unwrap();
        std::fs::write(src.join("foo.py"), "x = 1\n").unwrap();
        // gitignored subtree (stands in for `.venv`/site-packages).
        std::fs::write(src.join(".gitignore"), "vendored/\n").unwrap();
        std::fs::write(src.join("vendored").join("huge.py"), "y = 2\n").unwrap();
        // stray bytecode + a .py under __pycache__ — never part of the run.
        std::fs::write(src.join("__pycache__").join("foo.cpython.py"), "z = 3\n").unwrap();

        let fp = fingerprint_tree(&src, base);
        assert_eq!(
            fp.keys().cloned().collect::<Vec<_>>(),
            vec!["src/foo.py".to_string()],
            "only the tracked source file, not gitignored/__pycache__ trees"
        );
    }

    #[test]
    fn source_fingerprint_excludes_tests_living_under_source() {
        // source_root ".", tests nested under it — a test file must count once,
        // as a test, not also as a "changed source".
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let src = base.join("src");
        let tests = src.join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("foo.py"), "x = 1\n").unwrap();
        std::fs::write(tests.join("test_x.py"), "def test_x(): pass\n").unwrap();

        let fp = current_fingerprints(&tests, &src, base);
        assert!(fp.tests.contains_key("src/tests/test_x.py"));
        assert!(fp.sources.contains_key("src/foo.py"));
        assert!(
            !fp.sources.contains_key("src/tests/test_x.py"),
            "a test under the source tree must not double-count as source"
        );
    }

    #[test]
    fn changed_keys_detects_new_and_modified() {
        let prior = BTreeMap::from([
            ("a.py".to_string(), "h1".to_string()),
            ("b.py".to_string(), "h2".to_string()),
        ]);
        let current = BTreeMap::from([
            ("a.py".to_string(), "h1".to_string()),  // unchanged
            ("b.py".to_string(), "h2b".to_string()), // modified
            ("c.py".to_string(), "h3".to_string()),  // new
        ]);
        let mut changed = changed_keys(&current, &prior);
        changed.sort();
        assert_eq!(changed, vec!["b.py".to_string(), "c.py".to_string()]);
    }

    #[test]
    fn load_rejects_sidecar_with_mismatched_version() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        // A sidecar from a future schema version must be discarded (→ full
        // rebuild), not deserialized into today's semantics.
        std::fs::write(
            fingerprints_path(&db),
            format!(
                r#"{{"v":{},"tests":{{}},"sources":{{}}}}"#,
                CURRENT_FP_V + 1
            ),
        )
        .unwrap();
        assert!(load_fingerprints(&db).is_none());

        // The current version loads fine.
        std::fs::write(
            fingerprints_path(&db),
            format!(r#"{{"v":{CURRENT_FP_V},"tests":{{}},"sources":{{}}}}"#),
        )
        .unwrap();
        assert!(load_fingerprints(&db).is_some());
    }

    fn core_env(current: Option<&str>) -> Option<String> {
        let mut cmd = Command::new("pytest");
        set_coverage_core(&mut cmd, current.map(std::ffi::OsStr::new));
        cmd.get_envs()
            .find(|(k, _)| *k == "COVERAGE_CORE")
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn coverage_core_defaults_to_ctrace() {
        // sysmon (coverage.py's default on Python 3.14) drops per-test contexts.
        assert_eq!(core_env(None).as_deref(), Some("ctrace"));
    }

    #[test]
    fn coverage_core_respects_an_explicit_choice() {
        // Not overridden: the child inherits the caller's value unchanged.
        for core in ["sysmon", "pytrace", "ctrace"] {
            assert_eq!(core_env(Some(core)), None, "{core}");
        }
    }

    #[test]
    fn sidecar_from_another_version_is_stale() {
        // A v2 sidecar may describe a DB that lost per-test contexts on Python
        // 3.14: stale (auto mode rebuilds it), not "no sidecar" (mtime check).
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (src, tests) = (base.join("src"), base.join("tests"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_a.py"), "def test_a(): pass\n").unwrap();
        let db = base.join(".coverage");
        std::fs::write(&db, "").unwrap();
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            None,
            "no sidecar"
        );

        seed_fingerprints(&db, &tests, &src, base);
        assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

        let sidecar = fingerprints_path(&db);
        let raw = std::fs::read_to_string(&sidecar).unwrap();
        let old = raw.replace(&format!("\"v\": {CURRENT_FP_V}"), "\"v\": 2");
        assert_ne!(raw, old, "sidecar layout changed: {raw}");
        std::fs::write(&sidecar, old).unwrap();
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            Some(Some(sidecar))
        );
    }

    #[test]
    fn fingerprints_roundtrip_through_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        assert!(load_fingerprints(&db).is_none());
        let fp = Fingerprints {
            v: CURRENT_FP_V,
            tests: BTreeMap::from([("tests/t.py".to_string(), "h".to_string())]),
            sources: BTreeMap::from([("src/s.py".to_string(), "h2".to_string())]),
            source: Some("src".to_string()),
            subprocess: true,
        };
        save_fingerprints(&db, &fp).unwrap();
        assert!(fingerprints_path(&db).exists());
        let loaded = load_fingerprints(&db).unwrap();
        assert_eq!(loaded.tests, fp.tests);
        assert_eq!(loaded.sources, fp.sources);
        assert!(loaded.subprocess);
    }

    #[test]
    fn content_staleness_ignores_mtime_and_names_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (src, tests) = (base.join("src"), base.join("tests"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
        std::fs::write(tests.join("test_m.py"), "def test(): pass\n").unwrap();
        let db = base.join(".coverage");
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            None,
            "no sidecar"
        );

        save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

        // A checkout restoring identical bytes (newer mtime) is not a change.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, base), Some(None));

        std::fs::write(src.join("m.py"), "x = 2\n").unwrap();
        assert_eq!(
            content_staleness(&db, &src, &tests, base),
            Some(Some(src.join("m.py")))
        );

        // A sidecar tracking no tests can't vouch for them: defer to mtime.
        save_fingerprints(&db, &current_fingerprints(&base.join("nope"), &src, base)).unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, base), None);

        // Nor can one keyed against another base dir (every key would look
        // deleted, and a refresh would purge the whole DB).
        save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
        assert_eq!(content_staleness(&db, &src, &tests, &src), None);
    }

    /// A coverage DB where `src/foo.py` is covered by test_foo + test_both, and
    /// `src/bar.py` by test_bar. Used to prove source-aware invalidation picks
    /// exactly the tests that cover a changed source file.
    fn make_db_with_files(dir: &Path) -> PathBuf {
        make_db_with_files_opts(dir, false)
    }

    /// [`make_db_with_files`], optionally with the branch-coverage `arc` table
    /// and the `tracer` table populated for both files.
    fn make_db_with_files_opts(dir: &Path, arcs_and_tracer: bool) -> PathBuf {
        let db = dir.join(".coverage");
        let conn = Connection::open(&db).unwrap();
        if arcs_and_tracer {
            conn.execute_batch(
                "CREATE TABLE arc (file_id integer, context_id integer, fromno integer, tono integer);
                 CREATE TABLE tracer (file_id integer primary key, tracer text);
                 INSERT INTO arc VALUES (10,1,1,2),(10,3,1,2),(11,2,1,2);
                 INSERT INTO tracer VALUES (10,''),(11,'');",
            )
            .unwrap();
        }
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO context (id, context) VALUES
                (1, 'tests/test_foo.py::t|run'),
                (2, 'tests/test_bar.py::t|run'),
                (3, 'tests/test_both.py::t|run')",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file (id, path) VALUES (10, 'src/foo.py'), (11, 'src/bar.py')",
            (),
        )
        .unwrap();
        // foo covered by test_foo(1) + test_both(3); bar covered by test_bar(2).
        conn.execute(
            "INSERT INTO line_bits (file_id, context_id, numbits) VALUES
                (10,1,x'02'),(10,3,x'02'),(11,2,x'02')",
            (),
        )
        .unwrap();
        db
    }

    #[test]
    fn tests_covering_sources_selects_only_covering_tests() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db_with_files(tmp.path());

        let mut got: Vec<String> = tests_covering_sources(&db, &["src/foo.py".to_string()])
            .unwrap()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        got.sort();
        // foo's coverers, not test_bar.
        assert_eq!(
            got,
            vec![
                "tests/test_foo.py".to_string(),
                "tests/test_both.py".to_string()
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
        );

        // A source nothing covers → no tests.
        let none = tests_covering_sources(&db, &["src/unknown.py".to_string()]).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn tests_covering_sources_treats_underscore_literally() {
        // `_` is a LIKE wildcard; a source `my_module.py` must not match a
        // sibling `myXmodule.py` and drag in its unrelated test.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO context (id, context) VALUES
                (1, 'tests/test_mine.py::t|run'),
                (2, 'tests/test_other.py::t|run')",
            (),
        )
        .unwrap();
        // Two absolute source paths differing only at the `_` position.
        conn.execute(
            "INSERT INTO file (id, path) VALUES
                (10, '/abs/proj/src/my_module.py'),
                (11, '/abs/proj/src/myXmodule.py')",
            (),
        )
        .unwrap();
        conn.execute("INSERT INTO line_bits VALUES (10,1,x'02'),(11,2,x'02')", ())
            .unwrap();

        let got = tests_covering_sources(&db, &["src/my_module.py".to_string()]).unwrap();
        assert_eq!(
            got,
            vec![PathBuf::from("tests/test_mine.py")],
            "underscore must match literally, not myXmodule.py's test"
        );
    }

    #[test]
    fn tests_covering_sources_matches_absolute_stored_paths() {
        // coverage.py stores absolute source paths when relative_files is off;
        // the suffix match must still find them.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join(".coverage");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE context (id integer primary key, context text, unique(context));
             CREATE TABLE file (id integer primary key, path text, unique(path));
             CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO context (id, context) VALUES (1, 'tests/test_x.py::t|run')",
            (),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file (id, path) VALUES (10, '/home/runner/work/proj/src/foo.py')",
            (),
        )
        .unwrap();
        conn.execute("INSERT INTO line_bits VALUES (10,1,x'02')", ())
            .unwrap();

        let got = tests_covering_sources(&db, &["src/foo.py".to_string()]).unwrap();
        assert_eq!(got, vec![PathBuf::from("tests/test_x.py")]);
    }

    #[test]
    fn tests_covering_sources_reads_branch_arcs() {
        // `branch = true` DBs keep coverage in `arc`, leaving `line_bits`
        // empty; the coverers must still be found.
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db_with_files_opts(tmp.path(), true);
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM line_bits", ()).unwrap();
        drop(conn);

        let got = tests_covering_sources(&db, &["src/foo.py".to_string()]).unwrap();
        assert_eq!(
            got,
            vec![
                PathBuf::from("tests/test_both.py"),
                PathBuf::from("tests/test_foo.py")
            ]
        );
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Lay out `src/foo.py` (and `src/bar.py` unless `bar_deleted`) on disk to
    /// match [`make_db_with_files`].
    fn write_sources(base: &Path, bar_deleted: bool) {
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::write(base.join("src/foo.py"), "x = 1\n").unwrap();
        if !bar_deleted {
            std::fs::write(base.join("src/bar.py"), "y = 1\n").unwrap();
        }
    }

    /// Add `n` more live, covered files so a single deletion stays under the
    /// prune safety valve's majority threshold.
    fn add_live_files(db: &Path, base: &Path, n: i64) {
        let conn = Connection::open(db).unwrap();
        for i in 0..n {
            let rel = format!("src/live{i}.py");
            std::fs::write(base.join(&rel), "z = 1\n").unwrap();
            conn.execute(
                "INSERT INTO file (id, path) VALUES (?1, ?2)",
                (100 + i, &rel),
            )
            .unwrap();
            conn.execute("INSERT INTO line_bits VALUES (?1, 1, x'02')", [100 + i])
                .unwrap();
        }
    }

    #[test]
    fn prune_removes_orphan_file_and_children() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files_opts(base, true);
        write_sources(base, true); // src/bar.py deleted
        add_live_files(&db, base, 1);

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(got, Prune::Pruned(vec!["src/bar.py".to_string()]));

        let conn = Connection::open(&db).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 11"), 0);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM line_bits WHERE file_id = 11"),
            0
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM arc WHERE file_id = 11"),
            0
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM tracer WHERE file_id = 11"),
            0
        );
        // Live foo.py untouched.
        assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 10"), 1);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM line_bits WHERE file_id = 10"),
            2
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM arc WHERE file_id = 10"),
            2
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM tracer WHERE file_id = 10"),
            1
        );
        // test_bar's context only had bar.py data → dropped; the others stay.
        assert_eq!(count(&conn, "SELECT count(*) FROM context WHERE id = 2"), 0);
        assert_eq!(count(&conn, "SELECT count(*) FROM context"), 2);
    }

    #[test]
    fn prune_tolerates_line_only_db() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base); // no arc / tracer tables
        write_sources(base, true);
        add_live_files(&db, base, 1);

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(got, Prune::Pruned(vec!["src/bar.py".to_string()]));
        let conn = Connection::open(&db).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM file"), 2);
    }

    #[test]
    fn prune_is_noop_when_nothing_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        write_sources(base, false);

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(got, Prune::Pruned(Vec::new()));
        let conn = Connection::open(&db).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM file"), 2);
        assert_eq!(count(&conn, "SELECT count(*) FROM context"), 3);
    }

    #[test]
    fn prune_keeps_paths_outside_source_root() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        write_sources(base, false);
        // Missing, but outside the measured `src/` tree (and a `..` escape).
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO file (id, path) VALUES (20, 'other/gone.py'), (21, '../gone.py')",
            (),
        )
        .unwrap();

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(got, Prune::Pruned(Vec::new()));
        assert_eq!(count(&conn, "SELECT count(*) FROM file"), 4);
    }

    #[test]
    fn prune_skips_when_all_paths_missing() {
        // Simulates a CI cache restored onto a different checkout: every
        // recorded path under the root is "missing". Must not wipe the DB.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files_opts(base, true);
        std::fs::create_dir_all(base.join("src")).unwrap(); // no files on disk

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(
            got,
            Prune::Skipped {
                missing: 2,
                total: 2
            }
        );
        let conn = Connection::open(&db).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM file"), 2);
        assert_eq!(count(&conn, "SELECT count(*) FROM line_bits"), 3);
        assert_eq!(count(&conn, "SELECT count(*) FROM context"), 3);
    }

    #[test]
    fn prune_skips_when_majority_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        std::fs::create_dir_all(base.join("src")).unwrap();
        add_live_files(&db, base, 1); // 1 live of 3 → 2/3 missing

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(
            got,
            Prune::Skipped {
                missing: 2,
                total: 3
            }
        );
    }

    #[test]
    fn prune_resolves_absolute_stored_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        write_sources(base, false);
        add_live_files(&db, base, 2);
        // coverage.py records realpath'd absolute keys (`/private/var/...` on
        // macOS), so store the canonical form of a missing file under base.
        let canon_base = base.canonicalize().unwrap();
        let gone = canon_base.join("src/gone.py");
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO file (id, path) VALUES (30, ?1), (31, '/home/runner/work/proj/src/foo.py')",
            [gone.to_str().unwrap()],
        )
        .unwrap();

        let got = prune_orphan_files(&db, base, &base.join("src")).unwrap();
        assert_eq!(got, Prune::Pruned(vec!["src/gone.py".to_string()]));
        // The foreign-root path is kept: it can't be placed under our root.
        assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 31"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM file WHERE id = 30"), 0);
    }

    #[test]
    fn sidecar_records_the_measured_source_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (src, tests) = (base.join("src/pkg"), base.join("tests"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("m.py"), "x = 1\n").unwrap();
        let db = base.join(".coverage");
        assert_eq!(recorded_source(&db, base), None, "no sidecar");
        save_fingerprints(&db, &current_fingerprints(&tests, &src, base)).unwrap();
        assert_eq!(recorded_source(&db, base), Some(base.join("src/pkg")));
        // The project root itself is recorded as `.`.
        save_fingerprints(&db, &current_fingerprints(&tests, base, base)).unwrap();
        assert_eq!(recorded_source(&db, base), Some(base.to_path_buf()));
    }

    fn fp(tests: &[&str], sources: &[&str]) -> Fingerprints {
        let m = |ks: &[&str]| {
            ks.iter()
                .map(|k| (k.to_string(), "h".to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        Fingerprints {
            v: CURRENT_FP_V,
            tests: m(tests),
            sources: m(sources),
            source: None,
            subprocess: false,
        }
    }

    #[test]
    fn unchanged_tree_is_up_to_date() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db_with_files(tmp.path());
        let same = fp(&["tests/test_foo.py"], &["src/foo.py"]);
        assert!(plan_incremental(
            &same,
            &same,
            &db,
            tmp.path(),
            &tmp.path().join("tests"),
            &[]
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn deleted_source_only_is_not_up_to_date() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db_with_files(tmp.path());
        let prior = fp(&[], &["src/foo.py", "src/bar.py"]);
        let current = fp(&[], &["src/foo.py"]);
        let plan = plan_incremental(
            &current,
            &prior,
            &db,
            tmp.path(),
            &tmp.path().join("tests"),
            &[],
        )
        .unwrap()
        .expect("a deletion-only change must not short-circuit as up to date");
        assert_eq!(plan.deleted_sources, vec!["src/bar.py".to_string()]);
        assert!(plan.changed_sources.is_empty());
    }

    #[test]
    fn deleted_source_reruns_its_coverers() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        std::fs::create_dir_all(base.join("tests")).unwrap();
        for t in ["test_foo.py", "test_bar.py", "test_both.py"] {
            std::fs::write(base.join("tests").join(t), "def test_t(): pass\n").unwrap();
        }
        let tests = [
            "tests/test_foo.py",
            "tests/test_bar.py",
            "tests/test_both.py",
        ];
        let prior = fp(&tests, &["src/foo.py", "src/bar.py"]);
        let current = fp(&tests, &["src/foo.py"]);

        let plan = plan_incremental(&current, &prior, &db, base, &base.join("tests"), &[])
            .unwrap()
            .unwrap();
        let rerun: Vec<String> = plan
            .rerun
            .iter()
            .filter_map(|f| rel_to(f, base))
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect();
        // bar.py's coverer only — foo.py is unchanged.
        assert_eq!(rerun, vec!["tests/test_bar.py".to_string()]);
    }

    #[test]
    fn purge_import_time_drops_only_target_files_empty_context() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db_with_files_opts(tmp.path(), true);
        let conn = Connection::open(&db).unwrap();
        // Import-time bits for both files under the shared `""` context.
        conn.execute_batch(
            "INSERT INTO context (id, context) VALUES (4, '');
             INSERT INTO line_bits VALUES (10,4,x'ff'),(11,4,x'ff');
             INSERT INTO arc VALUES (10,4,-1,1),(11,4,-1,1);",
        )
        .unwrap();

        let removed = purge_import_time(&db, &["src/foo.py".to_string()]).unwrap();
        assert_eq!(removed, 1);
        // foo's import-time bits gone; bar's kept.
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM line_bits WHERE context_id = 4 AND file_id = 10"
            ),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM arc WHERE context_id = 4 AND file_id = 10"
            ),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM line_bits WHERE context_id = 4 AND file_id = 11"
            ),
            1
        );
        // Per-test bits for foo untouched; the shared `""` context row survives.
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM line_bits WHERE context_id IN (1,3)"
            ),
            2
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM context WHERE id = 4"), 1);
    }

    #[test]
    fn purge_import_time_tolerates_line_only_db() {
        let tmp = tempfile::tempdir().unwrap();
        let db = make_db_with_files(tmp.path()); // no arc table, no `""` context
        assert_eq!(
            purge_import_time(&db, &["src/foo.py".to_string()]).unwrap(),
            0
        );
    }

    #[test]
    fn reimported_covers_changed_tests_and_rerun_sources_only() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        std::fs::create_dir_all(base.join("tests")).unwrap();
        for t in ["test_foo.py", "test_bar.py", "test_both.py", "test_new.py"] {
            std::fs::write(base.join("tests").join(t), "def test_t(): pass\n").unwrap();
        }
        let prior = fp(
            &[
                "tests/test_foo.py",
                "tests/test_bar.py",
                "tests/test_both.py",
            ],
            &["src/foo.py", "src/orphan.py"],
        );
        let mut current = fp(
            &[
                "tests/test_foo.py",
                "tests/test_bar.py",
                "tests/test_both.py",
                "tests/test_new.py",
            ],
            &["src/foo.py", "src/orphan.py"],
        );
        // foo.py has coverers in the DB; orphan.py has none.
        current.sources.insert("src/foo.py".into(), "h2".into());
        current.sources.insert("src/orphan.py".into(), "h2".into());

        let plan = plan_incremental(&current, &prior, &db, base, &base.join("tests"), &[])
            .unwrap()
            .unwrap();
        let mut got = plan.reimported.clone();
        got.sort();
        // The new test re-runs (so re-imports); foo.py's coverers re-run; nothing
        // re-imports orphan.py, so its import-time bits must be left alone.
        assert_eq!(
            got,
            vec!["src/foo.py".to_string(), "tests/test_new.py".to_string()]
        );
    }

    /// A changed `conftest.py` or helper holds no tests: re-run the directory it
    /// scopes (the conftest's, or the whole tree for a helper), never the file.
    #[test]
    fn changed_support_file_reruns_its_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let db = make_db_with_files(base);
        std::fs::create_dir_all(base.join("tests/sub")).unwrap();
        let files = [
            "tests/conftest.py",
            "tests/_helpers.py",
            "tests/test_a.py",
            "tests/sub/conftest.py",
            "tests/sub/test_b.py",
        ];
        for f in files {
            std::fs::write(base.join(f), "\n").unwrap();
        }
        let prior = fp(&files, &[]);
        let plan_for = |changed: &[&str]| {
            let mut current = fp(&files, &[]);
            for f in changed {
                current.tests.insert(f.to_string(), "h2".into());
            }
            let plan = plan_incremental(&current, &prior, &db, base, &base.join("tests"), &[])
                .unwrap()
                .unwrap();
            let rel = |p: &PathBuf| {
                rel_to(p, base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            };
            let mut purge = plan.purge.clone();
            purge.sort();
            (plan.rerun.iter().map(rel).collect::<Vec<_>>(), purge)
        };

        // The issue's case: only a conftest changed.
        let (rerun, purge) = plan_for(&["tests/sub/conftest.py"]);
        assert_eq!(rerun, vec!["tests/sub"]);
        assert_eq!(purge, vec!["tests/sub/conftest.py", "tests/sub/test_b.py"]);
        // A test file inside a re-run directory isn't passed twice.
        let (rerun, _) = plan_for(&[
            "tests/sub/conftest.py",
            "tests/sub/test_b.py",
            "tests/test_a.py",
        ]);
        assert_eq!(rerun, vec!["tests/sub", "tests/test_a.py"]);
        // A helper's importers are unknown: the whole tree, nested dirs collapsed.
        let (rerun, purge) = plan_for(&["tests/_helpers.py", "tests/sub/conftest.py"]);
        assert_eq!(rerun, vec!["tests"]);
        assert_eq!(purge.len(), files.len());
    }

    /// `coverage(path, source)` on a project whose root is `proj` (it has the
    /// `pyproject.toml`), with a stand-in interpreter exiting `code` that logs
    /// its working directory and arguments. Returns the result and the log.
    #[cfg(unix)]
    fn run_in_project(
        proj: &Path,
        path: PathBuf,
        source: Option<PathBuf>,
        code: u8,
    ) -> (Result<Refreshed>, String) {
        use std::os::unix::fs::PermissionsExt;
        let log = proj.join("log");
        let py = proj.join("python");
        std::fs::write(
            &py,
            format!(
                "#!/bin/sh\ncase \"$*\" in *pytest*) {{ pwd; echo \"$@\"; }} >> '{}';; esac\nexit {code}\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = coverage(CoverageArgs {
            path,
            source,
            tests: Some(proj.join("tests")),
            full: false,
            output: None,
            python: Some(py),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        });
        (got, std::fs::read_to_string(&log).unwrap_or_default())
    }

    fn layout(proj: &Path) {
        std::fs::create_dir_all(proj.join("src/pkg")).unwrap();
        std::fs::create_dir_all(proj.join("tests")).unwrap();
        std::fs::write(proj.join("pyproject.toml"), "").unwrap();
        std::fs::write(proj.join("src/pkg/a.py"), "x = 1\n").unwrap();
        std::fs::write(proj.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();
    }

    /// No config, PATH = `src` (as `fermut run src`): pytest still runs from
    /// the project root `run` uses, and the DB lands where `run` looks.
    #[cfg(unix)]
    #[test]
    fn without_config_coverage_runs_from_the_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().canonicalize().unwrap();
        layout(&proj);
        let (got, log) = run_in_project(&proj, proj.join("src"), None, 0);
        assert_eq!(got.unwrap().path, proj.join(".coverage"));
        let mut lines = log.lines();
        assert_eq!(lines.next(), Some(proj.to_str().unwrap()), "{log}");
        assert!(lines.next().unwrap().contains("--cov=src"), "{log}");
    }

    /// A monorepo-root config with a package below it: pytest runs from the
    /// package, as `fermut run packages/b/src` does, so node ids match.
    #[cfg(unix)]
    #[test]
    fn a_root_config_runs_each_package_from_its_own_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let pkg = root.join("packages/b");
        layout(&pkg);
        let (got, log) = run_in_project(&pkg, root.clone(), Some(pkg.join("src")), 0);
        assert_eq!(got.unwrap().path, pkg.join(".coverage"));
        assert_eq!(log.lines().next(), Some(pkg.to_str().unwrap()), "{log}");
    }

    /// pytest found nothing to run: an error naming where it ran, not a
    /// "Wrote .coverage" for an empty file.
    #[cfg(unix)]
    #[test]
    fn no_tests_collected_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().canonicalize().unwrap();
        layout(&proj);
        let (got, _) = run_in_project(&proj, proj.join("src"), None, 5);
        let err = got.err().expect("exit 5 fails").to_string();
        assert!(err.contains("no tests were collected"), "{err}");
    }

    /// A stand-in interpreter for a session whose pytest-cov combine raised
    /// (a `[paths]` result path with a wildcard): it leaves one parallel
    /// fragment, reports `failed` tests to fermut's reporter and exits 3. As
    /// `-m coverage combine` it exits `combine_exit`, writing `.coverage` and
    /// removing the fragment on success; its argv goes to `combine.log`.
    #[cfg(unix)]
    fn uncombined(
        failed: &str,
        combine_exit: u8,
    ) -> (tempfile::TempDir, PathBuf, Result<Refreshed>) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().canonicalize().unwrap();
        layout(&proj);
        let py = proj.join("python");
        let fail = if failed.is_empty() {
            String::new()
        } else {
            format!(
                r#"echo '{{"ev":"test","nodeid":"{failed}","when":"call"}}' >> "$FERMUT_RESULT""#
            )
        };
        std::fs::write(
            &py,
            format!(
                r#"#!/bin/sh
case "$*" in
  *"coverage combine"*)
    echo "$@" > '{log}'
    [ {combine_exit} = 0 ] || exit {combine_exit}
    for a in "$@"; do case "$a" in *.XyZ) rm "$a";; esac; done
    touch "$COVERAGE_FILE"; exit 0;;
esac
[ -n "$COVERAGE_FILE" ] || exit 0
touch "$COVERAGE_FILE.host.123.XyZ"
echo '{{"v":1,"ev":"start","pid":1}}' >> "$FERMUT_RESULT"
echo '{{"ev":"begin","nodeid":"tests/test_a.py::test_a","pid":1}}' >> "$FERMUT_RESULT"
{fail}
echo '{{"ev":"finish","exit":0,"pid":1}}' >> "$FERMUT_RESULT"
exit 3
"#,
                log = proj.join("combine.log").display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = coverage(CoverageArgs {
            path: proj.clone(),
            source: Some(proj.join("src")),
            tests: Some(proj.join("tests")),
            full: false,
            output: None,
            python: Some(py),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        });
        (tmp, proj, got)
    }

    #[cfg(unix)]
    #[test]
    fn fragments_pytest_cov_failed_to_combine_are_combined_without_the_project_config() {
        let (_tmp, proj, got) = uncombined("", 0);
        let got = got.unwrap();
        assert!(got.passed, "every test passed; only the combine broke");
        assert!(proj.join(".coverage").exists());
        assert!(!proj.join(".coverage.host.123.XyZ").exists());
        assert!(fingerprints_path(&proj.join(".coverage")).exists());
        let argv = std::fs::read_to_string(proj.join("combine.log")).unwrap();
        assert!(
            argv.contains("--append") && argv.contains("--rcfile="),
            "{argv}"
        );
        assert!(argv.contains(".coverage.host.123.XyZ"), "{argv}");
    }

    #[cfg(unix)]
    #[test]
    fn a_combined_run_with_failing_tests_is_not_a_baseline() {
        let (_tmp, proj, got) = uncombined("tests/test_a.py::test_a", 0);
        assert!(!got.unwrap().passed);
        assert!(proj.join(".coverage").exists());
        assert!(!fingerprints_path(&proj.join(".coverage")).exists());
    }

    #[test]
    fn fragments_of_a_rootless_or_bare_db_path() {
        assert!(fragments(Path::new("/")).is_empty());
        // A bare name lists the cwd; the crate root holds no `.fermut-no-such.*`.
        assert!(fragments(Path::new(".fermut-no-such")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn fragments_fermut_cannot_combine_either_are_an_error() {
        let (_tmp, proj, got) = uncombined("", 1);
        let err = format!("{:#}", got.err().expect("uncombined data fails"));
        assert!(err.contains(".coverage.host.123.XyZ"), "{err}");
        assert!(err.contains("combine"), "{err}");
        assert!(!fingerprints_path(&proj.join(".coverage")).exists());
    }

    /// Full rebuild of a sidecar-less `.coverage` with a stand-in interpreter
    /// exiting `code`. Returns whether the fingerprint baseline was written.
    #[cfg(unix)]
    fn full_rebuild_with_exit(code: u8) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();
        // A DB with no sidecar: the "rebuild fully" path.
        std::fs::write(root.join(".coverage"), "").unwrap();
        let py = root.join("python");
        std::fs::write(&py, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
        coverage(CoverageArgs {
            path: root.to_path_buf(),
            source: Some(root.to_path_buf()),
            tests: Some(root.join("tests")),
            full: false,
            output: None,
            python: Some(py),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        })
        .unwrap();
        fingerprints_path(&root.join(".coverage")).exists()
    }

    /// Incremental refresh where every recorded source is gone (a DB restored
    /// onto another checkout), a new uncovered source appeared, and the re-run
    /// pytest fails: contexts of the re-run tests are purged, the file rows are
    /// kept (prune refuses), and the baseline sidecar is NOT advanced.
    #[cfg(unix)]
    #[test]
    fn incremental_failed_rerun_keeps_baseline_and_skips_mass_prune() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        let db = make_db_with_files(&root);
        std::fs::create_dir_all(root.join("tests")).unwrap();
        for t in ["test_foo", "test_bar", "test_both"] {
            std::fs::write(root.join(format!("tests/{t}.py")), "def test(): pass\n").unwrap();
        }
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/new.py"), "z = 1\n").unwrap();
        // Prior baseline: stale test hashes (all re-run), foo/bar present.
        let prior = fp(
            &[
                "tests/test_foo.py",
                "tests/test_bar.py",
                "tests/test_both.py",
            ],
            &["src/foo.py", "src/bar.py"],
        );
        save_fingerprints(&db, &prior).unwrap();
        let sidecar_before = std::fs::read(fingerprints_path(&db)).unwrap();

        let args_log = root.join("args.txt");
        let py = root.join("python");
        std::fs::write(
            &py,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nexit 1\n",
                args_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();

        let got = coverage(CoverageArgs {
            path: root.clone(),
            source: Some(root.join("src")),
            tests: Some(root.join("tests")),
            full: false,
            output: None,
            python: Some(py),
            pytest_args: vec!["--extra-flag".into()],
            runner: None,
            subprocess: false,
        })
        .unwrap();
        assert!(!got.passed);
        assert_eq!(
            std::fs::read(fingerprints_path(&db)).unwrap(),
            sidecar_before,
            "a failed re-run must not advance the baseline"
        );
        let args = std::fs::read_to_string(&args_log).unwrap();
        assert!(args.contains("--cov=src"), "{args}");
        assert!(args.contains("--cov-append"), "{args}");
        assert!(args.contains("--extra-flag"), "{args}");
        let conn = Connection::open(&db).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM context"), 0);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM file"),
            2,
            "all-missing sources look like a checkout move: not pruned"
        );
    }

    #[test]
    fn full_rebuild_surfaces_an_unspawnable_interpreter() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        let err = coverage(CoverageArgs {
            path: root.to_path_buf(),
            source: Some(root.to_path_buf()),
            tests: Some(root.join("tests")),
            full: true,
            output: None,
            python: Some(root.join("no-such-python")),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        });
        assert!(err.is_err());
        assert!(!fingerprints_path(&root.join(".coverage")).exists());
    }

    #[cfg(unix)]
    #[test]
    fn full_rebuild_writes_baseline_only_when_pytest_passes() {
        assert!(full_rebuild_with_exit(0));
        assert!(!full_rebuild_with_exit(1));
    }

    /// Stand-in interpreter that ignores its args and exits `code`.
    #[cfg(unix)]
    fn fake_python(path: &Path, code: u8) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A DB measured over one source tree is rebuilt, not refreshed in place,
    /// when asked for another: an append run would only record the new tree.
    #[cfg(unix)]
    #[test]
    fn other_source_tree_forces_full_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        std::fs::write(base.join("fermut.toml"), "").unwrap();
        let db = make_db_with_files(&base);
        write_sources(&base, false);
        std::fs::create_dir_all(base.join("src/sub")).unwrap();
        std::fs::create_dir(base.join("tests")).unwrap();
        std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
        let py = base.join("python");
        fake_python(&py, 0);
        let args = |source: &str, full: bool| CoverageArgs {
            path: base.clone(),
            source: Some(base.join(source)),
            tests: Some(base.join("tests")),
            full,
            output: None,
            python: Some(py.clone()),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        };
        coverage(args("src", true)).unwrap();
        assert_eq!(recorded_source(&db, &base), Some(base.join("src")));

        coverage(args("src/sub", false)).unwrap();
        assert_eq!(recorded_source(&db, &base), Some(base.join("src/sub")));
    }

    /// A changed `conftest.py` re-runs its directory, never the conftest as a
    /// test path; a re-run that collects nothing (exit 5) has nothing left to
    /// measure, so it passes and advances the baseline rather than failing.
    #[cfg(unix)]
    #[test]
    fn incremental_conftest_change_collecting_nothing_passes() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        std::fs::write(
            base.join("fermut.toml"),
            "source_root = \"src\"\ntests = \"tests\"\ncoverage = \".coverage\"\n",
        )
        .unwrap();
        let db = make_db_with_files(&base);
        write_sources(&base, false);
        std::fs::create_dir(base.join("tests")).unwrap();
        std::fs::write(base.join("tests/conftest.py"), "\n").unwrap();
        std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
        let py = base.join("python");
        fake_python(&py, 0);
        let args = |full: bool| CoverageArgs {
            path: base.clone(),
            source: None,
            tests: None,
            full,
            output: None,
            python: Some(py.clone()),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        };
        assert!(coverage(args(true)).unwrap().passed);

        std::fs::write(base.join("tests/conftest.py"), "# autouse fixture\n").unwrap();
        let log = base.join("args.txt");
        std::fs::write(
            &py,
            format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 5\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(coverage(args(false)).unwrap().passed);
        let ran = std::fs::read_to_string(&log).unwrap();
        assert!(ran.contains("--cov-append"), "{ran}");
        assert!(ran.trim_end().ends_with(" tests"), "{ran}");
        assert!(!ran.contains("conftest.py"), "{ran}");
        assert_eq!(
            load_fingerprints(&db).unwrap().tests,
            current_fingerprints(&base.join("tests"), &base.join("src"), &base).tests,
            "baseline advanced"
        );
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_flag_rebuilds_once_then_sticks_until_full() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        std::fs::write(
            base.join("fermut.toml"),
            "source_root = \"src\"\ntests = \"tests\"\ncoverage = \".coverage\"\n",
        )
        .unwrap();
        let db = make_db_with_files(&base);
        write_sources(&base, false);
        std::fs::create_dir(base.join("tests")).unwrap();
        std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
        let py = base.join("python");
        let log = base.join("runs.txt");
        // One line per pytest run under coverage: the opt-in env, then argv.
        std::fs::write(
            &py,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--cov=*) echo \"[$FERMUT_SUBPROCESS_COVERAGE] $*\" >> '{}';; esac\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = |full: bool, subprocess: bool| CoverageArgs {
            path: base.clone(),
            source: None,
            tests: None,
            full,
            output: None,
            python: Some(py.clone()),
            pytest_args: vec![],
            runner: None,
            subprocess,
        };
        let last = || {
            let runs = std::fs::read_to_string(&log).unwrap();
            runs.lines().last().unwrap().to_string()
        };

        coverage(args(true, false)).unwrap();
        assert!(last().starts_with("[] "), "{}", last());
        assert!(!load_fingerprints(&db).unwrap().subprocess);

        // Turning it on rebuilds: tests not re-run would have no child lines.
        coverage(args(false, true)).unwrap();
        assert!(last().starts_with("[1] "), "{}", last());
        assert!(!last().contains("--cov-append"), "{}", last());
        assert!(load_fingerprints(&db).unwrap().subprocess);

        // A refresh without the flag keeps measuring children.
        std::fs::write(base.join("tests/test_foo.py"), "def test_u(): pass\n").unwrap();
        coverage(args(false, false)).unwrap();
        assert!(last().starts_with("[1] "), "{}", last());
        assert!(last().contains("--cov-append"), "{}", last());

        // A full rebuild without it turns it off.
        coverage(args(true, false)).unwrap();
        assert!(last().starts_with("[] "), "{}", last());
        assert!(!load_fingerprints(&db).unwrap().subprocess);
    }

    #[cfg(unix)]
    #[test]
    fn incremental_refresh_uncovered_change_then_failed_rerun() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        std::fs::write(
            base.join("fermut.toml"),
            "source_root = \"src\"\ntests = \"tests\"\ncoverage = \".coverage\"\n",
        )
        .unwrap();
        let db = make_db_with_files(base);
        write_sources(base, false);
        std::fs::write(base.join("src/baz.py"), "b = 1\n").unwrap();
        std::fs::create_dir(base.join("tests")).unwrap();
        std::fs::write(base.join("tests/test_foo.py"), "def test_t(): pass\n").unwrap();
        let py = base.join("python");
        fake_python(&py, 0);
        let args = |full: bool| CoverageArgs {
            path: base.to_path_buf(),
            source: None,
            tests: None,
            full,
            output: None,
            python: Some(py.clone()),
            pytest_args: vec!["-q".into()],
            runner: None,
            subprocess: false,
        };

        // 1. Forced full rebuild seeds the baseline.
        assert!(coverage(args(true)).unwrap().passed);
        let seeded = load_fingerprints(&db).unwrap();
        assert!(seeded.sources.contains_key("src/baz.py"));

        // 2. A source no DB context covers changes: nothing to re-run, but the
        //    baseline advances so it isn't re-detected forever.
        std::fs::write(base.join("src/baz.py"), "b = 2\n").unwrap();
        assert!(coverage(args(false)).unwrap().passed);
        let advanced = load_fingerprints(&db).unwrap();
        assert_ne!(advanced.sources["src/baz.py"], seeded.sources["src/baz.py"]);

        // 3. Both DB-recorded sources deleted: prune is skipped (all missing →
        //    likely a moved checkout) and their surviving coverer re-runs; the
        //    re-run fails, so the baseline must NOT advance.
        std::fs::remove_file(base.join("src/foo.py")).unwrap();
        std::fs::remove_file(base.join("src/bar.py")).unwrap();
        fake_python(&py, 1);
        assert!(!coverage(args(false)).unwrap().passed);
        let kept = load_fingerprints(&db).unwrap();
        assert!(
            kept.sources.contains_key("src/foo.py"),
            "baseline not advanced"
        );
        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            count(&conn, "SELECT count(*) FROM file"),
            2,
            "prune skipped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn full_rebuild_measures_source_outside_project_root() {
        let proj = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = proj.path();
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(outside.path().join("m.py"), "x = 1\n").unwrap();
        let py = root.join("python");
        fake_python(&py, 0);
        // No `.coverage` yet → the plain "run full suite" path.
        let out = coverage(CoverageArgs {
            path: root.to_path_buf(),
            source: Some(outside.path().to_path_buf()),
            tests: Some(root.join("tests")),
            full: false,
            output: None,
            python: Some(py),
            pytest_args: vec![],
            runner: None,
            subprocess: false,
        })
        .unwrap();
        assert!(out.passed);
        let fp = load_fingerprints(&root.join(".coverage")).unwrap();
        assert!(
            fp.sources.is_empty(),
            "outside-root sources have no rel key"
        );
    }
}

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
