use super::*;
use crate::mutator::{Mutant, Operator};
use crate::report::{MutantOutcome, Report};
use ruff_text_size::TextRange;
use std::path::PathBuf;

fn mutant(id: &str) -> Mutant {
    Mutant {
        id: id.into(),
        file: PathBuf::from("test.py"),
        operator: Operator::ArithOpSwap,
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

#[test]
fn merge_history_entry_carries_version_hash_and_merged_counts() {
    let tmp = tempfile::tempdir().unwrap();
    // Two shard reports: 2 killed + 1 survived across the union.
    let r1 = Report::new(vec![
        MutantOutcome::killed(mutant("a")),
        MutantOutcome::survived(mutant("b")),
    ]);
    let r2 = Report::new(vec![MutantOutcome::killed(mutant("c"))]);
    let p1 = tmp.path().join("s1.json");
    let p2 = tmp.path().join("s2.json");
    r1.write_json(&p1).unwrap();
    r2.write_json(&p2).unwrap();

    let combined = tmp.path().join("combined.json");
    let hist = tmp.path().join("entry.json");
    merge_reports(
        &[p1, p2],
        &ReportSinks {
            json: Some(combined),
            ..Default::default()
        },
        Some(&hist),
        Some("deadbeef".into()),
        tmp.path(),
        &MergeGates::default(),
    )
    .unwrap();

    let raw = std::fs::read_to_string(&hist).unwrap();
    let entry: crate::history::HistoryEntry = serde_json::from_str(raw.trim()).unwrap();
    // Auto-stamped by from_outcomes.
    assert_eq!(
        entry.fermut_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    // An explicit hash is passed through.
    assert_eq!(entry.config_hash.as_deref(), Some("deadbeef"));
    // Counts are the merged full-universe totals, not one shard's.
    assert_eq!(entry.killed, 2);
    assert_eq!(entry.survived, 1);
    assert_eq!(entry.total, Some(3));
}

fn shard(index: u32, total: u32) -> Option<Shard> {
    Some(Shard { index, total })
}

fn check(expect: Option<u32>, inputs: &[Option<Shard>]) -> Result<()> {
    let mut c = ShardCheck {
        expect,
        ..ShardCheck::default()
    };
    for s in inputs {
        c.add(Path::new("r.json"), *s)?;
    }
    c.finish()
}

#[test]
fn shard_check_accepts_a_complete_set_and_unsharded_inputs() {
    check(None, &[shard(2, 2), shard(1, 2)]).unwrap();
    check(Some(2), &[shard(2, 2), shard(1, 2)]).unwrap();
    check(None, &[None, None]).unwrap();
    // Re-merging the same shard is idempotent without --expect-shards.
    check(None, &[shard(1, 2), shard(1, 2), shard(2, 2)]).unwrap();
}

#[test]
fn shard_check_rejects_missing_mixed_and_duplicate_shards() {
    let err = |e: Option<u32>, i: &[Option<Shard>]| check(e, i).unwrap_err().to_string();
    assert!(err(None, &[shard(1, 3), shard(3, 3)]).contains("2/3"));
    assert!(err(None, &[shard(1, 16), shard(2, 8)]).contains("16-shard"));
    assert!(err(Some(2), &[shard(1, 2), shard(1, 2)]).contains("more than once"));
    assert!(err(Some(4), &[shard(1, 2), shard(2, 2)]).contains("--expect-shards is 4"));
    assert!(err(Some(1), &[None]).contains("no shard spec"));
    assert!(err(Some(3), &[shard(1, 3), shard(2, 3)]).contains("3/3"));
}

#[test]
fn untagged_input_suspends_the_missing_index_check() {
    // An older report records no spec; it may be the shard that looks missing.
    check(None, &[shard(1, 2), None]).unwrap();
}

fn merge_one(report: Report, history: bool, gates: &MergeGates) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path();
    let p = tmp.join("s.json");
    report.write_json(&p).unwrap();
    let hist = tmp.join("entry.json");
    merge_reports(
        &[p],
        &ReportSinks {
            json: Some(tmp.join("c.json")),
            ..Default::default()
        },
        history.then_some(&hist),
        None,
        tmp,
        gates,
    )
    .map(|()| dir)
}

#[test]
fn max_errored_fails_after_writing_reports_but_before_history() {
    let r = Report::new(vec![
        MutantOutcome::killed(mutant("a")),
        MutantOutcome::error(mutant("b"), "boom".into()),
    ]);
    let gates = MergeGates {
        max_errored: Some(0),
        ..MergeGates::default()
    };
    let err = merge_one(r.clone(), true, &gates).unwrap_err();
    assert!(err.to_string().contains("1 mutant(s) errored"), "{err}");
    let ok = MergeGates {
        max_errored: Some(1),
        ..MergeGates::default()
    };
    let dir = merge_one(r, true, &ok).unwrap();
    assert!(dir.path().join("entry.json").exists());
}

#[test]
fn scoreless_merge_writes_no_history_entry() {
    let r = Report::new(vec![MutantOutcome::skipped(mutant("a"), "ty")]);
    let err = merge_one(r.clone(), true, &MergeGates::default()).unwrap_err();
    assert!(err.to_string().contains("N/A"), "{err}");
    // Without --history a scoreless merge is fine: it's just a report.
    merge_one(r, false, &MergeGates::default()).unwrap();
}

#[test]
fn sharded_report_round_trips_its_shard_spec() {
    let mut r = Report::new(vec![MutantOutcome::killed(mutant("a"))]);
    r.shard = shard(2, 4);
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("s.json");
    r.write_json(&p).unwrap();
    assert_eq!(crate::report::load(&p).unwrap().shard, shard(2, 4));
}

#[test]
fn merge_history_overwrites_rather_than_appends() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Report::new(vec![MutantOutcome::killed(mutant("a"))]);
    let p = tmp.path().join("s.json");
    r.write_json(&p).unwrap();
    let hist = tmp.path().join("entry.json");
    for _ in 0..2 {
        merge_reports(
            std::slice::from_ref(&p),
            &ReportSinks {
                json: Some(tmp.path().join("c.json")),
                ..Default::default()
            },
            Some(&hist),
            None,
            tmp.path(),
            &MergeGates::default(),
        )
        .unwrap();
    }
    // Re-running merge leaves exactly one staged line, not two.
    let raw = std::fs::read_to_string(&hist).unwrap();
    assert_eq!(raw.lines().filter(|l| !l.trim().is_empty()).count(), 1);
}

/// Writes one report per hash, merges them with `--history`, and returns
/// the merge result plus the staged entry's `config_hash`.
fn merge_hashed(hashes: &[Option<&str>], explicit: Option<&str>) -> Result<Option<String>> {
    let tmp = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = hashes
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let mut r = Report::new(vec![MutantOutcome::killed(mutant(&format!("m{i}")))]);
            r.config_hash = h.map(str::to_string);
            let p = tmp.path().join(format!("s{i}.json"));
            r.write_json(&p).unwrap();
            p
        })
        .collect();
    let hist = tmp.path().join("entry.json");
    merge_reports(
        &paths,
        &ReportSinks {
            json: Some(tmp.path().join("c.json")),
            ..Default::default()
        },
        Some(&hist),
        explicit.map(str::to_string),
        tmp.path(),
        &MergeGates::default(),
    )?;
    let raw = std::fs::read_to_string(&hist).unwrap();
    let entry: crate::history::HistoryEntry = serde_json::from_str(raw.trim()).unwrap();
    Ok(entry.config_hash)
}

