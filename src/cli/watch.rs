//! Watch loop. Re-runs the mutation suite each time a `.py` file changes
//! under the source root or the tests dir. Debounces rapid event bursts
//! (saves, formatter on-save, batched git operations).
//!
//! Each re-run rebuilds the config, so an auto-managed `.coverage` is
//! refreshed for the tests that changed; the verdict cache then re-runs only
//! the mutants whose source or selected tests moved. A change that lands
//! while a run is in flight cancels it and starts over.
//!
//! Exit with Ctrl+C.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify::{event::EventKind, recommended_watcher, RecursiveMode, Watcher};
use tracing::info;

use crate::config::Config;
use crate::engine;
use crate::history::{self, HistoryEntry};
use crate::report::Report;

const DEBOUNCE: Duration = Duration::from_millis(500);
/// How often a running pass checks for a change that makes it stale.
const POLL: Duration = Duration::from_millis(100);

type Events = Receiver<notify::Result<notify::Event>>;

/// The watcher's events, filtered down to real content changes.
///
/// FSEvents (macOS) re-reports a file as modified when its content didn't
/// change — seen: a test file, over and over while pytest runs it — which
/// would cancel and restart every pass forever. So an event only counts
/// when a `.py` file's content differs from the last time it was seen.
// ponytail: no snapshot at start, so a file's first event always counts;
// at most one spurious pass per file.
struct Changes {
    rx: Events,
    seen: HashMap<PathBuf, Option<u64>>,
}

impl Changes {
    fn new(rx: Events) -> Self {
        Self {
            rx,
            seen: HashMap::new(),
        }
    }

    /// Whether `event` changed a watched `.py` file (recording what it saw).
    fn is_change(&mut self, event: &notify::Event) -> bool {
        if !is_interesting(event) {
            return false;
        }
        let mut changed = false;
        for p in event.paths.iter().filter(|p| is_python_path(p)) {
            let now = std::fs::read(p).ok().map(|bytes| {
                let mut h = DefaultHasher::new();
                bytes.hash(&mut h);
                h.finish()
            });
            changed |= self.seen.insert(p.clone(), now) != Some(now);
        }
        changed
    }

    /// The next event within `timeout`: `Ok(true)` when it is a change.
    fn poll(&mut self, timeout: Duration) -> Result<bool, RecvTimeoutError> {
        match self.rx.recv_timeout(timeout)? {
            Ok(e) => Ok(self.is_change(&e)),
            Err(e) => {
                tracing::warn!(error = %e, "watcher event error");
                Ok(false)
            }
        }
    }

    /// Block until a change arrives.
    fn wait(&mut self) -> Result<()> {
        loop {
            match self.poll(Duration::MAX) {
                Ok(true) => return Ok(()),
                Ok(false) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("watcher channel closed"),
            }
        }
    }

    /// Swallow the rest of a burst (still recording what changed).
    fn drain_debounce(&mut self) {
        let deadline = Instant::now() + DEBOUNCE;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if remaining.is_zero() || self.poll(remaining).is_err() {
                break;
            }
        }
    }
}

/// Run once, then loop forever re-running on `.py` changes.
///
/// `rebuild` makes the config for each re-run (so coverage refreshes after
/// test edits). The callback receives the `Report` plus a snapshot of the
/// history file taken *before* that pass's `engine::run` — the trend block's
/// "every earlier run" window, captured per pass in case an external writer
/// appended in between.
pub fn watch_loop<B, F>(cfg: &Config, rebuild: B, on_report: F) -> Result<()>
where
    B: Fn() -> Result<Config>,
    F: Fn(&Report, &[HistoryEntry]) -> Result<()>,
{
    let (tx, rx) = channel();
    let mut watcher = recommended_watcher(move |res| {
        let _ = tx.send(res);
    })
    .context("creating file watcher")?;
    // Watch before the first run, so an edit made during it isn't lost.
    for root in watch_roots(cfg) {
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .with_context(|| format!("watching {}", root.display()))?;
        info!(path = %root.display(), "watching for .py changes");
        eprintln!("watching {} — Ctrl+C to exit", root.display());
    }
    serve(cfg, Changes::new(rx), &rebuild, on_report)
}

