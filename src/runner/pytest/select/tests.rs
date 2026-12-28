use super::*;

// --- should_capture: locks the #4 wiring (no capture unless it can pay off).

#[test]
fn should_capture_only_when_ordering_on_and_multiple_tests() {
    // Off → never capture, regardless of how many tests were selected.
    assert!(!should_capture(false, 0));
    assert!(!should_capture(false, 1));
    assert!(!should_capture(false, 5));
    // On but ≤1 selected → nothing to reorder next run, so no capture.
    assert!(!should_capture(true, 0));
    assert!(!should_capture(true, 1));
    // On and >1 selected → capture to learn the killer.
    assert!(should_capture(true, 2));
    assert!(should_capture(true, 100));
}

// --- select_args: locks the arg wiring (ordering, `-rfE`, sweep fallback).

use crate::kill_order::KillOrder;

fn sids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn assert_ids(sel: Selection, want_args: &[&str], want_capture: bool) -> Vec<String> {
    match sel {
        Selection::Ids { args, capture } => {
            assert_eq!(args, sids(want_args), "positional args");
            assert_eq!(capture, want_capture, "capture flag");
            args
        }
        Selection::Sweep => panic!("expected Ids, got Sweep"),
    }
}

#[test]
fn select_args_puts_whole_modules_last_and_drops_their_node_ids() {
    // click: an import-time module id between two `test_basic.py` ids made
    // pytest re-collect test_basic.py and exit 4.
    let ko = KillOrder::default();
    for smart in [true, false] {
        let sel = select_args(
            Some(&sids(&[
                "tests/a.py::x",
                "tests/m.py",
                "tests/m.py::inside",
                "tests/a.py::y[1-2]",
                "tests/n.py",
            ])),
            smart,
            false,
            &ko,
            "src/f.py",
            "op",
        );
        assert_ids(
            sel,
            &[
                "tests/a.py::x",
                "tests/a.py::y[1-2]",
                "tests/m.py",
                "tests/n.py",
            ],
            false,
        );
    }
}

#[test]
fn select_args_multi_test_captures_and_appends_rfe() {
    // Smart order on + >1 test → capture, and `-rfE` must be the last arg
    // so the summary surfaces the killer. This is the wiring the ignored
    // e2e can't cheaply guard.
    let ko = KillOrder::default();
    let sel = select_args(
        Some(&sids(&["t::a", "t::b"])),
        true,
        true,
        &ko,
        "src/f.py",
        "op",
    );
    assert_ids(sel, &["t::a", "t::b", "-rfE"], true);
}

#[test]
fn select_args_single_test_neither_captures_nor_adds_rfe() {
    // One selected test → nothing to reorder next run, so no capture and no
    // `-rfE` (piping + summary would be pure overhead).
    let ko = KillOrder::default();
    let sel = select_args(Some(&sids(&["t::only"])), true, true, &ko, "src/f.py", "op");
    assert_ids(sel, &["t::only"], false);
}

#[test]
fn select_args_smart_order_off_keeps_input_order_no_rfe() {
    // Ordering off → ids pass through untouched, never capture even with
    // many tests.
    let ko = KillOrder::default();
    let sel = select_args(
        Some(&sids(&["t::a", "t::b", "t::c"])),
        false,
        false,
        &ko,
        "src/f.py",
        "op",
    );
    assert_ids(sel, &["t::a", "t::b", "t::c"], false);
}

#[test]
fn select_args_reorders_by_history_then_appends_rfe() {
    // A learned killer must be lifted ahead of the coverage order, and
    // `-rfE` still trails the reordered ids.
    let mut ko = KillOrder::default();
    ko.record("src/f.py", "op", "t::c");
    ko.record("src/f.py", "op", "t::c");
    let sel = select_args(
        Some(&sids(&["t::a", "t::b", "t::c"])),
        true,
        true,
        &ko,
        "src/f.py",
        "op",
    );
    assert_ids(sel, &["t::c", "t::a", "t::b", "-rfE"], true);
}

#[test]
fn select_args_no_or_empty_coverage_is_sweep() {
    let ko = KillOrder::default();
    assert!(matches!(
        select_args(None, true, false, &ko, "src/f.py", "op"),
        Selection::Sweep
    ));
    assert!(matches!(
        select_args(Some(&[]), true, false, &ko, "src/f.py", "op"),
        Selection::Sweep
    ));
}

#[test]
fn baseline_ids_over_the_argv_budget_do_not_fit() {
    let id = "tests/test_x.py::test_case".to_string();
    assert!(fits_argv(&vec![id.clone(); 10]));
    assert!(!fits_argv(&vec![id; ARGV_BUDGET]));
}

#[test]
fn select_args_learn_killer_captures_without_smart_order() {
    // The killer-keyed cache needs the killer even with ordering off.
    let ko = KillOrder::default();
    let sel = select_args(Some(&sids(&["t::a", "t::b"])), false, true, &ko, "f", "op");
    assert_ids(sel, &["t::a", "t::b", "-rfE"], true);
    let sel = select_args(Some(&sids(&["t::only"])), false, true, &ko, "f", "op");
    assert_ids(sel, &["t::only"], false);
}

/// A selection goes in an `@file` only when the command line can't hold it.
#[test]
fn a_selection_over_the_room_goes_in_a_file() {
    let args = sids(&["t.py::a[x y]", "t.py::b", "-rfE"]);
    let passed = |args: &[String], room: usize| {
        let mut cmd = Command::new("pytest");
        let file = pass_args(&mut cmd, args, room).unwrap();
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        (argv, file)
    };
    let (argv, file) = passed(&args, 1024);
    assert_eq!(argv, args);
    assert!(file.is_none());

    let (argv, file) = passed(&args, 10);
    let file = file.unwrap();
    assert_eq!(argv, [format!("@{}", file.path().display())]);
    let body = std::fs::read_to_string(file.path()).unwrap();
    assert_eq!(body, "t.py::a[x y]\nt.py::b\n-rfE");

    // An id Python would split over two lines can't go in the file.
    let odd = sids(&["t.py::a[x\u{2028}y]", "t.py::b"]);
    let (argv, file) = passed(&odd, 10);
    assert_eq!(argv, odd);
    assert!(file.is_none());
}