/// Merges one report per duration with `--history` and returns the staged
/// entry's `duration_ms`.
fn merge_durations(durations: &[Option<u64>]) -> Option<u64> {
    let tmp = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = durations
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let mut r = Report::new(vec![MutantOutcome::killed(mutant(&format!("m{i}")))]);
            r.duration_ms = *d;
            let p = tmp.path().join(format!("s{i}.json"));
            r.write_json(&p).unwrap();
            p
        })
        .collect();
    let hist = tmp.path().join("entry.json");
    merge_reports(
        &paths,
        &ReportSinks::default(),
        Some(&hist),
        None,
        tmp.path(),
        &MergeGates::default(),
    )
    .unwrap();
    let raw = std::fs::read_to_string(&hist).unwrap();
    let entry: crate::history::HistoryEntry = serde_json::from_str(raw.trim()).unwrap();
    entry.duration_ms
}

#[test]
fn merge_sums_shard_durations() {
    assert_eq!(merge_durations(&[Some(1000), Some(250)]), Some(1250));
}

#[test]
fn merge_leaves_duration_unset_when_a_shard_predates_it() {
    assert_eq!(merge_durations(&[Some(1000), None]), None);
}

#[test]
fn merge_stamps_the_hash_the_shards_agree_on() {
    let got = merge_hashed(&[Some("abc"), Some("abc")], None).unwrap();
    assert_eq!(got.as_deref(), Some("abc"));
}

