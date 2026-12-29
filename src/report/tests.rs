use super::*;
use crate::mutator::{Mutant, Operator};
use ruff_text_size::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

#[test]
fn report_json_carries_schema_version_and_env_round_trips() {
    let mut r = Report::new(Vec::new());
    r.env = Some(env::RunEnv {
        fermut_version: "1.2.3".into(),
        python_version: Some("3.12.1".into()),
        ..env::RunEnv::default()
    });
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["schema_version"], env::SCHEMA_VERSION);
    assert_eq!(json["env"]["python_version"], "3.12.1");
    let back: Report = serde_json::from_value(json).unwrap();
    assert_eq!(back.env, r.env);
    // Older reports have neither field.
    let old: Report = serde_json::from_str(r#"{"outcomes": []}"#).unwrap();
    assert!(old.env.is_none());
}

#[test]
fn splice_takes_env_from_the_new_run() {
    let env_of = |v: &str| {
        Some(env::RunEnv {
            fermut_version: v.into(),
            ..env::RunEnv::default()
        })
    };
    let mut prev = Report::new(Vec::new());
    prev.config_hash = Some("h".into());
    prev.env = env_of("old");
    let mut run = Report::new(Vec::new());
    run.config_hash = Some("h".into());
    run.env = env_of("new");
    assert_eq!(Report::splice(prev, &run).unwrap().env, env_of("new"));
}

#[test]
fn splice_replaces_appends_and_keeps_the_rest() {
    use crate::filter::select::UNSELECTED_FILTER;
    let m = |id: &str| Mutant {
        id: id.into(),
        ..crate::report::testing::make_mutant()
    };
    let mut prev = Report::new(vec![
        MutantOutcome::survived(m("a")),
        MutantOutcome::survived(m("b")),
        MutantOutcome::killed(m("c")),
    ]);
    prev.config_hash = Some("u".into());
    prev.duration_ms = Some(9_000);
    let mut run = Report::new(vec![
        MutantOutcome::killed(m("a")),
        MutantOutcome::skipped(m("b"), UNSELECTED_FILTER),
        MutantOutcome::skipped(m("c"), UNSELECTED_FILTER),
        MutantOutcome::survived(m("new")),
    ]);
    run.config_hash = Some("u".into());
    run.duration_ms = Some(10);
    let out = Report::splice(prev.clone(), &run).unwrap();
    let got: Vec<_> = out
        .outcomes
        .iter()
        .map(|o| (o.mutant().id.as_str(), o.status_label()))
        .collect();
    assert_eq!(
        got,
        [
            ("a", "killed"),
            ("b", "survived"),
            ("c", "killed"),
            ("new", "survived")
        ]
    );
    assert_eq!(out.summary().killed, 2);

    // An edit above moved `a`: same key, new id. It replaces the old row.
    let moved = Mutant {
        key: "k".into(),
        ..m("a@2")
    };
    let mut prev2 = prev.clone();
    Arc::make_mut(prev2.outcomes[0].mutant_mut()).key = "k".into();
    let mut run2 = Report::new(vec![MutantOutcome::killed(moved)]);
    run2.config_hash = Some("u".into());
    let ids: Vec<_> = Report::splice(prev2, &run2)
        .unwrap()
        .outcomes
        .iter()
        .map(|o| o.mutant().id.clone())
        .collect();
    assert_eq!(ids, ["a@2", "b", "c"]);
    assert_eq!(
        out.duration_ms,
        Some(9_000),
        "keeps the full run's duration"
    );

    // Another universe (or a report from before the hash): no splice.
    run.config_hash = Some("other".into());
    assert!(Report::splice(prev.clone(), &run).is_none());
    prev.config_hash = None;
    assert!(Report::splice(prev, &run).is_none());
}

