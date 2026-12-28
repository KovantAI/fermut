//! Smart test ordering — historical "which test killed this kind of mutant".
//!
//! The per-mutant pytest run passes coverage-selected test node ids as
//! positional args under `-x` (stop at first failure). pytest runs them in the
//! given order, so putting a test that has *historically* killed this
//! `(file, operator)` first makes the kill — and thus the whole run — return
//! sooner. This module is the pure core: the persisted kill counts, the
//! ordering, and the pytest-output parse that learns the killer. No I/O beyond
//! an advisory JSON sidecar; losing it costs a slow run, never correctness.
//!
//! Key is `(source-root-relative file, operator name)` — the file is made
//! relative to the run's `source_root`, robust to line shifts so a normal edit
//! doesn't discard the history. Value is a per-node-id kill count;
//! ordering is count-descending, ties keeping the caller's (coverage) order.
//! A count whose last kill is older than [`TEST_MEMORY_SECS`] is dropped on load.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::util::{unix_now, TEST_MEMORY_SECS};

/// Default kill-order sidecar location, beside the cache/history under
/// `<artifact_root>/.fermut/`. Overridable via `kill_order_path` in config.
pub fn default_kill_order_path(artifact_root: &Path) -> PathBuf {
    artifact_root.join(".fermut").join("kill-order.json")
}

/// Kills by one test, and when the last one was (Unix seconds). In JSON
/// `[kills, last]`; a bare `kills`, from before the date, counts as just seen.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[serde(from = "TallyIn", into = "(u64, u64)")]
struct Tally {
    kills: u64,
    last: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TallyIn {
    Dated(u64, u64),
    Undated(u64),
}

impl From<TallyIn> for Tally {
    fn from(t: TallyIn) -> Self {
        let (kills, last) = match t {
            TallyIn::Dated(kills, last) => (kills, last),
            TallyIn::Undated(kills) => (kills, unix_now()),
        };
        Self { kills, last }
    }
}

impl From<Tally> for (u64, u64) {
    fn from(t: Tally) -> Self {
        (t.kills, t.last)
    }
}

/// `{ file : { operator : { test_nodeid : [kills, last] } } }`. Serialized
/// transparently, so the JSON is the bare nested map.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KillOrder(HashMap<String, HashMap<String, HashMap<String, Tally>>>);

/// One learned kill: test `nodeid` killed a `operator` mutant in `file`.
/// Accumulated in a shared sink during a run, folded into the on-disk
/// [`KillOrder`] once at the end.
#[derive(Debug, Clone)]
pub struct KillRecord {
    pub file: String,
    pub operator: String,
    pub nodeid: String,
}

impl KillOrder {
    /// Load the sidecar. Any problem (missing, unreadable, malformed) yields an
    /// empty store — the history is advisory, so a bad file must never fail a
    /// run, only forfeit ordering until the next save rewrites it.
    pub fn load(path: &Path) -> Self {
        let mut ko: Self = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        ko.forget_before(unix_now().saturating_sub(TEST_MEMORY_SECS));
        ko
    }

    /// Drop counts whose last kill is before `cutoff`, and maps left empty.
    fn forget_before(&mut self, cutoff: u64) {
        self.0.retain(|_, ops| {
            ops.retain(|_, tests| {
                tests.retain(|_, t| t.last >= cutoff);
                !tests.is_empty()
            });
            !ops.is_empty()
        });
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let raw = serde_json::to_string_pretty(self).context("serializing kill-order")?;
        crate::util::file::atomic_write(path, raw)
    }

    /// Fold in another store, keeping the larger count and later date per test. Shards start
    /// from the same history, so summing would count it once per shard.
    pub fn absorb(&mut self, other: KillOrder) {
        for (file, ops) in other.0 {
            let mine = self.0.entry(file).or_default();
            for (op, tests) in ops {
                let mine = mine.entry(op).or_default();
                for (test, theirs) in tests {
                    let t = mine.entry(test).or_default();
                    t.kills = t.kills.max(theirs.kills);
                    t.last = t.last.max(theirs.last);
                }
            }
        }
    }

    /// Increment the kill count for `(file, operator, nodeid)`.
    pub fn record(&mut self, file: &str, operator: &str, nodeid: &str) {
        let t = self
            .0
            .entry(file.to_string())
            .or_default()
            .entry(operator.to_string())
            .or_default()
            .entry(nodeid.to_string())
            .or_default();
        t.kills += 1;
        t.last = unix_now();
    }

    /// Fold a batch of records (from a run's shared sink) into the store.
    pub fn apply(&mut self, records: &[KillRecord]) {
        for r in records {
            self.record(&r.file, &r.operator, &r.nodeid);
        }
    }

