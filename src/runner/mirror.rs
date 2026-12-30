//! Per-worker mirror of the project tree: build, patch, restore.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use super::{pristine, pytest_result, python, tail_lines};
use crate::config::IsolationMode;
use crate::emit::patch_source;
use crate::mutator::Mutant;
use crate::outcome::MutantOutcome;
use crate::sync::lock_recover;

/// `--keep-mirror`: the workdir of every mirror built since [`super::build`] turned
/// it on, left on disk. `None`: mirrors are deleted as usual.
pub(super) static KEPT_MIRRORS: std::sync::Mutex<Option<Vec<PathBuf>>> =
    std::sync::Mutex::new(None);

/// The mirror workdirs `--keep-mirror` left on disk, in build order.
pub fn kept_mirrors() -> Vec<PathBuf> {
    lock_recover(&KEPT_MIRRORS).clone().unwrap_or_default()
}

/// Build a one-shot, unprecompiled mirror (tests).
#[cfg(test)]
pub(crate) fn build_mirror(tests: &[PathBuf], mode: IsolationMode) -> Result<Mirror> {
    Mirror::build(tests, mode)
}

/// Build a one-shot mirror for a baseline run, precompiled like every worker
/// mirror: the baseline must see the same tree as the mutant runs
/// (`__pycache__` included), or a test that lists the package passes the
/// baseline and fails every mutant. Unlike [`with_worker_mirror`], this isn't
/// cached in a thread-local — the baseline runs once on the calling thread
/// before the rayon pool spins up, so there is nothing to reuse.
pub(crate) fn build_baseline_mirror(
    tests: &[PathBuf],
    mode: IsolationMode,
    python: Option<&Path>,
) -> Result<Mirror> {
    let mirror = Mirror::build(tests, mode)?;
    precompile(&mirror, &python::pytest_interpreter(python));
    Ok(mirror)
}

/// PYTHONPATH that makes the mirror's (possibly mutated) package win over an
/// editable install whose `.pth` points at the original source tree. Prepends
/// the mirror's `src/` and root, then the ambient PYTHONPATH. Shared by the
/// per-mutant run and the baseline run so both resolve imports identically.
pub(crate) fn mirror_pythonpath(mirror: &Mirror) -> Result<std::ffi::OsString> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mirror_src = mirror.root.join("src");
    if mirror_src.is_dir() {
        paths.push(mirror_src);
    }
    paths.push(mirror.root.clone());
    if let Some(existing) = std::env::var_os("PYTHONPATH") {
        paths.extend(std::env::split_paths(&existing).filter(|p| !p.as_os_str().is_empty()));
    }
    std::env::join_paths(&paths).context("joining PYTHONPATH")
}

/// Run `f` against this worker's mirror with `mutant`'s patch spliced in for the
/// duration of the call: reuse (or lazily build) the thread-local mirror, apply
/// the patch, invoke `f`, then revert the patch on scope exit via the guard.
/// Both runners funnel through here so the mirror-reuse + patch-lifecycle wiring
/// lives in exactly one place.
pub(crate) fn run_patched<F>(
    tests: &[PathBuf],
    mode: IsolationMode,
    python: Option<&Path>,
    mutant: &Mutant,
    f: F,
) -> Result<MutantOutcome>
where
    F: FnOnce(&Mirror) -> Result<MutantOutcome>,
{
    with_worker_mirror(tests, mode, python, |mirror| {
        let _guard = apply_patch(mirror, mutant)?;
        f(mirror)
    })
}

/// Per-worker mirror of the project tree. Built once on first use, then
/// reused for every mutant that worker handles.
pub(crate) struct Mirror {
    _workdir: tempfile::TempDir,
    pub root: PathBuf,
    /// The mirror copies of the tests paths, in the given order.
    pub tests: Vec<PathBuf>,
    pub project_root: PathBuf,
    /// `project_root` resolved, as it appears inside a node id (pytest starts
    /// from `getcwd()` and escapes the id; see [`id_path`]). Ids recorded in
    /// the real project embed it.
    project_real: String,
    /// `project_root` resolved, as Python prints it (unescaped).
    pub(super) project_shown: String,
    /// `root` as it appears inside a node id, for mapping ids.
    root_shown: String,
    /// pytest's temp root for runs in this mirror (`PYTEST_DEBUG_TEMPROOT`),
    /// beside the project copy. See [`super::configure_mirror_cmd`].
    pub pytest_temproot: PathBuf,
    /// The private `HOME` for runs in this mirror, beside the project copy.
    pub home: PathBuf,
    /// Directory beside (not inside) the project copy holding fermut's pytest
    /// reporter plugin and its per-run result files. Kept out of `root` so it
    /// can't be collected, imported by the project, or swept into a test path.
    pub plugin_dir: PathBuf,
}