#[test]
fn operator_stats_ranks_and_flags_noisy_operators() {
    fn m(op: Operator) -> Mutant {
        Mutant {
            id: "x".into(),
            file: PathBuf::from("t.py"),
            operator: op,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }
    let r = Report::new(vec![
        MutantOutcome::killed(m(Operator::ArithOpSwap)), // 2 killed, 0 surv → signal
        MutantOutcome::killed(m(Operator::ArithOpSwap)),
        MutantOutcome::survived(m(Operator::ConstantReplace)), // 0 killed, 2 surv → noise
        MutantOutcome::survived(m(Operator::ConstantReplace)),
        MutantOutcome::killed(m(Operator::CompareOpSwap)), // 1 killed, 1 surv → noise (>=)
        MutantOutcome::survived(m(Operator::CompareOpSwap)),
        MutantOutcome::skipped(m(Operator::BoundaryShift), "ty"), // no verdict → excluded
    ]);
    let stats = r.operator_stats();
    let names: Vec<&str> = stats.iter().map(|s| s.operator).collect();
    // Sorted by survivors desc; boundary-shift excluded (only skipped).
    assert_eq!(
        names,
        vec!["constant-replace", "compare-op-swap", "arith-op-swap"]
    );
    let noisy: Vec<&str> = stats
        .iter()
        .filter(|s| s.is_noisy())
        .map(|s| s.operator)
        .collect();
    assert_eq!(noisy, vec!["constant-replace", "compare-op-swap"]);
    let arith = stats
        .iter()
        .find(|s| s.operator == "arith-op-swap")
        .unwrap();
    assert!(
        !arith.is_noisy(),
        "an all-killed operator is signal, not noise"
    );
    assert_eq!(arith.killed, 2);
}

fn make_mutant() -> Mutant {
    Mutant {
        id: "id-1".into(),
        file: PathBuf::from("test.py"),
        operator: Operator::ArithOpSwap,
        range: TextRange::new(0u32.into(), 1u32.into()),
        original: "+".into(),
        replacement: "-".into(),
        line: 2,
        stmt_line: 2,
        body_line: 0,
        key: String::new(),
        site: None,
    }
}

fn report(outcomes: Vec<MutantOutcome>) -> Report {
    Report::new(outcomes)
}

#[test]
fn inferred_kills_count_in_the_score_and_get_an_observed_score() {
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::killed_inferred(make_mutant(), "t".into(), "d".into()),
        MutantOutcome::killed_inferred(make_mutant(), "t".into(), "d".into()),
        MutantOutcome::survived(make_mutant()),
    ]);
    let s = r.summary();
    assert_eq!(s.killed, 3);
    assert_eq!(s.inferred_killed, 2);
    assert_eq!(s.mutation_score, 75.0);
    // Observed only: 1 killed of 2 run.
    assert_eq!(s.observed_score, Some(50.0));
    let json = serde_json::to_value(&s).unwrap();
    assert_eq!(json["observed_score"], 50.0);
    // Without inference neither field appears.
    let plain =
        serde_json::to_value(report(vec![MutantOutcome::killed(make_mutant())]).summary()).unwrap();
    assert!(plain.get("inferred_killed").is_none());
    assert!(plain.get("observed_score").is_none());
}

#[test]
fn summary_counts_survivor_targets_after_folding() {
    let s = report(testing::folded_pair()).summary();
    assert_eq!(s.survived, 2);
    assert_eq!(s.survivor_targets, 1);
    // Score is untouched by folding.
    assert_eq!(s.mutation_score, 0.0);
}

#[test]
fn has_survivors_reflects_survived_only() {
    let with_survivor = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    assert!(with_survivor.has_survivors());

    let without = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::timed_out(make_mutant()),
        MutantOutcome::skipped(make_mutant(), "ty"),
    ]);
    assert!(!without.has_survivors());
}

#[test]
fn should_fail_default_fails_on_any_survivor() {
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    assert!(r.should_fail(None));
}

#[test]
fn should_fail_default_passes_with_no_survivors() {
    let r = report(vec![MutantOutcome::killed(make_mutant())]);
    assert!(!r.should_fail(None));
}

#[test]
fn should_fail_passes_when_score_meets_threshold() {
    // 2 killed, 1 survived → 66.67%
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    assert!(!r.should_fail(Some(60.0)));
}

#[test]
fn should_fail_fails_when_score_below_threshold() {
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    assert!(r.should_fail(Some(80.0)));
}

#[test]
fn all_time_budget_skipped_run_labels_na_not_vacuous_hundred() {
    // A --max-time budget that expired before any mutant ran: every mutant
    // is a time-budget skip, zero denominator. The human summary uses
    // `score_label`, so it must read N/A, never a vacuous 100.0%.
    let r = report(vec![
        MutantOutcome::skipped(make_mutant(), "time-budget"),
        MutantOutcome::skipped(make_mutant(), "time-budget"),
    ]);
    assert!(r.is_scoreless());
    assert_eq!(r.counts().score_label(), "N/A");
}

#[test]
fn should_fail_fails_vacuous_hundred_when_all_errored() {
    // The reported bug: every mutant errored, denominator is zero, the
    // floored score is a vacuous 100% that must NOT pass a threshold gate.
    let r = report(vec![
        MutantOutcome::error(make_mutant(), "boom".into()),
        MutantOutcome::error(make_mutant(), "boom".into()),
    ]);
    assert!(r.should_fail(Some(50.0)));
}