    /// Reorder `ids` so historically-frequent killers for `(file, operator)`
    /// come first. Stable: equal counts (including the many zeros for ids with
    /// no history) keep their input order, so a cold store is a no-op and a
    /// warm one only lifts proven killers. Never adds or drops an id.
    pub fn order(&self, ids: &[String], file: &str, operator: &str) -> Vec<String> {
        let counts = self.0.get(file).and_then(|ops| ops.get(operator));
        let mut indexed: Vec<(usize, &String)> = ids.iter().enumerate().collect();
        indexed.sort_by(|a, b| {
            let kills = |id| counts.and_then(|c| c.get(id)).map_or(0, |t| t.kills);
            let (ca, cb) = (kills(a.1), kills(b.1));
            // Count descending; ties broken by original index (stable).
            cb.cmp(&ca).then_with(|| a.0.cmp(&b.0))
        });
        indexed.into_iter().map(|(_, id)| id.clone()).collect()
    }
}

/// The node id of the first `FAILED`/`ERROR <nodeid>` line in pytest `-rfE`
/// output — the test that killed the mutant (under `-x` the first is the only
/// one). A mutant can kill by a failed assertion (`FAILED`) or a raised error
/// (`ERROR`, e.g. a mutated import or fixture), so we accept either prefix.
/// `None` when there is no such line (a survivor, or output we can't read).
/// pytest prints `<PREFIX> <nodeid> - <reason>`; we take the first token after
/// the prefix, so the trailing reason is ignored. The nodeid itself may contain
/// spaces (parametrized ids like `test_f[a b]`) *and* the ` - ` sequence
/// (a param repr like `test_f[a - b]`), so we split on the reason separator
/// only at bracket depth 0 — a ` - ` inside `[...]` belongs to the params, not
/// the reason. A line with no depth-0 separator is all nodeid.
///
/// We require the `::` that separates a test's file from its function, so a
/// *collection* error — which `-rfE` prints as `ERROR <file>` (a bare path, no
/// `::`) — is not mistaken for a killing test. Recording that bogus "nodeid"
/// would never match a coverage-selected id (so it can't reorder anything) and
/// would only pollute the sidecar.
///
/// Matches the plain `FAILED `/`ERROR ` prefix, so it assumes an uncolored
/// summary. fermut pipes stdout (not a TTY), which makes pytest drop color by
/// default; but a forced color (`PY_COLORS=1`, `force_color`, or `--color=yes`
/// in `addopts`) wraps the prefix in ANSI escapes, the `strip_prefix` misses,
/// and the killer simply isn't learned. Advisory only — this forfeits the next
/// run's ordering speedup, never a verdict. If forced color becomes common,
/// strip ANSI before matching.
pub fn parse_first_failed(stdout: &str) -> Option<String> {
    // The `FAILED`/`ERROR <nodeid>` lines we parse belong to pytest's `-rfE`
    // "short test summary info" section. Anchor to that section when its header
    // is present, so a `FAILED …`-shaped line printed *earlier* — by the test's
    // own stdout, a subprocess it runs, or a doctest — can't be mistaken for the
    // killer and recorded as a bogus nodeid. When the header is absent (already
    // -sliced input in unit tests, or an unusual pytest build) fall back to
    // scanning every line.
    let skip = stdout
        .lines()
        .position(|l| l.contains("short test summary info"))
        .map(|i| i + 1)
        .unwrap_or(0);
    stdout.lines().skip(skip).find_map(|line| {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("FAILED ")
            .or_else(|| trimmed.strip_prefix("ERROR "))?;
        let nodeid = split_nodeid_reason(rest).trim();
        (nodeid.contains("::")).then(|| nodeid.to_string())
    })
}

/// Every failing/erroring test nodeid in a pytest `-rfE` summary, in order.
///
/// The kill-set analogue of [`parse_first_failed`]: where that returns only the
/// first killer (all `-x` ever reveals), this collects the complete set a
/// no-`-x` run surfaces — the mutant's kill-set `K(m)`. Same `short test summary
/// info` anchoring and same `::`-required guard (a bare `ERROR <file>`
/// collection error carries no `::` and is skipped, not counted as a killing
/// test). Duplicates are preserved in encounter order; the caller dedupes if it
/// wants set semantics.
pub fn parse_all_failed(stdout: &str) -> Vec<String> {
    let skip = stdout
        .lines()
        .position(|l| l.contains("short test summary info"))
        .map(|i| i + 1)
        .unwrap_or(0);
    stdout
        .lines()
        .skip(skip)
        .filter_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed
                .strip_prefix("FAILED ")
                .or_else(|| trimmed.strip_prefix("ERROR "))?;
            let nodeid = split_nodeid_reason(rest).trim();
            (nodeid.contains("::")).then(|| nodeid.to_string())
        })
        .collect()
}