/// The first pass, then `pump`. The first pass fails loudly: a broken setup
/// must not loop forever.
fn serve<B, F>(cfg: &Config, mut changes: Changes, rebuild: &B, on_report: F) -> Result<()>
where
    B: Fn() -> Result<Config>,
    F: Fn(&Report, &[HistoryEntry]) -> Result<()>,
{
    let prior = load_prior(cfg);
    let stale = match run_until_change(cfg, &mut changes)? {
        Some(report) => {
            on_report(&report, &prior)?;
            false
        }
        None => true,
    };
    pump(rebuild, &mut changes, on_report, stale)
}

/// The source root plus the tests dir, unless the source root holds it.
fn watch_roots(cfg: &Config) -> Vec<PathBuf> {
    let tests = cfg
        .tests
        .clone()
        .unwrap_or_else(|| crate::util::root::default_tests_dir(&cfg.source_root));
    let mut roots = vec![cfg.source_root.clone()];
    if tests.is_dir() && !tests.starts_with(&cfg.source_root) {
        roots.push(tests);
    }
    roots
}

/// Re-run after each change until the channel closes. `stale`: the previous
/// pass was cancelled by a change, so re-run without waiting.
fn pump<B, F>(rebuild: &B, changes: &mut Changes, on_report: F, mut stale: bool) -> Result<()>
where
    B: Fn() -> Result<Config>,
    F: Fn(&Report, &[HistoryEntry]) -> Result<()>,
{
    loop {
        if !stale {
            changes.wait()?;
        }
        changes.drain_debounce();
        eprintln!("change detected — re-running");
        stale = false;
        let cfg = match rebuild() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "re-run failed");
                continue;
            }
        };
        let prior = load_prior(&cfg);
        match run_until_change(&cfg, changes) {
            Ok(Some(report)) => {
                if let Err(e) = on_report(&report, &prior) {
                    tracing::warn!(error = %e, "re-run failed");
                }
            }
            Ok(None) => stale = true,
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "re-run failed"),
        }
    }
}

