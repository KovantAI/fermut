use super::*;

fn entry(ts: &str, score: f64, branch: Option<&str>) -> HistoryEntry {
    HistoryEntry {
        schema_version: crate::history::CURRENT_SCHEMA_V,
        timestamp: ts.into(),
        mutation_score: score,
        // Non-zero so the entry is a real scored run, not a scoreless
        // vacuous-100 that trend/regression now filter out.
        killed: 1,
        survived: 0,
        timed_out: 0,
        skipped: 0,
        errored: 0,
        equivalent: 0,
        total: None,
        duration_ms: None,
        config_hash: None,
        fermut_version: None,
        git_sha: None,
        git_branch: branch.map(str::to_string),
        survivor_ids: None,
        excluded_ids: None,
        baseline: false,
        partial: false,
        projects: Vec::new(),
    }
}

#[test]
fn truncate_keeps_short_strings() {
    assert_eq!(truncate("hi", 5), "hi");
    assert_eq!(truncate("hello world", 5), "hello");
}

#[test]
fn normalize_since_accepts_date_only() {
    assert_eq!(
        normalize_date_bound("2026-06-01", false, "--since").unwrap(),
        "2026-06-01T00:00:00Z"
    );
}

#[test]
fn normalize_until_accepts_date_only_as_end_of_day() {
    assert_eq!(
        normalize_date_bound("2026-06-01", true, "--until").unwrap(),
        "2026-06-01T23:59:59Z"
    );
}

#[test]
fn normalize_bound_accepts_full_iso() {
    let s = "2026-06-01T12:34:56Z";
    assert_eq!(normalize_date_bound(s, false, "--since").unwrap(), s);
    assert_eq!(normalize_date_bound(s, true, "--until").unwrap(), s);
}

#[test]
fn normalize_bound_rejects_relative() {
    let err = normalize_date_bound("1 week ago", false, "--since").unwrap_err();
    assert!(err.to_string().contains("--since"));
    let err = normalize_date_bound("yesterday", true, "--until").unwrap_err();
    assert!(err.to_string().contains("--until"));
}

fn entry_with_hash(ts: &str, hash: Option<&str>) -> HistoryEntry {
    let mut e = entry(ts, 0.0, None);
    e.config_hash = hash.map(str::to_string);
    e
}

#[test]
fn mixed_hashes_detected() {
    let es = vec![
        entry_with_hash("a", Some("aaa")),
        entry_with_hash("b", Some("bbb")),
    ];
    assert!(crate::history::mixed_config_hashes(&es));
}

#[test]
fn uniform_hashes_not_flagged() {
    let es = vec![
        entry_with_hash("a", Some("aaa")),
        entry_with_hash("b", Some("aaa")),
    ];
    assert!(!crate::history::mixed_config_hashes(&es));
}

#[test]
fn streak_up_detected() {
    let es = vec![
        entry("a", 50.0, None),
        entry("b", 60.0, None),
        entry("c", 70.0, None),
        entry("d", 80.0, None),
    ];
    assert_eq!(history::trailing_streak(&es), Some((StreakDir::Up, 3)));
}

#[test]
fn streak_down_detected() {
    let es = vec![
        entry("a", 80.0, None),
        entry("b", 70.0, None),
        entry("c", 65.0, None),
    ];
    assert_eq!(history::trailing_streak(&es), Some((StreakDir::Down, 2)));
}

#[test]
fn streak_broken_by_direction_flip() {
    let es = vec![
        entry("a", 50.0, None),
        entry("b", 60.0, None), // up
        entry("c", 55.0, None), // down breaks the up streak
    ];
    // Trailing direction is down with only one move → not a streak.
    assert_eq!(history::trailing_streak(&es), None);
}

#[test]
fn streak_needs_minimum_three_entries() {
    let es = vec![entry("a", 50.0, None), entry("b", 60.0, None)];
    assert_eq!(history::trailing_streak(&es), None);
}

#[test]
fn streak_ignores_micro_movements() {
    // Deltas within ±0.05 are treated as flat (ties), so a near-zero
    // jitter run terminates the streak instead of being counted in it.
    let es = vec![
        entry("a", 50.0, None),
        entry("b", 60.0, None),
        entry("c", 60.02, None),
    ];
    assert_eq!(history::trailing_streak(&es), None);
}

#[test]
fn resolve_scale_fixed_returns_full_range() {
    let es = vec![entry("a", 85.0, None), entry("b", 95.0, None)];
    assert_eq!(
        resolve_scale(&es, TrendScale::Fixed),
        (0.0, 100.0, String::new())
    );
}

