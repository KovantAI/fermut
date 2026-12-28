//! Per-mutant test selection: which node ids a pytest run gets, in what
//! order, and whether they fit on the command line.

use std::ffi::OsString;
use std::io::Write;
use std::mem::size_of;
use std::process::Command;

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

/// Whether to capture the per-mutant pytest stdout to learn the killing test.
/// Only worth it when something consumes the killer — smart ordering or the
/// killer-keyed cache (`learn`) — AND more than one test was selected: with a
/// single selected test the killer is that test (no parse needed), and with
/// zero there's nothing to name, so the pipe + read + `-rfE` are pure
/// overhead. Kept pure so the wiring is tested.
#[must_use]
fn should_capture(learn: bool, selected_len: usize) -> bool {
    learn && selected_len > 1
}

/// Per-mutant test selection: either coverage-selected node ids or the
/// whole-tests-dir sweep. Returned by [`select_args`] so the caller keeps the
/// sweep path as an `OsStr` (no lossy conversion) while the id wiring stays pure
/// and testable.
pub(super) enum Selection {
    /// Positional args to append after the base flags: the (reordered) node
    /// ids, plus `-rfE` when `capture` is set so the summary names the killer.
    Ids { args: Vec<String>, capture: bool },
    /// No coverage selection → run the whole tests dir. Never captures.
    Sweep,
}

/// Decide the per-mutant selection. Pure — no mirror, no spawn — so the arg
/// wiring (smart reordering, the `-rfE` capture flag, and the sweep fallback)
/// is unit-tested without launching pytest. `ids` is the coverage selection;
/// `None` or empty falls back to [`Selection::Sweep`]. `capture_killer` asks
/// for the killer from stdout (smart ordering or the killer-keyed cache want
/// it, and the reporter plugin isn't supplying it).
#[must_use]
pub(super) fn select_args(
    ids: Option<&[String]>,
    smart_order: bool,
    capture_killer: bool,
    kill_order: &crate::kill_order::KillOrder,
    key_file: &str,
    key_op: &str,
) -> Selection {
    match ids {
        Some(ids) if !ids.is_empty() => {
            let ordered = modules_last(if smart_order {
                kill_order.order(ids, key_file, key_op)
            } else {
                ids.to_vec()
            });
            let capture = should_capture(capture_killer, ordered.len());
            let mut args = ordered;
            if capture {
                // `-rfE` prints a `FAILED`/`ERROR <nodeid>` summary line so a
                // kill tells us *which* test did it — a mutant can die by a
                // failed assertion or a raised error, so accept either.
                args.push("-rfE".to_string());
            }
            Selection::Ids { args, capture }
        }
        _ => Selection::Sweep,
    }
}

/// Put whole test modules (import-time coverage ids, no `::`) after every node
/// id, and drop node ids inside a module that is selected whole. pytest 8.4
/// collects a module twice when its node ids straddle another module's path
/// argument; a one-shot parametrize iterator (click's `chain(...)`) is empty the
/// second time, so those ids are "not found" and the run exits 4. Modules first
/// is no better: pytest then silently drops some of the node ids that follow.
fn modules_last(ids: Vec<String>) -> Vec<String> {
    let (modules, nodes): (Vec<String>, Vec<String>) =
        ids.into_iter().partition(|id| !id.contains("::"));
    let mut out: Vec<String> = nodes
        .into_iter()
        .filter(|id| {
            id.split_once("::")
                .is_none_or(|(file, _)| !modules.iter().any(|m| m == file))
        })
        .collect();
    out.extend(modules);
    out
}

/// Command-line budget for baseline node ids, well under the OS limit
/// (Windows: 32K chars for the whole command; macOS: 1 MiB `ARG_MAX`
/// shared with the environment).
pub(super) const ARGV_BUDGET: usize = if cfg!(windows) { 16 * 1024 } else { 256 * 1024 };

/// Whether `ids` fit [`ARGV_BUDGET`] as separate arguments.
pub(super) fn fits_argv(ids: &[String]) -> bool {
    ids.iter().map(|id| id.len() + 1).sum::<usize>() <= ARGV_BUDGET
}

/// Room left under the OS limit for what isn't a node id: the program, its
/// flags and the variables fermut adds to the environment.
const ARGV_SLACK: usize = if cfg!(windows) { 8 * 1024 } else { 64 * 1024 };

/// Bytes of node ids a spawn can take before the OS refuses it ("Argument
/// list too long"). Unix counts the environment against the same limit.
#[cfg_attr(unix, allow(unsafe_code))]
pub(super) fn argv_room() -> usize {
    #[cfg(unix)]
    let (limit, env) = {
        // SAFETY: `sysconf` only reads a system constant.
        let max = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
        let env: usize = std::env::vars_os()
            .map(|(k, v)| k.len() + v.len() + 2 + size_of::<usize>())
            .sum();
        // No limit reported (-1): POSIX's macOS value, the lowest in use.
        (usize::try_from(max).unwrap_or(1024 * 1024), env)
    };
    #[cfg(not(unix))]
    let (limit, env) = (32 * 1024_usize, 0_usize);
    limit.saturating_sub(env + ARGV_SLACK)
}

/// Pass `args` to pytest: on the command line when they fit in `room` bytes,
/// else one per line in a file given as `@file` (pytest 8.2+ and rstest).
/// Only then, so an older pytest keeps every selection that fits. The file
/// must outlive the run's start: keep it until the child exits.
pub(super) fn pass_args(
    cmd: &mut Command,
    args: &[String],
    room: usize,
) -> Result<Option<NamedTempFile>> {
    // Each argument also costs its terminator and a pointer.
    let bytes: usize = args.iter().map(|a| a.len() + 1 + size_of::<usize>()).sum();
    // Python's `splitlines` would cut an argument holding one of these in two.
    let splits = |a: &String| {
        a.contains([
            '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
        ])
    };
    if bytes <= room || args.iter().any(splits) {
        cmd.args(args);
        return Ok(None);
    }
    let mut file = NamedTempFile::new().context("creating the test selection file")?;
    file.write_all(args.join("\n").as_bytes())
        .context("writing the test selection file")?;
    let mut at = OsString::from("@");
    at.push(file.path());
    cmd.arg(at);
    Ok(Some(file))
}

#[cfg(test)]
mod tests;
