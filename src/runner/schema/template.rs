//! The template process every schemata worker shares, and the fork protocol
//! over its stdio.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tracing::{debug, info, warn};

use super::{fork_headroom, in_ranges, tail, Schema, RSTEST_ENV};
use crate::runner::pytest_result::RunResult;
use crate::runner::{configure_mirror_cmd, Mirror};
use crate::sync::lock_recover;

/// Waiting for a template's `{"pid"}` after a request: a fork is instant, so
/// missing this means the template is wedged.
const FORK_TIMEOUT: Duration = Duration::from_secs(30);

/// Waiting for the result past the run's timeout: the template enforces the
/// timeout itself and only has to kill and reap the child. Missing this means
/// the template is wedged.
const REAP_GRACE: Duration = Duration::from_secs(5);

/// At drop, how long the template gets after stdin's EOF to kill and reap its
/// running children before it is killed itself.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// One forked run, as the template reported it.
pub(crate) struct Served {
    /// `None` when it timed out (the child was killed).
    pub(crate) status: Option<ExitStatus>,
    pub(crate) result: RunResult,
    pub(crate) wall: Duration,
    /// Traceback when the child itself broke rather than a test failing.
    pub(crate) error: Option<String>,
    /// The tests the child ran, in order.
    pub(crate) ran: Vec<String>,
    /// First line of each failed test's error.
    pub(crate) why: HashMap<String, String>,
    /// A kill or hang that the same tests reproduce with no mutant active:
    /// not the mutant's doing (see [`super::SchemaRunner::confirm`]).
    pub(crate) unconfirmed: bool,
    /// A kill that didn't happen again when the same tests re-ran with the
    /// mutant active (see [`super::SchemaRunner::reproduces`]).
    pub(crate) unreproduced: bool,
    /// Re-run in coverage order after the selected order failed with no
    /// mutant active; the spawn path can't stand in for it (it reorders).
    pub(crate) reordered: bool,
    /// How a run the template gave more time (see [`crate::runner::stall`]) ran out
    /// of it, with the extended budget; `None` unless it was extended and
    /// timed out.
    pub(crate) stall: Option<(crate::runner::stall::Stall, Duration)>,
}

#[derive(Deserialize)]
pub(super) struct Ready {
    pub(super) ready: bool,
    #[serde(default, rename = "unsafe")]
    pub(super) unsafe_ranges: Vec<(u64, u64)>,
    #[serde(default)]
    pub(super) error: Option<String>,
    /// Third-party daemon threads the template allowed (name and code).
    #[serde(default)]
    pub(super) threads: Vec<String>,
    /// The template's private writable memory (Linux): every fork inherits
    /// it, and its `RLIMIT_DATA` cap counts it.
    #[serde(default)]
    pub(super) data: Option<u64>,
    /// On a refusal: the schematized files in the traceback of the first
    /// collection error.
    #[serde(default)]
    pub(super) files: Vec<PathBuf>,
}

/// A template that refused to serve, and the schematized files it blames.
#[derive(Debug)]
pub(super) struct Refused {
    pub(super) message: String,
    pub(super) files: Vec<PathBuf>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Read only to keep replies in step: the template does any killing.
#[derive(Deserialize)]
pub(super) struct Pid {
    pub(super) pid: u32,
}

#[derive(Deserialize)]
pub(super) struct Done {
    pub(super) status: i32,
    #[serde(default)]
    pub(super) timed_out: bool,
    #[serde(default)]
    pub(super) failed: Vec<String>,
    #[serde(default)]
    pub(super) test_secs: f64,
    #[serde(default)]
    pub(super) unfinished: Option<String>,
    #[serde(default)]
    pub(super) unfinished_since: Option<f64>,
    /// The total budget the template extended a slow run to.
    #[serde(default)]
    pub(super) extended: Option<f64>,
    #[serde(default)]
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) ran: Vec<String>,
    #[serde(default)]
    pub(super) why: HashMap<String, String>,
    #[serde(default)]
    pub(super) out: Option<String>,
}