#[test]
fn resolve_scale_auto_uses_window_minmax() {
    let es = vec![
        entry("a", 85.0, None),
        entry("b", 92.5, None),
        entry("c", 95.0, None),
    ];
    let (lo, hi, label) = resolve_scale(&es, TrendScale::Auto);
    assert!((lo - 85.0).abs() < f64::EPSILON);
    assert!((hi - 95.0).abs() < f64::EPSILON);
    assert!(label.contains("85.0-95.0"));
}

#[test]
fn resolve_scale_ignores_partial_subset_score() {
    // A `--max-time` partial run scored a subset 40.0. It must not drop the
    // auto-scale floor — the range stays 85-95 over the comparable runs.
    let mut partial = entry("p", 40.0, None);
    partial.partial = true;
    let es = vec![entry("a", 85.0, None), partial, entry("c", 95.0, None)];
    let (lo, hi, label) = resolve_scale(&es, TrendScale::Auto);
    assert!(
        (lo - 85.0).abs() < f64::EPSILON,
        "partial 40 must not lower the floor"
    );
    assert!((hi - 95.0).abs() < f64::EPSILON);
    assert!(label.contains("85.0-95.0"));
}

#[test]
fn resolve_scale_auto_falls_back_when_span_under_1pt() {
    // Flat window — auto-scale would amplify noise.
    let es = vec![entry("a", 90.0, None), entry("b", 90.3, None)];
    let (lo, hi, label) = resolve_scale(&es, TrendScale::Auto);
    assert_eq!((lo, hi), (0.0, 100.0));
    assert!(label.is_empty());
}

#[test]
fn resolve_scale_empty_window_is_safe() {
    let (lo, hi, label) = resolve_scale(&[], TrendScale::Auto);
    assert_eq!((lo, hi), (0.0, 100.0));
    assert!(label.is_empty());
}

#[test]
fn group_by_file_aggregation_smoke() {
    // Smoke: ensure aggregation helpers can be called end-to-end with
    // realistic ids without panicking. Output-shape assertions live in
    // history.rs tests; this test guards the wiring path.
    let mut last = entry("t1", 80.0, None);
    last.survivor_ids = Some(vec![
        "src/a.py@1:x->y".into(),
        "src/a.py@2:x->y".into(),
        "src/b.py@1:x->y".into(),
    ]);
    let entries = vec![last];
    print_grouping(&entries, TrendGroupBy::File);
}

#[test]
fn print_human_renders_partial_baseline_and_scoreless_rows() {
    // Smoke: drive the full human table over the mix of run kinds the
    // `--max-time` work added branches for — a baseline anchor, a full run,
    // a `--max-time` partial subset run, and a scoreless vacuous-100 run.
    // Guards that the `[partial]`/`[baseline]` tag and N/A score-cell paths
    // (see `trend_step`/`is_comparable`) render end-to-end without panicking
    // on the mix. Output-shape assertions live in the history.rs unit tests.
    let anchor = {
        let mut e = entry("2026-01-01T00:00:00Z", 54.0, Some("main"));
        e.baseline = true;
        e
    };
    let full = entry("2026-01-02T00:00:00Z", 80.0, Some("main"));
    let partial = {
        let mut e = entry("2026-01-03T00:00:00Z", 40.0, Some("main"));
        e.partial = true; // --max-time-truncated subset score
        e
    };
    // Scoreless: zero denominator (killed+survived+timed_out == 0) → N/A.
    let scoreless = {
        let mut e = entry("2026-01-04T00:00:00Z", 100.0, Some("main"));
        e.killed = 0;
        assert!(e.is_scoreless() && !e.is_comparable());
        e
    };
    // A tagged run with no git info exercises the "tags only, empty git"
    // column branch (a partial run before any commit metadata was recorded).
    let partial_no_git = {
        let mut e = entry("2026-01-05T00:00:00Z", 42.0, None);
        e.partial = true;
        e
    };
    let entries = vec![anchor, full, partial, scoreless, partial_no_git];
    // diff on so `print_survivor_diff` is exercised too; group_by None.
    print_human(
        &entries,
        Path::new("/tmp/history.jsonl"),
        TrendScale::Auto,
        true,
        None,
    );
}

#[test]
fn missing_hashes_dont_trigger_warning() {
    let es = vec![
        entry_with_hash("a", Some("aaa")),
        entry_with_hash("b", None),
        entry_with_hash("c", Some("aaa")),
    ];
    assert!(!crate::history::mixed_config_hashes(&es));
}

