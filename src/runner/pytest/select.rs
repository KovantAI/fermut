//! Per-mutant test selection: which node ids a pytest run gets, in what
//! order, and whether they fit on the command line.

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

#[cfg(test)]
mod tests;