/// The template process every worker shares, and the protocol over its
/// stdio: requests carry an id, the template forks each at once and answers
/// with that id, so many children run side by side under one parent that
/// imported and collected the suite once.
pub(super) struct Template {
    pub(super) child: Mutex<Child>,
    /// Memory cap the watchdog holds each forked child to (macOS; on Linux
    /// the child sets its own rlimit).
    pub(super) mem_cap: Option<u64>,
    /// `None` once [`Drop`] closed it: EOF tells the template to stop.
    pub(super) stdin: Mutex<Option<ChildStdin>>,
    /// Requests waiting on an answer, by id; the reader thread routes lines to
    /// them and drops them all when the template exits.
    pub(super) waiting: Arc<Mutex<HashMap<u64, mpsc::Sender<String>>>>,
    pub(super) next_id: AtomicU64,
    /// Index ranges of functions that ran inside the template before forking.
    pub(super) unsafe_ranges: Vec<(u64, u64)>,
    /// The schema's mirror; node ids are mapped in and out of it.
    pub(super) mirror: Arc<Mirror>,
    /// The template's stderr (and its children's), for [`Self::post_mortem`].
    pub(super) log: tempfile::NamedTempFile,
}

/// Set on the macOS template, from its start, so forked children never reach
/// system code that isn't fork-safe. A value the user exports wins.
const MACOS_FORK_ENV: &[(&str, &str)] = &[
    // Unified logging: a child that reads a system preference (PDFium's
    // CoreGraphics, psycopg's Kerberos) dies in `_os_log_preferences_refresh`.
    ("OS_ACTIVITY_MODE", "disable"),
    // libpq negotiates GSS encryption when the user holds Kerberos tickets,
    // and that init segfaults in a fork (`connect_start`): healthchecks on
    // Postgres crashed 12/12 forks, 0/12 with this. Test databases don't need
    // GSS encryption.
    ("PGGSSENCMODE", "disable"),
];

fn set_unless_exported(cmd: &mut Command, vars: &[(&str, &str)], exported: impl Fn(&str) -> bool) {
    for (key, value) in vars {
        if !exported(key) {
            cmd.env(key, value);
        }
    }
}