/// Build a mirror at `tests`'s project root, drop it, return wall-clock
/// elapsed. Exposed so external benches (`examples/bench_isolation.rs`)
/// can measure each `IsolationMode` without poking at internal types.
#[doc(hidden)]
pub fn time_mirror_build(tests: &Path, mode: IsolationMode) -> Result<Duration> {
    let start = std::time::Instant::now();
    let m = Mirror::build(&[tests.to_path_buf()], mode)?;
    let elapsed = start.elapsed();
    drop(m);
    Ok(elapsed)
}

impl Mirror {
    /// The mirror copy of project file `file`.
    ///
    /// `file` and `project_root` can spell the same directory differently: on
    /// macOS the temp dir is `/var/...` but its canonical form is
    /// `/private/var/...`, and the CLI path and config-resolved `tests` path
    /// don't agree on which one they use. A plain `strip_prefix` then fails,
    /// so retry with both sides canonicalized. Never fall back to `file`
    /// itself: `root.join(<absolute>)` is that absolute path, so the mutant
    /// would be written into the user's real source tree.
    pub(super) fn target_for(&self, file: &Path) -> Result<PathBuf> {
        if let Ok(rel) = file.strip_prefix(&self.project_root) {
            return Ok(self.root.join(rel));
        }
        let canon_file = file
            .canonicalize()
            .with_context(|| format!("resolving mutant file {}", file.display()))?;
        let canon_root = self
            .project_root
            .canonicalize()
            .with_context(|| format!("resolving project root {}", self.project_root.display()))?;
        let rel = canon_file.strip_prefix(&canon_root).with_context(|| {
            format!(
                "mutant file {} is outside the mirrored project root {}",
                file.display(),
                self.project_root.display()
            )
        })?;
        Ok(self.root.join(rel))
    }

    pub(super) fn build(tests: &[PathBuf], mode: IsolationMode) -> Result<Self> {
        let mut workdir = tempfile::tempdir().context("creating workdir")?;
        if let Some(kept) = lock_recover(&KEPT_MIRRORS).as_mut() {
            workdir.disable_cleanup(true);
            kept.push(workdir.path().to_path_buf());
        }
        // Several paths always have a project (`util::root::resolve_tests`).
        let shared = crate::util::root::common_ancestor(tests).context("no tests path")?;
        let project_root = crate::util::project_root(&shared).unwrap_or_else(|| {
            shared
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| shared.clone())
        });
        // Resolved, so paths handed to pytest match its `getcwd()`. On macOS the
        // temp dir sits behind the `/var` → `/private/var` symlink, and pytest
        // would otherwise print ids for an absolute test path as
        // `../../var/…/project/tests/…`, unique per mirror.
        let base = workdir.path().canonicalize().context("resolving workdir")?;
        let root = base.join("project");
        copy_dir_all(&project_root, &root, mode)?;
        let tests_in_mirror = tests
            .iter()
            .map(|t| root.join(t.strip_prefix(&project_root).unwrap_or(t)))
            .collect();
        // Short name: tmp_path lands under it, and AF_UNIX socket paths in
        // tests are limited to ~104 bytes.
        let pytest_temproot = base.join("t");
        std::fs::create_dir_all(&pytest_temproot)
            .with_context(|| format!("mkdir -p {}", pytest_temproot.display()))?;
        let home = base.join("h");
        std::fs::create_dir_all(&home).with_context(|| format!("mkdir -p {}", home.display()))?;
        let plugin_dir = base.join("fermut-plugin");
        std::fs::create_dir_all(&plugin_dir)
            .with_context(|| format!("mkdir -p {}", plugin_dir.display()))?;
        let module = plugin_dir.join(format!("{}.py", pytest_result::REPORTER_MODULE));
        std::fs::write(&module, pytest_result::REPORTER_SOURCE)
            .with_context(|| format!("writing {}", module.display()))?;
        let project_shown = shown_path(
            &project_root
                .canonicalize()
                .unwrap_or_else(|_| project_root.clone()),
        );
        let project_real = py_unicode_escape(&project_shown);
        let root_shown = id_path(&root);
        Ok(Self {
            _workdir: workdir,
            root,
            tests: tests_in_mirror,
            project_root,
            project_real,
            project_shown,
            root_shown,
            pytest_temproot,
            home,
            plugin_dir,
        })
    }

    /// A node id recorded in the real project, as pytest names it in this
    /// mirror. Parametrize ids can embed an absolute path (werkzeug:
    /// `test_from_directory[/repo/tests/res-test.txt]`); in the mirror pytest
    /// generates the mirror's path instead, so the recorded id would not
    /// resolve (pytest exit 4, scored `error`). Only the part after the first
    /// `::` is rewritten; the file part is relative.
    pub(crate) fn id_into_mirror(&self, id: &str) -> String {
        match id.split_once("::") {
            Some((file, rest)) => format!(
                "{file}::{}",
                replace_path(rest, &self.project_real, &self.root_shown)
            ),
            None => id.to_string(),
        }
    }

    /// pytest output or reporter results from a run in this mirror, with the
    /// mirror path mapped back to the real project's, so node ids it names
    /// (killer, kill-set, `hung_in`) match the recorded coverage ids.
    pub(crate) fn text_from_mirror(&self, text: &str) -> String {
        replace_path(text, &self.root_shown, &self.project_real)
    }
}