#[test]
fn merge_refuses_shards_with_different_configs() {
    let err = merge_hashed(&[Some("abc"), Some("xyz")], None).unwrap_err();
    assert!(err.to_string().contains("different configs"), "{err}");
}

#[test]
fn merge_explicit_config_hash_overrides_the_shards() {
    let got = merge_hashed(&[Some("abc"), Some("abc")], Some("override")).unwrap();
    assert_eq!(got.as_deref(), Some("override"));
}

#[test]
fn merge_leaves_hash_unset_when_a_shard_predates_it() {
    let got = merge_hashed(&[Some("abc"), None], None).unwrap();
    assert_eq!(got, None);
}

fn shard_skip(id: &str) -> MutantOutcome {
    MutantOutcome::skipped(mutant(id), "shard")
}

/// One shard's report over a 3-mutant universe: real verdict for the id it
/// owns, `shard` placeholders for the rest.
fn shard_report(owned: &str, outcome: MutantOutcome, universe: &[&str]) -> Vec<MutantOutcome> {
    universe
        .iter()
        .map(|&id| {
            if id == owned {
                outcome.clone()
            } else {
                shard_skip(id)
            }
        })
        .collect()
}

fn labels(outcomes: &[MutantOutcome]) -> Vec<(&str, &str)> {
    outcomes
        .iter()
        .map(|o| (o.mutant().id.as_str(), o.status_label()))
        .collect()
}

#[test]
fn real_verdicts_survive_shard_placeholders_regardless_of_order() {
    let universe = ["a", "b", "c"];
    // Three shards, each owning one mutant. Placeholders for "a" and "c"
    // appear AFTER their real verdicts here — the exact last-write-wins
    // collapse the old HashMap insert produced.
    let reports = vec![
        shard_report("a", MutantOutcome::killed(mutant("a")), &universe),
        shard_report("b", MutantOutcome::survived(mutant("b")), &universe),
        shard_report("c", MutantOutcome::timed_out(mutant("c")), &universe),
    ];
    let merged = combine_outcomes(reports.into_iter().map(Ok)).unwrap();
    assert_eq!(
        labels(&merged),
        vec![("a", "killed"), ("b", "survived"), ("c", "timeout")]
    );
}

fn budget_skip(id: &str) -> MutantOutcome {
    MutantOutcome::skipped(mutant(id), crate::filter::select::TIME_BUDGET_FILTER)
}

fn filter_of(o: &MutantOutcome) -> Option<&str> {
    match o {
        MutantOutcome::Skipped { filter, .. } => Some(filter),
        _ => None,
    }
}