fn strict_opts(history_path: PathBuf) -> TrendOpts {
    TrendOpts {
        path: PathBuf::from("."),
        history_path: Some(history_path),
        limit: 20,
        all: true,
        format: Format::Json,
        scale: TrendScale::Auto,
        branch: None,
        since: None,
        until: None,
        fail_on_regression: None,
        diff: false,
        group_by: None,
        strict: true,
        project: None,
    }
}

/// An aggregate entry over projects `(dir, config_hash, killed, survived)`.
fn agg(ts: &str, projects: &[(&str, &str, usize, usize)]) -> HistoryEntry {
    let mut e = entry(ts, 0.0, Some("main"));
    e.projects = projects
        .iter()
        .map(
            |&(dir, hash, killed, survived)| crate::report::ProjectSummary {
                dir: dir.into(),
                config_hash: Some(hash.into()),
                counts: crate::report::Counts {
                    killed,
                    survived,
                    ..Default::default()
                },
            },
        )
        .collect();
    let (k, s) = projects.iter().fold((0, 0), |(k, s), p| (k + p.2, s + p.3));
    e.killed = k;
    e.survived = s;
    e.mutation_score = 100.0 * k as f64 / (k + s) as f64;
    e
}

#[test]
fn project_drop_fails_the_gate_while_the_aggregate_rebaselines() {
    // `b`'s config changed (hash h2 → h3), so the aggregate hash would
    // change and its line re-baseline. `a` still dropped 90 → 50 on its
    // own unchanged hash: the per-project gate must catch it, and `b`'s
    // new hash must not read as a drop.
    let mut prev = agg("1", &[("a", "h1", 9, 1), ("b", "h2", 10, 0)]);
    prev.config_hash = Some("agg1".into());
    let mut curr = agg("2", &[("a", "h1", 5, 5), ("b", "h3", 1, 9)]);
    curr.config_hash = Some("agg2".into());
    let got = regressions(&[prev, curr], 1.0);
    assert_eq!(
        got,
        ["project a: mutation score regressed by 40.0 pts (threshold 1.0)"]
    );
}

#[test]
fn trend_project_filter_and_by_project_render() {
    let (_tmp, p) = write_history(&[
        agg(
            "2026-01-01T00:00:00Z",
            &[("a", "h1", 9, 1), ("b", "h2", 1, 1)],
        ),
        agg(
            "2026-01-02T00:00:00Z",
            &[("a", "h1", 8, 2), ("b", "h2", 2, 0)],
        ),
    ]);
    let mut opts = strict_opts(p);
    opts.format = Format::Human;
    opts.group_by = Some(TrendGroupBy::Project);
    // a: 90 → 80, under a 50-pt threshold.
    opts.fail_on_regression = Some(50.0);
    assert!(trend(opts.clone()).is_ok());
    opts.project = Some("a".into());
    assert!(trend(opts.clone()).is_ok());
    // Unknown project drops every entry: empty window, still ok.
    opts.project = Some("zzz".into());
    assert!(trend(opts).is_ok());
    // Non-aggregate latest entry: per-project view is silent.
    print_grouping(&[entry("t", 50.0, None)], TrendGroupBy::Project);
}

#[test]
fn regressions_reports_aggregate_drop_and_skips_rising_projects() {
    let prev = agg("1", &[("a", "h1", 9, 1)]);
    let curr = agg("2", &[("a", "h1", 10, 0)]);
    assert!(regressions(&[prev.clone(), curr], 1.0).is_empty());
    let drop = agg("2", &[("a", "h1", 1, 9)]);
    assert_eq!(
        regressions(&[prev, drop], 1.0),
        [
            "mutation score regressed by 80.0 pts (threshold 1.0)",
            "project a: mutation score regressed by 80.0 pts (threshold 1.0)",
        ]
    );
    assert!(regressions(&[], 1.0).is_empty());
}

#[test]
fn project_arg_drops_trailing_slash() {
    use clap::Parser;
    let cli = crate::cli::Cli::try_parse_from(["fermut", "trend", "--project", "pkg/a/"]).unwrap();
    let crate::cli::Cmd::Trend(args) = cli.cmd else {
        panic!("not trend")
    };
    assert_eq!(TrendOpts::from(args).project.as_deref(), Some("pkg/a"));
}

#[test]
fn project_view_keeps_only_that_projects_counts_hash_and_survivors() {
    let mut e = agg("1", &[("pkg/a", "h1", 3, 1), ("pkg/b", "h2", 0, 2)]);
    e.survivor_ids = Some(vec!["pkg/a/x.py@1".into(), "pkg/ab/y.py@2".into()]);
    let a = e.project("pkg/a").unwrap();
    assert_eq!((a.killed, a.survived), (3, 1));
    assert_eq!(a.mutation_score, 75.0);
    assert_eq!(a.config_hash.as_deref(), Some("h1"));
    assert_eq!(a.survivor_ids.unwrap(), ["pkg/a/x.py@1"]);
    assert!(a.projects.is_empty());
    assert!(e.project("pkg/c").is_none());
}