/// A resolved path as it appears inside a pytest node id: in Python's form
/// ([`shown_path`]), escaped the way pytest escapes string parametrize
/// values (`unicode_escape`: `C:\\x`, `Jos\xe9`).
pub(super) fn id_path(p: &Path) -> String {
    py_unicode_escape(&shown_path(p))
}

/// Python's `s.encode("unicode_escape").decode("ascii")`.
fn py_unicode_escape(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ' '..='~' => out.push(c),
            c if (c as u32) < 0x100 => write!(out, "\\x{:02x}", c as u32).unwrap(),
            c if (c as u32) < 0x10000 => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => write!(out, "\\U{:08x}", c as u32).unwrap(),
        }
    }
    out
}

/// A resolved path as Python prints it. Windows `canonicalize` returns the
/// verbatim form (`\\?\C:\x`, `\\?\UNC\host\share`); `os.getcwd()` gives
/// `C:\x` / `\\host\share`, so ids would never match the verbatim string.
pub(super) fn shown_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    }
}

/// `text` with each occurrence of the path `from` replaced by `to`, where the
/// match is a whole path: `/repo` maps `/repo/x` and `[/repo]`, not the
/// sibling `/repo2/x` or the relative `fixtures/repo/x`. (A parametrize value
/// that is itself `/repo/...` is still mapped; text can't tell them apart.)
fn replace_path(text: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in text.match_indices(from) {
        let end = i + from.len();
        // `-` joins parametrize values (`[1-/repo/x]`), so it may precede.
        let starts = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || "_./\\".contains(c)));
        let ends = text[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || "_-.".contains(c)));
        if starts && ends {
            out.push_str(&text[last..i]);
            out.push_str(to);
            last = end;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// RAII guard: restores the original mirror file bytes on drop.
///
/// Holds the pre-patch bytes so a panic, timeout, or early return still
/// returns the worker's mirror to a clean state before the next mutant runs.
pub(crate) struct PatchGuard {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl Drop for PatchGuard {
    fn drop(&mut self) {
        let Some(bytes) = self.original.take() else {
            return;
        };
        if std::fs::write(&self.path, &bytes).is_ok() {
            return;
        }
        // Retry once — a transient failure (a concurrent reader still holding
        // the file, a momentary FS hiccup) may clear on a second try.
        if let Err(e) = std::fs::write(&self.path, &bytes) {
            // Drop can't return a Result, but a swallowed restore failure is
            // dangerous: the mirror file is left MUTATED, so every later mutant
            // this worker runs on that file measures against corrupt source and
            // may report bogus survivors/kills. At minimum, name the path.
            tracing::error!(
                path = %self.path.display(),
                error = %e,
                "failed to restore mirror file after mutant (retried once); \
                 file left MUTATED — later mutants on this file in this worker \
                 may report incorrect results"
            );
        }
    }
}

/// Write the mutant's patched source into the mirror, returning a guard
/// that reverts the file when dropped.
pub(crate) fn apply_patch(mirror: &Mirror, mutant: &Mutant) -> Result<PatchGuard> {
    let target = mirror.target_for(&mutant.file)?;

    let original_bytes = std::fs::read(&target)
        .with_context(|| format!("reading mirror file {}", target.display()))?;
    let original_str = std::str::from_utf8(&original_bytes)
        .with_context(|| format!("mirror file not utf8: {}", target.display()))?;
    let patched = patch_source(original_str, mutant.range, &mutant.replacement);

    let guard = PatchGuard {
        path: target.clone(),
        original: Some(original_bytes),
    };
    // Unlink first so hardlinked mirrors don't clobber the source file.
    // Plain `fs::write` reuses the existing inode in O_TRUNC mode; if that
    // inode is shared with the real source tree, the original loses its
    // bytes. Removing + rewriting gives us a fresh inode. Harmless under
    // copy/reflink too.
    let _ = std::fs::remove_file(&target);
    std::fs::write(&target, patched)
        .with_context(|| format!("writing patched mirror at {}", target.display()))?;
    Ok(guard)
}

/// A worker's mirror, with the tests paths and isolation it was built for.
type WorkerMirror = (Vec<PathBuf>, IsolationMode, Mirror, pristine::Pristine);

thread_local! {
    static WORKER_MIRROR: RefCell<Option<WorkerMirror>> = const { RefCell::new(None) };
}

/// Run `f` against this worker's mirror, building one on first call.
/// The mirror is rebuilt only if `tests` or isolation mode changes — neither
/// should within a run, or if putting it back after a run fails. A fresh
/// mirror is precompiled for `python` (the runner's `--python`, else pytest's
/// interpreter); see [`precompile`]. After `f`, files its tests left changed
/// are restored ([`pristine`]), so the next mutant sees the tree as built.
pub(crate) fn with_worker_mirror<F, T>(
    tests: &[PathBuf],
    mode: IsolationMode,
    python: Option<&Path>,
    f: F,
) -> Result<T>
where
    F: FnOnce(&Mirror) -> Result<T>,
{
    WORKER_MIRROR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let needs_build = !matches!(&*slot, Some((p, m, ..)) if p == tests && *m == mode);
        if needs_build {
            *slot = None;
            let mirror = build_baseline_mirror(tests, mode, python)?;
            let pristine = pristine::Pristine::take(&mirror.root, &mirror.project_root);
            *slot = Some((tests.to_vec(), mode, mirror, pristine));
        }
        let (_, _, mirror, pristine) = slot.as_mut().unwrap();
        let out = f(mirror);
        match pristine.restore(&mirror.project_root, mode) {
            Ok(dirty) if !dirty.is_empty() => warn_dirtied(&dirty),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("restoring the mirror after a run failed, rebuilding it: {e:#}");
                *slot = None;
            }
        }
        out
    })
}