#[test]
fn should_fail_default_fails_vacuous_hundred_when_all_errored() {
    // Same vacuous 100%, but no --fail-under: the default gate must also
    // fail rather than exit 0 while claiming the gate failed.
    let r = report(vec![
        MutantOutcome::error(make_mutant(), "boom".into()),
        MutantOutcome::error(make_mutant(), "boom".into()),
    ]);
    assert!(r.should_fail(None));
}

#[test]
fn should_fail_default_passes_when_nothing_to_score_and_no_errors() {
    // No threshold, nothing scored, nothing errored — legitimate N/A pass.
    let r = report(vec![MutantOutcome::skipped(make_mutant(), "coverage")]);
    assert!(!r.should_fail(None));
    assert!(r.is_scoreless());
}

#[test]
fn summary_scored_zero_flags_vacuous_score() {
    // JSON consumers read `scored` to tell a real 100% from an N/A floor.
    let r = report(vec![MutantOutcome::error(make_mutant(), "boom".into())]);
    let s = r.summary();
    assert_eq!(s.scored, 0);
    assert!((s.mutation_score - 100.0).abs() < f64::EPSILON);

    let real = report(vec![MutantOutcome::killed(make_mutant())]);
    assert_eq!(real.summary().scored, 1);
}

#[test]
fn should_fail_passes_when_nothing_to_score_and_no_errors() {
    // Nothing scored and nothing errored — a legitimate N/A (e.g. a diff
    // touching no mutable lines), a pass rather than a fake perfect score.
    let r = report(vec![
        MutantOutcome::skipped(make_mutant(), "coverage"),
        MutantOutcome::skipped(make_mutant(), "shard"),
    ]);
    assert!(!r.should_fail(Some(90.0)));
    assert!(r.is_scoreless());
}

#[test]
fn should_fail_empty_report_passes_threshold_gate() {
    // No mutants at all: N/A, not a failing gate.
    let r = report(vec![]);
    assert!(!r.should_fail(Some(90.0)));
    assert!(r.is_scoreless());
}

#[test]
fn should_fail_ignores_survivors_when_score_above() {
    // 9 killed, 1 survived → 90%, threshold 80 → pass
    let mut outcomes: Vec<MutantOutcome> = (0..9)
        .map(|_| MutantOutcome::killed(make_mutant()))
        .collect();
    outcomes.push(MutantOutcome::survived(make_mutant()));
    let r = report(outcomes);
    assert!(!r.should_fail(Some(80.0)));
}

#[test]
fn should_fail_passes_when_score_equals_threshold() {
    // 1 killed, 1 survived → 50.0%, threshold 50.0 → pass.
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    assert!(!r.should_fail(Some(50.0)));
}

#[test]
fn should_fail_passes_at_boundary_when_score_rounds_to_threshold() {
    // 4 killed, 1 survived → 80.0%, threshold 80.0 → pass at boundary.
    // Guards against f64 drift where the printed score equals the
    // threshold but the raw comparison would fail.
    let mut outcomes: Vec<MutantOutcome> = (0..4)
        .map(|_| MutantOutcome::killed(make_mutant()))
        .collect();
    outcomes.push(MutantOutcome::survived(make_mutant()));
    let r = report(outcomes);
    assert!(!r.should_fail(Some(80.0)));
}

#[test]
fn should_fail_honours_sub_decimal_threshold() {
    // 4 killed, 1 survived → 80.0% exactly. Threshold 80.04 must fail
    // (score strictly below threshold). Previously the threshold was
    // rounded to 80.0 and passed, silently shifting the user's bar by up
    // to 0.05 points.
    let mut outcomes: Vec<MutantOutcome> = (0..4)
        .map(|_| MutantOutcome::killed(make_mutant()))
        .collect();
    outcomes.push(MutantOutcome::survived(make_mutant()));
    let r = report(outcomes);
    assert!(r.should_fail(Some(80.04)));
}

#[test]
fn round1_helper_rounds_to_one_decimal() {
    assert!((round1(79.9999) - 80.0).abs() < f64::EPSILON);
    assert!((round1(80.04) - 80.0).abs() < f64::EPSILON);
    assert!((round1(80.05) - 80.1).abs() < f64::EPSILON);
}

#[test]
fn json_roundtrip() {
    let original = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    let s = serde_json::to_string(&original).unwrap();
    let parsed: Report = serde_json::from_str(&s).unwrap();
    assert_eq!(parsed.counts().total(), 2);
    assert!(parsed.has_survivors());
}