#[test]
fn strict_fails_on_a_malformed_line() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("history.jsonl");
    let good = serde_json::to_string(&entry("2026-06-04T12:00:00Z", 50.0, None)).unwrap();
    std::fs::write(&p, format!("{good}\nnot json\n")).unwrap();

    let err = trend(strict_opts(p)).unwrap_err().to_string();
    assert!(err.contains("malformed"), "got: {err}");
}

#[test]
fn filters_that_match_nothing_render_empty_in_both_formats() {
    let (_tmp, p) = write_history(&[
        entry("2026-06-01T12:00:00Z", 50.0, Some("main")),
        entry("2026-06-03T12:00:00Z", 60.0, Some("main")),
    ]);
    for format in [Format::Json, Format::Human] {
        // Branch mismatch empties the set.
        let mut o = strict_opts(p.clone());
        o.format = format;
        o.branch = Some("feature".into());
        assert!(trend(o).is_ok());
        // Since/until window between the two runs empties it too.
        let mut o = strict_opts(p.clone());
        o.format = format;
        o.since = Some("2026-06-02".into());
        o.until = Some("2026-06-02".into());
        assert!(trend(o).is_ok());
    }
    // A bad bound is an error, not an empty result.
    let mut o = strict_opts(p);
    o.since = Some("last week".into());
    assert!(trend(o).unwrap_err().to_string().contains("--since"));
}

#[test]
fn human_trend_with_diff_grouping_and_a_tolerated_regression() {
    // A drop below the threshold renders and returns Ok (no exit).
    let ids = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let mut a = entry("2026-06-01T12:00:00Z", 90.0, Some("main"));
    a.config_hash = Some("aaa".into());
    a.survivor_ids = ids(&["src/a.py@1:x->y", "src/a.py@9:gone"]);
    let mut b = entry("2026-06-02T12:00:00Z", 80.0, Some("main"));
    b.config_hash = Some("bbb".into()); // mixed hashes → note
    b.git_sha = Some("abc123".into());
    b.survivor_ids = ids(&["src/a.py@1:x->y", "src/a.py@9:gone"]);
    let mut c = entry("2026-06-03T12:00:00Z", 70.0, Some("main"));
    c.survivor_ids = ids(&["src/a.py@1:x->y", "src/b.py@2:new"]);
    let (_tmp, p) = write_history(&[a, b, c]);
    let mut o = strict_opts(p);
    o.format = Format::Human;
    o.branch = Some("main".into());
    o.since = Some("2026-06-01".into());
    o.until = Some("2026-06-30".into());
    o.diff = true;
    o.group_by = Some(TrendGroupBy::File);
    o.fail_on_regression = Some(50.0);
    assert!(trend(o).is_ok());
}

#[test]
fn print_grouping_is_silent_without_survivor_data() {
    // No entries, no survivor ids, and an empty id list all return early.
    print_grouping(&[], TrendGroupBy::File);
    print_grouping(&[entry("t", 50.0, None)], TrendGroupBy::File);
    let mut e = entry("t", 50.0, None);
    e.survivor_ids = Some(vec![]);
    print_grouping(&[e], TrendGroupBy::File);
}

#[test]
fn strict_does_not_fail_on_a_newer_schema_line() {
    // A newer-schema line is readable by a newer binary and unrepairable by
    // this one — --strict must warn, not fail, or version skew wedges CI.
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("history.jsonl");
    let good = serde_json::to_string(&entry("2026-06-04T12:00:00Z", 50.0, None)).unwrap();
    let newer = format!(
        r#"{{"v":{},"timestamp":"2026-06-05T12:00:00Z","mutation_score":80.0,"killed":4,"survived":1,"timed_out":0,"skipped":0,"errored":0}}"#,
        crate::history::CURRENT_SCHEMA_V + 1
    );
    std::fs::write(&p, format!("{good}\n{newer}\n")).unwrap();

    assert!(trend(strict_opts(p)).is_ok());
}

fn write_history(entries: &[HistoryEntry]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("history.jsonl");
    for e in entries {
        crate::history::append(&p, e).unwrap();
    }
    (tmp, p)
}