impl Template {
    pub(super) fn start(schema: &Schema) -> Result<Self> {
        let mut cmd = Command::new(&schema.python);
        cmd.args(&schema.serve_args);
        configure_mirror_cmd(&mut cmd, &schema.mirror, schema.private_home)?;
        cmd.env_remove("FM_ACTIVE");
        if schema.rstest {
            cmd.env(RSTEST_ENV, "1");
        }
        if cfg!(target_os = "macos") {
            set_unless_exported(&mut cmd, MACOS_FORK_ENV, |k| std::env::var_os(k).is_some());
        }
        // The template stays uncapped; each forked child caps itself.
        match schema.mem_cap {
            Some(bytes) => cmd.env(crate::runner::memory::CAP_ENV, bytes.to_string()),
            None => cmd.env_remove(crate::runner::memory::CAP_ENV),
        };
        crate::runner::log_command("the schemata template", &cmd);
        let log = tempfile::NamedTempFile::new_in(&schema.mirror.plugin_dir)
            .context("creating template log")?;
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log.as_file().try_clone()?)
            .spawn()
            .context("starting a schemata template")?;
        let stdin = child.stdin.take().context("template stdin")?;
        let stdout = child.stdout.take().context("template stdout")?;
        let waiting: Arc<Mutex<HashMap<u64, mpsc::Sender<String>>>> = Arc::default();
        let (ready_tx, ready_rx) = mpsc::channel();
        let routes = Arc::clone(&waiting);
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            if let Some(Ok(line)) = lines.next() {
                let _ = ready_tx.send(line);
            }
            for line in lines {
                let Ok(line) = line else { break };
                let id = serde_json::from_str::<Routed>(&line)
                    .ok()
                    .and_then(|r| r.id);
                if let Some(tx) = id.and_then(|id| lock_recover(&routes).get(&id).cloned()) {
                    let _ = tx.send(line);
                }
            }
            lock_recover(&routes).clear(); // every waiter sees the exit
        });
        let stderr_tail = || tail(&std::fs::read_to_string(log.path()).unwrap_or_default(), 40);
        let line = recv(&ready_rx, schema.ready_timeout).with_context(|| {
            format!(
                "template never became ready; its stderr:\n{}",
                stderr_tail()
            )
        })?;
        let ready: Ready =
            serde_json::from_str(&line).context("parsing the template's ready line")?;
        if !ready.ready {
            // pytest says why it stopped (usage error, conftest import
            // failure) on stderr; stdout went to /dev/null.
            let error = ready.error.unwrap_or_default();
            let message = match stderr_tail() {
                t if t.trim().is_empty() => format!("template refused: {error}"),
                t => format!("template refused: {error}; its stderr:\n{t}"),
            };
            return Err(Refused {
                message,
                files: ready.files,
            }
            .into());
        }
        if let (Some(data), Some(cap)) = (ready.data, schema.mem_cap) {
            match fork_headroom(data, cap) {
                (true, msg) => warn!(
                    "--{msg}: tests that allocate may fail in a fork with MemoryError; \
                     raise --max-memory / max_memory"
                ),
                (false, msg) => info!("{msg}"),
            }
        }
        if !ready.threads.is_empty() {
            info!(
                "schemata: forking beside third-party daemon thread(s): {}",
                ready.threads.join(", ")
            );
        }
        debug!(unsafe_ranges = ?ready.unsafe_ranges, "template ready");
        Ok(Self {
            child: Mutex::new(child),
            mem_cap: schema.mem_cap,
            stdin: Mutex::new(Some(stdin)),
            waiting,
            next_id: AtomicU64::new(0),
            unsafe_ranges: ready.unsafe_ranges,
            mirror: Arc::clone(&schema.mirror),
            log,
        })
    }

    /// How the template ended, for the warning when it stops answering: its
    /// exit status (an OOM kill shows as SIGKILL) and its stderr's tail.
    pub(super) fn post_mortem(&self) -> String {
        let mut status = None;
        for _ in 0..20 {
            status = lock_recover(&self.child).try_wait().ok().flatten();
            if status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = status.map_or("; it is still running".to_string(), |s| {
            format!("; it exited ({s})")
        });
        let stderr = tail(
            &std::fs::read_to_string(self.log.path()).unwrap_or_default(),
            40,
        );
        if stderr.trim().is_empty() {
            status
        } else {
            format!("{status}; its stderr:\n{stderr}")
        }
    }

    pub(super) fn is_unsafe(&self, idx: u64) -> bool {
        in_ranges(&self.unsafe_ranges, idx)
    }

    pub(super) fn request(
        &self,
        idx: u64,
        ids: Option<&[String]>,
        all: bool,
        timeout: Duration,
    ) -> Result<Served> {
        self.request_extending(idx, ids, all, timeout, timeout)
    }

    /// [`Self::request`], where the template may extend a run still making
    /// progress at `timeout` up to `ceiling` in all (see [`crate::runner::stall`]).
    pub(super) fn request_extending(
        &self,
        idx: u64,
        ids: Option<&[String]>,
        all: bool,
        timeout: Duration,
        ceiling: Duration,
    ) -> Result<Served> {
        let mut req = serde_json::json!({"idx": idx, "ids": ids, "all": all});
        if ceiling > timeout {
            req["ceiling"] = ceiling.as_secs_f64().into();
        }
        self.send(&req, timeout)
    }

    pub(super) fn send(&self, req: &serde_json::Value, timeout: Duration) -> Result<Served> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lock_recover(&self.waiting).insert(id, tx);
        let answer = self.exchange(id, req, &rx, timeout);
        lock_recover(&self.waiting).remove(&id);
        answer
    }

    pub(super) fn exchange(
        &self,
        id: u64,
        req: &serde_json::Value,
        rx: &Receiver<String>,
        timeout: Duration,
    ) -> Result<Served> {
        let mut req = req.clone();
        req["id"] = id.into();
        // The template kills a child past `timeout` itself: it alone knows the
        // child isn't reaped yet, so its group id can't have been recycled.
        req["timeout"] = timeout.as_secs_f64().into();
        // The sending worker's test-DB name, as its spawns get it: children
        // run side by side, so the template's own would be shared.
        if let Some(suffix) = crate::runner::db_suffix() {
            req["db_suffix"] = suffix.into();
        }
        // Ids as pytest names them in the mirror (parametrize ids can embed
        // the project path), and results mapped back, as on the spawn path.
        let into_mirror = |v: &serde_json::Value| -> Option<serde_json::Value> {
            v.as_str().map(|id| self.mirror.id_into_mirror(id).into())
        };
        if let Some(ids) = req["ids"].as_array_mut() {
            for v in ids.iter_mut() {
                if let Some(mapped) = into_mirror(v) {
                    *v = mapped;
                }
            }
        }
        if let Some(mapped) = into_mirror(&req["after"]) {
            req["after"] = mapped;
        }
        {
            let mut guard = lock_recover(&self.stdin);
            let stdin = guard.as_mut().context("the template was stopped")?;
            writeln!(stdin, "{req}").context("sending a request")?;
            stdin.flush().context("sending a request")?;
        }
        let pid: Pid =
            serde_json::from_str(&recv(rx, FORK_TIMEOUT)?).context("parsing the fork reply")?;
        let started = Instant::now();
        let watch = crate::runner::memory::watch(pid.pid, self.mem_cap);
        // An extended run may take up to its ceiling.
        let most = req["ceiling"]
            .as_f64()
            .map_or(timeout, |c| timeout.max(Duration::from_secs_f64(c)));
        let line = recv(rx, most + REAP_GRACE)?;
        drop(watch);
        let wall = started.elapsed();
        let done: Done = serde_json::from_str(&line).context("parsing the run result")?;
        // The template answers right after the kill: stopped ≈ now.
        let stall = done.extended.filter(|_| done.timed_out).map(|total| {
            let s = crate::runner::stall::Stall::new(
                done.unfinished_since,
                std::time::SystemTime::now(),
                done.ran.len(),
                req["ids"].as_array().map_or(0, Vec::len),
            );
            (s, Duration::from_secs_f64(total))
        });
        let from_mirror = |id: String| self.mirror.text_from_mirror(&id);
        Ok(Served {
            status: (!done.timed_out).then(|| ExitStatus::from_raw(done.status)),
            result: RunResult {
                failures: done.failed.into_iter().map(from_mirror).collect(),
                killer_output: done.out,
                unfinished: done.unfinished.map(from_mirror),
                test_secs: done.test_secs,
                ..RunResult::default()
            },
            wall,
            error: done.error,
            ran: done.ran.into_iter().map(from_mirror).collect(),
            why: done
                .why
                .into_iter()
                .map(|(id, why)| (from_mirror(id), why))
                .collect(),
            unconfirmed: false,
            unreproduced: false,
            reordered: false,
            stall,
        })
    }
}