fn warn_dirtied(dirty: &[PathBuf]) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    tracing::debug!("restored mirror paths a run left changed: {dirty:?}");
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let shown: Vec<_> = dirty
            .iter()
            .take(5)
            .map(|p| p.display().to_string())
            .collect();
        tracing::warn!(
            "tests changed files inside the project tree and didn't put them back ({}); \
             fermut restores its copy after each mutant, but a test that leaves the tree \
             changed when it fails isn't hermetic",
            shown.join(", ")
        );
    }
}

/// Compile the mirror's sources to checked-hash `.pyc` (PEP 552), so each
/// per-mutant process loads untouched project modules instead of recompiling
/// them (~3–12% per spawn on large projects). Safe against the stale-`.pyc`
/// false survivor that `copy_dir_all` prunes for: a checked-hash `.pyc` is
/// validated by a hash of the source bytes, not (mtime, size), so the mutated
/// file always misses and compiles from source, and `PYTHONDONTWRITEBYTECODE`
/// stops its bytecode being written back. Never use `unchecked-hash` here.
/// Best effort: a failure (unparseable file, wrong interpreter) only costs
/// the speedup.
///
/// Data directories of the tests get no `__pycache__` (see
/// [`prune_test_data_pycache`]).
pub(super) fn precompile(mirror: &Mirror, python: &Path) {
    let out = std::process::Command::new(python)
        .args([
            "-m",
            "compileall",
            "-q",
            "-j",
            "0",
            "--invalidation-mode",
            "checked-hash",
        ])
        .arg(&mirror.root)
        .stdin(std::process::Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => tracing::debug!(
            "precompiling mirror: compileall exited {}: {}",
            o.status,
            tail_lines(&String::from_utf8_lossy(&o.stdout), 5)
        ),
        Err(e) => tracing::debug!("precompiling mirror: can't run {}: {e}", python.display()),
    }
    for tests in &mirror.tests {
        prune_test_data_pycache(tests);
    }
}