#[test]
fn a_budget_skip_beats_placeholders_and_loses_to_a_leftover_verdict() {
    let universe = ["a", "b"];
    // Shard "a" owns a but ran out of time; the placeholder from shard "b"
    // comes first and must not read as a missing shard.
    let wave1 = vec![
        shard_report("b", MutantOutcome::killed(mutant("b")), &universe),
        shard_report("a", budget_skip("a"), &universe),
    ];
    let merged = combine_outcomes(wave1.clone().into_iter().map(Ok)).unwrap();
    assert_eq!(
        filter_of(&merged[0]),
        Some(crate::filter::select::TIME_BUDGET_FILTER)
    );

    // The leftover wave (--mutants-from): a verdict for a, placeholder for b.
    let wave2 = shard_report("a", MutantOutcome::survived(mutant("a")), &universe);
    for reports in [
        vec![merged.clone(), wave2.clone()],
        vec![wave2.clone(), merged.clone()],
    ] {
        let merged = combine_outcomes(reports.into_iter().map(Ok)).unwrap();
        assert_eq!(labels(&merged), vec![("a", "survived"), ("b", "killed")]);
    }
}

#[test]
fn a_slow_shards_budget_skip_never_conflicts_with_another_shards_verdict() {
    // Older reports skip every mutant past the deadline as
    // `time-budget` before the filters run, other shards' slices and
    // filter rejects included. Those must lose to the real outcome, not
    // read as a conflicting verdict.
    let slow = vec![budget_skip("a"), budget_skip("b"), budget_skip("c")];
    let other = vec![
        shard_skip("a"),
        MutantOutcome::killed(mutant("b")),
        MutantOutcome::skipped(mutant("c"), "profile"),
    ];
    for reports in [
        vec![slow.clone(), other.clone()],
        vec![other.clone(), slow.clone()],
    ] {
        let merged = combine_outcomes(reports.into_iter().map(Ok)).unwrap();
        assert_eq!(
            merged.iter().map(filter_of).collect::<Vec<_>>(),
            vec![
                Some(crate::filter::select::TIME_BUDGET_FILTER),
                None,
                Some("profile")
            ]
        );
    }
}

#[test]
fn require_complete_fails_on_a_budget_skip_after_writing_reports() {
    let r = Report::new(vec![MutantOutcome::killed(mutant("a")), budget_skip("b")]);
    // Default: merges (warns), and the history entry is written.
    let dir = merge_one(r.clone(), true, &MergeGates::default()).unwrap();
    assert!(dir.path().join("entry.json").exists());

    let gates = MergeGates {
        require_complete: true,
        ..MergeGates::default()
    };
    let err = merge_one(r, true, &gates).unwrap_err();
    assert!(
        err.to_string().contains("1 mutant(s) were never tested"),
        "{err}"
    );
}

#[test]
fn missing_shard_leaves_a_placeholder_and_errors() {
    let universe = ["a", "b", "c"];
    // Only two of three shards supplied — "c" is never given a real verdict.
    let reports = vec![
        shard_report("a", MutantOutcome::killed(mutant("a")), &universe),
        shard_report("b", MutantOutcome::survived(mutant("b")), &universe),
    ];
    let err = combine_outcomes(reports.into_iter().map(Ok))
        .unwrap_err()
        .to_string();
    assert!(err.contains("shard is missing"), "got: {err}");
}

#[test]
fn conflicting_real_verdicts_error() {
    let reports = vec![
        vec![MutantOutcome::killed(mutant("a"))],
        vec![MutantOutcome::survived(mutant("a"))],
    ];
    let err = combine_outcomes(reports.into_iter().map(Ok))
        .unwrap_err()
        .to_string();
    assert!(err.contains("conflicting verdicts"), "got: {err}");
}

#[test]
fn identical_verdicts_are_idempotent() {
    let reports = vec![
        vec![MutantOutcome::killed(mutant("a"))],
        vec![MutantOutcome::killed(mutant("a"))],
    ];
    let merged = combine_outcomes(reports.into_iter().map(Ok)).unwrap();
    assert_eq!(labels(&merged), vec![("a", "killed")]);
}