/// Just enough of a template line to route it.
#[derive(Deserialize)]
pub(super) struct Routed {
    pub(super) id: Option<u64>,
}

fn recv(rx: &Receiver<String>, timeout: Duration) -> Result<String> {
    match rx.recv_timeout(timeout) {
        Ok(line) => Ok(line),
        Err(RecvTimeoutError::Timeout) => bail!("no answer within {timeout:?}"),
        Err(RecvTimeoutError::Disconnected) => bail!("the template exited"),
    }
}

impl Drop for Template {
    fn drop(&mut self) {
        // EOF on stdin ends it cleanly: it SIGKILLs its running children's
        // groups first. Killed outright, it couldn't, and a child in a hanging
        // mutant would spin forever. The kill covers a wedged template.
        drop(
            self.stdin
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        let child = self.child.get_mut().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + STOP_GRACE;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_fork_env_keeps_what_the_user_exported() {
        let mut cmd = Command::new("python");
        set_unless_exported(&mut cmd, MACOS_FORK_ENV, |k| k == "PGGSSENCMODE");
        let set: Vec<_> = cmd.get_envs().collect();
        assert_eq!(
            set,
            [(
                std::ffi::OsStr::new("OS_ACTIVITY_MODE"),
                Some(std::ffi::OsStr::new("disable"))
            )]
        );
        assert!(MACOS_FORK_ENV.contains(&("PGGSSENCMODE", "disable")));
    }

    #[test]
    fn recv_names_a_silent_and_an_exited_template() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let err = recv(&rx, Duration::from_millis(10)).unwrap_err();
        assert!(err.to_string().contains("no answer within"), "{err}");
        tx.send("hi".into()).unwrap();
        assert_eq!(recv(&rx, Duration::from_millis(10)).unwrap(), "hi");
        drop(tx);
        let err = recv(&rx, Duration::from_millis(10)).unwrap_err();
        assert!(err.to_string().contains("exited"), "{err}");
    }
}