/// Remove the `__pycache__` that [`precompile`] left in directories at or below
/// a tests path that aren't packages. Suites keep `.py` files there as data
/// and list the directory (black's `tests/data`), so an extra entry fails the
/// baseline. Little speed is lost: pytest compiles test modules itself. The
/// mirror is copied without `__pycache__`, so every one found is `precompile`'s.
fn prune_test_data_pycache(tests: &Path) {
    let dir = if tests.is_file() {
        tests.parent().unwrap_or(tests)
    } else {
        tests
    };
    let mut walk = walkdir::WalkDir::new(dir).into_iter();
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_dir() || entry.file_name() != "__pycache__" {
            continue;
        }
        walk.skip_current_dir();
        if entry.path().with_file_name("__init__.py").is_file() {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            tracing::debug!("removing {}: {e}", entry.path().display());
        }
    }
}

pub(super) fn copy_dir_all(src: &Path, dst: &Path, mode: IsolationMode) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("mkdir -p {}", dst.display()))?;
    // Mirror only the working source tree. A naive recursive copy duplicates the
    // entire project root per mutant — virtualenvs (`.venv`/`venv`), VCS metadata
    // (`.git`), tool caches, `node_modules`, local data dirs, and editor/agent
    // state (e.g. `.claude`). On a real project that can be gigabytes copied to
    // run tests against ~megabytes of source.
    //
    // What we prune:
    //   - named junk directories (`.git`, `.venv`, `.claude`, `.pytest_cache`, ...;
    //     see `util::is_pruned_dir_name`). Other hidden dirs like `.github` are
    //     kept: tests may read scripts or fixtures from them.
    //   - `__pycache__` directories and stray `.pyc`/`.pyo` files. CRITICAL for
    //     correctness, not just size: the mirror is reused across mutants, and a
    //     stale compiled `.pyc` whose (mtime, size) still validates against the
    //     patched `.py` makes Python import the ORIGINAL bytecode — the mutation
    //     silently doesn't apply and the mutant is falsely reported survived.
    //     Same-size mutations (e.g. `<`→`>`) are the worst case since the size
    //     check can't catch them. We also set PYTHONDONTWRITEBYTECODE on the test
    //     subprocess so pytest can't write fresh `.pyc` back mid-run.
    //   - directories matched by `.gitignore` (`venv`, `node_modules`, data dirs,
    //     ...), and ignored files outside Python packages (`coverage.json`, logs).
    //     Ignored files inside a package are build output the package imports
    //     or reads (`*.so`, compiled `*.mo`), so `copy_ignored_files` keeps them.
    //     Files git tracks anyway are in every checkout, so they are copied last.
    //
    // What we keep: hidden *files*. Dotfiles like `.env`, `.python-version`,
    // `.coveragerc`, `.flake8` are tiny but can change test behavior, so `hidden`
    // filtering stays off and we only drop the named directories. `require_git(false)`
    // keeps `.gitignore` honored even though the walk root need not be a git
    // checkout. Third-party deps load from the ambient interpreter (the `pytest`
    // on PATH), never from a copied virtualenv, so dropping `.venv` is safe.
    let walker = ignore::WalkBuilder::new(src)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .require_git(false)
        .parents(false)
        .filter_entry(|entry| {
            // Never prune the walk root.
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            let name = entry.file_name().to_str();
            // Drop junk directories and `__pycache__` (stale bytecode).
            !(is_dir && name.is_some_and(crate::util::is_pruned_dir_name))
        })
        .build();
    for entry in walker {
        let entry = entry?;
        let path = entry.path();
        let rel = path.strip_prefix(src).unwrap();
        let target = dst.join(rel);
        let file_type = entry
            .file_type()
            .with_context(|| format!("no file type for {}", path.display()))?;
        if file_type.is_dir() {
            std::fs::create_dir_all(&target)
                .with_context(|| format!("create mirror dir {}", target.display()))?;
            let in_package = rel
                .ancestors()
                .take_while(|a| !a.as_os_str().is_empty())
                .any(|a| src.join(a).join("__init__.py").is_file());
            copy_ignored_files(path, &target, mode, in_package)?;
        } else if file_type.is_file() {
            // Skip stray compiled bytecode outside `__pycache__` (e.g. legacy
            // sidecar `.pyc`); same staleness hazard as above.
            if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("pyc") | Some("pyo")
            ) {
                continue;
            }
            // Already copied by its directory's `copy_ignored_files` pass.
            if target.is_file() {
                continue;
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create mirror dir {}", parent.display()))?;
            }
            // A file deleted mid-walk (a filter's `<stem>_fermut_*.py` temp file,
            // written beside the source while workers build mirrors) is no
            // longer part of the project.
            if let Err(e) = clone_file(path, &target, mode) {
                if path.exists() {
                    return Err(e);
                }
            }
        }
    }
    for rel in crate::util::tracked_but_ignored(src) {
        let target = dst.join(&rel);
        if target.exists() {
            continue; // copied by `copy_ignored_files`
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create mirror dir {}", parent.display()))?;
        }
        clone_file(&src.join(&rel), &target, mode)?;
    }
    Ok(())
}