/// Run `cfg` on a worker thread while watching for changes. `Ok(None)`: a
/// change arrived mid-run, so the run was cancelled (its finished verdicts
/// stay cached) and its result is stale.
fn run_until_change(cfg: &Config, changes: &mut Changes) -> Result<Option<Report>> {
    let cancel = AtomicBool::new(false);
    std::thread::scope(|s| {
        let run = s.spawn(|| engine::run_cancellable(cfg, Some(&cancel)));
        while !run.is_finished() {
            match changes.poll(POLL) {
                Ok(true) => cancel.store(true, Ordering::Relaxed),
                Ok(false) | Err(RecvTimeoutError::Timeout) => {}
                // No more events can come: let the run finish undisturbed.
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let res = run.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        if cancel.load(Ordering::Relaxed) {
            eprintln!("changed during the run — restarting");
            return Ok(None);
        }
        res.map(|(report, _)| Some(report))
    })
}

fn load_prior(cfg: &Config) -> Vec<HistoryEntry> {
    if cfg.sidecars.history {
        history::load(&cfg.sidecars.history_path).unwrap_or_default()
    } else {
        Vec::new()
    }
}

fn is_interesting(event: &notify::Event) -> bool {
    if !matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return false;
    }
    event.paths.iter().any(|p| is_python_path(p))
}

fn is_python_path(p: &Path) -> bool {
    p.extension().and_then(|s| s.to_str()) == Some("py")
        && !path_contains_segment(p, ".fermut")
        && !path_contains_segment(p, "__pycache__")
}

fn path_contains_segment(p: &Path, needle: &str) -> bool {
    p.components()
        .any(|c| c.as_os_str().to_string_lossy() == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};
    use std::path::PathBuf;

    fn event(kind: EventKind, paths: &[&str]) -> notify::Event {
        notify::Event {
            kind,
            paths: paths.iter().map(PathBuf::from).collect(),
            attrs: Default::default(),
        }
    }

    #[test]
    fn python_source_is_watched() {
        assert!(is_python_path(Path::new("src/app.py")));
        assert!(is_python_path(Path::new("app.py")));
    }

    #[test]
    fn non_python_and_generated_paths_are_ignored() {
        // Wrong extension, or none at all.
        assert!(!is_python_path(Path::new("README.md")));
        assert!(!is_python_path(Path::new("Makefile")));
        // fermut's own artifacts and bytecode caches must not trigger re-runs,
        // even though the file ends in `.py`.
        assert!(!is_python_path(Path::new(".fermut/cache/x.py")));
        assert!(!is_python_path(Path::new("src/__pycache__/app.py")));
    }

    #[test]
    fn interesting_only_on_create_modify_remove_of_python() {
        for kind in [
            EventKind::Create(CreateKind::Any),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::Any),
        ] {
            assert!(is_interesting(&event(kind, &["src/app.py"])));
        }
        // Access events never re-run — they don't change the tree.
        assert!(!is_interesting(&event(
            EventKind::Access(AccessKind::Any),
            &["src/app.py"]
        )));
        // A qualifying event kind but no `.py` path → not interesting.
        assert!(!is_interesting(&event(
            EventKind::Modify(ModifyKind::Any),
            &["notes.txt"]
        )));
    }

    #[test]
    fn interesting_when_any_path_in_batch_is_python() {
        // notify batches multiple paths; one Python file is enough.
        let ev = event(
            EventKind::Modify(ModifyKind::Any),
            &["notes.txt", "src/app.py"],
        );
        assert!(is_interesting(&ev));
    }

    #[test]
    fn path_contains_segment_matches_only_whole_components() {
        assert!(path_contains_segment(Path::new("a/.fermut/b"), ".fermut"));
        // Substring of a component must not match.
        assert!(!path_contains_segment(
            Path::new("a/my.fermut.bak/b"),
            ".fermut"
        ));
    }

    #[test]
    fn drain_debounce_returns_after_events_then_disconnect() {
        // Queued events are consumed (the Ok branch), then a dropped sender
        // ends the drain via Disconnected without waiting out the full window.
        let (tx, rx) = channel();
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["a.py"])))
            .unwrap();
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["b.py"])))
            .unwrap();
        drop(tx);
        let start = Instant::now();
        Changes::new(rx).drain_debounce();
        assert!(start.elapsed() < DEBOUNCE, "must not block for full window");
    }

    #[test]
    fn only_content_changes_count() {
        // FSEvents re-reports unchanged files; same bytes must not re-run.
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("m.py");
        std::fs::write(&f, "x = 1\n").unwrap();
        let ev = event(EventKind::Modify(ModifyKind::Any), &[f.to_str().unwrap()]);
        let mut changes = Changes::new(channel().1);
        assert!(changes.is_change(&ev), "first sighting counts");
        assert!(!changes.is_change(&ev), "same content again");
        std::fs::write(&f, "x = 2\n").unwrap();
        assert!(changes.is_change(&ev), "new content");
        std::fs::remove_file(&f).unwrap();
        assert!(changes.is_change(&ev), "deleted");
        assert!(!changes.is_change(&ev), "still deleted");
    }

    fn tiny_project(root: &Path) {
        std::fs::write(root.join("fermut.toml"), "").unwrap();
        std::fs::write(root.join("calc.py"), "def adult(x):\n    return x >= 18\n").unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("tests/test_calc.py"),
            "from calc import adult\n\ndef test_adult():\n    assert adult(18)\n    assert not adult(17)\n",
        )
        .unwrap();
    }

    fn config(root: &Path, python: Option<PathBuf>, no_history: bool) -> Config {
        crate::cli::build_config::build_config(
            root.to_path_buf(),
            crate::cli::RunConfigArgs {
                tests: Some(root.join("tests")),
                jobs: Some(1),
                timeout: Some(30),
                python,
                history_path: Some(root.join("history.jsonl")),
                no_history,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn load_prior_reads_history_only_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let entry: HistoryEntry = serde_json::from_value(serde_json::json!({
            "timestamp": "t1", "mutation_score": 50.0, "killed": 1,
            "survived": 1, "timed_out": 0, "skipped": 0, "errored": 0
        }))
        .unwrap();
        history::append(&tmp.path().join("history.jsonl"), &entry).unwrap();
        assert_eq!(load_prior(&config(tmp.path(), None, false)).len(), 1);
        assert!(load_prior(&config(tmp.path(), None, true)).is_empty());
    }

    #[test]
    fn watch_loop_surfaces_initial_run_failure_without_calling_back() {
        // A broken interpreter fails the initial run; the loop must return
        // that error instead of entering the (endless) watch phase.
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let cfg = config(tmp.path(), Some(tmp.path().join("no-such-python")), true);
        // FSEvents (macOS) can replay the files `tiny_project` just wrote,
        // cancelling the pass; `pump` then rebuilds. Panic there to get out
        // of the endless loop. Either way the handler never runs.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            watch_loop(&cfg, || panic!("replayed"), |_, _| unreachable!())
        }));
        match res {
            Ok(r) => assert!(r.is_err()),
            Err(p) => assert_eq!(p.downcast_ref::<&str>(), Some(&"replayed")),
        }
    }

    #[test]
    fn watch_loop_fails_when_source_root_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        tiny_project(&root);
        let cfg = config(&root, None, true);
        std::fs::remove_dir_all(&root).unwrap();
        let err = watch_loop(&cfg, || unreachable!(), |_, _| unreachable!()).unwrap_err();
        assert!(format!("{err:#}").contains("watching"), "got: {err:#}");
    }

    #[test]
    fn watch_roots_add_tests_dir_only_outside_source_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        tiny_project(root);
        std::fs::create_dir(root.join("src")).unwrap();
        // Source root `src/`, tests at `tests/`: both watched.
        let mut cfg = config(root, None, true);
        cfg.source_root = root.join("src");
        assert_eq!(
            watch_roots(&cfg),
            vec![root.join("src"), root.join("tests")]
        );
        // Source root is the project: `tests/` is already under it.
        cfg.source_root = root.to_path_buf();
        assert_eq!(watch_roots(&cfg), vec![root.to_path_buf()]);
    }

    #[test]
    #[ignore = "requires pytest on PATH"]
    fn change_during_run_cancels_it() {
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let cfg = config(tmp.path(), None, true);
        // The change is already queued: the first poll sees it while the
        // baseline is still running, so the run must come back cancelled.
        let (tx, rx) = channel();
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["calc.py"])))
            .unwrap();
        let mut changes = Changes::new(rx);
        assert!(run_until_change(&cfg, &mut changes).unwrap().is_none());
        // Uninteresting events don't cancel: the report comes back.
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["a.txt"])))
            .unwrap();
        let report = run_until_change(&cfg, &mut changes)
            .unwrap()
            .expect("not cancelled");
        assert!(!report.outcomes.is_empty());
    }

    /// Queue: a watcher error, an uninteresting event, then a `.py` change;
    /// the sender is dropped so `pump` exits after one re-run.
    fn one_change() -> Changes {
        let (tx, rx) = channel();
        tx.send(Err(notify::Error::generic("boom"))).unwrap();
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["a.txt"])))
            .unwrap();
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["a.py"])))
            .unwrap();
        Changes::new(rx)
    }

    #[test]
    fn pump_survives_failed_rerun_and_stops_when_channel_closes() {
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let cfg = config(tmp.path(), Some(tmp.path().join("no-such-python")), true);
        // A failed run must not reach the handler.
        let rebuild = || Ok(cfg.clone());
        let err = pump(&rebuild, &mut one_change(), |_, _| unreachable!(), false).unwrap_err();
        assert!(
            err.to_string().contains("watcher channel closed"),
            "got: {err}"
        );
    }

    #[test]
    fn pump_survives_failed_rebuild() {
        // A config that no longer builds (bad edit to fermut.toml) warns and
        // waits for the next change instead of ending the watch.
        let err = pump(
            &|| anyhow::bail!("bad config"),
            &mut one_change(),
            |_, _| unreachable!(),
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("watcher channel closed"),
            "got: {err}"
        );
    }

    #[test]
    #[ignore = "requires pytest on PATH"]
    fn pump_reruns_on_python_change_and_tolerates_handler_error() {
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let cfg = config(tmp.path(), None, true);
        let calls = std::cell::Cell::new(0);
        let rebuild = || Ok(cfg.clone());
        let err = pump(
            &rebuild,
            &mut one_change(),
            |report, _| {
                calls.set(calls.get() + 1);
                assert!(!report.outcomes.is_empty());
                anyhow::bail!("handler failed")
            },
            false,
        )
        .unwrap_err();
        assert_eq!(calls.get(), 1, "exactly one re-run for one .py change");
        assert!(
            err.to_string().contains("watcher channel closed"),
            "got: {err}"
        );
    }

    #[test]
    fn serve_reruns_at_once_when_first_pass_is_cancelled() {
        // A change queued before the first pass cancels it; `serve` must then
        // re-run without waiting for another change. The rebuild fails, so
        // `pump` waits, finds the channel closed and returns.
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let cfg = config(tmp.path(), Some(tmp.path().join("no-such-python")), true);
        let (tx, rx) = channel();
        tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["a.py"])))
            .unwrap();
        drop(tx);
        let rebuilds = std::cell::Cell::new(0);
        let rebuild = || {
            rebuilds.set(rebuilds.get() + 1);
            anyhow::bail!("bad config")
        };
        let err = serve(&cfg, Changes::new(rx), &rebuild, |_, _| unreachable!()).unwrap_err();
        assert!(
            err.to_string().contains("watcher channel closed"),
            "got: {err}"
        );
        assert_eq!(rebuilds.get(), 1, "re-ran once without a new change");
    }

    #[test]
    #[ignore = "requires pytest on PATH"]
    fn serve_reports_first_pass_then_waits_for_a_change() {
        // The first pass reaches the handler, then `pump` waits for a change.
        // A closed channel instead of a real watcher (so the wait ends):
        // FSEvents can replay the files written just above and cancel the pass.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"w\"\n").unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(
            root.join("fermut.toml"),
            "source_root = \"src\"\ntests = \"tests\"\nty_filter = false\n",
        )
        .unwrap();
        std::fs::write(root.join("src/m.py"), "def f(a):\n    return a + 1\n").unwrap();
        std::fs::write(
            root.join("tests/test_m.py"),
            "import m\n\n\ndef test_f():\n    assert m.f(1) == 2\n",
        )
        .unwrap();
        let cfg =
            crate::cli::build_config::build_config(root.join("src"), Default::default()).unwrap();
        let seen = std::cell::Cell::new(0usize);
        // Bound and dropped: a `channel().1` temporary would keep the sender
        // alive for the whole statement, and `pump` would wait forever.
        let (tx, rx) = channel();
        drop(tx);
        let err = serve(
            &cfg,
            Changes::new(rx),
            &|| unreachable!(),
            |report: &Report, _prior: &[HistoryEntry]| {
                seen.set(report.outcomes.len());
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("watcher channel closed"),
            "got: {err}"
        );
        assert!(seen.get() > 0, "initial run produced outcomes");
    }

    #[test]
    #[ignore = "requires pytest on PATH"]
    fn pump_reruns_at_once_when_a_pass_is_cancelled() {
        // The first rebuild queues a change and drops the sender, so that
        // pass is cancelled; `pump` must re-run without waiting. The second
        // rebuild fails, so `pump` waits, finds the channel closed and returns.
        let tmp = tempfile::tempdir().unwrap();
        tiny_project(tmp.path());
        let cfg = config(tmp.path(), None, true);
        let (tx, rx) = channel();
        let tx = std::cell::RefCell::new(Some(tx));
        let rebuilds = std::cell::Cell::new(0);
        let rebuild = || {
            rebuilds.set(rebuilds.get() + 1);
            let tx = tx.borrow_mut().take().context("second rebuild")?;
            tx.send(Ok(event(EventKind::Modify(ModifyKind::Any), &["a.py"])))?;
            Ok(cfg.clone())
        };
        let err = pump(&rebuild, &mut Changes::new(rx), |_, _| unreachable!(), true).unwrap_err();
        assert!(
            err.to_string().contains("watcher channel closed"),
            "got: {err}"
        );
        assert_eq!(rebuilds.get(), 2);
    }
}