/// Return the nodeid portion of a pytest `-rfE` summary tail (`<nodeid> - <reason>`),
/// cutting at the first ` - ` that sits **outside** any `[...]` param bracket.
/// A ` - ` inside brackets is part of a parametrized id's value, not the reason
/// separator, so it must not truncate the nodeid. No depth-0 separator → the
/// whole string is the nodeid.
fn split_nodeid_reason(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b' ' if depth == 0
                && bytes.get(i + 1) == Some(&b'-')
                && bytes.get(i + 2) == Some(&b' ') =>
            {
                return &rest[..i];
            }
            _ => {}
        }
        i += 1;
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_first_failed ---

    #[test]
    fn parse_takes_first_failed_nodeid_dropping_reason() {
        let out = "F\n\
                   =short test summary=\n\
                   FAILED tests/test_x.py::test_add - AssertionError: 3 != 4\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/test_x.py::test_add")
        );
    }

    #[test]
    fn parse_takes_error_line_when_mutant_raises() {
        // A mutant that breaks import/fixture kills via `ERROR`, not `FAILED`.
        // `-rfE` surfaces it and we must learn that killer too.
        let out = "E\n\
                   =short test summary=\n\
                   ERROR tests/test_x.py::test_add - ImportError: boom\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/test_x.py::test_add")
        );
    }

    #[test]
    fn parse_takes_first_of_mixed_failed_and_error() {
        // Whichever kill line comes first wins (under `-x` there's only one).
        let out = "FAILED tests/a.py::t1 - E\nERROR tests/b.py::t2 - E\n";
        assert_eq!(parse_first_failed(out).as_deref(), Some("tests/a.py::t1"));
        let out = "ERROR tests/b.py::t2 - E\nFAILED tests/a.py::t1 - E\n";
        assert_eq!(parse_first_failed(out).as_deref(), Some("tests/b.py::t2"));
    }

    #[test]
    fn parse_none_when_no_failure() {
        assert_eq!(parse_first_failed("1 passed in 0.01s\n"), None);
        assert_eq!(parse_first_failed(""), None);
    }

    #[test]
    fn parse_takes_the_first_of_several() {
        let out = "FAILED tests/a.py::t1 - E\nFAILED tests/b.py::t2 - E\n";
        assert_eq!(parse_first_failed(out).as_deref(), Some("tests/a.py::t1"));
    }

    #[test]
    fn parse_ignores_a_bare_or_malformed_line() {
        // A line that merely contains FAILED but isn't the summary form.
        assert_eq!(parse_first_failed("this FAILED somewhere\n"), None);
        // `FAILED` with nothing after → no nodeid.
        assert_eq!(parse_first_failed("FAILED \n"), None);
    }

    #[test]
    fn parse_skips_collection_error_without_nodeid() {
        // A *collection* error is `ERROR <file>` — a bare path, no `::`. It is
        // not a killing test, so it must not be recorded (a path-only "nodeid"
        // never matches a coverage-selected id, only pollutes the sidecar). A
        // real per-test ERROR later on the same output still wins.
        assert_eq!(
            parse_first_failed("ERROR tests/test_x.py - ImportError: boom\n"),
            None
        );
        let out = "ERROR tests/test_x.py - ImportError: boom\n\
                   ERROR tests/test_x.py::test_add - fixture failed\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/test_x.py::test_add")
        );
    }

    #[test]
    fn parse_ignores_failed_shaped_lines_before_the_summary() {
        // Finding #3 regression guard: a test (or a subprocess/doctest it runs)
        // can print a line that *looks* like a summary `FAILED <nodeid>` to its
        // own stdout. That pre-summary line must NOT be recorded as the killer —
        // only lines inside pytest's `short test summary info` section count.
        let out = "\
FAILED tests/decoy.py::spoofed - printed by the test itself\n\
=========== short test summary info ============\n\
FAILED tests/real.py::test_kills - AssertionError: 3 != 4\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/real.py::test_kills"),
            "must skip the decoy line before the summary header"
        );
    }

    #[test]
    fn parse_all_failed_collects_every_failure_and_error_after_the_header() {
        // Kill-set recording drops `-x`, so the summary lists all failures. We
        // must collect the full set (both FAILED and ERROR), skip a pre-header
        // decoy, and skip a bare collection ERROR that carries no `::`.
        let out = "\
FAILED tests/decoy.py::spoofed - printed by the test itself\n\
=========== short test summary info ============\n\
FAILED tests/a.py::test_one - AssertionError\n\
ERROR tests/b.py::test_two - RuntimeError\n\
ERROR tests/collection_broken.py - import error\n\
FAILED tests/a.py::test_three[1 - 2] - AssertionError: reason\n";
        assert_eq!(
            parse_all_failed(out),
            vec![
                "tests/a.py::test_one".to_string(),
                "tests/b.py::test_two".to_string(),
                // bare `ERROR <file>` (no `::`) is a collection error, not a test
                "tests/a.py::test_three[1 - 2]".to_string(),
            ],
            "collect all FAILED/ERROR nodeids in the summary, skip decoy + bare-file error"
        );
    }

    #[test]
    fn parse_all_failed_empty_when_no_failures() {
        assert!(parse_all_failed("2 passed in 0.1s\n").is_empty());
    }

    #[test]
    fn parse_still_reads_summary_line_under_the_header() {
        // The common real shape: the header precedes the killer line. Anchoring
        // must not break the ordinary case.
        let out = "\
F\n\
=========== short test summary info ============\n\
FAILED tests/t.py::test_add - AssertionError\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/t.py::test_add")
        );
    }

    #[test]
    fn parse_keeps_parametrized_nodeid_with_spaces() {
        // Parametrized ids can contain spaces; the ` - ` reason separator, not
        // whitespace, bounds the nodeid. A truncated key would never match the
        // coverage-selected id, silently defeating ordering for param tests.
        let out = "FAILED tests/t.py::test_add[a b] - AssertionError\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/t.py::test_add[a b]")
        );
        // No reason on the line → whole rest is the nodeid.
        assert_eq!(
            parse_first_failed("FAILED tests/t.py::test_x[a b]\n").as_deref(),
            Some("tests/t.py::test_x[a b]")
        );
    }

    #[test]
    fn parse_keeps_param_id_containing_the_reason_separator() {
        // A param repr can itself contain ` - ` (e.g. a string value "a - b").
        // Splitting on the first ` - ` would truncate the id to `...test_f[a`
        // — which never matches the coverage-selected id, silently killing
        // ordering for such tests. Only a ` - ` OUTSIDE the brackets is the
        // real reason separator.
        let out = "FAILED tests/t.py::test_f[a - b] - AssertionError: nope\n";
        assert_eq!(
            parse_first_failed(out).as_deref(),
            Some("tests/t.py::test_f[a - b]")
        );
        // ` - ` inside brackets, and no reason at all → whole rest is the id.
        assert_eq!(
            parse_first_failed("FAILED tests/t.py::test_f[a - b]\n").as_deref(),
            Some("tests/t.py::test_f[a - b]")
        );
        // Nested brackets with an inner ` - ` still bound to depth 0.
        assert_eq!(
            parse_first_failed("FAILED tests/t.py::test_f[x[a - b]] - E\n").as_deref(),
            Some("tests/t.py::test_f[x[a - b]]")
        );
    }

    // --- order ---

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn order_is_noop_on_empty_history() {
        let ko = KillOrder::default();
        let input = ids(&["t::a", "t::b", "t::c"]);
        assert_eq!(ko.order(&input, "src/f.py", "arith-op-swap"), input);
    }

    #[test]
    fn order_lifts_the_frequent_killer_first() {
        let mut ko = KillOrder::default();
        // t::c killed twice, t::a once, t::b never.
        ko.record("src/f.py", "arith-op-swap", "t::c");
        ko.record("src/f.py", "arith-op-swap", "t::c");
        ko.record("src/f.py", "arith-op-swap", "t::a");
        let out = ko.order(&ids(&["t::a", "t::b", "t::c"]), "src/f.py", "arith-op-swap");
        assert_eq!(out, ids(&["t::c", "t::a", "t::b"]));
    }

    #[test]
    fn parsed_param_killer_matches_and_lifts_the_selected_id() {
        // End-to-end guard for the space-in-nodeid fix: the id parsed from
        // pytest's `-rf` line must be byte-identical to the coverage-selected
        // id, so recording it actually lifts that id next run. A whitespace-
        // truncating parse would record `test_x.py::t[a` and never match.
        let selected = ids(&["tests/t.py::t[a b]", "tests/t.py::t[c d]"]);
        let killer = parse_first_failed("FAILED tests/t.py::t[c d] - AssertionError\n").unwrap();
        assert!(
            selected.contains(&killer),
            "parsed killer {killer:?} must match a selected id"
        );
        let mut ko = KillOrder::default();
        ko.record("src/f.py", "op", &killer);
        let out = ko.order(&selected, "src/f.py", "op");
        assert_eq!(out, ids(&["tests/t.py::t[c d]", "tests/t.py::t[a b]"]));
    }

    #[test]
    fn order_ties_and_unknowns_keep_input_order() {
        let mut ko = KillOrder::default();
        ko.record("src/f.py", "op", "t::b"); // only t::b has history (count 1)
                                             // t::a and t::c tie at 0 → keep input order; t::b (1) lifts to front.
        let out = ko.order(&ids(&["t::a", "t::b", "t::c"]), "src/f.py", "op");
        assert_eq!(out, ids(&["t::b", "t::a", "t::c"]));
    }

    #[test]
    fn order_is_always_a_permutation() {
        // The verdict-invariance guarantee: ordering only permutes the id set,
        // never adds or drops one. Since pytest `-x` exits non-zero iff *any*
        // selected test fails — independent of order — an identical set means an
        // identical kill/survive verdict. Reordering can only change *speed*.
        let mut ko = KillOrder::default();
        ko.record("src/f.py", "op", "t::c");
        ko.record("src/f.py", "op", "t::c");
        ko.record("src/f.py", "op", "t::a");
        for input in [
            vec![],
            ids(&["t::a"]),
            ids(&["t::a", "t::b", "t::c"]),
            ids(&["t::c", "t::b", "t::a", "t::d"]),
            ids(&["dup", "dup"]), // duplicates preserved
        ] {
            let out = ko.order(&input, "src/f.py", "op");
            let mut a = input.clone();
            let mut b = out.clone();
            a.sort();
            b.sort();
            assert_eq!(
                a, b,
                "order must be a permutation of {input:?}, got {out:?}"
            );
        }
    }

    #[test]
    fn order_scopes_by_file_and_operator() {
        let mut ko = KillOrder::default();
        ko.record("src/other.py", "op", "t::a"); // different file
        ko.record("src/f.py", "other-op", "t::a"); // different operator
                                                   // Neither entry applies to (src/f.py, op) → order unchanged.
        let input = ids(&["t::a", "t::b"]);
        assert_eq!(ko.order(&input, "src/f.py", "op"), input);
    }

    // --- KillOrder load/save/apply ---

    #[test]
    fn save_load_roundtrip_and_apply_accumulates() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".fermut").join("kill-order.json");
        let mut ko = KillOrder::default();
        ko.apply(&[
            KillRecord {
                file: "src/f.py".into(),
                operator: "op".into(),
                nodeid: "t::a".into(),
            },
            KillRecord {
                file: "src/f.py".into(),
                operator: "op".into(),
                nodeid: "t::a".into(),
            },
        ]);
        ko.save(&path).unwrap();

        let loaded = KillOrder::load(&path);
        // Counts survived the roundtrip: t::a killed twice → sorts first.
        let out = loaded.order(&ids(&["t::z", "t::a"]), "src/f.py", "op");
        assert_eq!(out, ids(&["t::a", "t::z"]));
    }

    #[test]
    fn load_drops_old_counts_and_dates_undated_ones_now() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ko.json");
        let now = unix_now();
        let old = now - TEST_MEMORY_SECS - 60;
        let recent = now - TEST_MEMORY_SECS + 60;
        std::fs::write(
            &path,
            format!(
                r#"{{"f":{{"op":{{"t::old":[9,{old}],"t::recent":[2,{recent}],"t::undated":3}}}},
                    "gone":{{"op":{{"t::old":[1,{old}]}}}}}}"#
            ),
        )
        .unwrap();
        let ko = KillOrder::load(&path);
        assert_eq!(
            ko.order(&ids(&["t::old", "t::recent", "t::undated"]), "f", "op"),
            ids(&["t::undated", "t::recent", "t::old"])
        );
        assert!(!ko.0.contains_key("gone"), "emptied maps go too");
        assert!(ko.0["f"]["op"]["t::undated"].last >= now);

        ko.save(&path).unwrap();
        let again = KillOrder::load(&path);
        assert_eq!(again.0["f"]["op"]["t::recent"].last, recent);
    }

    #[test]
    fn load_missing_or_corrupt_is_empty_never_errors() {
        let tmp = tempfile::tempdir().unwrap();
        // Missing file.
        let missing = KillOrder::load(&tmp.path().join("nope.json"));
        assert!(missing.order(&ids(&["t::a"]), "f", "op") == ids(&["t::a"]));
        // Corrupt file.
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        let corrupt = KillOrder::load(&bad);
        assert_eq!(corrupt.order(&ids(&["t::a"]), "f", "op"), ids(&["t::a"]));
    }
}