#[test]
fn non_shard_skips_are_preserved_not_treated_as_placeholders() {
    // A coverage-skip is a real decision by the owning shard and must
    // survive, unlike a shard placeholder.
    let universe = ["a", "b"];
    let reports = vec![
        shard_report(
            "a",
            MutantOutcome::skipped(mutant("a"), "coverage"),
            &universe,
        ),
        shard_report("b", MutantOutcome::killed(mutant("b")), &universe),
    ];
    let merged = combine_outcomes(reports.into_iter().map(Ok)).unwrap();
    assert_eq!(labels(&merged), vec![("a", "skipped"), ("b", "killed")]);
}

#[test]
fn same_status_different_detail_conflicts() {
    // Two real skips for one id with different filters share the "skipped"
    // label. A label-only conflict check would treat them as idempotent and
    // silently drop one; full-outcome comparison flags the disagreement.
    let reports = vec![
        vec![MutantOutcome::skipped(mutant("a"), "coverage")],
        vec![MutantOutcome::skipped(mutant("a"), "boundary")],
    ];
    let err = combine_outcomes(reports.into_iter().map(Ok))
        .unwrap_err()
        .to_string();
    assert!(err.contains("conflicting verdicts"), "got: {err}");
}

/// Writes `reports` (project dir, report) and runs an aggregating merge;
/// returns the merged JSON report.
fn aggregate_merge(reports: Vec<(&str, Report)>) -> Result<Report> {
    let tmp = tempfile::tempdir().unwrap();
    let inputs: Vec<PathBuf> = reports
        .into_iter()
        .enumerate()
        .map(|(i, (dir, r))| {
            let p = tmp.path().join(format!("r{i}.json"));
            r.write_json(&p).unwrap();
            PathBuf::from(format!("{dir}={}", p.display()))
        })
        .collect();
    let out = tmp.path().join("agg.json");
    merge_reports(
        &inputs,
        &ReportSinks {
            json: Some(out.clone()),
            ..Default::default()
        },
        None,
        None,
        tmp.path(),
        &MergeGates::default(),
    )?;
    Ok(crate::report::load(&out).unwrap())
}

fn verdicts(killed: usize, survived: usize) -> Report {
    let k = (0..killed).map(|i| MutantOutcome::killed(mutant(&format!("k{i}"))));
    let s = (0..survived).map(|i| MutantOutcome::survived(mutant(&format!("s{i}"))));
    Report::new(k.chain(s).collect())
}

#[test]
fn colliding_ids_across_projects_are_rebased_not_deduped() {
    // Same id in both projects, different verdicts: a plain merge would
    // bail on the conflict (or dedup identical ones).
    let agg = aggregate_merge(vec![
        (
            "packages/a",
            Report::new(vec![MutantOutcome::killed(mutant("x"))]),
        ),
        (
            "packages/b",
            Report::new(vec![MutantOutcome::survived(mutant("x"))]),
        ),
    ])
    .unwrap();
    assert_eq!(
        labels(&agg.outcomes),
        vec![("packages/a/x", "killed"), ("packages/b/x", "survived")]
    );
    assert_eq!(
        agg.outcomes[0].mutant().file,
        Path::new("packages/a/test.py")
    );
}

#[test]
fn absolute_mutant_paths_are_rerooted_at_the_project_dir() {
    let mut m = mutant("/ci/repo/packages/a/src/x.py@3:op:+->-");
    m.file = PathBuf::from("/ci/repo/packages/a/src/x.py");
    m.key = "/ci/repo/packages/a/src/x.py::f@1:op:+->-".into();
    let agg = aggregate_merge(vec![(
        "packages/a",
        Report::new(vec![MutantOutcome::killed(m.clone())]),
    )])
    .unwrap();
    let got = agg.outcomes[0].mutant();
    assert_eq!(got.file, Path::new("packages/a/src/x.py"));
    assert_eq!(got.id, "packages/a/src/x.py@3:op:+->-");
    assert_eq!(got.key, "packages/a/src/x.py::f@1:op:+->-");

    let err = aggregate_merge(vec![(
        "packages/b",
        Report::new(vec![MutantOutcome::killed(m)]),
    )])
    .unwrap_err();
    assert!(err.to_string().contains("is not under it"), "{err}");
}