/// Copy the files directly in `dir` that `.gitignore` excluded but that are
/// part of the importable package:
/// - compiled extension modules (`*.so`, `*.pyd`) anywhere. A C extension
///   built in place (`build_ext --inplace`, editable installs) is what the
///   project imports; without it node ids parametrized on the extension
///   (markupsafe's `[markupsafe._speedups]`) don't exist, so pytest exits 4.
/// - any other file when `dir` sits inside a Python package (`in_package`):
///   build output generated into the package, like flaskbb's compiled `*.mo`
///   catalogues, without which its translation test fails in the mirror only.
///   Stray `.pyc`/`.pyo` stay out (stale-bytecode hazard).
///
/// Only directories the walk mirrors are scanned, so ignored trees (venvs,
/// build dirs) stay out, and out-of-package ignored files (`coverage.json`,
/// logs at the root) aren't copied.
fn copy_ignored_files(
    dir: &Path,
    target: &Path,
    mode: IsolationMode,
    in_package: bool,
) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        let ext = path.extension().and_then(|e| e.to_str());
        let keep = match ext {
            Some("so") | Some("pyd") => true,
            Some("pyc") | Some("pyo") => false,
            _ => in_package,
        };
        let to = target.join(path.file_name().unwrap());
        if keep && path.is_file() && !to.exists() {
            clone_file(&path, &to, mode)?;
        }
    }
    Ok(())
}

/// Materialize one mirror file from `src` to `dst` using the requested
/// isolation strategy, falling back to plain copy when the filesystem says
/// no (`EXDEV`, `EOPNOTSUPP`, ...). Anything other than a copy keeps
/// `apply_patch` from being a no-op safety risk because the patched file
/// is always unlinked before being rewritten.
pub(super) fn clone_file(src: &Path, dst: &Path, mode: IsolationMode) -> Result<()> {
    let attempt = match mode {
        // `reflink_or_copy` handles macOS clonefile + Linux ficlone + Windows
        // CoW, and falls back to `fs::copy` on filesystems that lack support.
        IsolationMode::Reflink | IsolationMode::Auto => reflink_copy::reflink_or_copy(src, dst)
            .map(|_| ())
            .map_err(anyhow::Error::from),
        IsolationMode::Hardlink => std::fs::hard_link(src, dst)
            .or_else(|_| std::fs::copy(src, dst).map(|_| ()))
            .map_err(anyhow::Error::from),
        IsolationMode::Copy => std::fs::copy(src, dst)
            .map(|_| ())
            .map_err(anyhow::Error::from),
    };
    attempt.with_context(|| {
        format!(
            "materializing {} -> {} (mode={})",
            src.display(),
            dst.display(),
            mode
        )
    })
}

#[cfg(test)]
pub(super) mod tests;