#[test]
fn trend_filters_by_branch_and_date_then_renders_both_formats() {
    let (_tmp, p) = write_history(&[
        entry("2026-01-01T00:00:00Z", 70.0, Some("main")),
        entry("2026-01-02T00:00:00Z", 75.0, Some("dev")),
        entry("2026-01-03T00:00:00Z", 80.0, Some("main")),
        entry("2026-01-05T00:00:00Z", 60.0, Some("main")),
    ]);
    let mut opts = strict_opts(p);
    opts.branch = Some("main".into());
    opts.since = Some("2026-01-01".into());
    opts.until = Some("2026-01-04".into());
    opts.all = false;
    opts.limit = 1;
    // A 10-pt rise passes any non-negative regression threshold.
    opts.fail_on_regression = Some(0.0);
    assert!(trend(opts.clone()).is_ok());
    opts.format = Format::Human;
    opts.group_by = Some(TrendGroupBy::File);
    assert!(trend(opts.clone()).is_ok());
    // A regression smaller than the threshold does not exit.
    opts.until = None; // includes the 80 → 60 drop
    opts.fail_on_regression = Some(50.0);
    assert!(trend(opts).is_ok());
}

#[test]
fn trend_with_no_matching_entries_is_ok_in_both_formats() {
    let (_tmp, p) = write_history(&[entry("2026-01-01T00:00:00Z", 70.0, Some("main"))]);
    let mut opts = strict_opts(p);
    opts.branch = Some("nope".into());
    assert!(trend(opts.clone()).is_ok());
    opts.format = Format::Human;
    assert!(trend(opts).is_ok());
}

#[test]
fn trend_rejects_malformed_date_bounds() {
    let (_tmp, p) = write_history(&[entry("2026-01-01T00:00:00Z", 70.0, None)]);
    let mut opts = strict_opts(p.clone());
    opts.since = Some("yesterday".into());
    assert!(trend(opts).unwrap_err().to_string().contains("--since"));
    let mut opts = strict_opts(p);
    opts.until = Some("tomorrow".into());
    assert!(trend(opts).unwrap_err().to_string().contains("--until"));
}

#[test]
fn survivor_diff_expands_new_persistent_and_killed() {
    // "old" survives all three runs (persistent, age 3), "gone" is killed
    // in the latest run, "new" appears only in the latest run.
    let mut a = entry("t1", 80.0, None);
    a.survivor_ids = Some(vec!["src/a.py@1:old".into(), "src/a.py@2:gone".into()]);
    let mut b = a.clone();
    b.timestamp = "t2".into();
    let mut c = entry("t3", 80.0, None);
    c.survivor_ids = Some(vec!["src/a.py@1:old".into(), "src/b.py@1:new".into()]);
    let entries = vec![a, b, c];
    let ages = crate::history::survivor_age_map(&entries);
    assert_eq!(ages.get("src/a.py@1:old").copied(), Some(3));
    // Wiring smoke for the expanded diff + grouping paths.
    print_survivor_diff(&entries, true);
    print_survivor_diff(&entries, false);
    print_grouping(&entries, TrendGroupBy::File);
    // An identical pair has an empty diff → silent early return.
    print_survivor_diff(&entries[..2], true);
    // A survivor marked equivalent is listed as excluded, not killed.
    let mut d = entries[2].clone();
    d.survivor_ids = Some(vec!["src/b.py@1:new".into()]);
    d.excluded_ids = Some(vec!["src/a.py@1:old".into()]);
    print_survivor_diff(&[entries[2].clone(), d], true);
}

#[test]
fn print_human_renders_regressing_streak_and_partial_git_cells() {
    // Strictly falling scores → negative deltas + a "regressing" streak;
    // git cells cover sha-only, branch+sha and no-git rows.
    let mut es: Vec<HistoryEntry> = [90.0, 80.0, 70.0]
        .iter()
        .enumerate()
        .map(|(i, s)| entry(&format!("2026-01-0{}T00:00:00Z", i + 1), *s, None))
        .collect();
    es[0].git_sha = Some("abc".into());
    es[1].git_branch = Some("main".into());
    es[1].git_sha = Some("def".into());
    assert!(matches!(
        crate::history::trailing_streak(&es),
        Some((StreakDir::Down, _))
    ));
    print_human(
        &es,
        Path::new("/tmp/h.jsonl"),
        TrendScale::Fixed,
        false,
        None,
    );
    // Grouping is silent on an empty window or an empty survivor list.
    print_grouping(&[], TrendGroupBy::File);
    let mut none = entry("t", 100.0, None);
    none.survivor_ids = Some(vec![]);
    print_grouping(&[none], TrendGroupBy::File);
}