#[test]
fn pooled_score_is_scored_weighted_with_worst_project_first() {
    // 9/10 and 1/90: pooled 10/100 = 10%, not the 50% mean.
    let agg = aggregate_merge(vec![("a", verdicts(9, 1)), ("b", verdicts(1, 89))]).unwrap();
    assert_eq!(agg.counts().mutation_score_opt(), Some(10.0));
    let dirs: Vec<&str> = agg.projects.iter().map(|p| p.dir.as_str()).collect();
    assert_eq!(dirs, ["b", "a"]);
    assert_eq!(agg.projects[1].counts.killed, 9);
}

#[test]
fn missing_shard_in_one_project_names_it() {
    let mut s1 = verdicts(1, 0);
    s1.shard = shard(1, 2);
    let err = aggregate_merge(vec![("a", verdicts(1, 0)), ("b", s1)]).unwrap_err();
    assert!(format!("{err:#}").contains("project b"), "{err:#}");
    assert!(format!("{err:#}").contains("2/2"), "{err:#}");
}

#[test]
fn bad_project_dirs_and_mixed_inputs_are_rejected() {
    for dirs in [["/abs", "b"], ["../up", "b"], ["a", "a/sub"], ["", "b"]] {
        let err = aggregate_merge(vec![(dirs[0], verdicts(1, 0)), (dirs[1], verdicts(1, 0))])
            .unwrap_err();
        assert!(err.to_string().contains("project"), "{dirs:?}: {err}");
    }
    let err = group_by_project(&[PathBuf::from("a=x.json"), PathBuf::from("y.json")]).unwrap_err();
    assert!(err.to_string().contains("no `DIR=` prefix"), "{err}");
    // Component-wise nesting: `a/bc` is not inside `a/b`.
    group_by_project(&[PathBuf::from("a/b=x"), PathBuf::from("a/bc=y")]).unwrap();
    // Shards of one project (trailing slash or not) land in one group.
    let groups = group_by_project(&[
        PathBuf::from("a=s1.json"),
        PathBuf::from("b=s.json"),
        PathBuf::from("a/=s2.json"),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(
        groups,
        [
            (
                "a".into(),
                vec![PathBuf::from("s1.json"), PathBuf::from("s2.json")]
            ),
            ("b".into(), vec![PathBuf::from("s.json")]),
        ]
    );
}

#[test]
fn scoreless_project_fails_the_aggregate() {
    let none = Report::new(vec![MutantOutcome::skipped(mutant("a"), "ty")]);
    let err = aggregate_merge(vec![("a", verdicts(5, 0)), ("b", none)]).unwrap_err();
    assert!(
        err.to_string().contains("project b scored no mutant"),
        "{err}"
    );
}

#[test]
fn aggregate_hash_is_order_free_and_tracks_each_project() {
    let p = |dir: &str, h: Option<&str>| ProjectSummary {
        dir: dir.into(),
        config_hash: h.map(str::to_string),
        counts: Default::default(),
    };
    let ab = aggregate_hash(&[p("a", Some("1")), p("b", Some("2"))]).unwrap();
    assert_eq!(
        aggregate_hash(&[p("b", Some("2")), p("a", Some("1"))]),
        Some(ab.clone())
    );
    assert_ne!(
        aggregate_hash(&[p("a", Some("1")), p("b", Some("3"))]),
        Some(ab.clone())
    );
    assert_ne!(aggregate_hash(&[p("a", Some("1"))]), Some(ab));
    assert_eq!(aggregate_hash(&[p("a", Some("1")), p("b", None)]), None);
}

#[test]
fn plain_merge_writes_no_projects_key() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("s.json");
    verdicts(1, 0).write_json(&p).unwrap();
    let out = tmp.path().join("c.json");
    merge_reports(
        &[p],
        &ReportSinks {
            json: Some(out.clone()),
            ..Default::default()
        },
        None,
        None,
        tmp.path(),
        &MergeGates::default(),
    )
    .unwrap();
    assert!(!std::fs::read_to_string(out).unwrap().contains("projects"));
}

#[test]
fn same_verdict_with_mutant_field_skew_is_idempotent() {
    // Same killed verdict for one id, but the reports disagree on a `Mutant`
    // field (an older report defaults `stmt_line` to 0). Payload-only
    // comparison must treat this as an idempotent re-merge, not a conflict.
    let mut old = mutant("a");
    old.stmt_line = 0;
    let mut new = mutant("a");
    new.stmt_line = 5;
    let reports = vec![
        vec![MutantOutcome::killed(old)],
        vec![MutantOutcome::killed(new)],
    ];
    let merged = combine_outcomes(reports.into_iter().map(Ok)).unwrap();
    assert_eq!(labels(&merged), vec![("a", "killed")]);
}

#[test]
fn same_verdict_compares_payloads_per_status() {
    use MutantOutcome as O;
    let m = || mutant("a");
    assert!(same_verdict(&O::survived(m()), &O::survived(m())));
    assert!(same_verdict(&O::timed_out(m()), &O::timed_out(m())));
    assert!(same_verdict(&O::skipped(m(), "ty"), &O::skipped(m(), "ty")));
    assert!(!same_verdict(
        &O::skipped(m(), "ty"),
        &O::skipped(m(), "ruff")
    ));
    assert!(same_verdict(
        &O::error(m(), "boom".into()),
        &O::error(m(), "boom".into())
    ));
    assert!(!same_verdict(
        &O::error(m(), "boom".into()),
        &O::error(m(), "bang".into())
    ));
    let eq = |r: &str, s: &str| O::equivalent(m(), r, s);
    assert!(same_verdict(&eq("r", "s"), &eq("r", "s")));
    assert!(!same_verdict(&eq("r", "s"), &eq("r2", "s")));
    assert!(!same_verdict(&eq("r", "s"), &eq("r", "s2")));
    assert!(!same_verdict(&O::killed(m()), &O::survived(m())));
}

#[test]
fn parse_shard_spec_accepts_valid_and_rejects_bad_specs() {
    assert_eq!(parse_shard_spec("1/1"), Ok((1, 1)));
    assert_eq!(parse_shard_spec("3/4"), Ok((3, 4)));
    assert!(parse_shard_spec("3")
        .unwrap_err()
        .contains("expected `i/n`"));
    assert!(parse_shard_spec("x/4").is_err());
    assert!(parse_shard_spec("1/y").is_err());
    assert_eq!(
        parse_shard_spec("1/0").unwrap_err(),
        "shard total must be >= 1"
    );
    assert!(parse_shard_spec("0/4")
        .unwrap_err()
        .contains("out of range"));
    assert!(parse_shard_spec("5/4")
        .unwrap_err()
        .contains("out of range"));
}

#[test]
fn stryker_sink_reads_thresholds_from_project_config() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path();
    let p = tmp.join("s.json");
    Report::new(vec![MutantOutcome::killed(mutant("a"))])
        .write_json(&p)
        .unwrap();
    let out = tmp.join("r.stryker.json");
    let sinks = ReportSinks {
        stryker: Some(out.clone()),
        ..Default::default()
    };
    let merge = || {
        merge_reports(
            std::slice::from_ref(&p),
            &sinks,
            None,
            None,
            tmp,
            &MergeGates::default(),
        )
    };

    std::fs::write(tmp.join("fermut.toml"), "[stryker_thresholds]\nhigh = 70\n").unwrap();
    merge().unwrap();
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(v["thresholds"], serde_json::json!({"high": 70, "low": 60}));

    // Invalid bands fail the merge instead of writing a misleading report.
    std::fs::write(tmp.join("fermut.toml"), "[stryker_thresholds]\nhigh = 50\n").unwrap();
    assert!(format!("{:#}", merge().unwrap_err()).contains("stryker_thresholds"));
}