#[test]
fn skipped_by_filter_groups_and_sorts_by_count_desc() {
    let r = report(vec![
        MutantOutcome::skipped(make_mutant(), "operator"),
        MutantOutcome::skipped(make_mutant(), "operator"),
        MutantOutcome::skipped(make_mutant(), "operator"),
        MutantOutcome::skipped(make_mutant(), "parity"),
        MutantOutcome::skipped(make_mutant(), "parity"),
        MutantOutcome::skipped(make_mutant(), "experimental"),
        MutantOutcome::killed(make_mutant()),
    ]);
    let by = r.skipped_by_filter();
    assert_eq!(
        by,
        vec![
            ("operator".to_string(), 3),
            ("parity".to_string(), 2),
            ("experimental".to_string(), 1),
        ]
    );
}

#[test]
fn summary_json_carries_skipped_by_filter_only_when_nonzero() {
    let r = report(vec![
        MutantOutcome::skipped(make_mutant(), "ty"),
        MutantOutcome::skipped(make_mutant(), "ty"),
        MutantOutcome::killed(make_mutant()),
    ]);
    let v = serde_json::to_value(r.summary()).unwrap();
    assert_eq!(v["skipped_by_filter"], serde_json::json!({"ty": 2}));
    let clean = report(vec![MutantOutcome::killed(make_mutant())]);
    let v = serde_json::to_value(clean.summary()).unwrap();
    assert!(v.get("skipped_by_filter").is_none());
}

#[test]
fn skipped_by_filter_empty_when_nothing_skipped() {
    let r = report(vec![MutantOutcome::killed(make_mutant())]);
    assert!(r.skipped_by_filter().is_empty());
}

#[test]
fn skipped_by_filter_ties_break_by_name() {
    // Equal counts must order deterministically (alphabetical) so the
    // summary line is stable across runs.
    let r = report(vec![
        MutantOutcome::skipped(make_mutant(), "ty"),
        MutantOutcome::skipped(make_mutant(), "coverage"),
    ]);
    let by = r.skipped_by_filter();
    assert_eq!(by[0].0, "coverage");
    assert_eq!(by[1].0, "ty");
}

#[test]
fn json_output_carries_top_level_summary() {
    // 3 killed, 1 survived → 75.0%. An agent must read the score straight
    // from `summary` without counting outcomes itself.
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
        MutantOutcome::skipped(make_mutant(), "ty"),
    ]);
    let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    let summary = &v["summary"];
    assert_eq!(summary["mutation_score"], 75.0);
    assert_eq!(summary["total"], 5);
    assert_eq!(summary["killed"], 3);
    assert_eq!(summary["survived"], 1);
    assert_eq!(summary["skipped"], 1);
    // `outcomes` is still present and unchanged.
    assert_eq!(v["outcomes"].as_array().unwrap().len(), 5);
}

#[test]
fn report_with_summary_deserializes_back() {
    // The written form `{summary, outcomes}` must parse back into a
    // `Report` (summary ignored, outcomes authoritative) — proves callers
    // that re-load `last.json` aren't broken by the new field.
    let r = report(vec![
        MutantOutcome::killed(make_mutant()),
        MutantOutcome::survived(make_mutant()),
    ]);
    let s = serde_json::to_string(&r).unwrap();
    assert!(
        s.contains("\"summary\""),
        "serialized form must include summary"
    );
    let parsed: Report = serde_json::from_str(&s).unwrap();
    assert_eq!(parsed.counts().total(), 2);
}

#[test]
fn sampled_score_carries_an_interval_only_when_the_sample_is_uniform() {
    let sampled = || {
        vec![
            MutantOutcome::killed(make_mutant()),
            MutantOutcome::survived(make_mutant()),
            MutantOutcome::skipped(make_mutant(), "sample"),
        ]
    };
    let r = Report::new(sampled());
    assert_eq!(r.score_label(), "50.0% (95% CI 9.5–90.5%, n=2)");
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["summary"]["score_interval"]["low"], 9.5);
    // Derived from the outcomes, so a reloaded report still has it.
    let back: Report = serde_json::from_value(json).unwrap();
    assert_eq!(back.score_interval(), r.score_interval());

    // Nothing left out by the sample: the score is exact.
    let full = Report::new(sampled()[..2].to_vec());
    assert_eq!(full.score_label(), "50.0%");
    let json = serde_json::to_value(&full).unwrap();
    assert!(json["summary"].get("score_interval").is_none());

    // `--max-time` stopped the run part-way through the sample.
    let mut cut = sampled();
    cut.push(MutantOutcome::skipped(make_mutant(), "time-budget"));
    assert_eq!(Report::new(cut).score_interval(), None);

    // Pooled projects may each have their own ratio.
    let mut pooled = Report::new(sampled());
    pooled.projects = vec![ProjectSummary {
        dir: "a".into(),
        config_hash: None,
        counts: pooled.counts(),
    }];
    assert_eq!(pooled.score_interval(), None);
}
